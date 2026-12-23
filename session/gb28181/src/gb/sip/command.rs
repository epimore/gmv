//! PJSIP-backed GB28181 outbound business commands.
//!
//! This module replaces the old `gb::handler::cmd`/rsip layer. It only sends
//! SIP bytes produced by `gmv_pjsip` and keeps small business waiters for APIs
//! that need a synchronous result.

use std::future::Future;
use std::time::Duration;

use base::chrono::{Duration as TimeDelta, Local};
use base::err::BaseErrorCode;
use base::exception::{GlobalError, GlobalResult, GlobalResultExt};
use base::log::{debug, error, warn};
use base::net::state::Protocol;
use gmv_domain::info::media_info_ext::MediaExt;
use gmv_nodec::error_code::GmvErrorCode;
use gmv_pjsip::gb28181::sdp::build_play_sdp;
use gmv_pjsip::gb28181::xml::{
    CONTENT_TYPE_MANSRTSP, build_mansrtsp_seek_body, build_mansrtsp_speed_body,
};
use gmv_pjsip::{
    SipDialogMethod, SipDialogRequest, SipDialogSnapshot, SipIncomingInviteAllow,
    SipInviteIdentity, SipInviteResponse, SipOutboundInvite, SipOutboundMessage,
    SipRestoredDialogRequest,
};

use crate::gb::SessionConf;
use crate::register::core::Register;
use crate::state::model::{LiveStreamProfile, PtzControlModel, TransMode};
use crate::state::session::Cache as GeneralCache;
use crate::storage::dialog_session::{
    DialogSessionType, DialogState, DialogTransport, EstablishedDialogFields, SipDialogSession,
    SipDialogSessionRepository,
};

use super::adapter::pjsip_protocol_from_base;
use super::invite::{
    AcceptBroadcastInviteRequest, GbBroadcastInvite, GbInviteAcceptedEvent, InvitePlayRequest,
    InviteStopRequest,
};
use super::message::{CreateDeviceMessageRequest, target_uri};
use super::native_runtime::NativeSipRuntimeHandle;
use super::runtime_cache::{
    BroadcastResponseKey, NativeInviteError, NativeInviteMetadata, NativeRuntimeFailure,
    SipRuntimeCache, recv_with_timeout,
};
use super::{sdp, xml};

const INVITE_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const BYE_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const REQUEST_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const DIALOG_EXPIRE_HOURS: i64 = 8;

struct DurableDialogReservation {
    signal_node_id: String,
    version: i64,
    mansrtsp_cseq: u32,
}

pub(crate) struct PendingInviteStop {
    stream_id: Option<String>,
    call_id: String,
    terminal_reason: String,
    reservation: Option<DurableDialogReservation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotToMode {
    SignalingPeer,
    BusinessTarget,
}

impl SnapshotToMode {
    pub fn from_storage(value: i64) -> GlobalResult<Self> {
        match value {
            0 => Ok(Self::SignalingPeer),
            1 => Ok(Self::BusinessTarget),
            _ => Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidRequest.code(),
                "snapshot_to_mode must be 0 (signaling_peer) or 1 (business_target)",
                |msg| error!("{msg}: value={value}"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignalingPeer => "signaling_peer",
            Self::BusinessTarget => "business_target",
        }
    }
}

pub(super) fn connected_target(device_id: &str) -> GlobalResult<(String, u16, Protocol)> {
    let Some(session) = Register::get_connected_device_session(device_id) else {
        return Err(device_not_connected(device_id));
    };
    Ok((
        session.association.remote_addr.ip().to_string(),
        session.association.remote_addr.port(),
        session.association.protocol,
    ))
}

fn device_supports_gb_2022(device_id: &str) -> bool {
    Register::get_connected_device_session(device_id)
        .is_some_and(|session| sdp::supports_gb_2022(session.gb_version.as_deref()))
}

async fn send_native_message_and_wait(request: CreateDeviceMessageRequest) -> GlobalResult<()> {
    let device_id = request.device_id.clone();
    send_native_message_on_device_and_wait(&device_id, request).await
}

async fn send_native_message_on_device_and_wait(
    device_id: &str,
    request: CreateDeviceMessageRequest,
) -> GlobalResult<()> {
    let Some(session) = Register::get_connected_device_session(device_id) else {
        return Err(device_not_connected(device_id));
    };
    let runtime = NativeSipRuntimeHandle::global()?;
    let operation_id = runtime.next_operation_id();
    let rx =
        SipRuntimeCache::global().insert_native_response_waiter(operation_id, REQUEST_WAIT_TIMEOUT);
    let conf = SessionConf::get_session_by_conf();
    let body = xml::encode_document(&request.body, session.gb_version.as_deref());
    let message = SipOutboundMessage {
        operation_id,
        association_id: 0,
        protocol: request.protocol,
        target_uri: request.target_uri(),
        to_uri: request.to_uri(),
        from_uri: format!("<sip:{}@{}:{}>", conf.domain_id, conf.wan_ip, conf.wan_port),
        content_type: request.content_type,
        body: body.to_vec(),
    };
    if let Err(err) = runtime.send_message(&session.association, message) {
        SipRuntimeCache::global().remove_native_response_waiter(operation_id);
        return Err(err);
    }
    let result = recv_with_timeout(rx, REQUEST_WAIT_TIMEOUT)
        .await
        .map_err(|reason| {
            SipRuntimeCache::global().remove_native_response_waiter(operation_id);
            GlobalError::new_biz_error(
                BaseErrorCode::Timeout.code(),
                "device SIP response timeout",
                |msg| {
                    error!(
                        "device_id={device_id}; operation_id={operation_id}; {msg}; reason={reason}"
                    )
                },
            )
        })?
        .map_err(|failure| native_runtime_failure(device_id, operation_id, "message", failure))?;
    if (200..300).contains(&result.status) {
        return Ok(());
    }
    Err(GlobalError::new_biz_error(
        BaseErrorCode::InvalidState.code(),
        "device rejected SIP request",
        |msg| {
            error!(
                "device_id={device_id}; operation_id={operation_id}; status={}; {msg}",
                result.status
            )
        },
    ))
}

fn mansrtsp_cseq(body: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(body).ok()?;
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("cseq")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

fn validate_mansrtsp_response(body: &[u8], expected_cseq: Option<u32>) -> GlobalResult<()> {
    if body.is_empty() {
        // Some GB28181 devices acknowledge INFO only at the SIP layer.
        return Ok(());
    }
    let text = std::str::from_utf8(body).map_err(|_| {
        GlobalError::new_biz_error(
            BaseErrorCode::InvalidRequest.code(),
            "invalid MANSRTSP response encoding",
            |msg| error!("{msg}"),
        )
    })?;
    let first_line = text.lines().next().unwrap_or_default().trim();
    if !first_line.starts_with("RTSP/") {
        return Ok(());
    }
    let status = first_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok());
    if !status.is_some_and(|status| (200..300).contains(&status)) {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "device rejected MANSRTSP control",
            |msg| error!("{msg}: status_line={first_line}"),
        ));
    }
    if let (Some(expected), Some(actual)) = (expected_cseq, mansrtsp_cseq(body))
        && expected != actual
    {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "MANSRTSP CSeq mismatch",
            |msg| error!("{msg}: expected={expected}; actual={actual}"),
        ));
    }
    Ok(())
}

