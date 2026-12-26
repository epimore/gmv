use base::{
    serde::{Deserialize, Serialize},
    tokio::{self, time::timeout},
    utils::rt::{GlobalRuntime, RuntimeType},
};
use gmv_nodec::frame_transport::{self, FrameTransport};
use gmv_protocol::{
    avai::v1::{
        ModelRef, QueryCapabilitiesRequest, QueryTaskResponse, VideoTaskCoordinationRequest,
    },
    session::onvif::v1::{
        LiveState, LiveSubscription, SourceSelection, StartLiveRequest, SubscriptionRequest,
        onvif_live_client::OnvifLiveClient,
    },
    session::v1::{DeviceStreamResponse, RenewAnalysisInputRequest},
    stream::v1::{
        AuthorizeFramesRequest, FrameDemand, FrameSubscriptionKey, LiveStreamRef,
        QueryStreamRequest, VideoCodec, VideoInputMode, VideoPixelFormat,
    },
};
use prost::Message as _;

use super::*;
use crate::api::v2::http::onvif::{CatalogConnection, live_analysis_request as onvif_request};

const FRAME_LEASE_MS: i64 = 30_000;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(7);
const SUBMISSION_RECONCILE_MS: i64 = 30_000;

#[derive(Clone)]
pub(crate) struct VideoDispatch {
    frames: FrameTransport,
    catalog: Option<CatalogConnection>,
}

impl std::fmt::Debug for VideoDispatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VideoDispatch")
            .finish_non_exhaustive()
    }
}

