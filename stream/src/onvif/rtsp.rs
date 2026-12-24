use base::{
    bytes::{Buf, Bytes, BytesMut},
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::watch,
        time::Instant,
    },
    tokio_util::sync::CancellationToken,
};
use base_rpc::RpcChannelConfig;
use digest_auth::{AlgorithmType, Qop};
use gmv_domain::info::{
    format::CMaf,
    media_info::MediaConfig,
    media_info_ext::{
        MediaDeclaration, MediaDeclarationState, MediaExt, MediaSectionDeclaration, VideoParams,
    },
    output::{DashFmp4Output, OutputKind},
};
use gmv_protocol::session::onvif::v1::{
    BindListenTrackRequest, BindVideoTrackRequest, DigestAlgorithm, DigestChallenge, DigestRequest,
    LiveState, PullBinding, PullConnection, PullObservation, RtspMethod,
    pull_authority_client::PullAuthorityClient,
};
use rtsp_types::{
    self as rtsp, HeaderName, Message, Method, Response, StatusCode, Version, headers,
};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tonic::{Status, transport::Channel};
use url::Url;

use super::{now_ms, observation};
use crate::{
    media::rtp::{PullTimeline, RtpPacket},
    state::register::Register,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::sync::Arc;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const PACKET_IDLE: Duration = Duration::from_secs(8);
const MAX_RTSP_BYTES: usize = 256 * 1024;

pub(super) async fn run(
    config: RpcChannelConfig,
    binding: PullBinding,
    cancel: CancellationToken,
    status: &watch::Sender<PullObservation>,
    media_tx: tokio::sync::mpsc::Sender<crate::media::MediaDispatch>,
) -> PullObservation {
    let mut stopped = false;
    let mut teardown = false;
    for generation in 1..=6 {
        status.send_replace(observation(LiveState::Starting));
        let connection = PullConnection {
            binding: Some(binding.clone()),
            connection_generation: generation,
        };
        let opening = async {
            let mut delay = Duration::from_millis(250);
            loop {
                match Connection::open(&config, connection.clone()).await {
                    Err(error)
                        if now_ms() < binding.deadline_epoch_ms
                            && delay <= Duration::from_secs(4)
                            && matches!(
                                error.code(),
                                tonic::Code::Unavailable | tonic::Code::DeadlineExceeded
                            ) =>
                    {
                        tokio::time::sleep(delay).await;
                        delay *= 2;
                    }
                    result => break result,
                }
            }
        };
        let mut client = match tokio::select! {
            () = cancel.cancelled() => { stopped = true; break; }
            result = opening => result,
        } {
            Ok(client) => client,
            Err(error) => {
                base::log::warn!(
                    "ONVIF RTSP open failed: stream_id={}, code={:?}",
                    binding.stream_id,
                    error.code()
                );
                break;
            }
        };
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => { stopped = true; Ok(()) }
            value = client.video(&binding.stream_id, status, &media_tx, cancel.child_token()) => value,
        };
        if client.session.is_some() {
            let target = client.target.clone();
            teardown = tokio::time::timeout(
                Duration::from_secs(2),
                client.exchange(Method::Teardown, &target, &[]),
            )
            .await
            .is_ok_and(|result| result.is_ok_and(|response| response.status() == StatusCode::Ok));
        }
        let timeline = client.timeline.take();
        drop(client);
        Register::close_stream_by_id(&binding.stream_id);
        if let Some(timeline) = timeline {
            timeline.close().await;
        }
        if stopped || now_ms() >= binding.deadline_epoch_ms {
            break;
        }
        if let Err(error) = &outcome {
            base::log::warn!(
                "ONVIF RTSP session ended: stream_id={}, code={:?}",
                binding.stream_id,
                error.code()
            );
        }
        if outcome.is_err_and(|error| {
            !matches!(
                error.code(),
                tonic::Code::Unavailable | tonic::Code::DeadlineExceeded
            )
        }) {
            break;
        }
        tokio::select! {
            () = cancel.cancelled() => { stopped = true; break; }
            () = tokio::time::sleep(Duration::from_millis(250 * generation)) => {}
        }
    }
    let mut final_state = observation(if stopped || cancel.is_cancelled() {
        LiveState::Stopped
    } else {
        LiveState::Failed
    });
    final_state.device_teardown_confirmed = teardown;
    final_state
}