async fn send_native_dialog_and_wait(
    device_id: &str,
    method: SipDialogMethod,
    call_id: String,
    content_type: Option<String>,
    body: Vec<u8>,
    timeout: Duration,
) -> GlobalResult<()> {
    if Register::get_connected_device_session(device_id).is_none() {
        return Err(device_not_connected(device_id));
    }
    let expected_mansrtsp_cseq = mansrtsp_cseq(&body);
    let runtime = NativeSipRuntimeHandle::global()?;
    let operation_id = runtime.next_operation_id();
    let rx = SipRuntimeCache::global().insert_native_response_waiter(operation_id, timeout);
    if let Err(err) = runtime.send_dialog_request(SipDialogRequest {
        operation_id,
        method,
        call_id: call_id.clone(),
        content_type,
        body,
    }) {
        SipRuntimeCache::global().remove_native_response_waiter(operation_id);
        return Err(err);
    }
    let result = recv_with_timeout(rx, timeout)
        .await
        .map_err(|reason| {
            SipRuntimeCache::global().remove_native_response_waiter(operation_id);
            GlobalError::new_biz_error(
                BaseErrorCode::Timeout.code(),
                "device SIP dialog response timeout",
                |msg| {
                    error!(
                        "device_id={device_id}; call_id={call_id}; operation_id={operation_id}; \
                     {msg}; reason={reason}"
                    )
                },
            )
        })?
        .map_err(|failure| native_runtime_failure(device_id, operation_id, "dialog", failure))?;
    if (200..300).contains(&result.status)
        || (method == SipDialogMethod::Bye && result.status == 481)
    {
        validate_mansrtsp_response(&result.metadata.body, expected_mansrtsp_cseq)?;
        return Ok(());
    }
    Err(GlobalError::new_biz_error(
        BaseErrorCode::InvalidState.code(),
        "device rejected SIP dialog request",
        |msg| {
            error!(
                "device_id={device_id}; call_id={call_id}; operation_id={operation_id}; \
                 status={}; {msg}",
                result.status
            )
        },
    ))
}

async fn send_restored_dialog_and_wait(
    device_id: &str,
    method: SipDialogMethod,
    session: &SipDialogSession,
    content_type: Option<String>,
    body: Vec<u8>,
    timeout: Duration,
) -> GlobalResult<()> {
    let association = Register::get_connected_device_session(device_id);
    if session.transport == DialogTransport::Tcp && association.is_none() {
        return Err(device_not_connected(device_id));
    }
    let expected_mansrtsp_cseq = mansrtsp_cseq(&body);
    let runtime = NativeSipRuntimeHandle::global()?;
    let operation_id = runtime.next_operation_id();
    let rx = SipRuntimeCache::global().insert_native_response_waiter(operation_id, timeout);
    let request = SipRestoredDialogRequest {
        operation_id,
        method,
        snapshot: dialog_snapshot_from_session(session)?,
        content_type,
        body,
    };
    if let Err(err) = runtime.send_restored_dialog_request(
        association.as_ref().map(|value| &value.association),
        request,
    ) {
        SipRuntimeCache::global().remove_native_response_waiter(operation_id);
        return Err(err);
    }
    let result = recv_with_timeout(rx, timeout)
        .await
        .map_err(|reason| {
            SipRuntimeCache::global().remove_native_response_waiter(operation_id);
            GlobalError::new_biz_error(
                BaseErrorCode::Timeout.code(),
                "device restored SIP dialog response timeout",
                |msg| {
                    error!(
                        "device_id={device_id}; call_id={}; operation_id={operation_id}; \
                     {msg}; reason={reason}",
                        session.call_id
                    )
                },
            )
        })?
        .map_err(|failure| {
            native_runtime_failure(device_id, operation_id, "restored_dialog", failure)
        })?;
    if (200..300).contains(&result.status)
        || (method == SipDialogMethod::Bye && result.status == 481)
    {
        validate_mansrtsp_response(&result.metadata.body, expected_mansrtsp_cseq)?;
        return Ok(());
    }
    Err(GlobalError::new_biz_error(
        BaseErrorCode::InvalidState.code(),
        "device rejected restored SIP dialog request",
        |msg| {
            error!(
                "device_id={device_id}; call_id={}; operation_id={operation_id}; \
                 status={}; {msg}",
                session.call_id, result.status
            )
        },
    ))
}

fn dialog_snapshot_from_session(session: &SipDialogSession) -> GlobalResult<SipDialogSnapshot> {
    let remote_tag = session.remote_tag.clone().ok_or_else(|| {
        GlobalError::new_sys_error("restored SIP dialog remote tag is missing", |msg| {
            error!("stream_id={}; {msg}", session.stream_id)
        })
    })?;
    let remote_target = session
        .contact_uri
        .clone()
        .unwrap_or_else(|| session.remote_uri.clone());
    Ok(SipDialogSnapshot {
        call_id: session.call_id.clone(),
        local_uri: session.local_uri.clone(),
        remote_uri: session.remote_uri.clone(),
        local_tag: session.local_tag.clone(),
        remote_tag,
        local_cseq: u32::try_from(session.local_cseq).map_err(|_| {
            GlobalError::new_sys_error("restored SIP dialog CSeq is out of range", |msg| {
                error!("stream_id={}; {msg}", session.stream_id)
            })
        })?,
        remote_target,
        route_set: session.route_set.clone(),
        protocol: match session.transport {
            DialogTransport::Udp => gmv_pjsip::SipTransportProtocol::Udp,
            DialogTransport::Tcp => gmv_pjsip::SipTransportProtocol::Tcp,
            DialogTransport::Tls => gmv_pjsip::SipTransportProtocol::Tls,
        },
        association_id: 0,
        local_addr: session.local_sip_addr.parse().map_err(|_| {
            GlobalError::new_sys_error("invalid restored local SIP address", |msg| {
                error!("stream_id={}; {msg}", session.stream_id)
            })
        })?,
        remote_addr: session.remote_sip_addr.parse().map_err(|_| {
            GlobalError::new_sys_error("invalid restored remote SIP address", |msg| {
                error!("stream_id={}; {msg}", session.stream_id)
            })
        })?,
    })
}

fn stream_call_id(stream_id: &str) -> GlobalResult<String> {
    GeneralCache::stream_call_id(stream_id).ok_or_else(|| {
        GlobalError::new_biz_error(
            BaseErrorCode::NotFound.code(),
            "SIP dialog not found",
            |msg| error!("stream_id={stream_id}; {msg}"),
        )
    })
}

fn device_not_connected(device_id: &str) -> GlobalError {
    GlobalError::new_biz_error(
        BaseErrorCode::NotFound.code(),
        "device is not registered or connected",
        |msg| error!("device_id={device_id}; {msg}"),
    )
}

fn native_runtime_failure(
    device_id: &str,
    operation_id: u64,
    action: &str,
    failure: NativeRuntimeFailure,
) -> GlobalError {
    let stopped = failure == NativeRuntimeFailure::Stopped;
    GlobalError::new_sys_error("native SIP runtime operation failed", |msg| {
        if stopped {
            debug!(
                "device_id={device_id}; operation_id={operation_id}; action={action}; \
                 stage=native_runtime; outcome=local_cancelled; reason={failure}; {msg}"
            );
        } else {
            error!(
                "device_id={device_id}; operation_id={operation_id}; action={action}; \
                 stage=native_runtime; outcome=failed; reason={failure}; {msg}"
            );
        }
    })
}

fn format_gb_ssrc(ssrc: u32) -> String {
    format!("{ssrc:010}")
}

fn normalize_gb_ssrc(ssrc: &str) -> GlobalResult<String> {
    let ssrc = ssrc.trim();
    if ssrc.len() != 10 || !ssrc.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidRequest.code(),
            "invalid GB28181 SSRC",
            |msg| error!("{msg}: ssrc={ssrc}"),
        ));
    }
    Ok(ssrc.to_string())
}

fn invite_subject(channel_id: &str, receiver_id: &str, ssrc: u32) -> String {
    let ssrc = format_gb_ssrc(ssrc);
    format!("{channel_id}:{ssrc},{receiver_id}:0")
}