impl VideoDispatch {
    pub(crate) fn new(
        config: &frame_transport::Config,
        catalog: Option<CatalogConnection>,
    ) -> GuardResult<Self> {
        let frames = FrameTransport::from_config(config)
            .map_err(|message| GuardError::InvalidConfig(message.into()))?;
        Ok(Self { frames, catalog })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(crate) struct LiveAiRequest {
    pub source: LiveSource,
    pub mode: InputMode,
    pub model_id: String,
    pub model_version: String,
    pub model_revision: String,
    #[serde(default)]
    pub avai_node_id: String,
    pub duration_ms: u32,
    #[serde(default)]
    pub max_windows: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    crate = "base::serde",
    tag = "protocol",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum LiveSource {
    Onvif {
        session_node_id: String,
        device_id: String,
        channel_id: String,
        profile_id: String,
        catalog_revision: i64,
    },
    Gb28181 {
        session_node_id: String,
        device_id: String,
        channel_id: String,
        #[serde(default)]
        profile: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
pub(crate) enum InputMode {
    EncodedAccessUnits,
    DecodedFrames,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(crate) struct LiveAiIntent {
    pub task_id: String,
    capability: String,
    request: LiveAiRequest,
    deadline: i64,
    submission_check_until_ms: i64,
    held: Option<HeldInput>,
    grant: Vec<u8>,
    key: Vec<u8>,
    #[serde(rename = "release")]
    phase: LivePhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
enum LivePhase {
    Acquiring,
    InputHeld,
    Authorizing,
    Authorized,
    Submitting,
    Active,
    #[serde(rename = "source_release_unconfirmed")]
    Releasing,
    SourcesReleased,
    #[serde(rename = "released")]
    Done,
}

impl LivePhase {
    fn may_have_task(self) -> bool {
        matches!(
            self,
            Self::Submitting | Self::Active | Self::Releasing | Self::SourcesReleased
        )
    }
}

impl LiveAiIntent {
    pub(super) fn stream_id(&self) -> Option<&str> {
        self.held.as_ref().map(|held| held.stream_id.as_str())
    }

    pub(super) fn release(&self) -> &'static str {
        match self.phase {
            LivePhase::Done | LivePhase::SourcesReleased => "released",
            LivePhase::Releasing => "source_release_unconfirmed",
            _ => "held",
        }
    }

    pub(super) fn view(&self) -> base::serde_json::Value {
        let mut view = base::serde_json::json!(self.request);
        if let Some(held) = &self.held {
            view["stream_node_id"] = base::serde_json::json!(held.stream_node);
        }
        view
    }

    pub(crate) fn closed(&self) -> bool {
        self.phase == LivePhase::Done
    }

    fn grant(&self) -> Option<AuthorizeFramesRequest> {
        AuthorizeFramesRequest::decode(self.grant.as_slice())
            .ok()
            .filter(|grant| {
                grant.task_id == self.task_id
                    && grant.task_generation > 0
                    && grant.avai.as_ref().is_some_and(|owner| {
                        !owner.instance_id.is_empty() && !owner.node_id.is_empty()
                    })
                    && grant.input.is_some()
            })
    }

    fn confirmed_key(&self, grant: &AuthorizeFramesRequest) -> Option<FrameSubscriptionKey> {
        FrameSubscriptionKey::decode(self.key.as_slice())
            .ok()
            .filter(|key| {
                key.task_id == self.task_id
                    && key.task_generation == grant.task_generation
                    && key.avai == grant.avai
                    && key.subscription_generation != 0
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct HeldInput {
    stream_id: String,
    stream_node: String,
    stream_instance: String,
    session_node: String,
    session_instance: String,
    route_id: String,
    lease_id: String,
    subscription_id: String,
    source_id: String,
    expires: i64,
    onvif: bool,
}

impl HeldInput {
    fn owner(&self, task_id: &str) -> SubscriptionRequest {
        SubscriptionRequest {
            subscription_id: self.subscription_id.clone(),
            consumer_id: task_id.into(),
        }
    }
}

fn onvif_hold_id(task_id: &str) -> String {
    let hash = crate::integration::hmac::body_sha256(task_id.as_bytes());
    format!(
        "{}-{}-{}-{}-{}",
        &hash[0..8],
        &hash[8..12],
        &hash[12..16],
        &hash[16..20],
        &hash[20..32]
    )
}

impl BusinessControl {
    pub(crate) async fn video_models(&self) -> Vec<base::serde_json::Value> {
        use gmv_protocol::avai::v1::VideoInputContract;
        let mut models = Vec::new();
        for node in self.store.nodes().into_iter().filter(|node| {
            node.identity.kind == NodeKind::Avai
                && node.connection == ConnectionState::Connected
                && node.scheduling == SchedulingState::Enabled
        }) {
            let result = timeout(CLIENT_TIMEOUT, async {
                let mut rpc = AvaiControlClient::new(connect_rpc(&grpc_uri(&node)?, "avai").await?);
                let response = rpc
                    .query_capabilities(QueryCapabilitiesRequest::default())
                    .await
                    .map_err(video_error)?;
                Ok::<Vec<VideoInputContract>, GuardError>(response.into_inner().video_inputs)
            })
            .await;
            if let Ok(Ok(inputs)) = result {
                models.extend(inputs.into_iter().filter_map(|input| {
                    let model = input.active_model?;
                    Some(base::serde_json::json!({
                        "node_id": node.identity.node_id,
                        "capability": input.capability, "model_id": model.model_id,
                        "version": model.version, "revision": model.revision,
                        "modes": input.modes.into_iter().map(mode_name).collect::<Vec<_>>(),
                    }))
                }));
            }
        }
        models
    }

    pub(crate) async fn start_live_ai(
        &self,
        dispatch: &VideoDispatch,
        operation_id: &str,
        capability: &str,
        request: LiveAiRequest,
    ) -> GuardResult<AiTaskSummary> {
        let runtime = GlobalRuntime::get_runtime(&RuntimeType::CommonNetwork)
            .ok_or_else(|| GuardError::Conflict("video task runtime is unavailable".into()))?;
        if operation_id.is_empty()
            || operation_id.len() > 100
            || capability.is_empty()
            || request.model_id.is_empty()
            || request.model_version.is_empty()
            || request.model_revision.is_empty()
            || !(1_000..=3_600_000).contains(&request.duration_ms)
        {
            return Err(GuardError::InvalidConfig(
                "live analysis requires an exact model and a duration from 1s to 1h".into(),
            ));
        }
        let task_id = format!("ai-{operation_id}");
        let repository = self.live_ai_repository()?;
        if let Some(existing) = repository.get(&task_id).await? {
            if existing.request != request || existing.capability != capability {
                return Err(GuardError::Conflict(
                    "live analysis request identity has different parameters".into(),
                ));
            }
            return self.query_ai(&task_id).await.map(|detail| detail.summary);
        }
        let avai = if request.avai_node_id.is_empty() {
            self.select_node(NodeKind::Avai, capability)?
        } else {
            self.store
                .get_node(&request.avai_node_id)
                .filter(|node| {
                    node.identity.kind == NodeKind::Avai
                        && node.connection == ConnectionState::Connected
                        && node.scheduling == SchedulingState::Enabled
                })
                .ok_or_else(|| node_unavailable("avai", "start_live_ai", &request.avai_node_id))?
        };
        let mut avai_rpc = AvaiControlClient::new(connect_rpc(&grpc_uri(&avai)?, "avai").await?);
        let mode = match request.mode {
            InputMode::EncodedAccessUnits => VideoInputMode::EncodedAccessUnits,
            InputMode::DecodedFrames => VideoInputMode::DecodedFrames,
        };
        let reply = avai_rpc
            .query_capabilities(QueryCapabilitiesRequest::default())
            .await
            .map_err(video_error)?
            .into_inner();
        let contract = reply
            .video_inputs
            .into_iter()
            .find(|input| {
                input.capability == capability
                    && input.modes.contains(&(mode as i32))
                    && input.active_model.as_ref().is_some_and(|model| {
                        model.model_id == request.model_id
                            && model.version == request.model_version
                            && model.revision == request.model_revision
                    })
            })
            .ok_or_else(|| {
                GuardError::user_visible(
                    "model_input_contract_mismatch",
                    "AVAI did not advertise the requested temporal model and mode",
                    "该节点的活动模型不支持请求的视频输入",
                    false,
                    Default::default(),
                )
            })?;
        let model = contract.active_model.ok_or_else(|| {
            GuardError::Conflict("active temporal model identity is missing".into())
        })?;
        let width = contract.max_width.min(1920);
        let height = contract.max_height.min(1920);
        let fps = contract.frames_per_second;
        let encoded = mode == VideoInputMode::EncodedAccessUnits;
        let payload = if encoded {
            2 * 1024 * 1024
        } else {
            width * height * 3
        };
        let demand = FrameDemand {
            mode: mode as i32,
            accepted_codecs: if encoded {
                let codecs = contract
                    .encoded_codecs
                    .into_iter()
                    .filter(|codec| {
                        matches!(
                            VideoCodec::try_from(*codec),
                            Ok(VideoCodec::H264 | VideoCodec::H265)
                        )
                    })
                    .collect::<Vec<_>>();
                if codecs.is_empty() {
                    return Err(GuardError::user_visible(
                        "video_decoder_unavailable",
                        "AVAI has no verified decoder for encoded video",
                        "该节点没有可用的编码流解码器",
                        false,
                        Default::default(),
                    ));
                }
                codecs
            } else {
                Vec::new()
            },
            pixel_format: if encoded {
                0
            } else {
                VideoPixelFormat::Rgb24 as i32
            },
            max_width: width,
            max_height: height,
            max_payload_bytes: payload,
            max_frames_per_second: fps,
            max_bytes_per_second: if encoded {
                16 * 1024 * 1024
            } else {
                u64::from(payload) * u64::from(fps)
            },
        };
        let deadline = now_ms() + 30_000;
        let mut intent = LiveAiIntent {
            task_id: task_id.clone(),
            request,
            capability: capability.into(),
            deadline,
            submission_check_until_ms: 0,
            held: None,
            grant: Vec::new(),
            key: Vec::new(),
            phase: LivePhase::Acquiring,
        };
        if !repository.insert(&intent, now_ms()).await? {
            return Err(GuardError::Conflict(
                "live analysis request is already in progress".into(),
            ));
        }
        self.store
            .project_live_ai_request(&task_id, intent.request.clone());
        let (reply, wait) = tokio::sync::oneshot::channel();
        let dispatch = dispatch.clone();
        let control = self.clone();
        let owned_runtime = runtime.clone();
        let operation_id = operation_id.to_string();
        runtime
            .spawn("guard-live-ai-start", async move {
                let outcome = control
                    .open_live_ai(&dispatch, &operation_id, avai, model, demand, &mut intent)
                    .await;
                let monitor = control.spawn_live_ai_supervisor(&owned_runtime, dispatch, intent);
                if reply
                    .send(outcome.and_then(|summary| monitor.map(|()| summary)))
                    .is_err()
                {
                    base::log::debug!("live analysis admission reply was dropped");
                }
            })
            .map_err(|_| GuardError::Conflict("cannot start live analysis admission".into()))?;
        wait.await.map_err(|_| {
            GuardError::Conflict("live analysis admission result is unavailable".into())
        })?
    }

    async fn open_live_ai(
        &self,
        dispatch: &VideoDispatch,
        operation_id: &str,
        avai: NodeRecord,
        model: ModelRef,
        demand: FrameDemand,
        intent: &mut LiveAiIntent,
    ) -> GuardResult<AiTaskSummary> {
        let held = self
            .acquire_live_ai(dispatch, &intent.task_id, &intent.request.source)
            .await?;
        #[cfg(feature = "live-video-fault-tests")]
        live_video_checkpoint("input_acquired").await;
        intent.deadline = now_ms() + i64::from(intent.request.duration_ms);
        intent.held = Some(held.clone());
        intent.phase = LivePhase::InputHeld;
        self.live_ai_repository()?.save(intent, now_ms()).await?;
        #[cfg(feature = "live-video-fault-tests")]
        live_video_checkpoint("input_held").await;
        let capability = intent.capability.clone();
        self.setup_live_ai(
            dispatch,
            operation_id,
            &capability,
            &held,
            avai,
            model,
            demand,
            intent,
        )
        .await
    }

    fn live_ai_repository(&self) -> GuardResult<&crate::store::live_analysis::Repository> {
        self.store.live_analysis.as_ref().ok_or_else(|| {
            GuardError::Conflict("live analysis coordination storage is unavailable".into())
        })
    }

    pub(super) async fn recover_live_task_route(
        &self,
        task_id: &str,
    ) -> GuardResult<Option<RouteRecord>> {
        let Some(repository) = &self.store.live_analysis else {
            return Ok(None);
        };
        let Some(intent) = repository.get(task_id).await? else {
            return Ok(None);
        };
        let Some(expected) = AuthorizeFramesRequest::decode(intent.grant.as_slice())
            .ok()
            .and_then(|grant| grant.avai)
        else {
            return Ok(None);
        };
        let Some(owner) = self.store.get_node(&expected.node_id).filter(|node| {
            node.identity.kind == NodeKind::Avai && node.connection == ConnectionState::Connected
        }) else {
            return Ok(None);
        };
        let route_id = format!("route-{task_id}");
        let mut rpc = AvaiControlClient::new(connect_rpc(&grpc_uri(&owner)?, "avai").await?);
        let reply = rpc
            .query_task(QueryTaskRequest {
                task_id: task_id.into(),
            })
            .await
            .map_err(video_error)?
            .into_inner();
        let state = reply.state();
        let detached = matches!(
            state,
            AiTaskState::Succeeded
                | AiTaskState::Failed
                | AiTaskState::Cancelled
                | AiTaskState::Releasing
        );
        if reply.route_id != route_id
            || reply.task_id != task_id
            || state == AiTaskState::Unspecified
            || (owner.identity.instance_id != expected.instance_id && !detached)
        {
            return Ok(None);
        }
        let route = RouteRecord {
            route_id,
            resource_id: task_id.into(),
            node_id: owner.identity.node_id.clone(),
            instance_id: owner.identity.instance_id.clone(),
            desired_generation: 1,
            observed_generation: 0,
            observed_sequence: 0,
            state: match state {
                AiTaskState::Running => RouteState::Running,
                AiTaskState::Pending => RouteState::Allocated,
                AiTaskState::Cancelling | AiTaskState::Releasing => RouteState::Reconciling,
                _ => RouteState::Closed,
            },
        };
        self.store.upsert_route(route.clone());
        self.store.observe_ai(
            &owner.identity,
            &route.route_id,
            task_id,
            state,
            &intent.capability,
        );
        self.store.project_live_ai_request(task_id, intent.request);
        Ok(Some(route))
    }

    pub(crate) async fn recover_live_ai(
        &self,
        runtime: &GlobalRuntime,
        dispatch: &VideoDispatch,
    ) -> GuardResult<()> {
        for intent in self.live_ai_repository()?.unresolved().await? {
            self.store
                .project_live_ai_request(&intent.task_id, intent.request.clone());
            self.spawn_live_ai_supervisor(runtime, dispatch.clone(), intent)?;
        }
        Ok(())
    }

    fn spawn_live_ai_supervisor(
        &self,
        runtime: &GlobalRuntime,
        dispatch: VideoDispatch,
        intent: LiveAiIntent,
    ) -> GuardResult<()> {
        let control = self.clone();
        let cancel = runtime.cancel.clone();
        runtime
            .spawn("guard-live-ai-hold", async move {
                control.maintain_live_ai(dispatch, intent, cancel).await;
            })
            .map_err(|_| {
                GuardError::Conflict("cannot start live analysis lease supervisor".into())
            })?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn setup_live_ai(
        &self,
        dispatch: &VideoDispatch,
        operation_id: &str,
        capability: &str,
        held: &HeldInput,
        avai: NodeRecord,
        model: ModelRef,
        demand: FrameDemand,
        intent: &mut LiveAiIntent,
    ) -> GuardResult<AiTaskSummary> {
        let task_id = intent.task_id.clone();
        let deadline = intent.deadline;
        let stream = self
            .store
            .get_node(&held.stream_node)
            .filter(|node| {
                node.identity.kind == NodeKind::Stream
                    && node.identity.instance_id == held.stream_instance
                    && node.connection == ConnectionState::Connected
            })
            .ok_or_else(|| GuardError::Conflict("live media Stream instance changed".into()))?;
        let mut query = StreamControlClient::new(connect_rpc(&grpc_uri(&stream)?, "stream").await?);
        let observed = query
            .query_stream(QueryStreamRequest {
                stream_id: held.stream_id.clone(),
            })
            .await
            .map_err(video_error)?
            .into_inner();
        if observed.stream_id != held.stream_id || observed.lifecycle_generation == 0 {
            return Err(GuardError::Conflict(
                "Stream did not confirm the input generation".into(),
            ));
        }
        if (observed.video_width > 0 && observed.video_width > demand.max_width)
            || (observed.video_height > 0 && observed.video_height > demand.max_height)
            || (observed.video_fps > 0.0
                && (observed.video_fps - f64::from(demand.max_frames_per_second)).abs() > 0.5)
        {
            return Err(GuardError::Conflict(
                "live source size or frame rate differs from the temporal model".into(),
            ));
        }
        let input = LiveStreamRef {
            version: 1,
            source_id: held.source_id.clone(),
            stream_id: held.stream_id.clone(),
            input_subscription_id: held.subscription_id.clone(),
            session: None,
            stream: Some(proto_identity(&stream.identity)),
            route_id: held.route_id.clone(),
            lease_id: held.lease_id.clone(),
            input_generation: observed.lifecycle_generation,
            demand: Some(demand),
            max_windows: intent.request.max_windows,
            task_generation: 1,
        };
        let mut input = input;
        input.session = self
            .store
            .get_node(&held.session_node)
            .filter(|node| {
                node.identity.kind == NodeKind::Session
                    && node.identity.instance_id == held.session_instance
            })
            .map(|node| proto_identity(&node.identity));
        if input.session.is_none() {
            return Err(GuardError::Conflict(
                "live media Session instance changed".into(),
            ));
        }
        let grant = AuthorizeFramesRequest {
            input: Some(input.clone()),
            avai: Some(proto_identity(&avai.identity)),
            task_id: task_id.clone(),
            task_generation: 1,
            expires_at_epoch_ms: deadline.min(held.expires).min(now_ms() + FRAME_LEASE_MS),
        };
        let mut frames = dispatch
            .frames
            .connect(&held.stream_node)
            .await
            .map_err(video_error)?;
        intent.grant = grant.encode_to_vec();
        intent.phase = LivePhase::Authorizing;
        self.live_ai_repository()?.save(intent, now_ms()).await?;
        #[cfg(feature = "live-video-fault-tests")]
        live_video_checkpoint("grant_persisted").await;
        let authorization = timeout(CLIENT_TIMEOUT, async {
            loop {
                match frames.authorize_frames(grant.clone()).await {
                    Err(status) if status.message() == "video_input_not_ready" => {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    result => return result.map(tonic::Response::into_inner),
                }
            }
        })
        .await
        .map_err(|_| video_error(tonic::Status::deadline_exceeded("video_input_timeout")))?
        .map_err(video_error)?;
        #[cfg(feature = "live-video-fault-tests")]
        live_video_checkpoint("stream_authorized").await;
        let key = authorization.key.ok_or_else(|| {
            GuardError::Conflict("Stream did not issue a consumer subscription".into())
        })?;
        intent.key = key.encode_to_vec();
        if intent.confirmed_key(&grant).is_none()
            || authorization.closed
            || authorization.input.as_ref() != grant.input.as_ref()
        {
            return Err(GuardError::Conflict(
                "Stream returned a different frame subscription".into(),
            ));
        }
        intent.phase = LivePhase::Authorized;
        self.live_ai_repository()?.save(intent, now_ms()).await?;
        #[cfg(feature = "live-video-fault-tests")]
        live_video_checkpoint("key_persisted").await;
        intent.phase = LivePhase::Submitting;
        intent.submission_check_until_ms = deadline.min(now_ms() + SUBMISSION_RECONCILE_MS);
        self.live_ai_repository()?.save(intent, now_ms()).await?;
        let model_id = model.model_id.clone();
        let outcome = self
            .start_ai_source(
                operation_id,
                capability,
                &model_id,
                AiTaskSourceInput::LiveVideo {
                    input: Box::new(input),
                    model,
                    avai: Box::new(avai),
                    deadline_epoch_ms: deadline,
                },
            )
            .await;
        if outcome.is_ok() {
            intent.phase = LivePhase::Active;
            self.live_ai_repository()?.save(intent, now_ms()).await?;
        }
        outcome
    }

    async fn acquire_live_ai(
        &self,
        dispatch: &VideoDispatch,
        task_id: &str,
        source: &LiveSource,
    ) -> GuardResult<HeldInput> {
        match source {
            LiveSource::Onvif {
                session_node_id,
                device_id,
                channel_id,
                profile_id,
                catalog_revision,
            } => {
                let catalog = dispatch
                    .catalog
                    .as_ref()
                    .ok_or_else(|| GuardError::InvalidConfig("ONVIF catalog is disabled".into()))?;
                if session_node_id.is_empty()
                    || device_id.is_empty()
                    || channel_id.is_empty()
                    || profile_id.is_empty()
                    || *catalog_revision <= 0
                {
                    return Err(GuardError::InvalidConfig(
                        "ONVIF analysis requires device, channel, profile and catalog revision"
                            .into(),
                    ));
                }
                let (channel, session_instance) = catalog
                    .connect_live_analysis(&self.store, session_node_id)
                    .await
                    .map_err(|_| {
                        GuardError::Conflict("cannot connect to the ONVIF input owner".into())
                    })?;
                let owner = SubscriptionRequest {
                    subscription_id: onvif_hold_id(task_id),
                    consumer_id: task_id.into(),
                };
                let request = onvif_request(
                    StartLiveRequest {
                        source: Some(SourceSelection {
                            device_id: device_id.clone(),
                            channel_id: channel_id.clone(),
                            profile_id: profile_id.clone(),
                            catalog_revision: *catalog_revision,
                        }),
                        subscription_id: owner.subscription_id.clone(),
                        consumer_id: owner.consumer_id.clone(),
                    },
                    &session_instance,
                )
                .map_err(|_| GuardError::Conflict("invalid ONVIF Session identity".into()))?;
                let mut rpc = OnvifLiveClient::new(channel);
                let mut reply = match rpc.start_live(request).await {
                    Ok(reply) => reply.into_inner(),
                    Err(_) => rpc
                        .query_live(onvif_request(owner.clone(), &session_instance).map_err(
                            |_| GuardError::Conflict("invalid ONVIF Session identity".into()),
                        )?)
                        .await
                        .map_err(video_error)?
                        .into_inner(),
                };
                let wait_until = tokio::time::Instant::now() + Duration::from_secs(12);
                while reply.state == LiveState::Starting as i32
                    && tokio::time::Instant::now() < wait_until
                {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let query = onvif_request(owner.clone(), &session_instance)?;
                    match rpc.renew_live(query).await {
                        Ok(latest) => reply = latest.into_inner(),
                        Err(_) => break,
                    }
                }
                let source_id =
                    format!("onvif:{session_node_id}/{device_id}/{channel_id}/{profile_id}");
                let held = HeldInput {
                    stream_id: reply.stream_id,
                    stream_node: reply.stream_node_id,
                    stream_instance: reply.stream_instance_id,
                    route_id: reply.route_id,
                    lease_id: reply.lease_id,
                    subscription_id: owner.subscription_id.clone(),
                    source_id,
                    session_node: session_node_id.clone(),
                    session_instance,
                    expires: reply.expires_at_epoch_ms,
                    onvif: true,
                };
                if reply.state != LiveState::Ready as i32 {
                    if let Err(error) = self.release_live_ai(dispatch, &held, task_id).await {
                        base::log::warn!(
                            "action=live_ai, stage=rollback_onvif, task_id={task_id}, reason={error}"
                        );
                    }
                    return Err(GuardError::Conflict(
                        "ONVIF input did not become ready".into(),
                    ));
                }
                Ok(held)
            }
            LiveSource::Gb28181 {
                session_node_id,
                device_id,
                channel_id,
                profile,
            } => {
                if device_id.is_empty() || channel_id.is_empty() {
                    return Err(GuardError::InvalidConfig(
                        "GB28181 analysis requires a device and channel".into(),
                    ));
                }
                let reply = self
                    .start_live_with_options(
                        task_id,
                        device_id,
                        channel_id,
                        DeviceStreamOptions {
                            session_node_id: session_node_id.clone(),
                            token: format!("video-{task_id}"),
                            stream_profile: profile.clone(),
                            analysis_input_expires_at_ms: now_ms() + 45_000,
                            ..DeviceStreamOptions::default()
                        },
                    )
                    .await?;
                let session = self.monitor_session_node(&reply.session_node_id)?;
                let hold = self
                    .gb_analysis_input(&session, &reply.stream_id, &reply.subscription_id, 0)
                    .await?;
                let source_id = format!(
                    "gb28181:{}/{device_id}/{channel_id}/{}",
                    reply.session_node_id, reply.effective_stream_profile
                );
                Ok(HeldInput {
                    stream_id: reply.stream_id,
                    stream_node: reply.node_id,
                    stream_instance: reply.instance_id,
                    session_node: reply.session_node_id,
                    session_instance: reply.session_instance_id,
                    route_id: reply.route_id,
                    lease_id: reply.lease_id,
                    subscription_id: reply.subscription_id,
                    source_id,
                    expires: hold.analysis_input_expires_at_ms,
                    onvif: false,
                })
            }
        }
    }

    async fn onvif_live_ai_rpc(
        &self,
        dispatch: &VideoDispatch,
        held: &HeldInput,
        owner: SubscriptionRequest,
        renew: bool,
    ) -> GuardResult<LiveSubscription> {
        let catalog = dispatch
            .catalog
            .as_ref()
            .ok_or_else(|| GuardError::InvalidConfig("ONVIF catalog is disabled".into()))?;
        let (channel, instance) = catalog
            .connect_live_analysis(&self.store, &held.session_node)
            .await
            .map_err(|_| GuardError::Conflict("ONVIF input owner is unavailable".into()))?;
        let mut rpc = OnvifLiveClient::new(channel);
        let request = onvif_request(owner, &instance)
            .map_err(|_| GuardError::Conflict("invalid ONVIF Session identity".into()))?;
        let response = if renew {
            rpc.renew_live(request).await
        } else {
            rpc.stop_live(request).await
        };
        response
            .map(|reply| reply.into_inner())
            .map_err(video_error)
    }

    async fn gb_analysis_input(
        &self,
        session: &NodeRecord,
        stream_id: &str,
        subscription_id: &str,
        expiry: i64,
    ) -> GuardResult<DeviceStreamResponse> {
        self.session_client(session)
            .await?
            .renew_analysis_input(RenewAnalysisInputRequest {
                expected_session: Some(proto_identity(&session.identity)),
                subscription_id: subscription_id.into(),
                stream_id: stream_id.into(),
                expires_at_epoch_ms: expiry,
            })
            .await
            .map(|reply| reply.into_inner())
            .map_err(|error| {
                if error.code() == tonic::Code::NotFound {
                    GuardError::NotFound("GB28181 analysis input hold".into())
                } else {
                    video_error(error)
                }
            })
    }

    async fn release_live_ai(
        &self,
        dispatch: &VideoDispatch,
        held: &HeldInput,
        task_id: &str,
    ) -> GuardResult<()> {
        if held.onvif {
            let response = self
                .onvif_live_ai_rpc(dispatch, held, held.owner(task_id), false)
                .await?;
            if response.state != LiveState::Stopped as i32 {
                return Err(GuardError::Conflict(
                    "ONVIF input release remains unconfirmed".into(),
                ));
            }
        } else {
            let session = self.monitor_session_node(&held.session_node)?;
            let route = self
                .store
                .get_route(&held.route_id)
                .filter(|route| route.resource_id == held.stream_id)
                .map(|route| route.route_id);
            let reply = self
                .release_stream_from(
                    &format!("release-{task_id}"),
                    &held.stream_id,
                    &held.subscription_id,
                    session,
                    route,
                )
                .await?;
            if reply.state == StreamSummaryState::Stopping {
                return Err(GuardError::Conflict(
                    "GB28181 input release is still in progress".into(),
                ));
            }
        }
        Ok(())
    }

    async fn maintain_live_ai(
        &self,
        dispatch: VideoDispatch,
        mut intent: LiveAiIntent,
        cancel: base::tokio_util::sync::CancellationToken,
    ) {
        let mut ticks = tokio::time::interval(Duration::from_secs(2));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut next_renew = 0;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = ticks.tick() => {}
            }
            let step = self.reconcile_live_ai(&dispatch, &mut intent, &mut next_renew);
            match tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                step = timeout(CLIENT_TIMEOUT, step) => step,
            } {
                Ok(Ok(())) if intent.closed() => return,
                Ok(Ok(())) => {}
                _ => base::log::debug!(
                    "live analysis reconciliation deferred: task_id={}",
                    intent.task_id
                ),
            }
        }
    }

    async fn save_live_phase(
        &self,
        intent: &mut LiveAiIntent,
        phase: LivePhase,
    ) -> GuardResult<()> {
        let mut updated = intent.clone();
        updated.phase = phase;
        self.live_ai_repository()?.save(&updated, now_ms()).await?;
        *intent = updated;
        self.store
            .observe_live_ai_release(&intent.task_id, intent.release());
        Ok(())
    }

    async fn reconcile_live_ai(
        &self,
        dispatch: &VideoDispatch,
        intent: &mut LiveAiIntent,
        next_renew: &mut i64,
    ) -> GuardResult<()> {
        let now = now_ms();
        let grant = intent.grant();
        let confirmed = grant.as_ref().and_then(|grant| intent.confirmed_key(grant));
        if intent.phase == LivePhase::Releasing {
            self.cleanup_live_ai(dispatch, intent).await?;
            let released = if confirmed.is_some() {
                LivePhase::SourcesReleased
            } else {
                LivePhase::Done
            };
            return self.save_live_phase(intent, released).await;
        }

        if !intent.phase.may_have_task() || confirmed.is_none() {
            return self.save_live_phase(intent, LivePhase::Releasing).await;
        }

        let grant = grant.expect("confirmed subscription has a grant");
        let key = confirmed.expect("confirmed subscription required");
        let observation = self.observe_live_owner(intent, &grant).await;
        let submission_unknown = intent.phase == LivePhase::Submitting
            && observation.is_err()
            && now >= intent.submission_check_until_ms;
        if (now >= intent.deadline || submission_unknown)
            && intent.phase != LivePhase::SourcesReleased
            && !matches!(observation, Ok(Some(AiTaskState::Cancelling)))
        {
            return self.save_live_phase(intent, LivePhase::Releasing).await;
        }
        let state = observation?;
        match state {
            Some(AiTaskState::Releasing) if intent.phase == LivePhase::SourcesReleased => {
                self.confirm_live_release(intent, &grant).await?;
                self.save_live_phase(intent, LivePhase::Done).await
            }
            None if intent.phase == LivePhase::SourcesReleased => {
                let lease_id = format!("lease-{}", intent.task_id);
                let route_id = format!("route-{}", intent.task_id);
                if let Some(lease) = self.store.get_lease(&lease_id) {
                    fail_ai_allocation(&self.store, &lease_id, &route_id, &lease.instance_id);
                }
                self.save_live_phase(intent, LivePhase::Done).await
            }
            Some(AiTaskState::Succeeded | AiTaskState::Failed | AiTaskState::Cancelled)
                if intent.phase == LivePhase::SourcesReleased =>
            {
                self.query_ai(&intent.task_id).await?;
                self.save_live_phase(intent, LivePhase::Done).await
            }
            _ if intent.phase == LivePhase::SourcesReleased => Ok(()),
            None
            | Some(
                AiTaskState::Releasing
                | AiTaskState::Succeeded
                | AiTaskState::Failed
                | AiTaskState::Cancelled,
            ) => self.save_live_phase(intent, LivePhase::Releasing).await,
            Some(AiTaskState::Cancelling) => Ok(()),
            Some(AiTaskState::Pending | AiTaskState::Running) => {
                if intent.phase != LivePhase::Active {
                    self.save_live_phase(intent, LivePhase::Active).await?;
                }
                if now >= *next_renew {
                    if self
                        .renew_live_sources(dispatch, intent, grant, key)
                        .await?
                    {
                        *next_renew = now_ms() + 12_000;
                    } else {
                        self.save_live_phase(intent, LivePhase::Releasing).await?;
                    }
                }
                Ok(())
            }
            Some(AiTaskState::Unspecified) => Err(GuardError::Conflict(
                "AVAI did not confirm the live task state".into(),
            )),
        }
    }

    async fn live_owner(
        &self,
        intent: &LiveAiIntent,
        grant: &AuthorizeFramesRequest,
    ) -> GuardResult<(
        AvaiControlClient<tonic::transport::Channel>,
        VideoTaskCoordinationRequest,
    )> {
        let expected = grant.avai.as_ref().expect("valid grant");
        let owner = self
            .store
            .get_node(&expected.node_id)
            .filter(|node| {
                node.identity.kind == NodeKind::Avai
                    && node.connection == ConnectionState::Connected
            })
            .ok_or_else(|| GuardError::Conflict("AVAI registration is pending".into()))?;
        let client = AvaiControlClient::new(connect_rpc(&grpc_uri(&owner)?, "avai").await?);
        Ok((
            client,
            VideoTaskCoordinationRequest {
                task_id: intent.task_id.clone(),
                route_id: format!("route-{}", intent.task_id),
                expected_avai: Some(proto_identity(&owner.identity)),
            },
        ))
    }

    async fn observe_live_owner(
        &self,
        intent: &LiveAiIntent,
        grant: &AuthorizeFramesRequest,
    ) -> GuardResult<Option<AiTaskState>> {
        let (mut rpc, identity) = self.live_owner(intent, grant).await?;
        let mut response = rpc
            .query_task(QueryTaskRequest {
                task_id: intent.task_id.clone(),
            })
            .await
            .map_err(video_error)?
            .into_inner();
        if response
            .error
            .as_ref()
            .is_some_and(|error| error.code == "task_not_found")
        {
            // Serialize absence with CreateTask in AVAI. An in-flight CreateTask may have won.
            match rpc.fence_video_task_submission(identity.clone()).await {
                Ok(reply) => response = reply.into_inner(),
                Err(status)
                    if status.code() == tonic::Code::NotFound
                        && status.message() == "video_task_submission_fenced" =>
                {
                    return Ok(None);
                }
                Err(status) => return Err(video_error(status)),
            }
        }
        Self::validate_live_observation(response, &identity, grant)
    }

    fn validate_live_observation(
        response: QueryTaskResponse,
        identity: &VideoTaskCoordinationRequest,
        grant: &AuthorizeFramesRequest,
    ) -> GuardResult<Option<AiTaskState>> {
        let state = response.state();
        if response.task_id != identity.task_id
            || response.route_id != identity.route_id
            || state == AiTaskState::Unspecified
            || (matches!(state, AiTaskState::Pending | AiTaskState::Running)
                && identity.expected_avai != grant.avai)
        {
            return Err(GuardError::Conflict(
                "AVAI task identity or state is awaiting reconciliation".into(),
            ));
        }
        Ok(Some(state))
    }

    async fn confirm_live_release(
        &self,
        intent: &LiveAiIntent,
        grant: &AuthorizeFramesRequest,
    ) -> GuardResult<()> {
        let (mut rpc, identity) = self.live_owner(intent, grant).await?;
        let reply = rpc
            .confirm_video_task_release(identity)
            .await
            .map_err(video_error)?
            .into_inner();
        if reply.state() != AiTaskState::Cancelled {
            return Err(GuardError::Conflict(
                "AVAI has not confirmed cancellation".into(),
            ));
        }
        // Read AVAI's committed terminal state to close the task route and lease.
        self.query_ai(&intent.task_id).await?;
        Ok(())
    }

    async fn renew_live_sources(
        &self,
        dispatch: &VideoDispatch,
        intent: &mut LiveAiIntent,
        mut grant: AuthorizeFramesRequest,
        key: FrameSubscriptionKey,
    ) -> GuardResult<bool> {
        let held = intent
            .held
            .as_ref()
            .expect("confirmed grant has an input hold");
        let registered = self
            .store
            .get_node(&held.stream_node)
            .filter(|node| node.connection == ConnectionState::Connected)
            .ok_or_else(|| GuardError::Conflict("Stream registration is pending".into()))?;
        if registered.identity.instance_id != held.stream_instance {
            return Ok(false);
        }
        let mut frames = dispatch
            .frames
            .connect(&held.stream_node)
            .await
            .map_err(video_error)?;
        let current = match frames.query_frames(key.clone()).await {
            Ok(value) => value.into_inner(),
            Err(status) if status.code() == tonic::Code::NotFound => return Ok(false),
            Err(status) => return Err(video_error(status)),
        };
        if current.closed || current.expires_at_epoch_ms <= now_ms() {
            let reason = if current.revoked {
                "revoked"
            } else {
                "expired"
            };
            base::log::debug!(
                "live analysis authorization ended: task_id={}, reason={reason}",
                intent.task_id
            );
            return Ok(false);
        }
        if current.key.as_ref() != Some(&key) || current.input != grant.input {
            return Err(GuardError::Conflict(
                "Stream returned a different frame subscription".into(),
            ));
        }
        let upstream = self
            .renew_live_input(dispatch, held, &intent.task_id, intent.deadline)
            .await?;
        grant.expires_at_epoch_ms = intent.deadline.min(upstream).min(now_ms() + FRAME_LEASE_MS);
        let renewed = match frames.authorize_frames(grant.clone()).await {
            Ok(value) => value.into_inner(),
            Err(status) if status.message() == "video_lease_expired_or_closed" => return Ok(false),
            Err(status) => return Err(video_error(status)),
        };
        if renewed.closed || renewed.key.as_ref() != Some(&key) || renewed.input != grant.input {
            return Err(GuardError::Conflict(
                "Stream did not confirm the renewed subscription".into(),
            ));
        }
        grant.expires_at_epoch_ms = renewed.expires_at_epoch_ms;
        intent.grant = grant.encode_to_vec();
        self.live_ai_repository()?.save(intent, now_ms()).await?;
        Ok(true)
    }

    async fn renew_live_input(
        &self,
        dispatch: &VideoDispatch,
        held: &HeldInput,
        task_id: &str,
        deadline: i64,
    ) -> GuardResult<i64> {
        if held.onvif {
            // RenewLive could rebuild the input until the Stream snapshot restores its route.
            if !self.store.get_route(&held.route_id).is_some_and(|route| {
                route.resource_id == held.stream_id
                    && route.node_id == held.stream_node
                    && route.instance_id == held.stream_instance
                    && matches!(route.state, RouteState::Allocated | RouteState::Running)
            }) {
                return Err(GuardError::Conflict(
                    "live analysis route is awaiting Stream reconciliation".into(),
                ));
            }
            let latest = self
                .onvif_live_ai_rpc(dispatch, held, held.owner(task_id), true)
                .await?;
            if latest.state != LiveState::Ready as i32
                || latest.stream_id != held.stream_id
                || latest.stream_instance_id != held.stream_instance
            {
                return Err(GuardError::Conflict("live analysis input changed".into()));
            }
            return Ok(latest.expires_at_epoch_ms);
        }
        let session = self.monitor_session_node(&held.session_node)?;
        if session.identity.instance_id != held.session_instance {
            return Err(GuardError::Conflict(
                "GB28181 analysis input instance changed".into(),
            ));
        }
        let hold = self
            .gb_analysis_input(
                &session,
                &held.stream_id,
                &held.subscription_id,
                deadline.min(now_ms() + 45_000),
            )
            .await?;
        Ok(hold.analysis_input_expires_at_ms)
    }

    async fn cleanup_live_ai(
        &self,
        dispatch: &VideoDispatch,
        intent: &LiveAiIntent,
    ) -> GuardResult<()> {
        let task_id = intent.task_id.as_str();
        if let Some(held) = &intent.held {
            if let Some(grant) = intent.grant() {
                let key = intent.confirmed_key(&grant);
                let close = async {
                    let mut frames = dispatch.frames.connect(&held.stream_node).await?;
                    let reply = match key {
                        Some(key) => frames.close_frames(key).await?,
                        None => frames.revoke_frame_authorization(grant).await?,
                    };
                    if !reply.into_inner().closed {
                        return Err(tonic::Status::failed_precondition(
                            "frame_consumer_close_unconfirmed",
                        ));
                    }
                    Ok::<_, tonic::Status>(())
                };
                if let Err(status) = close.await
                    && status.code() != tonic::Code::NotFound
                    && !self.store.get_node(&held.stream_node).is_some_and(|node| {
                        node.connection == ConnectionState::Connected
                            && node.identity.instance_id != held.stream_instance
                    })
                {
                    return Err(video_error(status));
                }
            }
            return self.release_live_ai(dispatch, held, task_id).await;
        }
        if let LiveSource::Onvif {
            session_node_id, ..
        } = &intent.request.source
        {
            let catalog = dispatch
                .catalog
                .as_ref()
                .ok_or_else(|| GuardError::InvalidConfig("ONVIF catalog is disabled".into()))?;
            let (channel, instance) = catalog
                .connect_live_analysis(&self.store, session_node_id)
                .await?;
            let mut rpc = OnvifLiveClient::new(channel);
            let owner = SubscriptionRequest {
                subscription_id: onvif_hold_id(task_id),
                consumer_id: task_id.into(),
            };
            match rpc.stop_live(onvif_request(owner, &instance)?).await {
                Ok(result) if result.get_ref().state == LiveState::Stopped as i32 => return Ok(()),
                Err(status)
                    if status.code() == tonic::Code::NotFound && now_ms() >= intent.deadline =>
                {
                    return Ok(());
                }
                _ => {}
            }
        }
        if let LiveSource::Gb28181 {
            session_node_id, ..
        } = &intent.request.source
        {
            let session = if session_node_id.is_empty() {
                self.select_node(
                    NodeKind::Session,
                    DeviceStreamKind::Live.session_capability(),
                )?
            } else {
                self.monitor_session_node(session_node_id)?
            };
            let token = format!("video-{task_id}");
            match self.gb_analysis_input(&session, "", &token, 0).await {
                Ok(hold) => {
                    let result = self
                        .release_stream_from(
                            &format!("release-{task_id}"),
                            &hold.stream_id,
                            &token,
                            session,
                            None,
                        )
                        .await?;
                    if result.state != StreamSummaryState::Stopping {
                        return Ok(());
                    }
                }
                Err(GuardError::NotFound(_)) if now_ms() >= intent.deadline => return Ok(()),
                _ => {}
            }
        }
        Err(GuardError::Conflict("source release is unconfirmed".into()))
    }
}

pub(super) fn mode_name(value: i32) -> &'static str {
    match VideoInputMode::try_from(value) {
        Ok(VideoInputMode::EncodedAccessUnits) => "encoded_access_units",
        Ok(VideoInputMode::DecodedFrames) => "decoded_frames",
        _ => "unknown",
    }
}

fn video_error(status: tonic::Status) -> GuardError {
    let code = match status.message() {
        "video_decoder_capacity" => "video_decoder_capacity",
        "video_transport_budget" => "video_transport_budget",
        "unsupported_video_codec" => "unsupported_video_codec",
        "unsupported_pixel_format" => "unsupported_pixel_format",
        "model_input_contract_mismatch" => "model_input_contract_mismatch",
        "stale_input_generation" => "stale_input_generation",
        "video_input_timeout" => "video_input_timeout",
        "video_input_not_ready" => "video_input_not_ready",
        "video_lease_expired_or_closed" | "invalid_video_lease" => "video_authorization_failed",
        _ => "video_transport_unavailable",
    };
    GuardError::user_visible(
        code,
        "live analysis RPC was rejected",
        "实时视频分析链路暂时不可用",
        matches!(status.code(), tonic::Code::Unavailable),
        Default::default(),
    )
}

#[cfg(feature = "live-video-fault-tests")]
async fn live_video_checkpoint(stage: &str) {
    if std::env::var("GMV_TEST_VIDEO_CHECKPOINT").as_deref() == Ok(stage) {
        base::log::warn!("live video fault checkpoint: {stage}");
        std::future::pending::<()>().await;
    }
}

#[test]
fn live_ai_recovery_distinguishes_phase_from_release_status() {
    use base::serde_json::{from_value, json, to_value};

    let mut row = json!({
        "task_id": "task", "capability": "video", "deadline": 100,
        "request": {
            "source": {"protocol": "gb28181", "session_node_id": "session", "device_id": "device", "channel_id": "channel"},
            "mode": "encoded_access_units", "model_id": "model", "model_version": "1",
            "model_revision": "r1", "duration_ms": 100
        },
        "submission_check_until_ms": 80, "held": null, "grant": [], "key": []
    });
    for (phase, release, may_have_task) in [
        ("input_held", "held", false),
        ("submitting", "held", true),
        ("active", "held", true),
        (
            "source_release_unconfirmed",
            "source_release_unconfirmed",
            true,
        ),
        ("sources_released", "released", true),
        ("released", "released", false),
    ] {
        row["release"] = json!(phase);
        let intent: LiveAiIntent = from_value(row.clone()).unwrap();
        assert_eq!(intent.release(), release);
        assert_eq!(intent.phase.may_have_task(), may_have_task);
        assert_eq!(to_value(intent).unwrap()["release"], phase);
    }
    row["release"] = json!("held");
    assert!(from_value::<LiveAiIntent>(row.clone()).is_err());
    row["release"] = json!("submitting");
    row.as_object_mut()
        .unwrap()
        .remove("submission_check_until_ms");
    assert!(from_value::<LiveAiIntent>(row).is_err());
}
