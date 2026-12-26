use crate::general::cfg::{GuardConf, MediaListenerConf, MediaListenerMode, ServerConf};
use crate::io::media_endpoint::{MediaBootstrap, MediaEndpointManager};
use crate::io::{broadcast::BroadcastManager, http, rtp_handler};
use crate::media;
use crate::state::register::Register;
use base::cfg_lib::{CliBasic, default_cli_basic};
use base::daemon::Daemon;
use base::exception::GlobalResult;
use base::log::{error, info};
use base::logger;
use base::tokio::sync::mpsc;
use base::utils::rt::{GlobalRuntime, RuntimeType};
use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::Arc;

use crate::guard_integration::{
    StreamControlAdapter, StreamControlRpc, StreamGuardNode, init_guard_channel,
    init_guard_event_sender,
};
use gmv_nodec::component_management::{ComponentRuntimeHealth, ManagedDrainOwner, serve_local};
use gmv_nodec::{NodeReporter, NodeReporterConfig, generate_instance_id};
use gmv_protocol::common::v1::{Endpoint, EndpointMode};
use gmv_protocol::guard::v1::NodeResourceSnapshot;
use gmv_protocol::stream::v1::stream_control_server::StreamControlServer;

pub struct App {
    conf: ServerConf,
}

pub struct StreamBootstrap {
    http_listener: TcpListener,
    grpc_listener: TcpListener,
    media: MediaBootstrap,
    media_conf: MediaListenerConf,
}

impl Daemon<StreamBootstrap> for App {
    fn cli_basic() -> CliBasic {
        default_cli_basic!()
    }

    fn init_privilege() -> GlobalResult<(Self, StreamBootstrap)>
    where
        Self: Sized,
    {
        let app = App {
            conf: ServerConf::try_init_by_conf().map_err(|error| {
                base::exception::GlobalError::from_external_error(error, |_| {})
            })?,
        };
        logger::Logger::init()?;
        let http_addr = app.conf.http.listen_addr;
        let media_conf = app.conf.media_listener_conf().map_err(|message| {
            base::exception::GlobalError::new_biz_error(
                base::err::BaseErrorCode::InvalidRequest.code(),
                &message,
                |msg| error!("{msg}"),
            )
        })?;
        let grpc_addr = app.conf.grpc.listen_addr;
        let http_listener = http::listen_http_server(http_addr)?;
        let grpc_listener = TcpListener::bind(grpc_addr).map_err(|error| {
            base::exception::GlobalError::new_sys_error(
                &format!("bind stream grpc {grpc_addr} failed: {error}"),
                |_| {},
            )
        })?;
        let media = match media_conf.mode {
            MediaListenerMode::Single => MediaBootstrap::Single {
                listener: rtp_handler::listen_media_server(
                    media_conf.bind_ip,
                    media_conf.single_port,
                )?,
            },
            MediaListenerMode::Multi => MediaBootstrap::Multi,
        };
        banner(Self::cli_basic().version, &app.conf, &media_conf, |msg| {
            info!("{msg}")
        });
        Ok((
            app,
            StreamBootstrap {
                http_listener,
                grpc_listener,
                media,
                media_conf,
            },
        ))
    }

