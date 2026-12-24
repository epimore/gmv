mod listen;
mod rtsp;

use base::utils::rt::GlobalRuntime;
use base::{
    serde::Deserialize,
    tokio::{
        self,
        sync::{Mutex, watch},
    },
    tokio_util::sync::CancellationToken,
};
use base_rpc::{RpcChannelConfig, RpcServerConfig, TlsFileConfig};
use gmv_protocol::session::onvif::v1::{
    LiveState, PullBinding, PullObservation, PullSubscriptionRelease, PullSubscriptionReleased,
    onvif_pull_server::{OnvifPull, OnvifPullServer},
};
use gmv_protocol::{
    common::v1::{Endpoint, EndpointMode, NodeIdentity, ResourceRef},
    guard::v1::{ResourceReport, ResourceState},
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    net::{SocketAddr, TcpListener},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tonic::{Request, Response, Status};
use url::Url;

#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct Config {
    listen: SocketAddr,
    advertised: String,
    #[serde(default)]
    pub zone: String,
    server_ca: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
    client_ca: PathBuf,
    client_certificate: PathBuf,
    client_private_key: PathBuf,
    sessions: BTreeMap<String, PeerConfig>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct PeerConfig {
    authority: String,
    certificate_sha256: String,
}
struct Peer {
    authority: RpcChannelConfig,
    fingerprint: [u8; 32],
}
#[derive(Clone)]
pub(crate) struct PullServer(Arc<Inner>);
struct Inner {
    identity: NodeIdentity,
    runtime: GlobalRuntime,
    peers: BTreeMap<String, Peer>,
    media_tx: tokio::sync::mpsc::Sender<crate::media::MediaDispatch>,
    control: crate::guard_integration::StreamControlRpc,
    inputs: Mutex<BTreeMap<String, Job>>,
}
struct Job {
    binding: PullBinding,
    cancel: CancellationToken,
    observation: watch::Receiver<PullObservation>,
    released_at_ms: Option<i64>,
}

impl Config {
    pub(crate) fn start(
        &self,
        identity: NodeIdentity,
        runtime: &GlobalRuntime,
        media_tx: tokio::sync::mpsc::Sender<crate::media::MediaDispatch>,
        control: crate::guard_integration::StreamControlRpc,
    ) -> base::exception::GlobalResult<(Endpoint, PullServer)> {
        self.prepare(identity, runtime, media_tx, control)
            .map_err(|message| {
                base::exception::GlobalError::new_sys_error(message, |msg| {
                    base::log::error!("{msg}")
                })
            })
    }

    fn prepare(
        &self,
        identity: NodeIdentity,
        runtime: &GlobalRuntime,
        media_tx: tokio::sync::mpsc::Sender<crate::media::MediaDispatch>,
        control: crate::guard_integration::StreamControlRpc,
    ) -> Result<(Endpoint, PullServer), &'static str> {
        let advertised = origin(&self.advertised)?;
        let client = base_rpc::load_client_tls_from_files(&TlsFileConfig {
            ca_certificate_path: Some(self.server_ca.clone()),
            client_certificate_path: Some(self.client_certificate.clone()),
            client_private_key_path: Some(self.client_private_key.clone()),
            ..TlsFileConfig::default()
        })
        .map_err(|_| "cannot load ONVIF authority client TLS files")?;
        let peers = self
            .sessions
            .iter()
            .map(|(id, peer)| {
                let uri = origin(&peer.authority)?;
                let bytes = peer.certificate_sha256.as_bytes();
                if bytes.len() != 64 || !bytes.iter().all(u8::is_ascii_hexdigit) {
                    return Err("invalid ONVIF Session certificate fingerprint");
                }
                let mut fingerprint = [0; 32];
                for (index, slot) in fingerprint.iter_mut().enumerate() {
                    *slot =
                        u8::from_str_radix(&peer.certificate_sha256[index * 2..index * 2 + 2], 16)
                            .map_err(|_| "invalid ONVIF Session certificate fingerprint")?;
                }
                let mut authority = RpcChannelConfig::new(uri.as_str());
                authority.tls = Some(client.clone());
                authority.connect_timeout = Duration::from_secs(2);
                authority.request_timeout = Duration::from_secs(3);
                Ok((
                    id.clone(),
                    Peer {
                        authority,
                        fingerprint,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        if peers.is_empty() {
            return Err("ONVIF pull requires trusted Session peers");
        }
        let tls = base_rpc::load_server_tls_from_files(&TlsFileConfig {
            certificate_path: Some(self.certificate.clone()),
            private_key_path: Some(self.private_key.clone()),
            ca_certificate_path: Some(self.client_ca.clone()),
            client_auth: base_rpc::ClientAuthMode::Required,
            ..TlsFileConfig::default()
        })
        .map_err(|_| "cannot load ONVIF pull server TLS files")?;
        let mut server = base_rpc::build_server(&RpcServerConfig {
            tls: Some(tls),
            ..RpcServerConfig::default()
        })
        .map_err(|_| "cannot configure ONVIF pull TLS server")?;
        let listener =
            TcpListener::bind(self.listen).map_err(|_| "cannot bind ONVIF pull listener")?;
        let incoming = {
            let _runtime = runtime.rt_handle.enter();
            base_rpc::tcp_incoming_from_std(listener)
                .map_err(|_| "cannot start ONVIF pull listener")?
        };
        let pull = PullServer(Arc::new(Inner {
            identity,
            runtime: runtime.clone(),
            peers,
            media_tx,
            control,
            inputs: Mutex::default(),
        }));
        let cancel = runtime.cancel.clone();
        let rpc = pull.clone();
        runtime
            .spawn("onvif-pull-rpc", async move {
                if server
                    .add_service(OnvifPullServer::new(rpc))
                    .serve_with_incoming_shutdown(incoming, async move { cancel.cancelled().await })
                    .await
                    .is_err()
                {
                    base::log::error!("ONVIF pull service terminated");
                    GlobalRuntime::request_shutdown_with_error();
                }
            })
            .map_err(|_| "cannot register ONVIF pull service")?;
        let endpoint = Endpoint {
            name: "onvif-pull".to_string(),
            scheme: "grpcs".to_string(),
            host: advertised
                .host_str()
                .ok_or("ONVIF pull hostname is required")?
                .to_string(),
            port: u32::from(
                advertised
                    .port_or_known_default()
                    .ok_or("ONVIF pull port is required")?,
            ),
            mode: EndpointMode::Single as i32,
            ..Endpoint::default()
        };
        Ok((endpoint, pull))
    }
}

fn origin(value: &str) -> Result<Url, &'static str> {
    let uri = Url::parse(value).map_err(|_| "invalid ONVIF TLS endpoint")?;
    if uri.scheme() != "https"
        || uri.host().is_none()
        || !uri.username().is_empty()
        || uri.password().is_some()
        || uri.query().is_some()
        || uri.fragment().is_some()
        || uri.path() != "/"
    {
        return Err("ONVIF RPC expects an HTTPS origin");
    }
    Ok(uri)
}

impl PullServer {
    pub(crate) async fn resources(&self) -> Vec<ResourceReport> {
        let now = now_ms();
        self.0
            .inputs
            .lock()
            .await
            .values()
            .filter_map(|job| {
                if job.cancel.is_cancelled() || job.binding.deadline_epoch_ms <= now {
                    return None;
                }
                let state = match job.observation.borrow().state() {
                    LiveState::Starting => ResourceState::Starting,
                    LiveState::Ready => ResourceState::Running,
                    _ => return None,
                };
                Some(ResourceReport {
                    resource: Some(ResourceRef {
                        resource_id: job.binding.stream_id.clone(),
                        resource_type: "onvif.pull.tcp".into(),
                    }),
                    state: state as i32,
                    labels: [
                        ("route_id".into(), job.binding.route_id.clone()),
                        ("lease_id".into(), job.binding.lease_id.clone()),
                    ]
                    .into(),
                })
            })
            .collect()
    }

    fn peer(
        &self,
        request: &Request<PullBinding>,
        require_instance: bool,
    ) -> Result<&Peer, Status> {
        self.validate_peer(request, request.get_ref(), require_instance)
    }

    fn validate_peer<T>(
        &self,
        request: &Request<T>,
        binding: &PullBinding,
        require_instance: bool,
    ) -> Result<&Peer, Status> {
        let deny = || Status::permission_denied("ONVIF pull identity or binding rejected");
        let peer = self
            .0
            .peers
            .get(&binding.session_node_id)
            .ok_or_else(deny)?;
        let certified = request
            .peer_certs()
            .and_then(|chain| {
                chain
                    .first()
                    .map(|cert| Sha256::digest(cert.as_ref())[..] == peer.fingerprint)
            })
            .unwrap_or(false);
        let id = binding.stream_id.strip_prefix("onvif-").unwrap_or_default();
        if !certified
            || self.0.identity.node_id != binding.stream_node_id
            || require_instance && self.0.identity.instance_id != binding.stream_instance_id
            || uuid::Uuid::parse_str(id).is_err()
            || uuid::Uuid::parse_str(&binding.grant_id).is_err()
            || binding.route_id != format!("route-{}", binding.stream_id)
            || binding.lease_id != format!("lease-{}", binding.stream_id)
            || binding.generation == 0
            || binding.source.is_none()
        {
            return Err(deny());
        }
        Ok(peer)
    }
}

#[tonic::async_trait]
impl OnvifPull for PullServer {
    async fn start_pull(
        &self,
        request: Request<PullBinding>,
    ) -> Result<Response<PullObservation>, Status> {
        let peer = self.peer(&request, true)?;
        if request.get_ref().deadline_epoch_ms <= now_ms() {
            return Err(Status::deadline_exceeded("ONVIF pull grant expired"));
        }
        let binding = request.into_inner();
        let mut inputs = self.0.inputs.lock().await;
        if let Some(job) = inputs.get(&binding.stream_id) {
            if job.binding != binding {
                return Err(Status::already_exists("ONVIF pull binding conflict"));
            }
            return Ok(Response::new(job.observation.borrow().clone()));
        }
        let now = now_ms();
        inputs.retain(|_, job| {
            job.binding.deadline_epoch_ms > now
                && job
                    .released_at_ms
                    .is_none_or(|released| released + 120_000 > now)
        });
        if inputs
            .values()
            .filter(|job| job.released_at_ms.is_none())
            .count()
            >= 128
        {
            return Err(Status::resource_exhausted("ONVIF pull capacity reached"));
        }
        let cancel = self.0.runtime.cancel.child_token();
        let session = peer.authority.clone();
        let worker_cancel = cancel.clone();
        let id = binding.stream_id.clone();
        let worker_binding = binding.clone();
        let media_tx = self.0.media_tx.clone();
        let (tx, rx) = watch::channel(observation(LiveState::Starting));
        let control = self.0.control.clone();
        self.0
            .runtime
            .spawn(format!("onvif-pull-{id}"), async move {
                let stream_id = worker_binding.stream_id.clone();
                let terminal =
                    rtsp::run(session, worker_binding, worker_cancel, &tx, media_tx).await;
                control.remove_closed_pull_outputs(&stream_id).await;
                tx.send_replace(terminal);
            })
            .map_err(|_| Status::unavailable("cannot spawn ONVIF pull worker"))?;
        inputs.insert(
            id,
            Job {
                binding,
                cancel,
                observation: rx.clone(),
                released_at_ms: None,
            },
        );
        Ok(Response::new(rx.borrow().clone()))
    }

    async fn query_pull(
        &self,
        request: Request<PullBinding>,
    ) -> Result<Response<PullObservation>, Status> {
        self.peer(&request, true)?;
        let inputs = self.0.inputs.lock().await;
        let job = inputs
            .get(&request.get_ref().stream_id)
            .ok_or_else(|| Status::not_found("ONVIF pull not found"))?;
        if job.binding != *request.get_ref() {
            return Err(Status::permission_denied("ONVIF pull generation changed"));
        }
        Ok(Response::new(job.observation.borrow().clone()))
    }

    async fn release_pull_subscription(
        &self,
        request: Request<PullSubscriptionRelease>,
    ) -> Result<Response<PullSubscriptionReleased>, Status> {
        let release = request.get_ref();
        let binding = release
            .binding
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("ONVIF pull binding is required"))?;
        self.validate_peer(&request, binding, false)?;
        if uuid::Uuid::parse_str(&release.subscription_id).is_err() {
            return Err(Status::invalid_argument(
                "invalid ONVIF subscription identity",
            ));
        }
        let inputs = self.0.inputs.lock().await;
        if inputs
            .get(&binding.stream_id)
            .is_some_and(|job| job.binding != *binding)
        {
            return Err(Status::permission_denied("ONVIF pull generation changed"));
        }
        self.0
            .control
            .release_pull_outputs(&binding.stream_id, &release.subscription_id)
            .await?;
        Ok(Response::new(PullSubscriptionReleased {}))
    }

    async fn stop_pull(
        &self,
        request: Request<PullBinding>,
    ) -> Result<Response<PullObservation>, Status> {
        self.peer(&request, false)?;
        let mut rx = {
            let inputs = self.0.inputs.lock().await;
            let Some(job) = inputs.get(&request.get_ref().stream_id) else {
                return Ok(Response::new(observation(LiveState::Stopped)));
            };
            if job.binding != *request.get_ref() {
                return Err(Status::permission_denied("ONVIF pull generation changed"));
            }
            job.cancel.cancel();
            job.observation.clone()
        };
        let value = tokio::time::timeout(
            Duration::from_secs(3),
            rx.wait_for(|state| {
                state.state == LiveState::Stopped as i32 || state.state == LiveState::Failed as i32
            }),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("ONVIF pull closure is pending"))?
        .map_err(|_| Status::unavailable("ONVIF pull observation is unavailable"))?
        .clone();
        if let Some(job) = self
            .0
            .inputs
            .lock()
            .await
            .get_mut(&request.get_ref().stream_id)
        {
            job.released_at_ms.get_or_insert_with(now_ms);
        }
        let mut value = value;
        value.state = LiveState::Stopped as i32;
        Ok(Response::new(value))
    }
}

fn observation(state: LiveState) -> PullObservation {
    PullObservation {
        state: state as i32,
        ..PullObservation::default()
    }
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| {
            i64::try_from(time.as_millis()).unwrap_or(i64::MAX)
        })
}
