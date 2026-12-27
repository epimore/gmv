use gmv_nodec::component_management::{ManagedDrainOwner, RequestDrain, serve_local};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;

use base::cfg_lib::conf;
use base::cfg_lib::{CliBasic, default_cli_basic};
use base::daemon::Daemon;
use base::exception::{GlobalError, GlobalResult};
use base::serde::Deserialize;
use base::utils::rt::{GlobalRuntime, RuntimeType};
use base_rpc::{RpcChannelConfig, RpcServerConfig, TlsFileConfig};
use gmv_nodec::{NodeReporter, NodeReporterConfig, generate_instance_id};
use gmv_protocol::common::v1::{Endpoint, EndpointMode, NodeIdentity, NodeKind};
use gmv_protocol::guard::v1::RegisterNodeRequest;
use gmv_protocol::session::onvif::v1::{
    onvif_catalog_server::OnvifCatalogServer, onvif_live_server::OnvifLiveServer,
    pull_authority_server::PullAuthorityServer,
};
use ipnet::IpNet;

use crate::catalog::{Catalog, now_ms};
use crate::device::Policy;
use crate::rpc::CatalogRpc;

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
#[conf(prefix = "onvif")]
struct Config {
    #[serde(default)]
    management_socket: Option<PathBuf>,
    #[serde(default)]
    management_component_id: Option<String>,
    node_id: String,
    zone: String,
    listen: SocketAddr,
    advertised_host: String,
    advertised_port: u16,
    guard_endpoint: String,
    #[serde(default)]
    guard_ca: Option<PathBuf>,
    server_certificate: PathBuf,
    server_private_key: PathBuf,
    client_ca: PathBuf,
    guard_client_cert_sha256: String,
    database: PathBuf,
    #[serde(default)]
    credentials_dir: Option<PathBuf>,
    #[serde(default)]
    device_ca: Option<PathBuf>,
    allowed_device_networks: Vec<String>,
    #[serde(default)]
    discovery_interfaces: Vec<Ipv4Addr>,
    #[serde(default)]
    live: Option<crate::live::LiveConfig>,
}

pub(crate) struct App {
    config: Config,
    policy: Policy,
    server: RpcServerConfig,
    guard_channel: RpcChannelConfig,
    guard_cert: [u8; 32],
    credentials_dir: PathBuf,
}

impl Daemon<TcpListener> for App {
    fn cli_basic() -> CliBasic {
        default_cli_basic!()
    }

    fn init_privilege() -> GlobalResult<(Self, TcpListener)> {
        let config =
            Config::try_conf().map_err(|_| startup_error("invalid ONVIF configuration"))?;
        base::logger::Logger::init()?;
        if config.node_id.trim().is_empty()
            || config.advertised_host.trim().is_empty()
            || config.advertised_port == 0
            || config.database.as_os_str().is_empty()
        {
            return Err(startup_error(
                "ONVIF node, advertised endpoint and database are required",
            ));
        }
        let guard_cert = decode_fingerprint(&config.guard_client_cert_sha256)
            .ok_or_else(|| startup_error("invalid ONVIF Guard certificate fingerprint"))?;
        let networks = config
            .allowed_device_networks
            .iter()
            .map(|network| network.parse::<IpNet>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| startup_error("invalid ONVIF allowed device network"))?;
        if networks.is_empty() || networks.iter().any(|network| network.prefix_len() == 0) {
            return Err(startup_error(
                "ONVIF requires explicit allowed device networks",
            ));
        }
        let policy = Policy {
            networks,
            device_ca: config
                .device_ca
                .as_ref()
                .map(std::fs::read)
                .transpose()
                .map_err(|_| startup_error("cannot load ONVIF device CA"))?,
        };
        let credentials_dir = crate::credentials::directory(config.credentials_dir.clone())
            .filter(|path| path.is_absolute() && path.is_dir())
            .ok_or_else(|| {
                startup_error("ONVIF credential directory must be an existing absolute path")
            })?;
        let mut guard_channel = RpcChannelConfig::new(&config.guard_endpoint);
        let guard_url = url::Url::parse(&config.guard_endpoint)
            .map_err(|_| startup_error("invalid ONVIF Guard endpoint"))?;
        match guard_url.scheme() {
            "https" => {
                guard_channel.tls = Some(
                    base_rpc::load_client_tls_from_files(&TlsFileConfig {
                        ca_certificate_path: config.guard_ca.clone(),
                        use_native_roots: config.guard_ca.is_none(),
                        ..TlsFileConfig::default()
                    })
                    .map_err(|_| {
                        startup_error("cannot load ONVIF Guard connection TLS configuration")
                    })?,
                );
            }
            "http"
                if guard_url.host_str().is_some_and(|host| {
                    host.parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
                }) && config.guard_ca.is_none() => {}
            _ => return Err(startup_error("remote ONVIF Guard endpoint requires TLS")),
        }
        let server = RpcServerConfig {
            concurrency_limit_per_connection: 16,
            tls: Some(
                base_rpc::load_server_tls_from_files(&TlsFileConfig {
                    certificate_path: Some(config.server_certificate.clone()),
                    private_key_path: Some(config.server_private_key.clone()),
                    ca_certificate_path: Some(config.client_ca.clone()),
                    client_auth: base_rpc::ClientAuthMode::Required,
                    ..TlsFileConfig::default()
                })
                .map_err(|_| startup_error("cannot load ONVIF catalog mutual TLS configuration"))?,
            ),
            ..RpcServerConfig::default()
        };
        let listener = TcpListener::bind(config.listen)
            .map_err(|_| startup_error("cannot bind ONVIF catalog listener"))?;
        Ok((
            Self {
                config,
                policy,
                server,
                guard_channel,
                guard_cert,
                credentials_dir,
            },
            listener,
        ))
    }