    fn run_app(self, bootstrap: StreamBootstrap) -> GlobalResult<()> {
        let StreamBootstrap {
            http_listener,
            grpc_listener,
            media,
            media_conf,
        } = bootstrap;
        let node_name = self.conf.name.clone();
        let management_socket = self.conf.management_socket.clone();
        let management_component_id = self.conf.management_component_id.clone();
        let installation_id = self.conf.installation_id.clone();
        let (http_public_tls, http_public_host, http_public_port) =
            self.conf.http.public_endpoint().map_err(|message| {
                base::exception::GlobalError::new_biz_error(
                    base::err::BaseErrorCode::InvalidRequest.code(),
                    &message,
                    |msg| error!("{msg}"),
                )
            })?;
        let grpc = self.conf.grpc.clone();
        let (grpc_advertised_tls, grpc_advertised_host, grpc_advertised_port) =
            grpc.advertised_endpoint().map_err(|message| {
                base::exception::GlobalError::new_biz_error(
                    base::err::BaseErrorCode::InvalidRequest.code(),
                    &message,
                    |msg| error!("{msg}"),
                )
            })?;
        let guard = GuardConf::try_init_by_conf()
            .map_err(|error| base::exception::GlobalError::from_external_error(error, |_| {}))?;
        let started_at_epoch_ms = now_epoch_ms();
        let (tx, rx) = mpsc::channel(100);
        let network_rt = GlobalRuntime::register_default(RuntimeType::CommonNetwork)?;
        let component_health = ComponentRuntimeHealth::default();
        Register::init(&network_rt, self.conf.clone())?;
        {
            let _enter = network_rt.rt_handle.enter();
            let media_endpoints = MediaEndpointManager::new(network_rt.clone(), media_conf, media)?;
            MediaEndpointManager::install_global(media_endpoints.clone())?;
            MediaEndpointManager::spawn_expiry_task(media_endpoints.clone())?;
            BroadcastManager::init(network_rt.clone(), media_endpoints.clone())?;
            let receive_endpoint = media_endpoints.capability_endpoint();
            let mut node = StreamGuardNode::new(
                node_name,
                generate_instance_id(),
                http_public_host,
                guard.endpoint.clone(),
                u32::from(http_public_port),
                http_public_tls,
                receive_endpoint.port,
            );
            node.installation_id = installation_id;
            node.takeover = guard.takeover;
            node.endpoints.retain(|endpoint| endpoint.name != "rtp");
            node.endpoints.push(receive_endpoint.clone());
            node.started_at_epoch_ms = started_at_epoch_ms;
            node.endpoints.push(Endpoint {
                name: "grpc".to_string(),
                scheme: base_rpc::rpc_scheme(grpc_advertised_tls).to_string(),
                host: grpc_advertised_host,
                port: u32::from(grpc_advertised_port),
                mode: EndpointMode::Single as i32,
                labels: HashMap::new(),
            });
            let control_identity = node.identity.clone();
            let control_node_id = control_identity.node_id.clone();
            let control_addr = grpc.listen_addr;
            let control_cancel = network_rt.cancel.clone();
            let control_shutdown = control_cancel.clone();
            let control_rpc = StreamControlRpc::new(
                StreamControlAdapter::new(control_identity, receive_endpoint)
                    .with_media_endpoints(media_endpoints.clone())
                    .with_media_tx(tx.clone()),
            );
            if let Some(config) = &self.conf.rtc {
                node.endpoints.push(config.start(
                    node.identity.clone(),
                    &network_rt,
                    control_rpc.clone(),
                )?);
                node.capabilities.push("rtc.preview".into());
                node.capabilities.push("rtc.publish.reserve".into());
            }
            if let Some(config) = &self.conf.analysis {
                node.endpoints
                    .push(config.start(node.identity.clone(), &network_rt)?);
            }
            let onvif = if let Some(config) = &self.conf.onvif_pull {
                let (endpoint, pull) = config.start(
                    node.identity.clone(),
                    &network_rt,
                    tx.clone(),
                    control_rpc.clone(),
                )?;
                node.endpoints.push(endpoint);
                node.capabilities.push("onvif.pull.tcp".to_string());
                node.zone.clone_from(&config.zone);
                Some(pull)
            } else {
                None
            };
            if let Some(socket) = management_socket {
                let owner = Arc::new(ManagedDrainOwner::new(
                    management_component_id,
                    Arc::new(
                        control_rpc
                            .drain_behavior(media_endpoints.clone(), component_health.clone()),
                    ),
                ));
                let management_cancel = network_rt.cancel.clone();
                network_rt.spawn("stream-component-management", async move {
                    if let Err(error) = serve_local(&socket, owner, management_cancel).await {
                        error!("stream component management failed: {error}");
                        GlobalRuntime::request_shutdown_with_error();
                    }
                })?;
            }
            let server_rpc = control_rpc.clone();
            let control_critical = component_health.register_critical();
            network_rt.spawn("stream-control-rpc", async move {
                let _critical = control_critical;
                base::log::debug!(
                    "stream rpc service inbound: node_id={}, bind_addr={}, tls={}",
                    control_node_id,
                    control_addr,
                    grpc.tls.enabled
                );
                let mut server_config = base_rpc::RpcServerConfig::default();
                if grpc.tls.enabled {
                    server_config.tls = Some(
                        match base_rpc::load_server_tls_from_files(&base_rpc::TlsFileConfig {
                            certificate_path: Some(grpc.tls.certificate_path.clone()),
                            private_key_path: Some(grpc.tls.private_key_path.clone()),
                            ..base_rpc::TlsFileConfig::default()
                        }) {
                            Ok(tls) => tls,
                            Err(err) => {
                                error!("stream control RPC TLS config failed: {err}");
                                GlobalRuntime::request_shutdown_with_error();
                                return;
                            }
                        },
                    );
                }
                let incoming = match base_rpc::tcp_incoming_from_std(grpc_listener) {
                    Ok(incoming) => incoming,
                    Err(err) => {
                        error!("stream control RPC listener failed: {err}");
                        GlobalRuntime::request_shutdown_with_error();
                        return;
                    }
                };
                let mut server = match base_rpc::build_server(&server_config) {
                    Ok(server) => server,
                    Err(err) => {
                        error!("stream control RPC server build failed: {err}");
                        GlobalRuntime::request_shutdown_with_error();
                        return;
                    }
                };
                if let Err(err) = server
                    .add_service(StreamControlServer::new(server_rpc))
                    .serve_with_incoming_shutdown(incoming, async move {
                        control_shutdown.cancelled().await
                    })
                    .await
                {
                    error!("stream control RPC server stopped with error: {err}");
                    GlobalRuntime::request_shutdown_with_error();
                } else {
                    if !control_cancel.is_cancelled() {
                        error!("stream control RPC server stopped unexpectedly");
                        GlobalRuntime::request_shutdown_with_error();
                        return;
                    }
                    base::log::debug!(
                        "stream rpc service outbound: node_id={}, bind_addr={}",
                        control_node_id,
                        control_addr
                    );
                }
            })?;
            let mut reporter = NodeReporterConfig::new(
                node.guard_channel.clone(),
                node.register_request(NodeResourceSnapshot::default()),
            );
            reporter.resource_snapshot = Some(Arc::new(move || {
                let control_rpc = control_rpc.clone();
                let onvif = onvif.clone();
                Box::pin(async move {
                    let mut snapshot = control_rpc.resource_snapshot().await;
                    if let Some(onvif) = onvif {
                        snapshot.resources.extend(onvif.resources().await);
                    }
                    snapshot
                })
            }));
            let metrics_media_endpoints = media_endpoints.clone();
            reporter.business_metrics = Arc::new(move || {
                let media_stats = metrics_media_endpoints.stats_snapshot();
                HashMap::from([
                    (
                        "receiving_streams".to_string(),
                        Register::active_stream_count().to_string(),
                    ),
                    (
                        "active_broadcast_sessions".to_string(),
                        BroadcastManager::active_session_count().to_string(),
                    ),
                    (
                        "media_ports_total".to_string(),
                        media_stats.total.to_string(),
                    ),
                    ("media_ports_free".to_string(), media_stats.free.to_string()),
                    ("media_ports_binding".to_string(), "0".to_string()),
                    (
                        "media_ports_listening".to_string(),
                        media_stats.listening.to_string(),
                    ),
                    (
                        "media_ports_confirmed".to_string(),
                        media_stats.confirmed.to_string(),
                    ),
                    (
                        "media_ports_releasing".to_string(),
                        media_stats.releasing.to_string(),
                    ),
                    (
                        "media_port_bind_failures".to_string(),
                        media_stats.bind_failures.to_string(),
                    ),
                    (
                        "media_port_exhaustions".to_string(),
                        media_stats.exhaustions.to_string(),
                    ),
                ])
            });
            init_guard_channel(node.guard_channel.clone());
            let event_sender = NodeReporter::spawn_managed_with_events(
                &network_rt,
                reporter,
                network_rt.cancel.clone(),
            )?;
            init_guard_event_sender(event_sender);
            let shutdown_cancel = network_rt.cancel.clone();
            network_rt.spawn("stream-media-endpoint-shutdown", async move {
                shutdown_cancel.cancelled().await;
                if let Err(error) = media_endpoints.shutdown().await {
                    error!("media endpoint shutdown failed: {error}");
                    GlobalRuntime::request_shutdown_with_error();
                }
            })?;
        }
        let http_cancel = network_rt.cancel.clone();
        let http_shutdown = http_cancel.clone();
        let http_critical = component_health.register_critical();
        network_rt.spawn("stream-http", async move {
            let _critical = http_critical;
            let result = http::run(
                http_listener,
                self.conf.http.tls.enabled.then(|| http::HttpTlsConfig {
                    certificate_path: self.conf.http.tls.certificate_path.clone(),
                    private_key_path: self.conf.http.tls.private_key_path.clone(),
                }),
                tx,
                http_shutdown,
            )
            .await;
            match result {
                Ok(()) if http_cancel.is_cancelled() => {}
                Ok(()) => {
                    error!("stream HTTP service stopped unexpectedly");
                    GlobalRuntime::request_shutdown_with_error();
                }
                Err(err) => {
                    error!("stream HTTP service stopped with error: {err}");
                    GlobalRuntime::request_shutdown_with_error();
                }
            }
        })?;

        let compute_rt = GlobalRuntime::register_default(RuntimeType::CommonCompute)?;
        let dispatcher_rt = compute_rt.clone();
        let dispatcher_critical = component_health.register_critical();
        compute_rt.spawn("stream-media-dispatcher", async move {
            let _critical = dispatcher_critical;
            media::handle_process(rx, dispatcher_rt).await;
        })?;
        component_health.mark_ready();

        let report = GlobalRuntime::order_shutdown(&[
            RuntimeType::CommonNetwork,
            RuntimeType::CommonCompute,
        ]);
        if !report.is_graceful() {
            return Err(base::exception::GlobalError::new_sys_error(
                "stream shutdown was incomplete",
                |_| {},
            ));
        }
        Ok(())
    }
}