struct Connection {
    socket: TcpStream,
    peer: SocketAddr,
    authority: PullAuthorityClient<Channel>,
    grant: PullConnection,
    target: Url,
    input: BytesMut,
    frames: VecDeque<rtsp::Data<Vec<u8>>>,
    cseq: u32,
    digest_request: u64,
    challenge: Option<DigestChallenge>,
    session: Option<String>,
    timeline: Option<Arc<PullTimeline>>,
}

impl Connection {
    async fn open(config: &RpcChannelConfig, grant: PullConnection) -> Result<Self, Status> {
        let channel = base_rpc::connect_channel(config)
            .await
            .map_err(|_| network())?;
        let mut authority = PullAuthorityClient::new(channel);
        let approved = authority.acquire_target(grant.clone()).await?.into_inner();
        let target = Url::parse(&approved.uri)
            .map_err(|_| Status::invalid_argument("invalid granted RTSP target"))?;
        let ip = target
            .host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
            .ok_or_else(|| Status::permission_denied("RTSP target must use a literal IP"))?;
        if target.scheme() != "rtsp"
            || target.password().is_some()
            || !target.username().is_empty()
            || target.fragment().is_some()
        {
            return Err(Status::permission_denied(
                "RTSP target does not match pull policy",
            ));
        }
        let peer = SocketAddr::new(ip, target.port().unwrap_or(554));
        let socket = tokio::time::timeout(CONTROL_TIMEOUT, TcpStream::connect(peer))
            .await
            .map_err(|_| network())?
            .map_err(|_| network())?;
        socket.set_nodelay(true).map_err(|_| network())?;
        Ok(Self {
            socket,
            peer,
            authority,
            grant,
            target,
            input: BytesMut::with_capacity(16 * 1024),
            frames: VecDeque::new(),
            cseq: 0,
            digest_request: 0,
            challenge: None,
            session: None,
            timeline: None,
        })
    }

    async fn read_message(&mut self) -> Result<Message<Vec<u8>>, Status> {
        loop {
            let source = &self.input[..];
            match Message::parse(source) {
                Ok((message, size)) => {
                    self.input.advance(size);
                    return Ok(message);
                }
                Err(rtsp::ParseError::Incomplete(_)) if self.input.len() < MAX_RTSP_BYTES => {}
                _ => {
                    return Err(Status::failed_precondition(
                        "malformed or oversized RTSP message",
                    ));
                }
            }
            let read = self
                .socket
                .read_buf(&mut self.input)
                .await
                .map_err(|_| network())?;
            if read == 0 {
                return Err(network());
            }
        }
    }

    async fn exchange(
        &mut self,
        method: Method,
        target: &Url,
        extra: &[(HeaderName, &str)],
    ) -> Result<Response<Vec<u8>>, Status> {
        for attempt in 0..=2 {
            self.cseq = self.cseq.checked_add(1).ok_or_else(network)?;
            let mut request = rtsp::Request::builder(method.clone(), Version::V1_0)
                .request_uri(target.clone())
                .header(headers::CSEQ, self.cseq.to_string());
            if let Some(session) = &self.session {
                request = request.header(headers::SESSION, session.as_str());
            }
            for (name, value) in extra {
                request = request.header(name.clone(), *value);
            }
            if let Some(challenge) = &self.challenge {
                self.digest_request += 1;
                let method = match method {
                    Method::Describe => RtspMethod::Describe,
                    Method::Setup => RtspMethod::Setup,
                    Method::Play => RtspMethod::Play,
                    Method::GetParameter => RtspMethod::GetParameter,
                    Method::Options => RtspMethod::Options,
                    Method::Teardown => RtspMethod::Teardown,
                    _ => return Err(Status::invalid_argument("unsupported RTSP method")),
                };
                let response = self
                    .authority
                    .authorize_request(DigestRequest {
                        connection: Some(self.grant.clone()),
                        method: method as i32,
                        request_id: self.digest_request,
                        target: target.to_string(),
                        challenge: Some(challenge.clone()),
                    })
                    .await?
                    .into_inner();
                request = request.header(headers::AUTHORIZATION, response.authorization);
            }
            let mut wire = Vec::new();
            request.empty().write(&mut wire).map_err(|_| network())?;
            let response = tokio::time::timeout(CONTROL_TIMEOUT, async {
                self.socket.write_all(&wire).await.map_err(|_| network())?;
                loop {
                    match self.read_message().await? {
                        Message::Data(frame) => {
                            if self.frames.len() < 128 {
                                self.frames.push_back(frame);
                            }
                        }
                        Message::Response(response) => {
                            let cseq = header(&response, &headers::CSEQ).parse::<u32>().ok();
                            if cseq != Some(self.cseq) {
                                return Err(Status::failed_precondition(
                                    "RTSP CSeq does not match the outstanding request",
                                ));
                            }
                            return Ok(response);
                        }
                        Message::Request(_) => {
                            return Err(Status::unimplemented(
                                "server initiated RTSP requests are unsupported",
                            ));
                        }
                    }
                }
            })
            .await
            .map_err(|_| network())??;
            if response.status() != StatusCode::Unauthorized {
                return Ok(response);
            }
            let challenge = digest_challenge(header(&response, &headers::WWW_AUTHENTICATE))?;
            if attempt == 2
                || self
                    .challenge
                    .as_ref()
                    .is_some_and(|current| !challenge.stale && current.nonce == challenge.nonce)
            {
                return Err(Status::permission_denied(
                    "RTSP Digest rejected by the device",
                ));
            }
            self.challenge = Some(challenge);
        }
        Err(Status::permission_denied(
            "RTSP Digest retry budget exhausted",
        ))
    }

