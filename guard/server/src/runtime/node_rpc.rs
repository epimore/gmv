use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base::futures::Stream;
use base::tokio::sync::{mpsc, oneshot};
use base::tokio_util::sync::CancellationToken;
use gmv_protocol::common::v1::{
    Endpoint as ProtoEndpoint, EndpointMode as ProtoEndpointMode, NodeIdentity as ProtoIdentity,
    NodeKind as ProtoNodeKind,
};
use gmv_protocol::guard::v1::guard_control_server::GuardControlServer;
use gmv_protocol::guard::v1::guard_node_control_server::{
    GuardNodeControl, GuardNodeControlServer,
};
use gmv_protocol::guard::v1::{
    CommandResult, EventPriority, GmvCenterAgentStatusQuery, GmvCenterAgentStatusSnapshot,
    GuardCommand, GuardToNodeMessage, HostMetrics, NodeHealth, NodeHeartbeat, NodeResourceSnapshot,
    NodeToGuardMessage, RegisterDecision as ProtoRegisterDecision, RegisterNodeRequest,
    RegisterNodeResponse, ResourceState, StreamAck, guard_to_node_message, node_to_guard_message,
};
use parking_lot::Mutex;
use prost::Message;
use tonic::{Request, Response, Status, Streaming};

use crate::api::v2::http::rtc::Dispatch;
use crate::auth::AuthState;
use crate::core::{GuardError, HealthState, NodeIdentity, NodeKind, RouteState};
use crate::registry::{HeartbeatReport, RegisterDecision, RegisterRequest, RegistryService};
use crate::route::{ResourceSnapshot, RouteService, SnapshotResource};
use crate::runtime::event_forwarder::EventForwarder;
use crate::store::InMemoryGuardStore;
use crate::store::model::{EndpointModeRecord, EndpointRecord, EventRecord, HostMetricsRecord};

#[derive(Debug, Clone)]
pub struct NodeRpcConfig {
    pub bind_addr: SocketAddr,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_timeout_ms: u64,
    pub tls: Option<NodeRpcTlsConfig>,
}

#[derive(Debug, Clone)]
pub struct NodeRpcTlsConfig {
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
}

#[derive(Clone)]
pub struct NodeRpcState {
    pub(crate) rtc: Option<Dispatch>,
    pub registry: RegistryService,
    pub store: InMemoryGuardStore,
    pub auth: AuthState,
    pub forwarder: Option<EventForwarder>,
    pub control_hub: NodeControlHub,
}

#[derive(Debug, Clone)]
pub struct GuardNodeRpc {
    rtc: Option<Dispatch>,
    registry: RegistryService,
    routes: RouteService,
    store: InMemoryGuardStore,
    forwarder: Option<EventForwarder>,
    heartbeat_interval_ms: u64,
    heartbeat_timeout_ms: u64,
    control_hub: NodeControlHub,
}

#[derive(Debug, Clone)]
struct ControlConnection {
    instance_id: String,
    generation: u64,
    sender: mpsc::Sender<Result<GuardToNodeMessage, Status>>,
}

#[derive(Debug)]
struct PendingCommand {
    node_id: String,
    sender: oneshot::Sender<CommandResult>,
}

#[derive(Debug, Clone, Default)]
pub struct NodeControlHub {
    connections: Arc<Mutex<HashMap<String, ControlConnection>>>,
    pending: Arc<Mutex<HashMap<String, PendingCommand>>>,
}

struct PendingRequest<'a> {
    hub: &'a NodeControlHub,
    id: &'a str,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.hub.pending.lock().remove(self.id);
    }
}

impl NodeControlHub {
    pub(crate) fn idle(&self) -> bool {
        self.pending.lock().is_empty()
    }
    pub async fn query_gmv_center_agent_status(
        &self,
        node_id: &str,
        expected_instance_id: &str,
        installation_id: &str,
        host_id: &str,
        timeout: Duration,
    ) -> Result<GmvCenterAgentStatusSnapshot, String> {
        let result = self
            .agent_request(
                node_id,
                expected_instance_id,
                "gmv-center-agent.health.snapshot.v1",
                GmvCenterAgentStatusQuery {
                    installation_id: installation_id.to_owned(),
                    host_id: host_id.to_owned(),
                }
                .encode_to_vec(),
                timeout,
            )
            .await?;
        let snapshot = GmvCenterAgentStatusSnapshot::decode(result.payload.as_slice())
            .map_err(|error| format!("invalid gmv-center-agent status response: {error}"))?;
        if snapshot.installation_id != installation_id {
            return Err("gmv-center-agent status installation mismatch".to_string());
        }
        if snapshot.host_id != host_id {
            return Err("gmv-center-agent status host mismatch".to_string());
        }
        if snapshot.gmv_center_agent_instance_id != expected_instance_id {
            return Err("gmv-center-agent status instance mismatch".to_string());
        }
        Ok(snapshot)
    }

    pub(crate) async fn capability_request(
        &self,
        node_id: &str,
        instance: &str,
        request: &gmv_protocol::gmv_center_agent::v1::CapabilityRequest,
    ) -> Result<gmv_protocol::gmv_center_agent::v1::CapabilityDecision, String> {
        let result = self
            .agent_request(
                node_id,
                instance,
                "gmv-center-agent.capability.request.v1",
                request.encode_to_vec(),
                Duration::from_secs(3),
            )
            .await?;
        let decision = gmv_protocol::gmv_center_agent::v1::CapabilityDecision::decode(
            result.payload.as_slice(),
        )
        .map_err(|_| "invalid capability decision")?;
        if decision.request_id != request.request_id
            || decision.confirm_digest != request.confirm_digest
            || decision.expires_at_epoch_ms != request.expires_at_epoch_ms
        {
            return Err("decision mismatch".into());
        }
        Ok(decision)
    }