fn banner<F: FnOnce(String)>(
    version: &str,
    server_conf: &ServerConf,
    media_conf: &MediaListenerConf,
    f: F,
) {
    let (rtp_listen, rtp_public, rtp_status) = match media_conf.mode {
        MediaListenerMode::Single => (
            format!("{}:{}", media_conf.bind_ip, media_conf.single_port),
            format!("{}:{}", media_conf.advertised_host, media_conf.single_port),
            "🟢 Listening",
        ),
        MediaListenerMode::Multi => (
            format!(
                "{}:{}-{}",
                media_conf.bind_ip, media_conf.port_range.start, media_conf.port_range.end
            ),
            format!(
                "{}:{}-{}",
                media_conf.advertised_host, media_conf.port_range.start, media_conf.port_range.end
            ),
            "🟢 Dynamic",
        ),
    };
    let http_listen_addr = server_conf.http.listen_addr.to_string();
    let http_public_url = &server_conf.http.public_url;
    let grpc_listen_addr = server_conf.grpc.listen_addr.to_string();
    let grpc_advertised_url = &server_conf.grpc.advertised_url;
    let address_width = [
        http_listen_addr.len(),
        http_public_url.len(),
        grpc_listen_addr.len(),
        grpc_advertised_url.len(),
        rtp_listen.len(),
        rtp_public.len(),
    ]
    .into_iter()
    .max()
    .unwrap_or(0)
    .max(32);
    let address_border = "─".repeat(address_width + 2);
    let address_header = "Address";
    let banner_width = address_width + 53;
    let separator = "=".repeat(banner_width);
    let title = format!("[GMV:STREAM]   Version: {version}");
    let msg = format!(
        r#"
{separator}
{title:^banner_width$}
{separator}
┌──────────────────┬{address_border}┬──────────────┬──────────────┐
│ Service          │ {address_header:<address_width$} │ Protocols    │  Status      │
├──────────────────┼{address_border}┼──────────────┼──────────────┤
│ Stream HTTP      │ {http_listen_addr:<address_width$} │ HTTP         │ 🟢 Ready     │
│ HTTP Public      │ {http_public_url:<address_width$} │ HTTP         │ 🟢 Ready     │
│ Stream RPC       │ {grpc_listen_addr:<address_width$} │ gRPC         │ 🟢 Listening │
│ RPC Advertised   │ {grpc_advertised_url:<address_width$} │ gRPC         │ 🟢 Ready     │
│ Stream RTP       │ {rtp_listen:<address_width$} │ TCP, UDP     │ {rtp_status:<11} │
│ RTP Advertised   │ {rtp_public:<address_width$} │ TCP, UDP     │ 🟢 Ready     │
└──────────────────┴{address_border}┴──────────────┴──────────────┘"#
    );
    f(msg);
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}