pub async fn broadcast_notify_and_wait(
    device_id: &str,
    target_id: &str,
    sn: u32,
) -> GlobalResult<GbBroadcastInvite> {
    let (host, port, protocol) = connected_target(device_id)?;
    let registration_epoch_id = Register::registration_epoch_id(device_id);
    let protocol = pjsip_protocol_from_base(protocol);
    let source_id = SessionConf::get_session_by_conf().domain_id;
    let response_key = BroadcastResponseKey {
        sn: sn.to_string(),
        target_id: target_id.to_string(),
    };
    let response_rx = SipRuntimeCache::global()
        .insert_broadcast_response_waiter(response_key.clone(), INVITE_WAIT_TIMEOUT);
    let mut invite_rx = SipRuntimeCache::global().insert_broadcast_invite_waiter(
        target_id.to_string(),
        source_id.clone(),
        INVITE_WAIT_TIMEOUT,
    );
    if let Err(err) =
        NativeSipRuntimeHandle::global()?.allow_incoming_invite(SipIncomingInviteAllow {
            target_id: target_id.to_string(),
            source_id: source_id.clone(),
            remote_address: host.clone(),
            protocol,
            ttl: INVITE_WAIT_TIMEOUT,
        })
    {
        SipRuntimeCache::global().remove_broadcast_response_waiter(&response_key);
        reject_buffered_broadcast_invite(&mut invite_rx);
        SipRuntimeCache::global().remove_broadcast_invite_waiter(target_id);
        return Err(err);
    }
    let request = CreateDeviceMessageRequest::broadcast_notify(
        target_id, host, port, protocol, sn, &source_id,
    );
    if let Err(err) = send_native_message_on_device_and_wait(device_id, request).await {
        SipRuntimeCache::global().remove_broadcast_response_waiter(&response_key);
        reject_buffered_broadcast_invite(&mut invite_rx);
        SipRuntimeCache::global().remove_broadcast_invite_waiter(target_id);
        return Err(err);
    }
    match recv_with_timeout(response_rx, INVITE_WAIT_TIMEOUT).await {
        Ok(true) => {}
        Ok(false) => {
            reject_buffered_broadcast_invite(&mut invite_rx);
            SipRuntimeCache::global().remove_broadcast_invite_waiter(target_id);
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "device rejected broadcast notification",
                |msg| error!("device_id={device_id}; target_id={target_id}; {msg}"),
            ));
        }
        Err(reason) => {
            SipRuntimeCache::global().remove_broadcast_response_waiter(&response_key);
            reject_buffered_broadcast_invite(&mut invite_rx);
            SipRuntimeCache::global().remove_broadcast_invite_waiter(target_id);
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::Timeout.code(),
                "device broadcast response timeout",
                |msg| {
                    error!("device_id={device_id}; target_id={target_id}; {msg}; reason={reason}")
                },
            ));
        }
    }
    let invite = recv_with_timeout(invite_rx, INVITE_WAIT_TIMEOUT)
        .await
        .map_err(|reason| {
            SipRuntimeCache::global().remove_broadcast_invite_waiter(target_id);
            GlobalError::new_biz_error(
                BaseErrorCode::Timeout.code(),
                "device broadcast INVITE timeout",
                |msg| {
                    error!("device_id={device_id}; target_id={target_id}; {msg}; reason={reason}")
                },
            )
        })?;
    if !Register::registration_epoch_matches(device_id, registration_epoch_id.as_deref()) {
        reject_broadcast_invite(&invite.call_id, 481, "Registration epoch changed");
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "device registration epoch changed during broadcast setup",
            |msg| error!("device_id={device_id}; target_id={target_id}; {msg}"),
        ));
    }
    Ok(GbBroadcastInvite {
        invite,
        registration_epoch_id,
    })
}

fn reject_buffered_broadcast_invite(
    invite_rx: &mut base::tokio::sync::oneshot::Receiver<super::invite::GbIncomingInviteEvent>,
) {
    if let Ok(invite) = invite_rx.try_recv() {
        reject_broadcast_invite(&invite.call_id, 503, "Broadcast setup failed");
    }
}

pub fn reject_broadcast_invite(call_id: &str, status_code: u16, reason: &str) {
    let Ok(runtime) = NativeSipRuntimeHandle::global() else {
        return;
    };
    if let Err(err) = runtime.respond_invite(SipInviteResponse {
        call_id: call_id.to_string(),
        status_code,
        reason: Some(reason.to_string()),
        content_type: None,
        body: Vec::new(),
    }) {
        warn!("queue broadcast INVITE rejection failed: call_id={call_id}; err={err}");
    }
}

pub async fn accept_broadcast_invite(req: AcceptBroadcastInviteRequest) -> GlobalResult<()> {
    if !Register::registration_epoch_matches(&req.device_id, req.registration_epoch_id.as_deref()) {
        reject_broadcast_invite(&req.invite.call_id, 481, "Registration epoch changed");
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "device registration epoch changed before broadcast INVITE acceptance",
            |msg| {
                error!(
                    "device_id={}; call_id={}; {msg}",
                    req.device_id, req.invite.call_id
                )
            },
        ));
    }
    let snapshot = &req.invite.dialog_snapshot;
    let signal_node_id = SessionConf::get_session_by_conf().domain_id;
    let registration_epoch_id = req.registration_epoch_id.clone();
    let now = Local::now().naive_local();
    let session = SipDialogSession {
        stream_id: req.broadcast_id.clone(),
        parent_stream_id: Some(req.parent_broadcast_id),
        device_id: req.device_id.clone(),
        channel_id: req.channel_id.clone(),
        session_type: DialogSessionType::Broadcast,
        requested_stream_profile: None,
        effective_stream_profile: None,
        stream_profile_verification: None,
        signal_node_id: signal_node_id.clone(),
        media_node_id: req.media_node_id,
        ssrc: Some(format!("{:010}", req.ssrc)),
        registration_epoch_id: registration_epoch_id.clone(),
        call_id: req.invite.call_id.clone(),
        local_uri: snapshot.local_uri.clone(),
        remote_uri: snapshot.remote_uri.clone(),
        local_tag: snapshot.local_tag.clone(),
        remote_tag: None,
        local_cseq: i64::from(snapshot.local_cseq),
        remote_cseq: Some(i64::from(req.invite.cseq)),
        contact_uri: Some(snapshot.remote_target.clone()),
        route_set: snapshot.route_set.clone(),
        local_sip_addr: snapshot.local_addr.to_string(),
        remote_sip_addr: snapshot.remote_addr.to_string(),
        transport: dialog_transport(snapshot.protocol),
        state: DialogState::Inviting,
        established_at: None,
        terminated_at: None,
        terminal_reason: None,
        stop_reason: None,
        error_code: None,
        last_seen_at: now,
        expire_at: now + TimeDelta::hours(DIALOG_EXPIRE_HOURS),
        version: 0,
        created_at: now,
        updated_at: now,
    };
    if let Err(err) = SipDialogSessionRepository::insert_inviting(&session).await {
        reject_broadcast_invite(&req.invite.call_id, 500, "Persist broadcast dialog failed");
        return Err(err);
    }
    if !Register::registration_epoch_matches(&req.device_id, registration_epoch_id.as_deref()) {
        mark_inviting_terminal(&req.broadcast_id, &signal_node_id, DialogState::Orphan).await;
        reject_broadcast_invite(&req.invite.call_id, 481, "Registration epoch changed");
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "device registration epoch changed while persisting broadcast INVITE",
            |msg| {
                error!(
                    "broadcast_id={}; call_id={}; {msg}",
                    req.broadcast_id, req.invite.call_id
                )
            },
        ));
    }
    let sdp = format!(
        "v=0\r\no={source} 0 0 IN IP4 {ip}\r\ns=Play\r\nc=IN IP4 {ip}\r\nt=0 0\r\nm=audio {port} RTP/AVP {pt}\r\na=sendonly\r\na=rtpmap:{pt} PCMA/8000/1\r\nf=v/////a/1/8/1\r\ny={ssrc:010}\r\n",
        source = signal_node_id,
        ip = req.media_ip,
        port = req.media_port,
        pt = req.payload_type,
        ssrc = req.ssrc,
    );
    if let Err(err) = NativeSipRuntimeHandle::global()?.respond_invite(SipInviteResponse {
        call_id: req.invite.call_id.clone(),
        status_code: 200,
        reason: Some("OK".into()),
        content_type: Some("application/sdp".into()),
        body: sdp.into_bytes(),
    }) {
        mark_inviting_terminal(&req.broadcast_id, &signal_node_id, DialogState::Orphan).await;
        return Err(err);
    }
    let established_at = Local::now().naive_local();
    let fields = EstablishedDialogFields {
        remote_tag: snapshot.remote_tag.clone(),
        local_cseq: i64::from(snapshot.local_cseq),
        remote_cseq: Some(i64::from(req.invite.cseq)),
        contact_uri: Some(snapshot.remote_target.clone()),
        route_set: snapshot.route_set.clone(),
        local_sip_addr: snapshot.local_addr.to_string(),
        remote_sip_addr: snapshot.remote_addr.to_string(),
        established_at,
        last_seen_at: established_at,
        expire_at: established_at + TimeDelta::hours(DIALOG_EXPIRE_HOURS),
        updated_at: established_at,
    };
    match SipDialogSessionRepository::cas_mark_established(
        &req.broadcast_id,
        &signal_node_id,
        registration_epoch_id.as_deref(),
        0,
        &fields,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            rollback_established_invite(
                &req.device_id,
                &req.broadcast_id,
                &signal_node_id,
                &req.invite.call_id,
                DialogState::Orphan,
            )
            .await;
            return Err(GlobalError::new_sys_error(
                "broadcast dialog ESTABLISHED CAS lost",
                |msg| {
                    error!(
                        "broadcast_id={}; call_id={}; {msg}",
                        req.broadcast_id, req.invite.call_id
                    )
                },
            ));
        }
        Err(err) => {
            rollback_established_invite(
                &req.device_id,
                &req.broadcast_id,
                &signal_node_id,
                &req.invite.call_id,
                DialogState::Orphan,
            )
            .await;
            return Err(err);
        }
    }
    if !SipRuntimeCache::global().restore_stream_index_for_registration_epoch(
        &req.device_id,
        registration_epoch_id.as_deref(),
        req.invite.call_id.clone(),
        req.broadcast_id.clone(),
    ) {
        rollback_established_invite(
            &req.device_id,
            &req.broadcast_id,
            &signal_node_id,
            &req.invite.call_id,
            DialogState::Orphan,
        )
        .await;
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "device registration epoch changed while establishing broadcast INVITE",
            |msg| {
                error!(
                    "broadcast_id={}; call_id={}; {msg}",
                    req.broadcast_id, req.invite.call_id
                )
            },
        ));
    }
    Ok(())
}