    async fn agent_request(
        &self,
        node_id: &str,
        expected_instance_id: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<CommandResult, String> {
        let connection = self
            .connections
            .lock()
            .get(node_id)
            .cloned()
            .ok_or_else(|| "gmv-center-agent control stream is unavailable".to_string())?;
        if connection.instance_id != expected_instance_id {
            return Err("gmv-center-agent instance changed".to_string());
        }

        let command_id = uuid::Uuid::now_v7().to_string();
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().insert(
            command_id.clone(),
            PendingCommand {
                node_id: node_id.to_string(),
                sender,
            },
        );
        let _pending = PendingRequest {
            hub: self,
            id: &command_id,
        };
        let message = GuardToNodeMessage {
            message_id: command_id.clone(),
            sent_at_epoch_ms: now_ms(),
            payload: Some(guard_to_node_message::Payload::Command(GuardCommand {
                command_id: command_id.clone(),
                expected_instance_id: expected_instance_id.to_string(),
                command_type: kind.to_owned(),
                deadline_ms: u64::try_from(now_ms())
                    .unwrap_or(0)
                    .saturating_add(timeout.as_millis().min(u64::MAX as u128) as u64),
                payload,
            })),
        };
        if !matches!(
            base::tokio::time::timeout(timeout, connection.sender.send(Ok(message))).await,
            Ok(Ok(()))
        ) {
            return Err("gmv-center-agent control stream closed".to_string());
        }
        let result = match base::tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => return Err("gmv-center-agent control response was cancelled".to_string()),
            Err(_) => {
                return Err("gmv-center-agent control response timed out".to_string());
            }
        };
        if result.status != gmv_protocol::guard::v1::CommandStatus::Succeeded as i32 {
            return Err(result
                .error
                .map(|error| error.message)
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| "gmv-center-agent rejected status query".to_string()));
        }
        Ok(result)
    }

    fn attach(
        &self,
        owner: &ControlStreamOwner,
        sender: mpsc::Sender<Result<GuardToNodeMessage, Status>>,
    ) {
        let previous = self.connections.lock().insert(
            owner.identity.node_id.clone(),
            ControlConnection {
                instance_id: owner.identity.instance_id.clone(),
                generation: owner.generation,
                sender,
            },
        );
        if previous.is_some_and(|connection| {
            connection.instance_id != owner.identity.instance_id
                || connection.generation != owner.generation
        }) {
            self.pending
                .lock()
                .retain(|_, pending| pending.node_id != owner.identity.node_id);
        }
    }

    fn resolve(&self, node_id: &str, result: CommandResult) {
        let mut pending_commands = self.pending.lock();
        if pending_commands
            .get(&result.command_id)
            .is_none_or(|pending| pending.node_id != node_id)
        {
            return;
        }
        if let Some(pending) = pending_commands.remove(&result.command_id) {
            let _ = pending.sender.send(result);
        }
    }

    fn detach(&self, owner: &ControlStreamOwner) {
        let should_remove = self
            .connections
            .lock()
            .get(&owner.identity.node_id)
            .is_some_and(|connection| {
                connection.instance_id == owner.identity.instance_id
                    && connection.generation == owner.generation
            });
        if should_remove {
            self.connections.lock().remove(&owner.identity.node_id);
            self.pending
                .lock()
                .retain(|_, pending| pending.node_id != owner.identity.node_id);
        }
    }
}

impl GuardNodeRpc {
    pub fn new(
        registry: RegistryService,
        store: InMemoryGuardStore,
        heartbeat_interval_ms: u64,
        heartbeat_timeout_ms: u64,
        forwarder: Option<EventForwarder>,
    ) -> Self {
        Self::with_control_hub(
            registry,
            store,
            heartbeat_interval_ms,
            heartbeat_timeout_ms,
            forwarder,
            NodeControlHub::default(),
        )
    }

    pub fn with_control_hub(
        registry: RegistryService,
        store: InMemoryGuardStore,
        heartbeat_interval_ms: u64,
        heartbeat_timeout_ms: u64,
        forwarder: Option<EventForwarder>,
        control_hub: NodeControlHub,
    ) -> Self {
        Self {
            registry,
            rtc: None,
            routes: RouteService::new(store.clone()),
            store,
            forwarder,
            heartbeat_interval_ms,
            heartbeat_timeout_ms,
            control_hub,
        }
    }
}

type ControlStream = Pin<Box<dyn Stream<Item = Result<GuardToNodeMessage, Status>> + Send>>;

#[derive(Debug, Clone)]
struct ControlStreamOwner {
    identity: NodeIdentity,
    generation: u64,
}

#[derive(Debug)]
enum ControlStreamEnd {
    NormalEof,
    RemoteEof,
    TransportError(Status),
    OutputReceiverDropped,
    ApplicationError(String),
}