    async fn listen(
        &mut self,
        sdp: &sdp_types::Session,
        base: &str,
    ) -> Result<Option<super::listen::Track>, Status> {
        if Register::get_server_conf().rtc.is_none() {
            return Ok(None);
        }
        let Some((control, track)) = super::listen::select(sdp) else {
            return Ok(None);
        };
        let Ok(approved) = self
            .authority
            .bind_listen_track(BindListenTrackRequest {
                connection: Some(self.grant.clone()),
                content_base: base.to_owned(),
                audio_control: control.to_owned(),
            })
            .await
        else {
            return Ok(None);
        };
        let Ok(uri) = Url::parse(&approved.into_inner().uri) else {
            return Ok(None);
        };
        let reply = self
            .exchange(
                Method::Setup,
                &uri,
                &[(headers::TRANSPORT, "RTP/AVP/TCP;unicast;interleaved=2-3")],
            )
            .await?;
        let transport = header(&reply, &headers::TRANSPORT);
        let session = header(&reply, &headers::SESSION)
            .split(';')
            .next()
            .map(str::trim);
        let mut parts = transport.split(';').map(str::trim);
        if reply.status() != StatusCode::Ok
            || session != self.session.as_deref()
            || !parts
                .next()
                .is_some_and(|v| v.eq_ignore_ascii_case("RTP/AVP/TCP"))
            || !parts
                .clone()
                .any(|v| v.eq_ignore_ascii_case("interleaved=2-3"))
            || parts.any(|v| v.eq_ignore_ascii_case("multicast"))
        {
            return Ok(None);
        }
        Ok(Some(track))
    }