pub async fn query_catalog(device_id: &str, sn: u32) -> GlobalResult<()> {
    let (host, port, proto) = connected_target(device_id)?;
    send_native_message_and_wait(CreateDeviceMessageRequest::catalog_query(
        device_id.to_string(),
        host,
        port,
        pjsip_protocol_from_base(proto),
        sn,
    ))
    .await
}

pub async fn query_device_info(device_id: &str, sn: u32) -> GlobalResult<()> {
    let (host, port, proto) = connected_target(device_id)?;
    send_native_message_and_wait(CreateDeviceMessageRequest::device_info_query(
        device_id.to_string(),
        host,
        port,
        pjsip_protocol_from_base(proto),
        sn,
    ))
    .await
}

pub async fn query_record_info(
    parent_device_id: &str,
    channel_id: &str,
    sn: u32,
    start_time: &str,
    end_time: &str,
) -> GlobalResult<()> {
    let (host, port, proto) = connected_target(parent_device_id)?;
    send_native_message_and_wait(CreateDeviceMessageRequest::record_info_query(
        parent_device_id.to_string(),
        channel_id,
        host,
        port,
        pjsip_protocol_from_base(proto),
        sn,
        start_time,
        end_time,
    ))
    .await
}

pub async fn query_preset(device_id: &str) -> GlobalResult<()> {
    let (host, port, proto) = connected_target(device_id)?;
    send_native_message_and_wait(CreateDeviceMessageRequest::preset_query(
        device_id.to_string(),
        host,
        port,
        pjsip_protocol_from_base(proto),
    ))
    .await
}

pub async fn send_xml_message(device_id: &str, body: String) -> GlobalResult<()> {
    let (host, port, proto) = connected_target(device_id)?;
    send_native_message_and_wait(CreateDeviceMessageRequest::xml(
        device_id.to_string(),
        host,
        port,
        pjsip_protocol_from_base(proto),
        body,
    ))
    .await
}

pub async fn control_ptz(model: &PtzControlModel) -> GlobalResult<()> {
    let sn = super::sequence::next_sn();
    let command = build_ptz_command(model)?;
    let body = xml::build_ptz_control(sn, &model.channelId, &command);
    send_xml_message(&model.deviceId, body).await
}

fn build_ptz_command(model: &PtzControlModel) -> GlobalResult<String> {
    if model.leftRight > 2 || model.upDown > 2 || model.inOut > 2 || model.zoomSpeed > 15 {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidRequest.code(),
            "invalid PTZ control parameter",
            |msg| {
                error!(
                    "{msg}: left_right={}, up_down={}, in_out={}, zoom_speed={}",
                    model.leftRight, model.upDown, model.inOut, model.zoomSpeed
                )
            },
        ));
    }

    let mut bytes = [0xA5, 0x0F, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
    bytes[3] |= match model.leftRight {
        1 => 0x02,
        2 => 0x01,
        _ => 0,
    };
    bytes[3] |= match model.upDown {
        1 => 0x08,
        2 => 0x04,
        _ => 0,
    };
    bytes[3] |= match model.inOut {
        1 => 0x20,
        2 => 0x10,
        _ => 0,
    };
    bytes[4] = model.horizonSpeed;
    bytes[5] = model.verticalSpeed;
    bytes[6] = model.zoomSpeed << 4;
    bytes[7] = (bytes.iter().map(|value| u16::from(*value)).sum::<u16>() % 256) as u8;
    Ok(bytes.iter().map(|value| format!("{value:02X}")).collect())
}

pub async fn snapshot_image_call(
    device_id: &str,
    channel_id: &str,
    to_mode: SnapshotToMode,
    sn: u32,
    count: u8,
    interval: u8,
    url: &str,
    session_id: &str,
) -> GlobalResult<()> {
    let (host, port, proto) = connected_target(device_id)?;
    send_native_message_and_wait(CreateDeviceMessageRequest::snapshot_control(
        device_id.to_string(),
        (to_mode == SnapshotToMode::BusinessTarget).then(|| channel_id.to_string()),
        channel_id,
        host,
        port,
        pjsip_protocol_from_base(proto),
        sn,
        count,
        interval,
        url,
        session_id,
    ))
    .await
}

pub async fn invite_play(req: InvitePlayRequest) -> GlobalResult<()> {
    let device_id = req.device_id.clone();
    let Some(session) = Register::get_connected_device_session(&device_id) else {
        return Err(device_not_connected(&device_id));
    };
    let runtime = NativeSipRuntimeHandle::global()?;
    let protocol = pjsip_protocol_from_base(session.association.protocol);
    let operation_id = runtime.next_operation_id();
    let conf = SessionConf::get_session_by_conf();
    let sdp = req.sdp.unwrap_or_else(|| {
        build_play_sdp(gmv_pjsip::gb28181::sdp::PlaySdpOptions {
            ip: req.media_ip,
            port: req.media_port,
            ssrc: req.ssrc,
            payload_type: req.payload_type,
        })
    });
    runtime.send_invite(
        &session.association,
        SipOutboundInvite {
            operation_id,
            association_id: 0,
            protocol,
            identity: SipInviteIdentity::generate(),
            target_uri: target_uri(&req.device_id, &req.device_host, req.device_port, protocol),
            from_uri: format!("<sip:{}@{}:{}>", conf.domain_id, conf.wan_ip, conf.wan_port),
            contact_uri: format!(
                "<{}>",
                target_uri(
                    &conf.domain_id,
                    &conf.wan_ip.to_string(),
                    conf.wan_port,
                    protocol,
                )
            ),
            subject: Some(req.subject.unwrap_or_else(|| {
                invite_subject(&req.channel_id, conf.media_receiver_id(), req.ssrc)
            })),
            sdp,
        },
    )
}