#[tonic::async_trait]
impl GuardNodeControl for GuardNodeRpc {
    async fn register_node(
        &self,
        request: Request<RegisterNodeRequest>,
    ) -> Result<Response<RegisterNodeResponse>, Status> {
        let request = request.into_inner();
        base::log::debug!(
            "guard_node.register_node, req: identity={:?}, software_version={}, started_at_epoch_ms={}, endpoints={:?}, capabilities={:?}, zone={}, takeover={}, config={:?}, has_snapshot={}, has_host_metrics={}",
            request.identity,
            request.software_version,
            request.started_at_epoch_ms,
            request.endpoints,
            request.capabilities,
            request.zone,
            request.takeover,
            request.config,
            request.startup_snapshot.is_some(),
            request.host_metrics.is_some()
        );
        let identity = identity(request.identity)?;
        let mut node_config = request.config;
        if !request.installation_id.trim().is_empty() {
            node_config.insert("installation_id".to_string(), request.installation_id);
        }
        if !request.host_id.trim().is_empty() {
            node_config.insert("host_id".to_string(), request.host_id);
        }
        let startup_snapshot = request.startup_snapshot.clone();
        let decision = self
            .registry
            .register(RegisterRequest {
                identity: identity.clone(),
                capabilities: request.capabilities,
                endpoints: endpoint_records(request.endpoints),
                host_metrics: host_metrics(request.host_metrics),
                zone: (!request.zone.is_empty()).then_some(request.zone),
                now_ms: now_ms(),
                takeover: request.takeover,
                config: node_config,
            })
            .map_err(status)?;
        if let Some(snapshot) = startup_snapshot {
            let generation = self
                .store
                .get_node(&identity.node_id)
                .map_or(1, |node| node.generation);
            apply_snapshot(
                &self.store,
                &self.routes,
                identity.clone(),
                generation,
                1,
                snapshot,
            )
            .map_err(status)?;
        }
        Ok(Response::new(RegisterNodeResponse {
            decision: match decision {
                RegisterDecision::Accepted => ProtoRegisterDecision::Accepted as i32,
                RegisterDecision::Reconnected => ProtoRegisterDecision::Reconnected as i32,
                RegisterDecision::SupersededOldInstance => {
                    ProtoRegisterDecision::SupersededOldInstance as i32
                }
            },
            guard_epoch_ms: now_ms(),
            heartbeat_interval_ms: self.heartbeat_interval_ms,
            heartbeat_timeout_ms: self.heartbeat_timeout_ms,
            message: String::new(),
        }))
    }

    type OpenControlStreamStream = ControlStream;

