mod aac;
mod feed;
mod peer;
pub(crate) mod uplink;
pub(crate) use feed::{ListenCodec, Producer};

use crate::guard_integration::StreamControlRpc;
use crate::state::register::Register;
use base::{
    serde::Deserialize,
    tokio::{
        self,
        sync::{broadcast, mpsc, oneshot},
    },
    utils::rt::GlobalRuntime,
};
use base_rpc::{ClientAuthMode, RpcServerConfig, TlsFileConfig};
use gmv_protocol::{
    common::v1::{Endpoint, EndpointMode, NodeIdentity},
    stream::v1::{
        RtcAction, RtcOutputSnapshot, RtcReply, RtcRequest, RtcSnapshot, RtcSnapshotRequest,
        publish_control_server::PublishControlServer,
        rtc_preview_server::{RtcPreview, RtcPreviewServer},
    },
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tonic::{Request, Response, Status};

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct Config {
    listen: SocketAddr,
    media_ip: Ipv4Addr,
    certificate: PathBuf,
    private_key: PathBuf,
    client_ca: PathBuf,
    guard_certificate_sha256: String,
    #[serde(default)]
    publish_remotes: HashMap<String, uplink::Destination>,
    #[serde(default)]
    publisher_certificates: HashMap<String, String>,
}

impl Config {
    pub(crate) fn start(
        &self,
        node: NodeIdentity,
        runtime: &GlobalRuntime,
        control: StreamControlRpc,
    ) -> base::exception::GlobalResult<Endpoint> {
        self.bind(node, runtime, control).map_err(|msg| {
            base::exception::GlobalError::new_sys_error(msg, |msg| base::log::error!("{msg}"))
        })
    }

    fn bind(
        &self,
        node: NodeIdentity,
        runtime: &GlobalRuntime,
        control: StreamControlRpc,
    ) -> Result<Endpoint, &'static str> {
        if self.listen.ip().is_unspecified()
            || self.listen.port() == 0
            || self.media_ip.is_unspecified()
            || self.media_ip.is_multicast()
            || self.publisher_certificates.iter().any(|(id, fp)| {
                id.is_empty()
                    || fp.len() != 64
                    || !fp.bytes().all(|x| x.is_ascii_hexdigit())
                    || fp.eq_ignore_ascii_case(&self.guard_certificate_sha256)
            })
            || self.guard_certificate_sha256.len() != 64
            || !self
                .guard_certificate_sha256
                .bytes()
                .all(|x| x.is_ascii_hexdigit())
        {
            return Err("invalid RTC listener or Guard certificate fingerprint");
        }
        let tls = base_rpc::load_server_tls_from_files(&TlsFileConfig {
            certificate_path: Some(self.certificate.clone()),
            private_key_path: Some(self.private_key.clone()),
            ca_certificate_path: Some(self.client_ca.clone()),
            client_auth: ClientAuthMode::Required,
            ..Default::default()
        })
        .map_err(|_| "cannot load RTC mTLS")?;
        let mut server = base_rpc::build_server(&RpcServerConfig {
            tls: Some(tls),
            ..Default::default()
        })
        .map_err(|_| "cannot create RTC service")?;
        let listener = TcpListener::bind(self.listen).map_err(|_| "cannot bind RTC service")?;
        let incoming =
            base_rpc::tcp_incoming_from_std(listener).map_err(|_| "cannot start RTC listener")?;
        let publish = crate::guard_integration::publish::PublishRpc {
            guard: self.guard_certificate_sha256.to_ascii_lowercase(),
            control: control.clone(),
            runtime: runtime.clone(),
            media_ip: self.media_ip,
            publishers: self
                .publisher_certificates
                .iter()
                .map(|(id, fp)| (id.clone(), fp.to_ascii_lowercase()))
                .collect(),
            remotes: self
                .publish_remotes
                .iter()
                .map(|(k, v)| Ok((k.clone(), v.remote(self)?)))
                .collect::<Result<_, &str>>()?,
        };
        let service = Service {
            instance: node.instance_id,
            guard: self.guard_certificate_sha256.to_ascii_lowercase(),
            media_ip: self.media_ip,
            peers: Mutex::default(),
            runtime: runtime.clone(),
            control,
        };
        str0m::crypto::from_feature_flags().install_process_default();
        let cancel = runtime.cancel.clone();
        runtime
            .spawn("rtc-preview", async move {
                if server
                    .add_service(
                        RtcPreviewServer::new(service).max_decoding_message_size(70 * 1024),
                    )
                    .add_service(gmv_protocol::stream::v1::publish_ingress_server::PublishIngressServer::new(publish.clone()).max_decoding_message_size(70*1024))
                    .add_service(PublishControlServer::new(publish).max_decoding_message_size(4096))
                    .serve_with_incoming_shutdown(incoming, async move { cancel.cancelled().await })
                    .await
                    .is_err()
                {
                    base::log::error!("RTC preview RPC terminated");
                    GlobalRuntime::request_shutdown_with_error();
                }
            })
            .map_err(|_| "cannot start RTC service")?;
        Ok(Endpoint {
            name: "rtc-preview".into(),
            scheme: "grpcs".into(),
            host: self.listen.ip().to_string(),
            port: self.listen.port().into(),
            mode: EndpointMode::Single as i32,
            ..Default::default()
        })
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

type Command = (RtcRequest, oneshot::Sender<Result<RtcReply, Status>>);
struct Entry {
    owner: String,
    stream: String,
    subscription: String,
    tx: mpsc::Sender<Command>,
    snapshot: Arc<Mutex<RtcOutputSnapshot>>,
    terminal: tokio::sync::watch::Receiver<Option<RtcReply>>,
    retain_until: Instant,
}

struct Service {
    instance: String,
    guard: String,
    media_ip: Ipv4Addr,
    peers: Mutex<HashMap<String, Entry>>,
    runtime: GlobalRuntime,
    control: StreamControlRpc,
}

fn deny() -> Status {
    Status::permission_denied("rtc_binding_rejected")
}

impl Service {
    async fn closed_reply(&self, r: &RtcRequest) -> Result<Response<RtcReply>, Status> {
        let mut terminal = {
            let peers = self.peers.lock();
            let p = peers.get(&r.peer_id).ok_or_else(deny)?;
            if p.owner != r.owner_digest
                || p.stream != r.stream_id
                || p.subscription != r.subscription_id
                || !p.tx.is_closed()
            {
                return Err(deny());
            }
            p.terminal.clone()
        };
        let state =
            tokio::time::timeout(Duration::from_secs(1), terminal.wait_for(Option::is_some))
                .await
                .map_err(|_| Status::unavailable("rtc_close_pending"))?;
        let Some(reply) = state.ok().and_then(|v| v.clone()) else {
            if !r.output_id.is_empty() || r.negotiation != 1 {
                return Err(deny());
            }
            return Ok(Response::new(RtcReply {
                closed: true,
                negotiation: 1,
                ..Default::default()
            }));
        };
        if r.negotiation != reply.negotiation
            || (r.output_id != reply.output_id && !(r.output_id.is_empty() && r.negotiation == 1))
        {
            return Err(deny());
        }
        Ok(Response::new(reply))
    }

    fn dispatch(
        &self,
        r: &RtcRequest,
        action: RtcAction,
        revoked: Option<tokio::sync::watch::Receiver<bool>>,
        publication: Option<uplink::Link>,
    ) -> Result<Option<mpsc::Sender<Command>>, Status> {
        let mut peers = self.peers.lock();
        let now = Instant::now();
        peers.retain(|_, p| !p.tx.is_closed() || p.retain_until > now);
        if let Some(p) = peers.get_mut(&r.peer_id) {
            if p.owner != r.owner_digest
                || p.stream != r.stream_id
                || p.subscription != r.subscription_id
            {
                return Err(deny());
            }
            if p.tx.is_closed() {
                return if action == RtcAction::Close {
                    Ok(None)
                } else {
                    Err(Status::failed_precondition("rtc_closed"))
                };
            }
            p.retain_until = now + Duration::from_secs(90);
            return Ok(Some(p.tx.clone()));
        }
        if peers.len() >= 2048 || peers.values().filter(|p| !p.tx.is_closed()).count() >= 64 {
            return Err(Status::resource_exhausted("rtc_capacity"));
        }
        let (tx, rx) = mpsc::channel(8);
        let snapshot = Arc::new(Mutex::new(RtcOutputSnapshot::default()));
        let (finish, terminal) = tokio::sync::watch::channel(None);
        if action == RtcAction::Offer
            && r.negotiation == 1
            && r.output_id.is_empty()
            && r.sequence == 1
        {
            let (generation, video, frames, mut revoked) = if let Some(link) = publication {
                let (video, frames, revoked) = link.subscribe(&snapshot)?;
                (link.negotiation, video, frames, revoked)
            } else {
                let observation = Register::stream_runtime_observation(&r.stream_id)
                    .filter(|s| !s.closing)
                    .ok_or_else(deny)?;
                let generation = observation.lifecycle_generation;
                let (video, frames) = feed::subscribe(&r.stream_id, generation)
                    .ok_or_else(|| Status::failed_precondition("rtc_video_pending"))?;
                (generation, video, frames, revoked.ok_or_else(deny)?)
            };
            let cancel = self.runtime.cancel.clone();
            let ip = self.media_ip;
            let id = r.stream_id.clone();
            let view = snapshot.clone();
            self.runtime
                .spawn("rtc-peer", async move {
                    let mut peer = peer::Peer::new(id, generation, video);
                    tokio::select! {
                        biased;
                        _=revoked.changed()=>{},
                        _=cancel.cancelled()=>{},
                        result=peer.run(ip,frames,rx,view.clone())=>if result.is_err() {peer.emit_event("webrtc.failed");},
                    }
                    *view.lock()=RtcOutputSnapshot::default();
                    if let Some(reply) = peer.terminal() {
                        finish.send_replace(Some(reply));
                    }
                })
                .map_err(|_| Status::unavailable("rtc_start_failed"))?;
        } else if action != RtcAction::Close {
            return Err(Status::not_found("rtc_peer_missing"));
        }
        peers.insert(
            r.peer_id.clone(),
            Entry {
                owner: r.owner_digest.clone(),
                stream: r.stream_id.clone(),
                subscription: r.subscription_id.clone(),
                tx: tx.clone(),
                snapshot,
                terminal,
                retain_until: now + Duration::from_secs(90),
            },
        );
        Ok((action != RtcAction::Close).then_some(tx))
    }
}

pub(crate) fn authenticate<T>(guard: &str, request: &Request<T>) -> Result<(), Status> {
    let certs = request.peer_certs().ok_or_else(deny)?;
    if format!(
        "{:x}",
        Sha256::digest(certs.first().ok_or_else(deny)?.as_ref())
    ) != guard
    {
        return Err(deny());
    }
    Ok(())
}

#[tonic::async_trait]
impl RtcPreview for Service {
    async fn snapshot(
        &self,
        request: Request<RtcSnapshotRequest>,
    ) -> Result<Response<RtcSnapshot>, Status> {
        authenticate(&self.guard, &request)?;
        let r = request.into_inner();
        if r.stream_instance_id != self.instance
            || r.stream_id.is_empty()
            || r.stream_id.len() > 256
        {
            return Err(deny());
        }
        let current = Register::stream_runtime_observation(&r.stream_id).filter(|v| !v.closing);
        let now = now_ms();
        let mut outputs = Vec::new();
        if let Some(input) = current {
            for entry in self
                .peers
                .lock()
                .values()
                .filter(|e| e.stream == r.stream_id && !e.tx.is_closed())
            {
                let view = entry.snapshot.lock();
                if view.input_generation == input.lifecycle_generation
                    && view.negotiation > 0
                    && view.expires_at_ms > now
                {
                    outputs.push(view.clone());
                }
            }
        }
        Ok(Response::new(RtcSnapshot { outputs }))
    }
    async fn exchange(&self, request: Request<RtcRequest>) -> Result<Response<RtcReply>, Status> {
        authenticate(&self.guard, &request)?;
        let r = request.into_inner();
        let action = RtcAction::try_from(r.action).map_err(|_| deny())?;
        if action == RtcAction::Unspecified
            || r.stream_instance_id != self.instance
            || r.owner_digest.len() != 64
            || uuid::Uuid::parse_str(&r.peer_id).is_err()
            || r.stream_id.is_empty()
            || r.subscription_id.is_empty()
            || r.expires_at_ms <= now_ms()
            || r.expires_at_ms > now_ms() + 30_000
            || r.negotiation == 0
            || (action == RtcAction::Answer) != (r.sequence == 0)
            || (action == RtcAction::Offer) == r.offer.is_empty()
            || r.offer.len() > 65536
        {
            return Err(deny());
        }
        let initial = action == RtcAction::Offer && r.negotiation == 1;
        let publication = if let Some(name) = r.stream_id.strip_prefix("publish:")
            && action != RtcAction::Close
        {
            let (target, id) = name.split_once(':').ok_or_else(deny)?;
            let link = self.control.publication_viewer(id).await.ok_or_else(deny)?;
            if link
                .binding
                .key
                .as_ref()
                .is_none_or(|key| key.target_id != target)
                || r.expires_at_ms > link.until()
                || r.subscription_id != r.peer_id
            {
                return Err(deny());
            }
            Some(link)
        } else {
            None
        };
        let revoked = if initial && publication.is_none() {
            Some(
                self.control
                    .watch_rtc_subscription(&r.stream_id, &r.subscription_id)
                    .await
                    .ok_or_else(deny)?,
            )
        } else {
            None
        };
        let Some(tx) = self.dispatch(&r, action, revoked, publication)? else {
            return self.closed_reply(&r).await;
        };
        let close = (action == RtcAction::Close).then(|| r.clone());
        let (reply, rx) = oneshot::channel();
        match tx.try_send((r, reply)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed((r, _))) if action == RtcAction::Close => {
                return self.closed_reply(&r).await;
            }
            Err(_) => return Err(Status::unavailable("rtc_peer_busy")),
        }
        let response = match tokio::time::timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(reply)) => reply?,
            Ok(Err(_)) => {
                return self
                    .closed_reply(&close.ok_or_else(|| Status::unavailable("rtc_peer_closed"))?)
                    .await;
            }
            Err(_) => return Err(Status::deadline_exceeded("rtc_exchange_timeout")),
        };
        Ok(Response::new(response))
    }
}