pub async fn invite_play_and_wait<F>(
    req: InvitePlayRequest,
    prepare_media: F,
) -> GlobalResult<GbInviteAcceptedEvent>
where
    F: Future<Output = GlobalResult<()>>,
{
    let device_id = req.device_id.clone();
    let stream_id = req.stream_id.clone();
    let Some(session) = Register::get_connected_device_session(&device_id) else {
        return Err(device_not_connected(&device_id));
    };
    let runtime = NativeSipRuntimeHandle::global()?;
    let operation_id = runtime.next_operation_id();
    let protocol = pjsip_protocol_from_base(session.association.protocol);
    let conf = SessionConf::get_session_by_conf();
    let sdp = req.sdp.clone().unwrap_or_else(|| {
        build_play_sdp(gmv_pjsip::gb28181::sdp::PlaySdpOptions {
            ip: req.media_ip,
            port: req.media_port,
            ssrc: req.ssrc,
            payload_type: req.payload_type,
        })
    });
    let identity = SipInviteIdentity::generate();
    let invite = SipOutboundInvite {
        operation_id,
        association_id: 0,
        protocol,
        identity: identity.clone(),
        target_uri: target_uri(&req.device_id, &req.device_host, req.device_port, protocol),
        from_uri: format!("<sip:{}@{}:{}>", conf.domain_id, conf.wan_ip, conf.wan_port),
        contact_uri: format!(
            "<{}>",
            target_uri(
                &conf.domain_id,
                &conf.wan_ip.to_string(),
                conf.wan_port,
                protocol,
            )
        ),
        subject: Some(req.subject.clone().unwrap_or_else(|| {
            invite_subject(&req.channel_id, conf.media_receiver_id(), req.ssrc)
        })),
        sdp,
    };
    let signal_node_id = conf.domain_id.clone();
    let now = Local::now().naive_local();
    let registration_epoch_id = session.registration_epoch_id.clone();
    SipDialogSessionRepository::insert_inviting(&SipDialogSession {
        stream_id: stream_id.clone(),
        parent_stream_id: None,
        device_id: device_id.clone(),
        channel_id: req.channel_id.clone(),
        session_type: req.session_type,
        requested_stream_profile: req.requested_stream_profile.clone(),
        effective_stream_profile: req.requested_stream_profile.clone(),
        stream_profile_verification: req
            .requested_stream_profile
            .as_ref()
            .map(|_| "UNVERIFIED".to_string()),
        signal_node_id: signal_node_id.clone(),
        media_node_id: req.media_node_id.clone(),
        ssrc: Some(format_gb_ssrc(req.ssrc)),
        registration_epoch_id: registration_epoch_id.clone(),
        call_id: identity.call_id.clone(),
        local_uri: invite.from_uri.clone(),
        remote_uri: invite.target_uri.clone(),
        local_tag: identity.local_tag.clone(),
        remote_tag: None,
        local_cseq: i64::from(identity.local_cseq),
        remote_cseq: None,
        contact_uri: None,
        route_set: Vec::new(),
        local_sip_addr: session.association.local_addr.to_string(),
        remote_sip_addr: session.association.remote_addr.to_string(),
        transport: dialog_transport(protocol),
        state: DialogState::Inviting,
        established_at: None,
        terminated_at: None,
        terminal_reason: None,
        stop_reason: None,
        error_code: None,
        last_seen_at: now,
        expire_at: now + TimeDelta::hours(DIALOG_EXPIRE_HOURS),
        version: 0,
        created_at: now,
        updated_at: now,
    })
    .await?;
    prepare_media.await?;
    let rx = SipRuntimeCache::global().insert_native_invite_waiter(
        operation_id,
        NativeInviteMetadata {
            device_id: device_id.clone(),
            channel_id: req.channel_id.clone(),
            stream_id: stream_id.clone(),
            ssrc: Some(req.ssrc),
            registration_epoch_id: registration_epoch_id.clone(),
        },
        INVITE_WAIT_TIMEOUT,
    );
    if let Err(err) = runtime.send_invite(&session.association, invite) {
        SipRuntimeCache::global().remove_native_invite_waiter(operation_id);
        mark_inviting_terminal(&stream_id, &signal_node_id, DialogState::Terminated).await;
        return Err(err);
    }
    match recv_with_timeout(rx, INVITE_WAIT_TIMEOUT).await {
        Ok(Ok(event)) => {
            let snapshot = &event.dialog_snapshot;
            if !Register::registration_epoch_matches(&device_id, registration_epoch_id.as_deref()) {
                rollback_established_invite(
                    &device_id,
                    &stream_id,
                    &signal_node_id,
                    &event.call_id,
                    DialogState::Orphan,
                )
                .await;
                return Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "device registration epoch changed during INVITE",
                    |msg| error!("stream_id={stream_id}; call_id={}; {msg}", event.call_id),
                ));
            }
            if snapshot.call_id != identity.call_id
                || snapshot.local_tag != identity.local_tag
                || snapshot.local_cseq != identity.local_cseq
                || snapshot.protocol != protocol
            {
                rollback_established_invite(
                    &device_id,
                    &stream_id,
                    &signal_node_id,
                    &event.call_id,
                    DialogState::Orphan,
                )
                .await;
                return Err(GlobalError::new_sys_error(
                    "INVITE dialog snapshot does not match persisted identity",
                    |msg| error!("stream_id={stream_id}; call_id={}; {msg}", event.call_id),
                ));
            }
            let established_at = Local::now().naive_local();
            let fields = EstablishedDialogFields {
                remote_tag: snapshot.remote_tag.clone(),
                local_cseq: i64::from(snapshot.local_cseq),
                remote_cseq: None,
                contact_uri: Some(snapshot.remote_target.clone()),
                route_set: snapshot.route_set.clone(),
                local_sip_addr: snapshot.local_addr.to_string(),
                remote_sip_addr: snapshot.remote_addr.to_string(),
                established_at,
                last_seen_at: established_at,
                expire_at: established_at + TimeDelta::hours(DIALOG_EXPIRE_HOURS),
                updated_at: established_at,
            };
            match SipDialogSessionRepository::cas_mark_established(
                &stream_id,
                &signal_node_id,
                registration_epoch_id.as_deref(),
                0,
                &fields,
            )
            .await
            {
                Ok(true) => Ok(event),
                Ok(false) => {
                    rollback_established_invite(
                        &device_id,
                        &stream_id,
                        &signal_node_id,
                        &event.call_id,
                        DialogState::Orphan,
                    )
                    .await;
                    Err(GlobalError::new_sys_error(
                        "INVITE dialog ESTABLISHED CAS lost",
                        |msg| error!("stream_id={stream_id}; call_id={}; {msg}", event.call_id),
                    ))
                }
                Err(err) => {
                    rollback_established_invite(
                        &device_id,
                        &stream_id,
                        &signal_node_id,
                        &event.call_id,
                        DialogState::Orphan,
                    )
                    .await;
                    Err(err)
                }
            }
        }
        Ok(Err(NativeInviteError::Response(failure))) => {
            SipRuntimeCache::global().remove_stream_indexes(&stream_id, Some(&failure.call_id));
            if failure.dialog_established {
                rollback_established_invite(
                    &device_id,
                    &stream_id,
                    &signal_node_id,
                    &failure.call_id,
                    DialogState::Orphan,
                )
                .await;
            } else {
                mark_inviting_terminal(&stream_id, &signal_node_id, DialogState::Terminated).await;
            }
            Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "device rejected INVITE",
                |msg| {
                    error!(
                        "stream_id={}; call_id={}; status={}; {msg}",
                        failure.stream_id, failure.call_id, failure.status
                    )
                },
            ))
        }
        Ok(Err(NativeInviteError::Runtime(failure))) => {
            SipRuntimeCache::global().remove_stream_indexes(&stream_id, None);
            mark_inviting_terminal(&stream_id, &signal_node_id, DialogState::Orphan).await;
            Err(native_runtime_failure(
                &device_id,
                operation_id,
                "invite",
                failure,
            ))
        }
        Err(reason) => {
            SipRuntimeCache::global().remove_native_invite_waiter(operation_id);
            mark_inviting_terminal(&stream_id, &signal_node_id, DialogState::Orphan).await;
            Err(GlobalError::new_biz_error(
                BaseErrorCode::Timeout.code(),
                "device INVITE response timeout",
                |msg| error!("stream_id={stream_id}; {msg}; reason={reason}"),
            ))
        }
    }
}

fn dialog_transport(protocol: gmv_pjsip::SipTransportProtocol) -> DialogTransport {
    match protocol {
        gmv_pjsip::SipTransportProtocol::Udp => DialogTransport::Udp,
        gmv_pjsip::SipTransportProtocol::Tcp => DialogTransport::Tcp,
        gmv_pjsip::SipTransportProtocol::Tls => DialogTransport::Tls,
    }
}