    async fn open_control_stream(
        &self,
        request: Request<Streaming<NodeToGuardMessage>>,
    ) -> Result<Response<Self::OpenControlStreamStream>, Status> {
        base::log::debug!("guard_node.open_control_stream, req:<stream>");
        let mut input = request.into_inner();
        let registry = self.registry.clone();
        let routes = self.routes.clone();
        let store = self.store.clone();
        let forwarder = self.forwarder.clone();
        let rtc = self.rtc.clone();
        let control_hub = self.control_hub.clone();
        let (tx, rx) = mpsc::channel(32);
        base::tokio::spawn(async move {
            let mut stream_owner: Option<ControlStreamOwner> = None;
            let end = loop {
                let message = match input.message().await {
                    Ok(Some(message)) => message,
                    Ok(None) if stream_owner.is_none() => break ControlStreamEnd::NormalEof,
                    Ok(None) => break ControlStreamEnd::RemoteEof,
                    Err(error) => break ControlStreamEnd::TransportError(error),
                };
                let message_owner = match control_stream_owner(&store, message.identity.as_ref()) {
                    Ok(owner) => owner,
                    Err(error) => {
                        let error_message = error.to_string();
                        if tx.send(Err(status(error))).await.is_err() {
                            break ControlStreamEnd::OutputReceiverDropped;
                        }
                        break ControlStreamEnd::ApplicationError(error_message);
                    }
                };
                if let Some(owner) = stream_owner.as_ref()
                    && (owner.identity != message_owner.identity
                        || owner.generation != message_owner.generation)
                {
                    let error = GuardError::StaleInstance(
                        "control stream identity or generation changed".to_string(),
                    );
                    let error_message = error.to_string();
                    if tx.send(Err(status(error))).await.is_err() {
                        break ControlStreamEnd::OutputReceiverDropped;
                    }
                    break ControlStreamEnd::ApplicationError(error_message);
                }
                if stream_owner.is_none() {
                    control_hub.attach(&message_owner, tx.clone());
                    if message_owner.identity.kind == NodeKind::Stream
                        && let Some(dispatch) = &rtc
                    {
                        dispatch.reconcile(
                            store.clone(),
                            message_owner.identity.clone(),
                            message_owner.generation,
                        );
                    }
                    stream_owner = Some(message_owner.clone());
                }
                let sequence = message.sequence;
                match &message.payload {
                    Some(node_to_guard_message::Payload::Heartbeat(_)) => {
                        base::log::trace!(
                            "guard_node.open_control_stream message, req: identity={:?}, sequence={}, sent_at_epoch_ms={}, payload=heartbeat",
                            message.identity,
                            sequence,
                            message.sent_at_epoch_ms,
                        );
                    }
                    Some(node_to_guard_message::Payload::Snapshot(snapshot)) => {
                        base::log::debug!(
                            "guard_node.open_control_stream message, req: identity={:?}, sequence={}, sent_at_epoch_ms={}, payload=snapshot, resources={}, full={}",
                            message.identity,
                            sequence,
                            message.sent_at_epoch_ms,
                            snapshot.resources.len(),
                            snapshot.full
                        );
                    }
                    Some(node_to_guard_message::Payload::Event(event)) => {
                        base::log::debug!(
                            "guard_node.open_control_stream message, req: identity={:?}, sequence={}, sent_at_epoch_ms={}, payload=event, event_id={}, topic={}, payload_bytes={}",
                            message.identity,
                            sequence,
                            message.sent_at_epoch_ms,
                            event.event_id,
                            event.topic,
                            event.payload.len()
                        );
                    }
                    Some(_) => base::log::debug!(
                        "guard_node.open_control_stream message, req: identity={:?}, sequence={}, sent_at_epoch_ms={}, payload=other",
                        message.identity,
                        sequence,
                        message.sent_at_epoch_ms,
                    ),
                    None => base::log::debug!(
                        "guard_node.open_control_stream message, req: identity={:?}, sequence={}, sent_at_epoch_ms={}, payload=none",
                        message.identity,
                        sequence,
                        message.sent_at_epoch_ms,
                    ),
                }
                let result = match message.payload {
                    Some(node_to_guard_message::Payload::Heartbeat(heartbeat)) => {
                        apply_heartbeat(&registry, message_owner, sequence, heartbeat)
                    }
                    Some(node_to_guard_message::Payload::Snapshot(snapshot)) => apply_snapshot(
                        &store,
                        &routes,
                        message_owner.identity,
                        message_owner.generation,
                        sequence,
                        snapshot,
                    ),
                    Some(node_to_guard_message::Payload::Event(event))
                        if event.topic.starts_with("webrtc.") =>
                    {
                        if message_owner.identity.kind == NodeKind::Stream
                            && let Some(dispatch) = &rtc
                        {
                            dispatch.observe_event(
                                &store,
                                &message_owner.identity,
                                message_owner.generation,
                                event,
                            );
                        }
                        Ok(())
                    }
                    Some(node_to_guard_message::Payload::Event(event)) => {
                        if event.topic == "avai.task.terminal" {
                            #[derive(base::serde::Deserialize)]
                            #[serde(crate = "base::serde")]
                            struct Terminal {
                                task_id: String,
                                route_id: String,
                                avai_node_id: String,
                                avai_instance_id: String,
                                capability: String,
                                state: String,
                            }
                            if let Ok(t) = base::serde_json::from_slice::<Terminal>(&event.payload)
                                && message_owner.identity.kind == NodeKind::Avai
                                && t.avai_node_id == message_owner.identity.node_id
                                && t.avai_instance_id == message_owner.identity.instance_id
                                && matches!(t.state.as_str(), "succeeded" | "failed" | "cancelled")
                                && store
                                    .get_node(&t.avai_node_id)
                                    .is_some_and(|n| n.generation == message_owner.generation)
                            {
                                store.observe_ai(
                                    &message_owner.identity,
                                    &t.route_id,
                                    &t.task_id,
                                    ai_state(&t.state),
                                    &t.capability,
                                );
                            }
                        }
                        apply_event(&store, forwarder.as_ref(), event).await
                    }
                    Some(node_to_guard_message::Payload::CommandResult(result)) => {
                        control_hub.resolve(&message_owner.identity.node_id, result);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                if let Err(error) = result {
                    let error_message = error.to_string();
                    if tx.send(Err(status(error))).await.is_err() {
                        break ControlStreamEnd::OutputReceiverDropped;
                    }
                    break ControlStreamEnd::ApplicationError(error_message);
                }
                let ack = GuardToNodeMessage {
                    message_id: format!("ack-{sequence}"),
                    sent_at_epoch_ms: now_ms(),
                    payload: Some(guard_to_node_message::Payload::Ack(StreamAck {
                        received_sequence: sequence,
                    })),
                };
                if tx.send(Ok(ack)).await.is_err() {
                    break ControlStreamEnd::OutputReceiverDropped;
                }
            };
            if let Some(owner) = stream_owner.as_ref() {
                control_hub.detach(owner);
            }
            finish_control_stream(&registry, &store, stream_owner.as_ref(), end);
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }
}

pub async fn serve(
    config: NodeRpcConfig,
    listener: StdTcpListener,
    state: NodeRpcState,
    drain: gmv_nodec::component_management::RequestDrain,
    cancel: CancellationToken,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    base::log::debug!(
        "guard rpc service inbound: bind_addr={}, tls={}",
        config.bind_addr,
        config.tls.is_some()
    );
    let mut node_service = GuardNodeRpc::with_control_hub(
        state.registry,
        state.store.clone(),
        config.heartbeat_interval_ms,
        config.heartbeat_timeout_ms,
        state.forwarder,
        state.control_hub,
    );
    node_service.rtc = state.rtc;
    let control_service =
        crate::runtime::control_rpc::GuardControlRpc::with_auth(state.store, state.auth);
    let mut server_config = base_rpc::RpcServerConfig::default();
    if let Some(tls) = config.tls {
        server_config.tls = Some(base_rpc::load_server_tls_from_files(
            &base_rpc::TlsFileConfig {
                certificate_path: Some(tls.certificate_path),
                private_key_path: Some(tls.private_key_path),
                ..base_rpc::TlsFileConfig::default()
            },
        )?);
    }
    let incoming = base_rpc::tcp_incoming_from_std(listener)?;
    base_rpc::build_server(&server_config)?
        .layer(drain)
        .add_service(GuardNodeControlServer::new(node_service))
        .add_service(GuardControlServer::new(control_service))
        .serve_with_incoming_shutdown(incoming, async move { cancel.cancelled().await })
        .await?;
    base::log::debug!("guard rpc service outbound: bind_addr={}", config.bind_addr);
    Ok(())
}

fn endpoint_records(endpoints: Vec<ProtoEndpoint>) -> Vec<EndpointRecord> {
    endpoints
        .into_iter()
        .map(|endpoint| EndpointRecord {
            name: endpoint.name,
            scheme: endpoint.scheme,
            host: endpoint.host,
            port: endpoint.port,
            mode: match ProtoEndpointMode::try_from(endpoint.mode)
                .unwrap_or(ProtoEndpointMode::Unspecified)
            {
                ProtoEndpointMode::Multi => EndpointModeRecord::Multi,
                ProtoEndpointMode::Single | ProtoEndpointMode::Unspecified => {
                    EndpointModeRecord::Single
                }
            },
            labels: endpoint.labels,
        })
        .collect()
}

fn apply_heartbeat(
    registry: &RegistryService,
    owner: ControlStreamOwner,
    sequence: u64,
    heartbeat: NodeHeartbeat,
) -> Result<(), GuardError> {
    registry.heartbeat(HeartbeatReport {
        identity: owner.identity,
        generation: owner.generation,
        capabilities: heartbeat.capabilities,
        health: health(heartbeat.health),
        sequence,
        now_ms: now_ms(),
        host_metrics: host_metrics(heartbeat.host_metrics),
        business_metrics: heartbeat.metrics,
    })
}

fn control_stream_owner(
    store: &InMemoryGuardStore,
    value: Option<&ProtoIdentity>,
) -> Result<ControlStreamOwner, GuardError> {
    let identity = identity(value.cloned())
        .map_err(|error| GuardError::InvalidIdentity(error.message().to_string()))?;
    let node = store
        .get_node(&identity.node_id)
        .ok_or_else(|| GuardError::NotFound(format!("node {}", identity.node_id)))?;
    if node.identity != identity {
        return Err(GuardError::StaleInstance(format!(
            "node {} stale instance {} current {}",
            identity.node_id, identity.instance_id, node.identity.instance_id
        )));
    }
    Ok(ControlStreamOwner {
        identity,
        generation: node.generation,
    })
}

fn finish_control_stream(
    registry: &RegistryService,
    store: &InMemoryGuardStore,
    owner: Option<&ControlStreamOwner>,
    end: ControlStreamEnd,
) {
    let Some(owner) = owner else {
        base::log::debug!(
            "guard control stream ended: outcome=normal_eof, reason=no_authenticated_message"
        );
        return;
    };
    let current = store
        .get_node(&owner.identity.node_id)
        .is_some_and(|node| node.identity == owner.identity && node.generation == owner.generation);
    if !current {
        base::log::debug!(
            "guard control stream ended: node_id={}, instance_id={}, generation={}, outcome=normal_eof, reason=stale_generation",
            owner.identity.node_id,
            owner.identity.instance_id,
            owner.generation
        );
        return;
    }
    match end {
        ControlStreamEnd::NormalEof => {
            base::log::debug!(
                "guard control stream ended: node_id={}, instance_id={}, generation={}, outcome=normal_eof",
                owner.identity.node_id,
                owner.identity.instance_id,
                owner.generation
            );
        }
        ControlStreamEnd::RemoteEof => {
            let disconnected = registry.disconnect_if_current(&owner.identity, owner.generation);
            base::log::info!(
                "guard control stream ended: node_id={}, instance_id={}, generation={}, outcome=remote_eof, reason=peer_closed, disconnected={}",
                owner.identity.node_id,
                owner.identity.instance_id,
                owner.generation,
                disconnected
            );
        }
        ControlStreamEnd::TransportError(error) => {
            let disconnected = registry.disconnect_if_current(&owner.identity, owner.generation);
            base::log::warn!(
                "guard control stream ended: node_id={}, instance_id={}, generation={}, outcome=transport_error, tonic_code={:?}, reason={}, disconnected={}",
                owner.identity.node_id,
                owner.identity.instance_id,
                owner.generation,
                error.code(),
                error.message(),
                disconnected
            );
        }
        ControlStreamEnd::OutputReceiverDropped => {
            let disconnected = registry.disconnect_if_current(&owner.identity, owner.generation);
            base::log::warn!(
                "guard control stream ended: node_id={}, instance_id={}, generation={}, outcome=output_receiver_dropped, disconnected={}",
                owner.identity.node_id,
                owner.identity.instance_id,
                owner.generation,
                disconnected
            );
        }
        ControlStreamEnd::ApplicationError(error) => {
            let disconnected = registry.disconnect_if_current(&owner.identity, owner.generation);
            base::log::warn!(
                "guard control stream ended: node_id={}, instance_id={}, generation={}, outcome=application_error, reason={}, disconnected={}",
                owner.identity.node_id,
                owner.identity.instance_id,
                owner.generation,
                error,
                disconnected
            );
        }
    }
}

fn ai_state(name: &str) -> gmv_protocol::avai::v1::AiTaskState {
    use gmv_protocol::avai::v1::AiTaskState::*;
    match name {
        "succeeded" => Succeeded,
        "failed" => Failed,
        "cancelled" => Cancelled,
        "cancelling" => Cancelling,
        "releasing" => Releasing,
        "pending" => Pending,
        "running" => Running,
        _ => Unspecified,
    }
}

fn apply_snapshot(
    store: &InMemoryGuardStore,
    routes: &RouteService,
    owner: NodeIdentity,
    generation: u64,
    sequence: u64,
    snapshot: NodeResourceSnapshot,
) -> Result<(), GuardError> {
    let full = snapshot.full;
    let observations = snapshot
        .resources
        .iter()
        .filter_map(|r| {
            let id = r.resource.as_ref()?;
            if owner.kind != NodeKind::Avai || id.resource_type != "ai_task" {
                return None;
            }
            Some((
                id.resource_id.clone(),
                r.labels.get("route_id")?.clone(),
                ai_state(r.labels.get("task_state")?),
                r.labels.get("capability").cloned().unwrap_or_default(),
            ))
        })
        .collect::<Vec<_>>();
    let source = owner.clone();
    routes.apply_snapshot(ResourceSnapshot {
        owner,
        generation,
        sequence,
        full,
        resources: snapshot
            .resources
            .into_iter()
            .filter_map(|resource| {
                let resource_ref = resource.resource?;
                let endpoints = snapshot_endpoint(&resource.labels).into_iter().collect();
                Some(SnapshotResource {
                    resource_id: resource_ref.resource_id,
                    resource_type: resource_ref.resource_type,
                    route_id: resource.labels.get("route_id").cloned(),
                    lease_id: resource.labels.get("lease_id").cloned(),
                    route_state: match ResourceState::try_from(resource.state) {
                        Ok(ResourceState::Starting) => RouteState::Allocated,
                        Ok(ResourceState::Running) => RouteState::Running,
                        Ok(ResourceState::Stopping) => RouteState::Reconciling,
                        Ok(ResourceState::Stopped) => RouteState::Closed,
                        Ok(ResourceState::Failed) | Ok(ResourceState::Unspecified) | Err(_) => {
                            RouteState::Orphaned
                        }
                    },
                    endpoints,
                })
            })
            .collect(),
    })?;
    for (task, route, state, capability) in observations {
        store.observe_ai(&source, &route, &task, state, &capability);
    }
    Ok(())
}

fn snapshot_endpoint(labels: &std::collections::HashMap<String, String>) -> Option<EndpointRecord> {
    let host = labels.get("media_host")?.clone();
    let port = labels.get("media_port")?.parse().ok()?;
    let mut endpoint_labels = std::collections::HashMap::new();
    if let Some(endpoint_id) = labels.get("endpoint_id") {
        endpoint_labels.insert("endpoint_id".to_string(), endpoint_id.clone());
    }
    if let Some(generation) = labels.get("endpoint_generation") {
        endpoint_labels.insert("generation".to_string(), generation.clone());
    }
    Some(EndpointRecord {
        name: "rtp".to_string(),
        scheme: "rtp".to_string(),
        host,
        port,
        mode: EndpointModeRecord::Single,
        labels: endpoint_labels,
    })
}

async fn apply_event(
    store: &InMemoryGuardStore,
    forwarder: Option<&EventForwarder>,
    event: gmv_protocol::guard::v1::NodeEvent,
) -> Result<(), GuardError> {
    if event.event_id.is_empty() || event.topic.is_empty() {
        return Err(GuardError::InvalidConfig(
            "node event_id and topic are required".to_string(),
        ));
    }
    let event_id = event.event_id;
    let topic = event.topic;
    let priority = event_priority(event.priority);
    let payload = event.payload;
    let payload_bytes = payload.len();
    let inserted = store.insert_event_once(EventRecord {
        event_id: event_id.clone(),
        topic: topic.clone(),
        priority,
        payload: payload.clone(),
    })?;
    if inserted && topic == "session.playback_presence_terminal" {
        apply_playback_presence_terminal(store, &payload)?;
    }
    if inserted
        && let Some(forwarder) = forwarder
        && let Err(error) = forwarder
            .forward(event_id.clone(), topic.clone(), payload)
            .await
    {
        store.remove_event(&event_id);
        return Err(error);
    }
    if inserted {
        base::log::info!(
            "guard node event stored: event_id={}, topic={}, priority={}, payload_bytes={}",
            event_id,
            topic,
            priority,
            payload_bytes
        );
    } else {
        base::log::debug!(
            "guard node event deduplicated: event_id={}, topic={}, priority={}, payload_bytes={}",
            event_id,
            topic,
            priority,
            payload_bytes
        );
    }
    Ok(())
}

#[derive(base::serde::Deserialize)]
#[serde(crate = "base::serde")]
struct PlaybackPresenceTerminalEvent {
    stream_id: String,
    subscription_id: String,
    #[serde(default)]
    stream_stopped: bool,
}

fn apply_playback_presence_terminal(
    store: &InMemoryGuardStore,
    payload: &[u8],
) -> Result<(), GuardError> {
    let event: PlaybackPresenceTerminalEvent =
        base::serde_json::from_slice(payload).map_err(|err| {
            GuardError::InvalidConfig(format!(
                "decode playback presence terminal event failed: {err}"
            ))
        })?;
    store.revoke_playback_tickets_for_subscription(&event.stream_id, &event.subscription_id);
    if event.stream_stopped {
        store.revoke_playback_tickets_for_stream(&event.stream_id);
        for route in store.routes().into_iter().filter(|route| {
            route.resource_id == event.stream_id && route.state != RouteState::Closed
        }) {
            let mut route = route;
            route.state = RouteState::Closed;
            store.upsert_route(route);
        }
    }
    Ok(())
}

fn event_priority(value: i32) -> u8 {
    match EventPriority::try_from(value).unwrap_or(EventPriority::Unspecified) {
        EventPriority::P0 => 1,
        EventPriority::P1 => 2,
        EventPriority::P2 => 3,
        EventPriority::P3 | EventPriority::Unspecified => 4,
    }
}

fn identity(value: Option<ProtoIdentity>) -> Result<NodeIdentity, Status> {
    let value = value.ok_or_else(|| Status::invalid_argument("identity is required"))?;
    let kind = match ProtoNodeKind::try_from(value.kind).ok() {
        Some(ProtoNodeKind::Session) => NodeKind::Session,
        Some(ProtoNodeKind::Stream) => NodeKind::Stream,
        Some(ProtoNodeKind::Avai) => NodeKind::Avai,
        Some(ProtoNodeKind::GmvCenterAgent) => NodeKind::GmvCenterAgent,
        _ => return Err(Status::invalid_argument("node kind is required")),
    };
    Ok(NodeIdentity::new(value.node_id, value.instance_id, kind))
}

fn health(value: i32) -> HealthState {
    match NodeHealth::try_from(value).unwrap_or(NodeHealth::Unspecified) {
        NodeHealth::Starting => HealthState::Starting,
        NodeHealth::Ready => HealthState::Ready,
        NodeHealth::Degraded => HealthState::Degraded,
        NodeHealth::Draining => HealthState::Draining,
        NodeHealth::Offline | NodeHealth::Unspecified => HealthState::Offline,
    }
}

fn host_metrics(value: Option<HostMetrics>) -> HostMetricsRecord {
    value.map_or_else(HostMetricsRecord::default, |value| HostMetricsRecord {
        cpu_usage_percent: value.cpu_usage_percent,
        load_average_1m: value.load_average_1m,
        load_average_5m: value.load_average_5m,
        load_average_15m: value.load_average_15m,
        memory_total_bytes: value.memory_total_bytes,
        memory_used_bytes: value.memory_used_bytes,
        swap_total_bytes: value.swap_total_bytes,
        swap_used_bytes: value.swap_used_bytes,
        disk_read_bytes_per_sec: value.disk_read_bytes_per_sec,
        disk_write_bytes_per_sec: value.disk_write_bytes_per_sec,
        network_receive_bytes_per_sec: value.network_receive_bytes_per_sec,
        network_transmit_bytes_per_sec: value.network_transmit_bytes_per_sec,
        process_resident_memory_bytes: value.process_resident_memory_bytes,
        process_threads: value.process_threads,
    })
}

fn status(error: GuardError) -> Status {
    match error {
        GuardError::Conflict(message) => Status::already_exists(message),
        GuardError::StaleInstance(message) => Status::failed_precondition(message),
        GuardError::NotFound(message) => Status::not_found(message),
        other => Status::invalid_argument(other.to_string()),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gmv_protocol::guard::v1::{CenterConnectionState, CommandStatus};

    #[test]
    fn avai_terminal_snapshot_recovers_without_a_lease_and_rejects_late_running() {
        use gmv_protocol::{
            avai::v1::AiTaskState, common::v1::ResourceRef, guard::v1::ResourceReport,
        };
        let store = InMemoryGuardStore::default();
        let routes = RouteService::new(store.clone());
        let identity = NodeIdentity::new("avai-1", "current", NodeKind::Avai);
        RegistryService::new(store.clone())
            .register(RegisterRequest {
                identity: identity.clone(),
                capabilities: vec![],
                endpoints: vec![],
                host_metrics: Default::default(),
                zone: None,
                now_ms: 1,
                takeover: false,
                config: Default::default(),
            })
            .unwrap();
        let snapshot = NodeResourceSnapshot {
            full: true,
            resources: vec![ResourceReport {
                resource: Some(ResourceRef {
                    resource_id: "ai-task".into(),
                    resource_type: "ai_task".into(),
                }),
                state: ResourceState::Failed as i32,
                labels: HashMap::from([
                    ("route_id".into(), "route".into()),
                    ("task_state".into(), "failed".into()),
                    ("capability".into(), "tensor.test".into()),
                ]),
            }],
        };
        apply_snapshot(&store, &routes, identity.clone(), 1, 1, snapshot.clone()).unwrap();
        apply_snapshot(&store, &routes, identity.clone(), 1, 2, snapshot).unwrap();
        assert!(!store.observe_ai(&identity, "route", "ai-task", AiTaskState::Running, ""));
        let stale = NodeIdentity::new("avai-1", "old", NodeKind::Avai);
        assert!(!store.observe_ai(&stale, "route", "ai-task", AiTaskState::Succeeded, ""));
        assert_eq!(
            store.ai_observation("route"),
            Some((AiTaskState::Failed, "tensor.test".into()))
        );
        assert_eq!(store.get_route("route").unwrap().state, RouteState::Closed);
        assert!(store.leases().is_empty());
    }

    fn owner() -> ControlStreamOwner {
        ControlStreamOwner {
            identity: NodeIdentity::new(
                "gmv-center-agent-1",
                "instance-1",
                NodeKind::GmvCenterAgent,
            ),
            generation: 1,
        }
    }

    #[tokio::test]
    async fn gmv_center_agent_query_is_correlated_and_decoded() {
        let hub = NodeControlHub::default();
        let (sender, mut receiver) = mpsc::channel(2);
        hub.attach(&owner(), sender);
        let query_hub = hub.clone();
        let query = base::tokio::spawn(async move {
            query_hub
                .query_gmv_center_agent_status(
                    "gmv-center-agent-1",
                    "instance-1",
                    "installation-1",
                    "host-1",
                    Duration::from_secs(1),
                )
                .await
        });

        let outbound = receiver.recv().await.unwrap().unwrap();
        let guard_to_node_message::Payload::Command(command) = outbound.payload.unwrap() else {
            panic!("expected gmv_center_agent status command");
        };
        let request = GmvCenterAgentStatusQuery::decode(command.payload.as_slice()).unwrap();
        assert_eq!(request.installation_id, "installation-1");
        assert_eq!(request.host_id, "host-1");
        hub.resolve(
            "gmv-center-agent-2",
            CommandResult {
                command_id: command.command_id.clone(),
                status: CommandStatus::Succeeded as i32,
                ..CommandResult::default()
            },
        );
        base::tokio::task::yield_now().await;
        assert!(!query.is_finished());
        hub.resolve(
            "gmv-center-agent-1",
            CommandResult {
                command_id: command.command_id,
                status: CommandStatus::Succeeded as i32,
                payload: GmvCenterAgentStatusSnapshot {
                    installation_id: "installation-1".to_string(),
                    host_id: "host-1".to_string(),
                    gmv_center_agent_instance_id: "instance-1".to_string(),
                    center_connection: CenterConnectionState::Connected as i32,
                    ..GmvCenterAgentStatusSnapshot::default()
                }
                .encode_to_vec(),
                ..CommandResult::default()
            },
        );

        let snapshot = query.await.unwrap().unwrap();
        assert_eq!(snapshot.installation_id, "installation-1");
        assert_eq!(
            snapshot.center_connection,
            CenterConnectionState::Connected as i32
        );
        assert!(hub.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn cancelled_agent_request_no_longer_blocks_drain() {
        let hub = NodeControlHub::default();
        let (sender, mut receiver) = mpsc::channel(1);
        hub.attach(&owner(), sender);
        let query_hub = hub.clone();
        let query = base::tokio::spawn(async move {
            query_hub
                .query_gmv_center_agent_status(
                    "gmv-center-agent-1",
                    "instance-1",
                    "installation-1",
                    "host-1",
                    Duration::from_secs(30),
                )
                .await
        });
        receiver.recv().await.unwrap().unwrap();
        assert!(!hub.idle());
        query.abort();
        assert!(query.await.unwrap_err().is_cancelled());
        assert!(hub.idle());
    }

    #[tokio::test]
    async fn gmv_center_agent_query_timeout_removes_pending_waiter() {
        let hub = NodeControlHub::default();
        let (sender, mut receiver) = mpsc::channel(1);
        hub.attach(&owner(), sender);
        let query_hub = hub.clone();
        let query = base::tokio::spawn(async move {
            query_hub
                .query_gmv_center_agent_status(
                    "gmv-center-agent-1",
                    "instance-1",
                    "installation-1",
                    "host-1",
                    Duration::from_millis(10),
                )
                .await
        });
        receiver.recv().await.unwrap().unwrap();
        assert!(query.await.unwrap().unwrap_err().contains("timed out"));
        assert!(hub.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn gmv_center_agent_query_rejects_a_snapshot_with_a_mismatched_identity() {
        for (installation, host, instance, reason) in [
            (
                "installation-2",
                "host-1",
                "instance-1",
                "installation mismatch",
            ),
            ("installation-1", "host-2", "instance-1", "host mismatch"),
            (
                "installation-1",
                "host-1",
                "instance-2",
                "instance mismatch",
            ),
        ] {
            let hub = NodeControlHub::default();
            let (sender, mut receiver) = mpsc::channel(1);
            hub.attach(&owner(), sender);
            let query_hub = hub.clone();
            let query = base::tokio::spawn(async move {
                query_hub
                    .query_gmv_center_agent_status(
                        "gmv-center-agent-1",
                        "instance-1",
                        "installation-1",
                        "host-1",
                        Duration::from_secs(1),
                    )
                    .await
            });
            let outbound = receiver.recv().await.unwrap().unwrap();
            let guard_to_node_message::Payload::Command(command) = outbound.payload.unwrap() else {
                panic!("expected gmv_center_agent status command");
            };
            hub.resolve(
                "gmv-center-agent-1",
                CommandResult {
                    command_id: command.command_id,
                    status: CommandStatus::Succeeded as i32,
                    payload: GmvCenterAgentStatusSnapshot {
                        installation_id: installation.to_string(),
                        host_id: host.to_string(),
                        gmv_center_agent_instance_id: instance.to_string(),
                        ..GmvCenterAgentStatusSnapshot::default()
                    }
                    .encode_to_vec(),
                    ..CommandResult::default()
                },
            );

            assert!(query.await.unwrap().unwrap_err().contains(reason));
            assert!(hub.pending.lock().is_empty());
        }
    }
}