    async fn video(
        &mut self,
        stream_id: &str,
        status: &watch::Sender<PullObservation>,
        media_tx: &tokio::sync::mpsc::Sender<crate::media::MediaDispatch>,
        media_cancel: CancellationToken,
    ) -> Result<(), Status> {
        let target = self.target.clone();
        let describe = success(
            self.exchange(
                Method::Describe,
                &target,
                &[(headers::ACCEPT, "application/sdp")],
            )
            .await?,
        )?;
        if describe.body().len() > 64 * 1024 {
            return Err(Status::failed_precondition(
                "SDP exceeds the bounded response size",
            ));
        }
        let sdp = sdp_types::Session::parse(describe.body())
            .map_err(|_| Status::failed_precondition("invalid SDP"))?;
        let mut media = sdp.medias.iter().filter(|entry| entry.media == "video");
        let video = media
            .next()
            .ok_or_else(|| Status::failed_precondition("stream has no video track"))?;
        if media.next().is_some() || !["RTP/AVP", "RTP/AVP/TCP"].contains(&video.proto.as_str()) {
            return Err(Status::failed_precondition(
                "ambiguous or unsupported SDP video track",
            ));
        }
        let (payload, codec) = video
            .get_attribute_values("rtpmap")
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|value| {
                let (payload, spec) = value.split_once(' ')?;
                let (codec, clock) = spec.split_once('/')?;
                let wanted = payload.parse::<u8>().ok().filter(|p| *p <= 127)?;
                if video
                    .fmt
                    .split_ascii_whitespace()
                    .any(|item| item == payload)
                    && clock == "90000"
                {
                    match codec.to_ascii_uppercase().as_str() {
                        "H264" => Some((wanted, "h264")),
                        "H265" | "HEVC" => Some((wanted, "h265")),
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .next()
            .ok_or_else(|| {
                Status::unimplemented("SDP does not advertise H.264 or H.265 on a 90 kHz clock")
            })?;
        let controls: Vec<&str> = video
            .get_attribute_values("control")
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        if controls.len() != 1 {
            return Err(Status::failed_precondition("malformed SDP video control"));
        }
        let approved = self
            .authority
            .bind_video_track(BindVideoTrackRequest {
                connection: Some(self.grant.clone()),
                content_base: header(&describe, &headers::CONTENT_BASE).to_owned(),
                aggregate_control: sdp
                    .get_first_attribute_value("control")
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                    .to_owned(),
                video_control: controls[0].to_owned(),
            })
            .await?
            .into_inner();
        let track = Url::parse(&approved.uri)
            .map_err(|_| Status::failed_precondition("invalid approved SDP control"))?;
        let setup = success(
            self.exchange(
                Method::Setup,
                &track,
                &[(headers::TRANSPORT, "RTP/AVP/TCP;unicast;interleaved=0-1")],
            )
            .await?,
        )?;
        let session_header = header(&setup, &headers::SESSION);
        let session = session_header.split(';').next().unwrap_or_default().trim();
        let transport = header(&setup, &headers::TRANSPORT);
        if session.is_empty()
            || session.len() > 256
            || !session.bytes().all(|b| b.is_ascii_graphic())
            || !transport
                .split(';')
                .next()
                .is_some_and(|value| value.eq_ignore_ascii_case("RTP/AVP/TCP"))
            || !transport
                .split(';')
                .any(|value| value.trim().eq_ignore_ascii_case("interleaved=0-1"))
            || transport
                .split(';')
                .any(|value| value.trim().eq_ignore_ascii_case("multicast"))
        {
            return Err(Status::failed_precondition(
                "RTSP server did not accept TCP interleaving",
            ));
        }
        self.session = Some(session.to_string());
        let mut listen = self
            .listen(&sdp, header(&describe, &headers::CONTENT_BASE))
            .await?;
        success(self.exchange(Method::Play, &target, &[]).await?)?;
        let fps = video
            .get_first_attribute_value("framerate")
            .ok()
            .flatten()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|fps| (1.0..=120.0).contains(fps));
        let frame_ticks = fps.map_or(0, |fps| (90_000.0 / fps).round() as i64);
        let parameters = parameter_sets(video, payload, codec)?;
        let timeline = Arc::new(PullTimeline::new(parameters, frame_ticks, media_cancel));
        self.timeline = Some(timeline.clone());
        let key = Register::register_pull_input(
            MediaConfig {
                ssrc: 0,
                stream_id: stream_id.to_string(),
                in_wait_timeout: Some(10),
                out_idle_timeout: Some(45),
                codec: None,
                transcode: None,
                filter: Default::default(),
                session_hook_endpoint: None,
                output: OutputKind::DashFmp4(DashFmp4Output {
                    fmt: CMaf::default(),
                }),
            },
            MediaExt {
                type_code: payload,
                type_name: codec.to_owned(),
                clock_rate: 90_000,
                video_params: VideoParams {
                    codec_id: Some(codec.to_owned()),
                    ..VideoParams::default()
                },
                declaration: MediaDeclaration {
                    video: MediaSectionDeclaration {
                        state: MediaDeclarationState::Active,
                        payload_type: Some(payload),
                        codec: Some(codec.to_owned()),
                        clock_rate: Some(90_000),
                        ..MediaSectionDeclaration::default()
                    },
                    ..MediaDeclaration::default()
                },
                ..MediaExt::default()
            },
            timeline.clone(),
        )
        .map_err(|_| Status::failed_precondition("cannot register ONVIF media input"))?;
        let receiver = Register::sub_bus_mpsc_channel(&key)
            .map_err(|_| Status::internal("cannot subscribe to ONVIF media configuration"))?;
        media_tx
            .try_send(crate::media::MediaDispatch::Pull(key, receiver))
            .map_err(|_| Status::resource_exhausted("Stream media dispatcher busy"))?;
        let mut keepalive = tokio::time::interval(Duration::from_secs(5));
        let authority = Self::maintain_authorization(self.authority.clone(), self.grant.clone());
        let media = async {
            let mut profile_check = tokio::time::interval(Duration::from_millis(200));
            let mut last_packet = Instant::now();
            let mut seen_ssrc = None;
            let mut video_start = None;
            let mut ready = false;
            let startup_deadline = Instant::now() + Duration::from_secs(16);
            let receiver_ssrc = u32::from_be_bytes(
                uuid::Uuid::new_v4().as_bytes()[..4]
                    .try_into()
                    .expect("four UUID bytes"),
            );
            loop {
                let frame = if let Some(frame) = self.frames.pop_front() {
                    frame
                } else {
                    tokio::select! {
                        biased;
                        _ = profile_check.tick(), if !ready => {
                            if Register::actual_media_profile(stream_id).is_some_and(|profile| {
                                match codec {
                                    "h264" => profile.video_codec.starts_with("avc1."),
                                    "h265" => profile.video_codec.starts_with("hev1.") || profile.video_codec.starts_with("hvc1."),
                                    _ => false,
                                }
                            }) {
                                ready = true;
                                status.send_replace(PullObservation { state: LiveState::Ready as i32, codec: codec.to_owned(), device_teardown_confirmed: false });
                            }
                            if !ready && Instant::now() > startup_deadline { return Err(Status::failed_precondition("ONVIF media never became decodable")); }
                            continue;
                        }
                        _ = keepalive.tick() => {
                            let reply = self.exchange(Method::GetParameter, &target, &[]).await?;
                            if matches!(reply.status(), StatusCode::MethodNotAllowed | StatusCode::NotImplemented) {
                                success(self.exchange(Method::Options, &target, &[]).await?)?;
                            } else { success(reply)?; }
                            if seen_ssrc.is_some() { self.receiver_report(receiver_ssrc).await?; }
                            continue;
                        }
                        () = tokio::time::sleep_until(last_packet + PACKET_IDLE) => return Err(network()),
                        message = self.read_message() => match message? {
                            Message::Data(frame) => frame,
                            _ => return Err(Status::failed_precondition("unexpected RTSP control message")),
                        }
                    }
                };
                if frame.channel_id() == 1 {
                    let body = frame.into_body();
                    if rtcp_bye(&body) {
                        return Err(network());
                    }
                    if let (Some(track), Some(ssrc)) = (&mut listen, seen_ssrc) {
                        track.video_report(&body, ssrc);
                    }
                    continue;
                }
                if frame.channel_id() == 3 {
                    let body = frame.into_body();
                    if rtcp_bye(&body) {
                        listen = None;
                    } else if let Some(track) = &mut listen {
                        track.audio_report(&body);
                    }
                    continue;
                }
                if frame.channel_id() == 2 {
                    if let (Some(audio), Some(start)) = (&mut listen, video_start) {
                        audio.receive(
                            &frame.into_body(),
                            start,
                            timeline.first_timestamp.get().copied(),
                            stream_id,
                            key,
                        );
                    }
                    continue;
                }
                if frame.channel_id() != 0 {
                    continue;
                }
                let data = Bytes::from(frame.into_body());
                let packet = match rtp_types::RtpPacket::parse(data.as_ref()) {
                    Ok(packet) if packet.payload_type() == payload => packet,
                    _ => continue,
                };
                if seen_ssrc.is_some_and(|ssrc| ssrc != packet.ssrc()) {
                    return Err(network());
                }
                video_start.get_or_insert_with(std::time::Instant::now);
                seen_ssrc = Some(packet.ssrc());
                let payload_start = packet.payload_offset();
                let packet = RtpPacket {
                    ssrc: packet.ssrc(),
                    timestamp: packet.timestamp(),
                    marker: packet.marker_bit(),
                    seq: packet.sequence_number(),
                    payload: data.slice(payload_start..payload_start + packet.payload_len()),
                };
                last_packet = Instant::now();
                Register::push_pull_packet(key, stream_id, payload, self.peer, packet)
                    .map_err(|_| network())?;
            }
        };
        tokio::select! {
            biased;
            error = authority => Err(error),
            outcome = media => outcome,
        }
    }

    async fn maintain_authorization(
        mut authority: PullAuthorityClient<Channel>,
        connection: PullConnection,
    ) -> Status {
        let binding = connection.binding.as_ref().expect("validated pull binding");
        let mut expires = binding.deadline_epoch_ms;
        let mut check = tokio::time::interval(Duration::from_secs(2));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let remaining =
                Duration::from_millis(expires.saturating_sub(now_ms()).max(0).cast_unsigned());
            let result = tokio::time::timeout(remaining, async {
                check.tick().await;
                tokio::time::timeout(CONTROL_TIMEOUT, authority.validate_pull(connection.clone()))
                    .await
            })
            .await;
            match result {
                Ok(Ok(Ok(reply))) => {
                    expires = reply
                        .into_inner()
                        .expires_at_epoch_ms
                        .min(binding.deadline_epoch_ms);
                }
                Ok(Ok(Err(error))) => return error,
                Ok(Err(_)) => return network(),
                Err(_) => return Status::failed_precondition("ONVIF pull authorization expired"),
            }
        }
    }

    async fn receiver_report(&mut self, ssrc: u32) -> Result<(), Status> {
        // Empty receiver report with the local receiver identity and an SDES CNAME.
        let mut body = vec![0x80, 201, 0, 1];
        body.extend_from_slice(&ssrc.to_be_bytes());
        body.extend_from_slice(&[0x81, 202, 0, 3]);
        body.extend_from_slice(&ssrc.to_be_bytes());
        body.extend_from_slice(&[1, 3, b'g', b'm', b'v', 0, 0, 0]);
        let mut wire = Vec::new();
        rtsp::Data::new(1, body)
            .write(&mut wire)
            .map_err(|_| network())?;
        tokio::time::timeout(CONTROL_TIMEOUT, self.socket.write_all(&wire))
            .await
            .map_err(|_| network())?
            .map_err(|_| network())
    }
}

fn parameter_sets(video: &sdp_types::Media, payload: u8, codec: &str) -> Result<Bytes, Status> {
    let mut result = BytesMut::new();
    for value in video
        .get_attribute_values("fmtp")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
    {
        let Some((kind, settings)) = value.split_once(' ') else {
            continue;
        };
        if kind.parse::<u8>().ok() != Some(payload) {
            continue;
        }
        for (name, value) in settings
            .split(';')
            .filter_map(|entry| entry.trim().split_once('='))
        {
            let recognized = if codec == "h264" {
                name == "sprop-parameter-sets"
            } else {
                matches!(name, "sprop-vps" | "sprop-sps" | "sprop-pps")
            };
            if !recognized {
                continue;
            }
            for encoded in value.split(',') {
                if encoded.len() > 8192 {
                    return Err(Status::failed_precondition("oversized SDP parameter set"));
                }
                let nal = STANDARD
                    .decode(encoded)
                    .map_err(|_| Status::failed_precondition("invalid SDP parameter set"))?;
                if nal.is_empty() || result.len() + nal.len() > 32 * 1024 {
                    return Err(Status::failed_precondition("invalid SDP parameter sets"));
                }
                result.extend_from_slice(&[0, 0, 0, 1]);
                result.extend_from_slice(&nal);
            }
        }
    }
    Ok(result.freeze())
}

fn rtcp_bye(mut bytes: &[u8]) -> bool {
    while bytes.len() >= 4 && bytes[0] >> 6 == 2 {
        let length = (1 + usize::from(u16::from_be_bytes([bytes[2], bytes[3]]))) * 4;
        let Some(rest) = bytes.get(length..) else {
            return false;
        };
        if bytes[1] == 203 {
            return true;
        }
        bytes = rest;
    }
    false
}
fn header<'a>(response: &'a Response<Vec<u8>>, name: &HeaderName) -> &'a str {
    response.header(name).map_or("", |header| header.as_str())
}
fn digest_challenge(value: &str) -> Result<DigestChallenge, Status> {
    let challenge = digest_auth::parse(value)
        .map_err(|_| Status::permission_denied("device did not offer RTSP Digest"))?;
    if challenge.userhash
        || challenge.algorithm.sess
        || !challenge
            .qop
            .as_ref()
            .is_some_and(|qop| qop.contains(&Qop::AUTH))
    {
        return Err(Status::unimplemented("unsupported RTSP Digest negotiation"));
    }
    let algorithm = match challenge.algorithm.algo {
        AlgorithmType::SHA2_256 => DigestAlgorithm::Sha256,
        AlgorithmType::MD5 => DigestAlgorithm::Md5,
        _ => return Err(Status::unimplemented("unsupported RTSP Digest algorithm")),
    };
    Ok(DigestChallenge {
        algorithm: algorithm as i32,
        realm: challenge.realm,
        nonce: challenge.nonce,
        opaque: challenge.opaque,
        stale: challenge.stale,
    })
}
fn success(response: Response<Vec<u8>>) -> Result<Response<Vec<u8>>, Status> {
    if response.status() == StatusCode::Ok {
        Ok(response)
    } else {
        Err(Status::failed_precondition(
            "device rejected the RTSP operation",
        ))
    }
}
fn network() -> Status {
    Status::unavailable("RTSP connection interrupted")
}