pub(crate) async fn mark_media_setup_failed(stream_id: &str) {
    let signal_node_id = SessionConf::get_session_by_conf().domain_id;
    mark_inviting_terminal(stream_id, &signal_node_id, DialogState::Terminated).await;
}

async fn mark_inviting_terminal(stream_id: &str, signal_node_id: &str, next_state: DialogState) {
    let updated_at = Local::now().naive_local();
    let (terminal_reason, error_code) = if next_state == DialogState::Orphan {
        ("invite_failed", Some("INVITE_FAILED"))
    } else {
        ("invite_not_established", None)
    };
    match SipDialogSessionRepository::cas_mark_terminal(
        stream_id,
        signal_node_id,
        0,
        DialogState::Inviting,
        next_state,
        terminal_reason,
        error_code,
        updated_at,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => match SipDialogSessionRepository::find_by_stream_id(stream_id).await {
            Ok(Some(current)) if current.state == next_state => debug!(
                "INVITING terminal transition already completed: stream_id={stream_id}; state={next_state}"
            ),
            Ok(Some(current)) => error!(
                "INVITING terminal CAS conflict: stream_id={stream_id}; next_state={next_state}; current_state={}",
                current.state
            ),
            Ok(None) => error!(
                "INVITING dialog missing after terminal CAS conflict: stream_id={stream_id}; next_state={next_state}"
            ),
            Err(err) => error!(
                "INVITING terminal CAS conflict recheck failed: stream_id={stream_id}; next_state={next_state}; err={err}"
            ),
        },
        Err(err) => error!(
            "INVITING terminal persistence failed: stream_id={stream_id}; \
             next_state={next_state}; err={err}"
        ),
    }
}

async fn rollback_established_invite(
    device_id: &str,
    stream_id: &str,
    signal_node_id: &str,
    call_id: &str,
    next_state: DialogState,
) {
    let bye_result = send_native_dialog_and_wait(
        device_id,
        SipDialogMethod::Bye,
        call_id.to_string(),
        None,
        Vec::new(),
        BYE_WAIT_TIMEOUT,
    )
    .await;
    if let Err(err) = &bye_result {
        error!(
            "rollback established INVITE with BYE failed: stream_id={stream_id}; \
             call_id={call_id}; err={err}"
        );
    }
    SipRuntimeCache::global().remove_stream_indexes(stream_id, Some(call_id));
    mark_inviting_terminal(
        stream_id,
        signal_node_id,
        if bye_result.is_ok() {
            DialogState::Terminated
        } else {
            next_state
        },
    )
    .await;
}

async fn close_invite_after_answer_error(
    device_id: &str,
    stream_id: &str,
    accepted: &GbInviteAcceptedEvent,
    reason: &str,
) {
    if let Err(err) = invite_stop_by_device(
        device_id,
        InviteStopRequest {
            call_id: Some(accepted.call_id.clone()),
            stream_id: Some(stream_id.to_string()),
            terminal_reason: "start_commit_failed".to_string(),
        },
    )
    .await
    {
        error!(
            "device_id={device_id}; stream_id={stream_id}; call_id={}; \
             failed to close invalid SDP dialog: {:?}",
            accepted.call_id, err
        );
    }
    SipRuntimeCache::global().remove_stream_indexes(stream_id, Some(&accepted.call_id));
    error!(
        "device_id={device_id}; stream_id={stream_id}; call_id={}; {reason}",
        accepted.call_id
    );
}

async fn parse_media_ext_or_close(
    device_id: &str,
    stream_id: &str,
    expected_ssrc: &str,
    accepted: &GbInviteAcceptedEvent,
) -> GlobalResult<MediaExt> {
    let result = sdp::validate_invite_answer_sdp(&accepted.remote_sdp, expected_ssrc)
        .and_then(|()| sdp::parse_media_ext(accepted.remote_sdp.as_bytes()));
    match result {
        Ok(ext) => {
            if Register::get_connected_device_session(device_id).is_some_and(|session| {
                session.gb_version.as_deref() == Some("2.0") && sdp::uses_gb_2022_extension(&ext)
            }) {
                warn!(
                    "GB version mismatch: action=parse_answer_sdp, outcome=accepted_compatibly, reason=gb_version_mismatch, device_id={device_id}, declared_version=2.0"
                );
            }
            Ok(ext)
        }
        Err(err) => {
            close_invite_after_answer_error(
                device_id,
                stream_id,
                accepted,
                "invalid play answer SDP",
            )
            .await;
            Err(err)
        }
    }
}

pub async fn play_live_invite_wait<F>(
    device_id: &str,
    channel_id: &str,
    media_node_id: &str,
    media_ip: &str,
    media_port: u16,
    trans_mode: TransMode,
    ssrc: &str,
    stream_id: &str,
    stream_profile: LiveStreamProfile,
    prepare_media: F,
) -> GlobalResult<(GbInviteAcceptedEvent, MediaExt)>
where
    F: Future<Output = GlobalResult<()>>,
{
    let (host, port, proto) = connected_target(device_id)?;
    let ssrc = normalize_gb_ssrc(ssrc)?;
    let ssrc_u32 = ssrc.parse::<u32>().hand_log(|msg| error!("{msg}"))?;
    let protocol = transport_protocol(trans_mode, proto);
    let sdp = sdp::play_live_with_profile(
        channel_id,
        media_ip,
        media_port,
        trans_mode,
        &ssrc,
        stream_profile,
        device_supports_gb_2022(device_id),
    );
    let accepted = invite_play_and_wait(
        InvitePlayRequest {
            device_id: device_id.to_string(),
            channel_id: channel_id.to_string(),
            stream_id: stream_id.to_string(),
            media_node_id: media_node_id.to_string(),
            session_type: DialogSessionType::Live,
            requested_stream_profile: Some(stream_profile.as_str().to_string()),
            device_host: host,
            device_port: port,
            media_ip: media_ip.to_string(),
            media_port,
            ssrc: ssrc_u32,
            payload_type: 96,
            protocol,
            sdp: Some(sdp),
            call_id: None,
            cseq: None,
            subject: None,
        },
        prepare_media,
    )
    .await?;
    let ext = parse_media_ext_or_close(device_id, stream_id, &ssrc, &accepted).await?;
    if let Some(actual) = ext.stream_number
        && actual != stream_profile.stream_number()
    {
        close_invite_after_answer_error(
            device_id,
            stream_id,
            &accepted,
            "device stream profile mismatch",
        )
        .await;
        return Err(GlobalError::new_biz_error(
            GmvErrorCode::StreamProfileMismatch as u16,
            "STREAM_PROFILE_MISMATCH",
            |msg| {
                error!(
                    "{msg}: stream_id={stream_id}; requested_profile={}; actual_stream_number={actual}",
                    stream_profile.as_str()
                )
            },
        ));
    }
    let verification = if ext.stream_number.is_some() {
        "CONFIRMED"
    } else {
        "UNVERIFIED"
    };
    let signal_node_id = SessionConf::get_session_by_conf().domain_id;
    let persisted = SipDialogSessionRepository::update_stream_profile_verification(
        stream_id,
        &signal_node_id,
        stream_profile.as_str(),
        verification,
        Local::now().naive_local(),
    )
    .await;
    if !matches!(persisted, Ok(true)) {
        close_invite_after_answer_error(
            device_id,
            stream_id,
            &accepted,
            "live stream profile persistence failed",
        )
        .await;
    }
    match persisted {
        Ok(true) => {}
        Ok(false) => {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "live stream profile persistence lost dialog ownership",
                |msg| error!("{msg}: stream_id={stream_id}; signal_node_id={signal_node_id}"),
            ));
        }
        Err(err) => return Err(err),
    }
    Ok((accepted, ext))
}