    fn run_app(self, listener: TcpListener) -> GlobalResult<()> {
        let runtime = GlobalRuntime::register_default(RuntimeType::CommonNetwork)?;
        let service_runtime = runtime.clone();
        runtime.spawn("onvif-catalog", async move {
            if self.serve(listener, &service_runtime).await.is_err() {
                GlobalRuntime::request_shutdown_with_error();
            }
        })?;
        let report = GlobalRuntime::order_shutdown(&[RuntimeType::CommonNetwork]);
        if !report.is_graceful() {
            return Err(startup_error("ONVIF shutdown was incomplete"));
        }
        Ok(())
    }
}

impl App {
    async fn serve(self, listener: TcpListener, runtime: &GlobalRuntime) -> GlobalResult<()> {
        let server = base_rpc::build_server(&self.server)
            .map_err(|_| startup_error("cannot configure ONVIF catalog TLS server"))?;
        let incoming = base_rpc::tcp_incoming_from_std(listener)
            .map_err(|_| startup_error("cannot start ONVIF catalog listener"))?;
        let catalog = Catalog::open(&self.config.database)
            .await
            .map_err(|_| startup_error("cannot initialize ONVIF catalog SQLite database"))?;
        let instance_id = generate_instance_id();
        let node_id = self.config.node_id.clone();
        let zone = self.config.zone.clone();
        let enabled = self.config.live.is_some();
        let reporter = NodeReporterConfig::new(
            self.guard_channel.clone(),
            RegisterNodeRequest {
                identity: Some(NodeIdentity {
                    node_id: self.config.node_id,
                    instance_id: instance_id.clone(),
                    kind: NodeKind::Session as i32,
                }),
                software_version: env!("CARGO_PKG_VERSION").to_owned(),
                started_at_epoch_ms: now_ms(),
                endpoints: vec![Endpoint {
                    name: "onvif-catalog".to_owned(),
                    scheme: "grpcs".to_owned(),
                    host: self.config.advertised_host,
                    port: u32::from(self.config.advertised_port),
                    mode: EndpointMode::Single as i32,
                    ..Endpoint::default()
                }],
                capabilities: if enabled {
                    vec!["onvif.catalog".to_owned(), "onvif.live".to_owned()]
                } else {
                    vec!["onvif.catalog".to_owned()]
                },
                zone: self.config.zone,
                config: [("service".to_owned(), "session-onvif".to_owned())].into(),
                ..RegisterNodeRequest::default()
            },
        );
        let cancel = runtime.cancel.clone();
        let rpc = CatalogRpc {
            catalog: catalog.clone(),
            policy: self.policy,
            credentials_dir: self.credentials_dir,
            discovery_interfaces: self.config.discovery_interfaces,
            guard_cert: self.guard_cert,
            instance_id,
            device_requests: Arc::new(base::tokio::sync::Semaphore::new(8)),
            cancel: cancel.clone(),
        };
        let live = match self.config.live {
            Some(config) => Some(
                crate::live::Live::create(
                    config,
                    rpc.clone(),
                    node_id,
                    zone,
                    self.guard_channel,
                    runtime,
                )
                .await
                .map_err(|_| startup_error("cannot initialize ONVIF live service"))?,
            ),
            None => None,
        };
        NodeReporter::spawn_managed(runtime, reporter, cancel.clone())?;
        let drain = management(
            runtime,
            live.clone(),
            self.config.management_socket,
            self.config.management_component_id,
        )?;
        let _guard = drain.register_critical();
        drain.mark_ready();
        let result = server
            .layer(drain)
            .add_service(OnvifCatalogServer::new(rpc))
            .add_optional_service(live.clone().map(OnvifLiveServer::new))
            .add_optional_service(live.map(PullAuthorityServer::new))
            .serve_with_incoming_shutdown(incoming, async move { cancel.cancelled().await })
            .await;
        catalog.close().await;
        result.map_err(|_| startup_error("ONVIF catalog RPC stopped with error"))?;
        if !runtime.cancel.is_cancelled() {
            return Err(startup_error("ONVIF catalog RPC stopped unexpectedly"));
        }
        Ok(())
    }
}

pub(crate) fn decode_fingerprint(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut fingerprint = [0; 32];
    for (index, byte) in fingerprint.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(fingerprint)
}

fn startup_error(message: &str) -> GlobalError {
    GlobalError::new_sys_error(message, |event| base::log::error!("{event}"))
}

fn management(
    runtime: &GlobalRuntime,
    active: Option<crate::live::Live>,
    socket: Option<PathBuf>,
    component_id: Option<String>,
) -> GlobalResult<RequestDrain> {
    let drain = RequestDrain::new(move || {
        let live = active.clone();
        async move {
            match live {
                Some(owner) => owner.management_idle().await,
                None => true,
            }
        }
    });
    if let Some(socket) = socket {
        let id = component_id.unwrap_or_else(|| "session-onvif".into());
        if !socket.is_absolute() || id.trim().is_empty() {
            return Err(startup_error("invalid ONVIF management endpoint"));
        }
        let owner = Arc::new(ManagedDrainOwner::new(id, Arc::new(drain.clone())));
        let management_cancel = runtime.cancel.clone();
        runtime.spawn("onvif-component-management", async move {
            if serve_local(&socket, owner, management_cancel)
                .await
                .is_err()
            {
                GlobalRuntime::request_shutdown_with_error();
            }
        })?;
    }

    Ok(drain)
}