pub async fn play_back_invite_wait<F>(
    device_id: &str,
    channel_id: &str,
    media_node_id: &str,
    media_ip: &str,
    media_port: u16,
    trans_mode: TransMode,
    ssrc: &str,
    stream_id: &str,
    st: u32,
    et: u32,
    prepare_media: F,
) -> GlobalResult<(GbInviteAcceptedEvent, MediaExt)>
where
    F: Future<Output = GlobalResult<()>>,
{
    let (host, port, proto) = connected_target(device_id)?;
    let ssrc = normalize_gb_ssrc(ssrc)?;
    let ssrc_u32 = ssrc.parse::<u32>().hand_log(|msg| error!("{msg}"))?;
    let protocol = transport_protocol(trans_mode, proto);
    let sdp = sdp::playback(
        channel_id,
        media_ip,
        media_port,
        trans_mode,
        &ssrc,
        st,
        et,
        device_supports_gb_2022(device_id),
    );
    let accepted = invite_play_and_wait(
        InvitePlayRequest {
            device_id: device_id.to_string(),
            channel_id: channel_id.to_string(),
            stream_id: stream_id.to_string(),
            media_node_id: media_node_id.to_string(),
            session_type: DialogSessionType::Playback,
            requested_stream_profile: None,
            device_host: host,
            device_port: port,
            media_ip: media_ip.to_string(),
            media_port,
            ssrc: ssrc_u32,
            payload_type: 96,
            protocol,
            sdp: Some(sdp),
            call_id: None,
            cseq: None,
            subject: None,
        },
        prepare_media,
    )
    .await?;
    let ext = parse_media_ext_or_close(device_id, stream_id, &ssrc, &accepted).await?;
    Ok((accepted, ext))
}

pub async fn download_invite_wait<F>(
    device_id: &str,
    channel_id: &str,
    media_node_id: &str,
    media_ip: &str,
    media_port: u16,
    trans_mode: TransMode,
    ssrc: &str,
    stream_id: &str,
    st: u32,
    et: u32,
    speed: u8,
    prepare_media: F,
) -> GlobalResult<(GbInviteAcceptedEvent, MediaExt)>
where
    F: Future<Output = GlobalResult<()>>,
{
    let (host, port, proto) = connected_target(device_id)?;
    let ssrc = normalize_gb_ssrc(ssrc)?;
    let ssrc_u32 = ssrc.parse::<u32>().hand_log(|msg| error!("{msg}"))?;
    let protocol = transport_protocol(trans_mode, proto);
    let sdp = sdp::download(
        channel_id,
        media_ip,
        media_port,
        trans_mode,
        &ssrc,
        st,
        et,
        speed,
        device_supports_gb_2022(device_id),
    );
    let accepted = invite_play_and_wait(
        InvitePlayRequest {
            device_id: device_id.to_string(),
            channel_id: channel_id.to_string(),
            stream_id: stream_id.to_string(),
            media_node_id: media_node_id.to_string(),
            session_type: DialogSessionType::Download,
            requested_stream_profile: None,
            device_host: host,
            device_port: port,
            media_ip: media_ip.to_string(),
            media_port,
            ssrc: ssrc_u32,
            payload_type: 96,
            protocol,
            sdp: Some(sdp),
            call_id: None,
            cseq: None,
            subject: None,
        },
        prepare_media,
    )
    .await?;
    let ext = parse_media_ext_or_close(device_id, stream_id, &ssrc, &accepted).await?;
    Ok((accepted, ext))
}

pub async fn invite_stop_by_device(device_id: &str, req: InviteStopRequest) -> GlobalResult<()> {
    let pending = send_invite_stop_by_device(device_id, req).await?;
    complete_invite_stop(pending).await
}

pub(crate) async fn send_invite_stop_by_device(
    device_id: &str,
    req: InviteStopRequest,
) -> GlobalResult<PendingInviteStop> {
    let pending = prepare_invite_stop(req).await?;
    send_prepared_invite_stop(device_id, &pending).await?;
    Ok(pending)
}

pub(crate) async fn prepare_invite_stop(req: InviteStopRequest) -> GlobalResult<PendingInviteStop> {
    let terminal_reason = if req.terminal_reason.trim().is_empty() {
        "session_close"
    } else {
        req.terminal_reason.trim()
    }
    .to_string();
    let stream_id = req.stream_id.clone();
    let call_id = req
        .call_id
        .or_else(|| {
            req.stream_id
                .as_deref()
                .and_then(GeneralCache::stream_call_id)
        })
        .ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "SIP dialog not found",
                |msg| error!("{msg}"),
            )
        })?;
    let reservation = match stream_id.as_deref() {
        Some(stream_id) => reserve_durable_dialog_request(stream_id, SipDialogMethod::Bye).await?,
        None => None,
    };
    Ok(PendingInviteStop {
        stream_id,
        call_id,
        terminal_reason,
        reservation,
    })
}

pub(crate) async fn send_prepared_invite_stop(
    device_id: &str,
    pending: &PendingInviteStop,
) -> GlobalResult<()> {
    let use_restored = pending.stream_id.as_deref().is_some_and(|stream_id| {
        GeneralCache::stream_is_restored(stream_id)
            || GeneralCache::broadcast_is_restored(stream_id)
    }) || Register::get_connected_device_session(device_id).is_none();
    if use_restored {
        let session = load_durable_dialog(pending.stream_id.as_deref().unwrap_or_default()).await?;
        send_restored_dialog_and_wait(
            device_id,
            SipDialogMethod::Bye,
            &session,
            None,
            Vec::new(),
            BYE_WAIT_TIMEOUT,
        )
        .await?;
    } else {
        send_native_dialog_and_wait(
            device_id,
            SipDialogMethod::Bye,
            pending.call_id.clone(),
            None,
            Vec::new(),
            BYE_WAIT_TIMEOUT,
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn complete_invite_stop(pending: PendingInviteStop) -> GlobalResult<()> {
    let PendingInviteStop {
        stream_id,
        call_id,
        terminal_reason,
        reservation,
    } = pending;
    if let (Some(stream_id), Some(reservation)) = (stream_id.as_deref(), reservation) {
        let updated_at = Local::now().naive_local();
        let persisted = SipDialogSessionRepository::cas_mark_terminal(
            stream_id,
            &reservation.signal_node_id,
            reservation.version,
            DialogState::Terminating,
            DialogState::Terminated,
            &terminal_reason,
            None,
            updated_at,
        )
        .await?;
        if !persisted {
            if SipDialogSessionRepository::find_by_stream_id(stream_id)
                .await?
                .is_some_and(|current| current.state == DialogState::Terminated)
            {
                debug!(
                    "durable SIP dialog already terminated: stream_id={stream_id}; call_id={call_id}"
                );
                return Ok(());
            }
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "durable SIP dialog TERMINATED CAS lost",
                |msg| error!("stream_id={stream_id}; call_id={call_id}; {msg}"),
            ));
        }
    }
    Ok(())
}

pub async fn invite_stop_by_stream(stream_id: &str) -> GlobalResult<()> {
    let Some(call_id) = GeneralCache::stream_call_id(stream_id) else {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::NotFound.code(),
            "流不存在",
            |msg| error!("{msg}"),
        ));
    };
    let Some(device_id) = GeneralCache::stream_device_id(stream_id) else {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::NotFound.code(),
            "流设备状态不存在",
            |msg| error!("{msg}"),
        ));
    };
    invite_stop_by_device(
        &device_id,
        InviteStopRequest {
            call_id: Some(call_id),
            stream_id: Some(stream_id.to_string()),
            terminal_reason: "session_close".to_string(),
        },
    )
    .await
}

pub async fn play_seek(device_id: &str, stream_id: &str, seek_second: u32) -> GlobalResult<()> {
    let call_id = stream_call_id(stream_id)?;
    let mansrtsp_cseq = reserve_durable_dialog_request(stream_id, SipDialogMethod::Info)
        .await?
        .map(|reservation| reservation.mansrtsp_cseq)
        .unwrap_or(1);
    let content_type = Some(CONTENT_TYPE_MANSRTSP.to_string());
    let body = build_mansrtsp_seek_body(f64::from(seek_second), mansrtsp_cseq).into_bytes();
    if GeneralCache::stream_is_restored(stream_id) {
        let session = load_durable_dialog(stream_id).await?;
        send_restored_dialog_and_wait(
            device_id,
            SipDialogMethod::Info,
            &session,
            content_type,
            body,
            REQUEST_WAIT_TIMEOUT,
        )
        .await
    } else {
        send_native_dialog_and_wait(
            device_id,
            SipDialogMethod::Info,
            call_id,
            content_type,
            body,
            REQUEST_WAIT_TIMEOUT,
        )
        .await
    }
}

pub async fn play_state(device_id: &str, stream_id: &str, paused: bool) -> GlobalResult<()> {
    let call_id = stream_call_id(stream_id)?;
    let mansrtsp_cseq = reserve_durable_dialog_request(stream_id, SipDialogMethod::Info)
        .await?
        .map(|reservation| reservation.mansrtsp_cseq)
        .unwrap_or(1);
    let method = if paused { "PAUSE" } else { "PLAY" };
    let content_type = Some(CONTENT_TYPE_MANSRTSP.to_string());
    let body = format!("{method} RTSP/1.0\r\nCSeq: {mansrtsp_cseq}\r\n\r\n").into_bytes();
    if GeneralCache::stream_is_restored(stream_id) {
        let session = load_durable_dialog(stream_id).await?;
        send_restored_dialog_and_wait(
            device_id,
            SipDialogMethod::Info,
            &session,
            content_type,
            body,
            REQUEST_WAIT_TIMEOUT,
        )
        .await
    } else {
        send_native_dialog_and_wait(
            device_id,
            SipDialogMethod::Info,
            call_id,
            content_type,
            body,
            REQUEST_WAIT_TIMEOUT,
        )
        .await
    }
}

pub async fn play_speed(device_id: &str, stream_id: &str, speed: f32) -> GlobalResult<()> {
    let call_id = stream_call_id(stream_id)?;
    let mansrtsp_cseq = reserve_durable_dialog_request(stream_id, SipDialogMethod::Info)
        .await?
        .map(|reservation| reservation.mansrtsp_cseq)
        .unwrap_or(1);
    let content_type = Some(CONTENT_TYPE_MANSRTSP.to_string());
    let body = build_mansrtsp_speed_body(speed, None, mansrtsp_cseq).into_bytes();
    if GeneralCache::stream_is_restored(stream_id) {
        let session = load_durable_dialog(stream_id).await?;
        send_restored_dialog_and_wait(
            device_id,
            SipDialogMethod::Info,
            &session,
            content_type,
            body,
            REQUEST_WAIT_TIMEOUT,
        )
        .await
    } else {
        send_native_dialog_and_wait(
            device_id,
            SipDialogMethod::Info,
            call_id,
            content_type,
            body,
            REQUEST_WAIT_TIMEOUT,
        )
        .await
    }
}

async fn load_durable_dialog(stream_id: &str) -> GlobalResult<SipDialogSession> {
    SipDialogSessionRepository::find_by_stream_id(stream_id)
        .await?
        .ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "durable SIP dialog not found",
                |msg| error!("stream_id={stream_id}; {msg}"),
            )
        })
}

async fn reserve_durable_dialog_request(
    stream_id: &str,
    method: SipDialogMethod,
) -> GlobalResult<Option<DurableDialogReservation>> {
    let Some(session) = SipDialogSessionRepository::find_by_stream_id(stream_id).await? else {
        return Ok(None);
    };
    let current_epoch_matches =
        Register::get_device_session(&session.device_id).is_some_and(|current| {
            current.registration_epoch_id.as_deref() == session.registration_epoch_id.as_deref()
        });
    if !current_epoch_matches
        && !(method == SipDialogMethod::Bye
            && Register::get_device_session(&session.device_id).is_none())
    {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "durable SIP dialog registration epoch is no longer active",
            |msg| {
                error!(
                    "stream_id={stream_id}; device_id={}; registration_epoch_id={:?}; {msg}",
                    session.device_id, session.registration_epoch_id
                )
            },
        ));
    }
    let current_node_id = SessionConf::get_session_by_conf().domain_id;
    if session.signal_node_id != current_node_id {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "durable SIP dialog belongs to another signal node",
            |msg| {
                error!(
                    "stream_id={stream_id}; owner={}; current={current_node_id}; {msg}",
                    session.signal_node_id
                )
            },
        ));
    }
    let next_cseq = session.local_cseq.checked_add(1).ok_or_else(|| {
        GlobalError::new_sys_error("durable SIP dialog CSeq overflow", |msg| {
            error!("stream_id={stream_id}; {msg}")
        })
    })?;
    let updated_at = Local::now().naive_local();
    let reserved = match (method, session.state) {
        (SipDialogMethod::Info, DialogState::Established)
        | (SipDialogMethod::Bye, DialogState::Terminating) => {
            SipDialogSessionRepository::cas_reserve_local_cseq(
                stream_id,
                &session.signal_node_id,
                session.version,
                session.local_cseq,
                next_cseq,
                updated_at,
            )
            .await?
        }
        (SipDialogMethod::Bye, DialogState::Established) => {
            SipDialogSessionRepository::cas_begin_terminating(
                stream_id,
                &session.signal_node_id,
                session.version,
                session.local_cseq,
                next_cseq,
                updated_at,
            )
            .await?
        }
        (SipDialogMethod::Bye, DialogState::Inviting) => {
            SipDialogSessionRepository::cas_transition(
                stream_id,
                &session.signal_node_id,
                session.version,
                DialogState::Inviting,
                DialogState::Terminating,
                updated_at,
            )
            .await?
        }
        _ => {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "durable SIP dialog does not allow this request",
                |msg| {
                    error!(
                        "stream_id={stream_id}; method={method:?}; state={}; {msg}",
                        session.state
                    )
                },
            ));
        }
    };
    if !reserved {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "durable SIP dialog CSeq reservation lost",
            |msg| error!("stream_id={stream_id}; method={method:?}; {msg}"),
        ));
    }
    Ok(Some(DurableDialogReservation {
        signal_node_id: session.signal_node_id,
        version: session.version + 1,
        mansrtsp_cseq: u32::try_from(next_cseq).map_err(|_| {
            GlobalError::new_sys_error("MANSRTSP CSeq overflow", |msg| {
                error!("stream_id={stream_id}; {msg}")
            })
        })?,
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        build_ptz_command, invite_subject, mansrtsp_cseq, normalize_gb_ssrc,
        validate_mansrtsp_response,
    };
    use crate::state::model::PtzControlModel;

    #[test]
    fn validates_mansrtsp_response_cseq() {
        let body = b"RTSP/1.0 200 OK
CSeq: 7

";
        assert_eq!(mansrtsp_cseq(body), Some(7));
        assert!(validate_mansrtsp_response(body, Some(7)).is_ok());
        assert!(validate_mansrtsp_response(body, Some(8)).is_err());
    }

    #[test]
    fn builds_gb28181_ptz_hex_command() {
        let model = PtzControlModel {
            deviceId: "34020000001320000001".to_string(),
            channelId: "34020000001320000002".to_string(),
            leftRight: 1,
            upDown: 1,
            inOut: 2,
            horizonSpeed: 32,
            verticalSpeed: 16,
            zoomSpeed: 3,
        };

        assert_eq!(build_ptz_command(&model).unwrap(), "A50F011A2010302F");
    }

    #[test]
    fn invite_subject_keeps_gb28181_receiver_leg_zero() {
        assert_eq!(
            invite_subject("34020000001320000102", "34020000002000000001", 4423),
            "34020000001320000102:0000004423,34020000002000000001:0"
        );
    }

    #[test]
    fn gb28181_ssrc_must_be_ten_digits() {
        assert!(normalize_gb_ssrc("0000004423").is_ok());
        assert!(normalize_gb_ssrc("4423").is_err());
    }
}

pub fn transport_protocol(
    trans_mode: TransMode,
    fallback: Protocol,
) -> gmv_pjsip::SipTransportProtocol {
    match trans_mode {
        TransMode::TcpActive | TransMode::TcpPassive => gmv_pjsip::SipTransportProtocol::Tcp,
        TransMode::Udp if matches!(fallback, Protocol::TCP) => gmv_pjsip::SipTransportProtocol::Tcp,
        TransMode::Udp => gmv_pjsip::SipTransportProtocol::Udp,
    }
}
