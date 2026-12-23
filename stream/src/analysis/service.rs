use std::{
    collections::{BTreeMap, HashMap},
    net::{SocketAddr, TcpListener},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    time::Duration,
};

use base::net::{local_stream::ManagedLocalStream, transport::MessageTransport};
use base::{
    exception::{GlobalError, GlobalResult},
    serde::Deserialize,
    tokio::{
        self,
        sync::{Notify, Semaphore, broadcast},
    },
    tokio_util::sync::CancellationToken,
    utils::rt::GlobalRuntime,
};
use base_rpc::{ClientAuthMode, RpcServerConfig, TlsFileConfig};
use futures_core::Stream;
use gmv_nodec::frame_transport::{LocalConfig, MAX_VIDEO_MESSAGE};
use gmv_protocol::{
    common::v1::{Endpoint, EndpointMode, ErrorDetail, NodeIdentity},
    stream::v1::{
        AuthorizeFramesRequest, DecodedVideoSample, FrameDemand, FrameEnd, FrameSubscription,
        FrameSubscriptionKey, LiveStreamRef, LocalFrameMessage, OpenLocalFrames, VideoCodec,
        VideoGapReason, VideoInputMode, VideoPixelFormat, VideoPlane, VideoSample,
        frame_consumer_server::{FrameConsumer, FrameConsumerServer},
        local_frame_message, video_sample,
    },
};
use gmv_video_decode::VideoDecoder;
use parking_lot::Mutex;
use prost::Message as _;
use sha2::{Digest, Sha256};
use tonic::{Request, Response, Status};

use super::{MAX_ENCODED, MediaFeed, QUEUE_SAMPLES, SOURCES, now_ms};
use crate::state::register::Register;

const MAX_PAYLOAD: usize = 8 * 1024 * 1024;
const MAX_LEASE_MS: i64 = 60_000;
const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_DECODE_SOURCES: usize = 4;
const MAX_DIMENSION: u32 = 1920;
const MAX_FPS: u32 = 60;
const MAX_BYTES_PER_SECOND: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_BYTES_PER_SECOND: u64 = 512 * 1024 * 1024;
const READ_IDLE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct Config {
    listen: SocketAddr,
    advertised: String,
    certificate: PathBuf,
    private_key: PathBuf,
    client_ca: PathBuf,
    guard_certificate_sha256: String,
    avai_certificates_sha256: BTreeMap<String, String>,
    #[serde(default)]
    local: Option<LocalConfig>,
}

impl Config {
    pub(crate) fn start(
        &self,
        stream: NodeIdentity,
        runtime: &GlobalRuntime,
    ) -> GlobalResult<Endpoint> {
        self.prepare(stream, runtime).map_err(|message| {
            GlobalError::new_sys_error(message, |message| base::log::error!("{message}"))
        })
    }

    fn prepare(
        &self,
        stream: NodeIdentity,
        runtime: &GlobalRuntime,
    ) -> Result<Endpoint, &'static str> {
        let origin = url::Url::parse(&self.advertised).map_err(|_| "invalid analysis endpoint")?;
        if origin.scheme() != "https"
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err("analysis endpoint must be an HTTPS origin");
        }
        let host = origin
            .host_str()
            .ok_or("analysis endpoint must have a host")?;
        let port = origin
            .port_or_known_default()
            .ok_or("analysis endpoint must have a port")?;
        let guard = self.guard_certificate_sha256.to_ascii_lowercase();
        let avai = self
            .avai_certificates_sha256
            .iter()
            .map(|(node, value)| (node.clone(), value.to_ascii_lowercase()))
            .collect::<BTreeMap<_, _>>();
        if avai.is_empty()
            || std::iter::once(&guard)
                .chain(avai.values())
                .any(|json| json.len() != 64 || !json.bytes().all(|byte| byte.is_ascii_hexdigit()))
            || avai.values().any(|value| value == &guard)
            || avai
                .values()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != avai.len()
        {
            return Err("analysis peer configuration requires distinct certificate fingerprints");
        }
        let tls = base_rpc::load_server_tls_from_files(&TlsFileConfig {
            certificate_path: Some(self.certificate.clone()),
            private_key_path: Some(self.private_key.clone()),
            ca_certificate_path: Some(self.client_ca.clone()),
            client_auth: ClientAuthMode::Required,
            ..TlsFileConfig::default()
        })
        .map_err(|_| "cannot load Stream analysis TLS configuration")?;
        let mut server = base_rpc::build_server(&RpcServerConfig {
            tls: Some(tls),
            ..RpcServerConfig::default()
        })
        .map_err(|_| "cannot configure Stream analysis transport")?;
        let listener =
            TcpListener::bind(self.listen).map_err(|_| "cannot bind Stream analysis transport")?;
        let incoming = base_rpc::tcp_incoming_from_std(listener)
            .map_err(|_| "cannot start Stream analysis transport")?;
        if SOURCES.set(Mutex::default()).is_err() {
            return Err("Stream analysis source registry is already initialized");
        }
        let rpc = Arc::new(Consumer {
            stream,
            guard,
            avai,
            subscriptions: Mutex::default(),
            decoders: Mutex::default(),
            decoder_slots: Arc::new(Semaphore::new(MAX_DECODE_SOURCES)),
            generation: AtomicU64::new(1),
            runtime: runtime.clone(),
            local_enabled: self.local.is_some(),
        });
        if let Some(local) = self.local.clone() {
            let service = rpc.clone();
            runtime
                .spawn("stream-local-frame-server", async move {
                    if let Err(error) = service.serve_local(local).await {
                        base::log::error!("Stream local frame service failed: {error}");
                        GlobalRuntime::request_shutdown_with_error();
                    }
                })
                .map_err(|_| "cannot register Stream local frame service")?;
        }
        let cancel = runtime.cancel.clone();
        runtime
            .spawn("stream-frame-consumer-rpc", async move {
                if server
                    .add_service(
                        FrameConsumerServer::from_arc(rpc)
                            .max_encoding_message_size(MAX_VIDEO_MESSAGE),
                    )
                    .serve_with_incoming_shutdown(incoming, async move { cancel.cancelled().await })
                    .await
                    .is_err()
                {
                    base::log::error!("Stream frame consumer service terminated");
                    GlobalRuntime::request_shutdown_with_error();
                }
            })
            .map_err(|_| "cannot register Stream frame consumer service")?;
        Ok(Endpoint {
            name: "frame-consumer".into(),
            scheme: "grpcs".into(),
            host: host.to_string(),
            port: u32::from(port),
            mode: EndpointMode::Single as i32,
            ..Endpoint::default()
        })
    }
}

struct Consumer {
    stream: NodeIdentity,
    guard: String,
    avai: BTreeMap<String, String>,
    subscriptions: Mutex<HashMap<String, Arc<Subscription>>>,
    decoders: Mutex<HashMap<super::Key, Weak<DecodedFeed>>>,
    decoder_slots: Arc<Semaphore>,
    generation: AtomicU64,
    runtime: GlobalRuntime,
    local_enabled: bool,
}

struct Subscription {
    key: FrameSubscriptionKey,
    input: LiveStreamRef,
    expires: AtomicI64,
    dropped: AtomicU64,
    watching: AtomicBool,
    watch_done: Notify,
    ready: AtomicBool,
    closed: CancellationToken,
    local_ticket: Mutex<Option<([u8; 16], i64)>>,
}

impl Subscription {
    fn new(
        key: FrameSubscriptionKey,
        input: LiveStreamRef,
        expires: i64,
        cancel: &CancellationToken,
    ) -> Self {
        Self {
            key,
            input,
            expires: AtomicI64::new(expires),
            dropped: AtomicU64::new(0),
            watching: AtomicBool::new(false),
            watch_done: Notify::new(),
            ready: AtomicBool::new(false),
            closed: cancel.child_token(),
            local_ticket: Mutex::new(None),
        }
    }

    async fn close(&self) -> Result<FrameSubscription, Status> {
        self.closed.cancel();
        let stopped = async {
            loop {
                let done = self.watch_done.notified();
                if !self.watching.load(Ordering::Acquire) {
                    break;
                }
                done.await;
            }
        };
        tokio::time::timeout(Duration::from_secs(2), stopped)
            .await
            .map_err(|_| Status::deadline_exceeded("frame_consumer_close_unconfirmed"))?;
        Ok(self.report())
    }

    fn report(&self) -> FrameSubscription {
        let expires = self.expires.load(Ordering::Acquire);
        FrameSubscription {
            key: Some(self.key.clone()),
            input: Some(self.input.clone()),
            expires_at_epoch_ms: expires,
            dropped_samples: self.dropped.load(Ordering::Relaxed),
            closed: self.closed.is_cancelled() || expires <= now_ms(),
            local_ticket: Vec::new(),
            revoked: self.closed.is_cancelled(),
        }
    }
}

struct DecodedFeed {
    samples: broadcast::Sender<VideoSample>,
    cancel: CancellationToken,
}

impl Drop for DecodedFeed {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct Watch {
    subscription: Arc<Subscription>,
    receive: broadcast::Receiver<VideoSample>,
    _decoded: Option<Arc<DecodedFeed>>,
    cancel: CancellationToken,
    pending_gap: VideoGapReason,
    budget_updated: tokio::time::Instant,
    byte_credit: f64,
    frame_credit: f64,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.subscription.watching.store(false, Ordering::Release);
        self.subscription.watch_done.notify_waiters();
    }
}

fn certificate<T>(request: &Request<T>) -> Option<String> {
    let certs = request.peer_certs()?;
    Some(format!("{:x}", Sha256::digest(certs.first()?.as_ref())))
}

impl Consumer {
    fn authorized<T>(&self, request: &Request<T>, expected: &str) -> bool {
        certificate(request).is_some_and(|fingerprint| fingerprint == expected)
    }

    fn subscription(
        &self,
        request: &Request<FrameSubscriptionKey>,
        guard_allowed: bool,
        require_generation: bool,
    ) -> Result<Arc<Subscription>, Status> {
        let key = request.get_ref();
        let identity = key
            .avai
            .as_ref()
            .ok_or_else(|| Status::permission_denied("avai_identity_required"))?;
        let avai = self
            .avai
            .get(&identity.node_id)
            .is_some_and(|fingerprint| self.authorized(request, fingerprint));
        if !avai && !(guard_allowed && self.authorized(request, &self.guard)) {
            return Err(Status::permission_denied(
                "frame_consumer_identity_rejected",
            ));
        }
        let entry = self
            .subscriptions
            .lock()
            .get(&key.task_id)
            .cloned()
            .ok_or_else(|| Status::not_found("frame_subscription_not_found"))?;
        if entry.key.avai.as_ref() != Some(identity)
            || entry.key.task_generation != key.task_generation
            || (require_generation || key.subscription_generation != 0)
                && key.subscription_generation != entry.key.subscription_generation
        {
            return Err(Status::permission_denied("stale_frame_subscription"));
        }
        Ok(entry)
    }

    fn grant_identity<'a>(
        &self,
        grant: &'a AuthorizeFramesRequest,
    ) -> Result<(&'a LiveStreamRef, &'a NodeIdentity), Status> {
        let input = grant
            .input
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing_live_input"))?;
        let avai = grant
            .avai
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("missing_avai_identity"))?;
        if input.version != 1
            || input.stream.as_ref() != Some(&self.stream)
            || input
                .session
                .as_ref()
                .is_none_or(|node| node.node_id.is_empty() || node.instance_id.is_empty())
            || input.source_id.is_empty()
            || input.stream_id.is_empty()
            || input.input_subscription_id.is_empty()
            || input.route_id.is_empty()
            || input.lease_id.is_empty()
            || input.input_generation == 0
            || avai.instance_id.is_empty()
            || !self.avai.contains_key(&avai.node_id)
            || grant.task_generation == 0
            || input.task_generation != grant.task_generation
            || grant.task_id.is_empty()
            || grant.task_id.len() > 128
        {
            return Err(Status::failed_precondition(
                "invalid_video_route_or_instance",
            ));
        }
        Ok((input, avai))
    }

    fn feed(&self, input: &LiveStreamRef) -> Result<Arc<MediaFeed>, Status> {
        let observation = Register::stream_runtime_observation(&input.stream_id)
            .filter(|observation| {
                !observation.closing && observation.lifecycle_generation == input.input_generation
            })
            .ok_or_else(|| Status::failed_precondition("stale_input_generation"))?;
        SOURCES
            .get()
            .and_then(|sources| {
                sources
                    .lock()
                    .get(&(input.stream_id.clone(), observation.lifecycle_generation))
                    .and_then(Weak::upgrade)
            })
            .ok_or_else(|| Status::unavailable("video_input_not_ready"))
    }

    fn decoded(
        &self,
        source: &MediaFeed,
        input: &LiveStreamRef,
    ) -> Result<(broadcast::Receiver<VideoSample>, Arc<DecodedFeed>), Status> {
        let key = (input.stream_id.clone(), input.input_generation);
        let mut decoders = self.decoders.lock();
        decoders.retain(|_, feed| feed.strong_count() > 0);
        if let Some(feed) = decoders.get(&key).and_then(Weak::upgrade) {
            return Ok((feed.samples.subscribe(), feed));
        }
        let permit = self
            .decoder_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("video_decoder_capacity"))?;
        let (sender, receiver) = broadcast::channel(QUEUE_SAMPLES);
        let feed = Arc::new(DecodedFeed {
            samples: sender.clone(),
            cancel: self.runtime.cancel.child_token(),
        });
        let cancel = feed.cancel.clone();
        let mut input = source.encoded.subscribe();
        let sequence = source.decoded_sequence.clone();
        let handle = self.runtime.rt_handle.clone();
        self.runtime
            .spawn_blocking("stream-analysis-decoder", move || {
                let _permit = permit;
                let mut decoder = None;
                let mut gap = VideoGapReason::Unspecified;
                let mut revision = 0;
                while let Some(received) = handle.block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        received = input.recv() => Some(received),
                    }
                }) {
                    let sample = match received {
                        Ok(sample) if sample.expires_at_epoch_ms > now_ms() => sample,
                        Err(broadcast::error::RecvError::Closed) => break,
                        _ => {
                            gap = VideoGapReason::ConsumerLag;
                            decoder = None;
                            continue;
                        }
                    };
                    let (Some(video_sample::Format::Encoded(encoded)), Some(pts), Some(time_base)) =
                        (&sample.format, sample.pts, &sample.time_base)
                    else {
                        continue;
                    };
                    if sample.gap_reason != 0 || revision != encoded.parameter_revision {
                        decoder = None;
                        gap = VideoGapReason::DecoderReset;
                    }
                    let parameters = if decoder.is_none() {
                        if !encoded.random_access || encoded.parameter_sets.is_empty() {
                            continue;
                        }
                        let Ok(codec) = VideoCodec::try_from(encoded.codec) else {
                            continue;
                        };
                        let result = VideoDecoder::new(
                            codec,
                            (time_base.numerator, time_base.denominator),
                            MAX_DIMENSION,
                            MAX_DIMENSION,
                        );
                        let Ok(new_decoder) = result else { break };
                        decoder = Some(new_decoder);
                        revision = encoded.parameter_revision;
                        encoded.parameter_sets.as_ref()
                    } else {
                        &[]
                    };
                    let frames = decoder.as_mut().expect("decoder initialized").decode(
                        &sample.payload,
                        parameters,
                        pts,
                        encoded.dts,
                    );
                    let Ok(frames) = frames else {
                        decoder = None;
                        gap = VideoGapReason::DecoderReset;
                        continue;
                    };
                    for frame in frames {
                        let mut output = sample.clone();
                        output.sequence = sequence.fetch_add(1, Ordering::Relaxed) + 1;
                        output.pts = Some(frame.pts);
                        output.gap_reason =
                            std::mem::replace(&mut gap, VideoGapReason::Unspecified) as i32;
                        output.payload_length = frame.pixels.len() as u32;
                        output.payload = frame.pixels;
                        output.format = Some(video_sample::Format::Decoded(DecodedVideoSample {
                            width: frame.width,
                            height: frame.height,
                            pixel_format: VideoPixelFormat::Rgb24 as i32,
                            color_space: "rgb".into(),
                            color_range: "full".into(),
                            planes: vec![VideoPlane {
                                offset: 0,
                                stride: frame.width * 3,
                            }],
                        }));
                        if sender.send(output).is_err() {
                            return;
                        }
                    }
                }
            })
            .map_err(|_| Status::unavailable("video_decoder_runtime_unavailable"))?;
        decoders.insert(key, Arc::downgrade(&feed));
        Ok((receiver, feed))
    }
}

fn validate_demand(input: &LiveStreamRef) -> Result<&FrameDemand, Status> {
    let demand = input
        .demand
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("missing_frame_demand"))?;
    let mode = VideoInputMode::try_from(demand.mode)
        .map_err(|_| Status::invalid_argument("unsupported_video_mode"))?;
    match mode {
        VideoInputMode::EncodedAccessUnits => {
            if demand.pixel_format != 0
                || demand.accepted_codecs.is_empty()
                || demand.accepted_codecs.len() > 2
                || demand.accepted_codecs.iter().any(|codec| {
                    !matches!(
                        VideoCodec::try_from(*codec),
                        Ok(VideoCodec::H264 | VideoCodec::H265)
                    )
                })
            {
                return Err(Status::invalid_argument("unsupported_video_codec"));
            }
        }
        VideoInputMode::DecodedFrames => {
            if demand.pixel_format != VideoPixelFormat::Rgb24 as i32
                || !demand.accepted_codecs.is_empty()
            {
                return Err(Status::invalid_argument("unsupported_pixel_format"));
            }
        }
        VideoInputMode::Unspecified => {
            return Err(Status::invalid_argument("unsupported_video_mode"));
        }
    }
    if !(1..=MAX_DIMENSION).contains(&demand.max_width)
        || !(1..=MAX_DIMENSION).contains(&demand.max_height)
        || !(1..=MAX_FPS).contains(&demand.max_frames_per_second)
        || !(1..=MAX_PAYLOAD as u32).contains(&demand.max_payload_bytes)
        || !(1..=MAX_BYTES_PER_SECOND).contains(&demand.max_bytes_per_second)
    {
        return Err(Status::resource_exhausted("video_transport_budget"));
    }
    if mode == VideoInputMode::DecodedFrames {
        let frame_bytes = demand.max_width * demand.max_height * 3;
        if frame_bytes > demand.max_payload_bytes
            || u64::from(frame_bytes) * u64::from(demand.max_frames_per_second)
                > demand.max_bytes_per_second
        {
            return Err(Status::resource_exhausted("video_transport_budget"));
        }
    } else if demand.max_payload_bytes > MAX_ENCODED as u32 {
        return Err(Status::resource_exhausted("video_transport_budget"));
    }
    Ok(demand)
}

#[tonic::async_trait]
impl FrameConsumer for Consumer {
    type WatchFramesStream = Pin<Box<dyn Stream<Item = Result<VideoSample, Status>> + Send>>;

    async fn authorize_frames(
        &self,
        request: Request<AuthorizeFramesRequest>,
    ) -> Result<Response<FrameSubscription>, Status> {
        if !self.authorized(&request, &self.guard) {
            return Err(Status::permission_denied("frame_grant_authority_rejected"));
        }
        let grant = request.into_inner();
        let (input, avai) = self.grant_identity(&grant)?;
        let now = now_ms();
        if grant.expires_at_epoch_ms <= now || grant.expires_at_epoch_ms > now + MAX_LEASE_MS {
            return Err(Status::permission_denied("invalid_video_lease"));
        }
        let demand = validate_demand(input)?;
        let mut subscriptions = self.subscriptions.lock();
        if grant.expires_at_epoch_ms <= now_ms() {
            return Err(Status::permission_denied("invalid_video_lease"));
        }
        let existing = subscriptions.get(&grant.task_id);
        if let Some(entry) = existing {
            if &entry.input != input
                || entry.key.avai.as_ref() != Some(avai)
                || entry.key.task_generation != grant.task_generation
            {
                return Err(Status::already_exists("frame_grant_conflict"));
            }
            if entry.report().closed {
                return Err(Status::permission_denied("video_lease_expired_or_closed"));
            }
        }
        let source = self.feed(input)?;
        let profile = *source.profile.lock();
        if let Some((codec, width, height)) = profile {
            if !demand.accepted_codecs.is_empty()
                && !demand.accepted_codecs.contains(&(codec as i32))
            {
                return Err(Status::failed_precondition("unsupported_video_codec"));
            }
            if width > demand.max_width || height > demand.max_height {
                return Err(Status::failed_precondition("model_input_contract_mismatch"));
            }
        }
        if let Some(entry) = existing {
            entry
                .expires
                .fetch_max(grant.expires_at_epoch_ms, Ordering::AcqRel);
            return Ok(Response::new(entry.report()));
        }
        subscriptions.retain(|_, entry| entry.expires.load(Ordering::Acquire) > now - MAX_LEASE_MS);
        if subscriptions.len() >= MAX_SUBSCRIPTIONS * 4
            || subscriptions
                .values()
                .filter(|entry| !entry.report().closed)
                .count()
                >= MAX_SUBSCRIPTIONS
            || subscriptions
                .values()
                .filter(|entry| !entry.report().closed)
                .filter_map(|entry| entry.input.demand.as_ref())
                .map(|demand| demand.max_bytes_per_second)
                .sum::<u64>()
                + demand.max_bytes_per_second
                > MAX_TOTAL_BYTES_PER_SECOND
        {
            return Err(Status::resource_exhausted("video_transport_budget"));
        }
        let entry = Arc::new(Subscription::new(
            FrameSubscriptionKey {
                task_id: grant.task_id.clone(),
                task_generation: grant.task_generation,
                avai: Some(avai.clone()),
                subscription_generation: self.generation.fetch_add(1, Ordering::Relaxed),
                prefer_local: false,
            },
            input.clone(),
            grant.expires_at_epoch_ms,
            &self.runtime.cancel,
        ));
        let result = entry.report();
        subscriptions.insert(grant.task_id, entry);
        Ok(Response::new(result))
    }

    async fn subscribe_frames(
        &self,
        request: Request<FrameSubscriptionKey>,
    ) -> Result<Response<FrameSubscription>, Status> {
        let subscription = self.subscription(&request, false, false)?;
        if subscription.report().closed {
            return Err(Status::permission_denied("video_lease_expired_or_closed"));
        }
        self.feed(&subscription.input)?;
        let mut report = subscription.report();
        if request.get_ref().prefer_local {
            if !self.local_enabled {
                return Err(Status::failed_precondition(
                    "local_video_transport_unavailable",
                ));
            }
            let ticket = *uuid::Uuid::new_v4().as_bytes();
            *subscription.local_ticket.lock() = Some((ticket, now_ms() + 5_000));
            report.local_ticket = ticket.to_vec();
        }
        subscription.ready.store(true, Ordering::Release);
        Ok(Response::new(report))
    }

    async fn query_frames(
        &self,
        request: Request<FrameSubscriptionKey>,
    ) -> Result<Response<FrameSubscription>, Status> {
        Ok(Response::new(
            self.subscription(&request, true, false)?.report(),
        ))
    }

    async fn close_frames(
        &self,
        request: Request<FrameSubscriptionKey>,
    ) -> Result<Response<FrameSubscription>, Status> {
        let subscription = self.subscription(&request, true, true)?;
        subscription.close().await.map(Response::new)
    }

    async fn revoke_frame_authorization(
        &self,
        request: Request<AuthorizeFramesRequest>,
    ) -> Result<Response<FrameSubscription>, Status> {
        if !self.authorized(&request, &self.guard) {
            return Err(Status::permission_denied("frame_grant_authority_rejected"));
        }
        let grant = request.into_inner();
        let (input, avai) = self.grant_identity(&grant)?;
        if grant.expires_at_epoch_ms > now_ms() + MAX_LEASE_MS {
            return Err(Status::invalid_argument("invalid_video_lease"));
        }
        let subscription = {
            let mut entries = self.subscriptions.lock();
            if let Some(existing) = entries.get(&grant.task_id) {
                if &existing.input != input
                    || existing.key.avai.as_ref() != Some(avai)
                    || existing.key.task_generation != grant.task_generation
                {
                    return Err(Status::permission_denied("stale_frame_subscription"));
                }
                existing.closed.cancel();
                existing.clone()
            } else {
                let now = now_ms();
                if grant.expires_at_epoch_ms <= now {
                    return Ok(Response::new(FrameSubscription {
                        closed: true,
                        revoked: true,
                        ..Default::default()
                    }));
                }
                entries
                    .retain(|_, entry| entry.expires.load(Ordering::Acquire) > now - MAX_LEASE_MS);
                if entries.len() >= MAX_SUBSCRIPTIONS * 4 {
                    return Err(Status::resource_exhausted("video_transport_budget"));
                }
                let fence = Arc::new(Subscription::new(
                    FrameSubscriptionKey {
                        task_id: grant.task_id.clone(),
                        task_generation: grant.task_generation,
                        avai: Some(avai.clone()),
                        subscription_generation: self.generation.fetch_add(1, Ordering::Relaxed),
                        prefer_local: false,
                    },
                    input.clone(),
                    grant.expires_at_epoch_ms,
                    &self.runtime.cancel,
                ));
                fence.closed.cancel();
                entries.insert(grant.task_id, fence.clone());
                fence
            }
        };
        subscription.close().await.map(Response::new)
    }

    async fn watch_frames(
        &self,
        request: Request<FrameSubscriptionKey>,
    ) -> Result<Response<Self::WatchFramesStream>, Status> {
        let subscription = self.subscription(&request, false, true)?;
        if request.get_ref().prefer_local {
            return Err(Status::invalid_argument("local_video_requires_ipc"));
        }
        self.open_watch(subscription).map(Response::new)
    }
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<VideoSample, Status>> + Send>>;

impl Consumer {
    fn open_watch(&self, subscription: Arc<Subscription>) -> Result<FrameStream, Status> {
        if subscription.report().closed || !subscription.ready.load(Ordering::Acquire) {
            return Err(Status::permission_denied("video_subscription_not_active"));
        }
        let source = self.feed(&subscription.input)?;
        let demand = validate_demand(&subscription.input)?.clone();
        if subscription.watching.swap(true, Ordering::AcqRel) {
            return Err(Status::already_exists("video_connection_already_active"));
        }
        if subscription.closed.is_cancelled() {
            subscription.watching.store(false, Ordering::Release);
            subscription.watch_done.notify_waiters();
            return Err(Status::permission_denied("video_subscription_not_active"));
        }
        let mut watch = Watch {
            cancel: subscription.closed.clone(),
            subscription,
            receive: source.encoded.subscribe(),
            _decoded: None,
            pending_gap: VideoGapReason::Unspecified,
            budget_updated: tokio::time::Instant::now(),
            byte_credit: f64::from(demand.max_payload_bytes) * QUEUE_SAMPLES as f64,
            frame_credit: QUEUE_SAMPLES as f64,
        };
        if demand.mode == VideoInputMode::DecodedFrames as i32 {
            let (receive, decoded) = self.decoded(&source, &watch.subscription.input)?;
            watch.receive = receive;
            watch._decoded = Some(decoded);
        }
        let stream = futures_util::stream::try_unfold(
            (watch, demand),
            |(mut watch, demand)| async move {
                let idle = tokio::time::Instant::now() + READ_IDLE;
                loop {
                    let remaining = watch.subscription.expires.load(Ordering::Acquire) - now_ms();
                    if remaining <= 0 || watch.cancel.is_cancelled() {
                        return Err(Status::permission_denied("video_lease_expired_or_closed"));
                    }
                    if tokio::time::Instant::now() >= idle {
                        return Err(Status::deadline_exceeded("video_input_timeout"));
                    }
                    let timeout = idle
                        .min(tokio::time::Instant::now() + Duration::from_millis(remaining as u64));
                    let sample = tokio::select! {
                        biased;
                        _ = watch.cancel.cancelled() => return Ok(None),
                        received = tokio::time::timeout_at(timeout, watch.receive.recv()) => received,
                    };
                    let mut sample = match sample {
                        Ok(Ok(sample)) if sample.expires_at_epoch_ms > now_ms() => sample,
                        Ok(Err(broadcast::error::RecvError::Closed)) => {
                            return Err(Status::failed_precondition("stale_input_generation"));
                        }
                        Ok(Err(broadcast::error::RecvError::Lagged(count))) => {
                            watch
                                .subscription
                                .dropped
                                .fetch_add(count, Ordering::Relaxed);
                            watch.pending_gap = VideoGapReason::ConsumerLag;
                            continue;
                        }
                        Ok(Ok(_)) => {
                            watch.subscription.dropped.fetch_add(1, Ordering::Relaxed);
                            watch.pending_gap = VideoGapReason::ConsumerLag;
                            continue;
                        }
                        Err(_) => continue,
                    };
                    match sample.format.as_ref() {
                        Some(video_sample::Format::Encoded(format))
                            if !demand.accepted_codecs.contains(&format.codec) =>
                        {
                            return Err(Status::failed_precondition("unsupported_video_codec"));
                        }
                        Some(video_sample::Format::Decoded(format))
                            if format.width > demand.max_width
                                || format.height > demand.max_height =>
                        {
                            return Err(Status::failed_precondition(
                                "model_input_contract_mismatch",
                            ));
                        }
                        _ => {}
                    }
                    let elapsed = watch.budget_updated.elapsed().as_secs_f64();
                    watch.budget_updated = tokio::time::Instant::now();
                    // Allow a burst no larger than the queue while enforcing the agreed sustained rate.
                    watch.frame_credit = (watch.frame_credit
                        + elapsed * f64::from(demand.max_frames_per_second))
                    .min(QUEUE_SAMPLES as f64);
                    watch.byte_credit = (watch.byte_credit
                        + elapsed * demand.max_bytes_per_second as f64)
                        .min(f64::from(demand.max_payload_bytes) * QUEUE_SAMPLES as f64);
                    let parameter_bytes = match sample.format.as_ref() {
                        Some(video_sample::Format::Encoded(format)) => {
                            format.parameter_sets.len() as u64
                        }
                        _ => 0,
                    };
                    let sample_bytes = (u64::from(sample.payload_length) + parameter_bytes) as f64;
                    if sample.payload_length > demand.max_payload_bytes {
                        return Err(Status::resource_exhausted("video_transport_budget"));
                    }
                    if sample_bytes > watch.byte_credit || watch.frame_credit < 1.0 {
                        watch.subscription.dropped.fetch_add(1, Ordering::Relaxed);
                        watch.pending_gap = VideoGapReason::ConsumerLag;
                        continue;
                    }
                    watch.frame_credit -= 1.0;
                    watch.byte_credit -= sample_bytes;
                    sample.subscription_generation = watch.subscription.key.subscription_generation;
                    if watch.pending_gap != VideoGapReason::Unspecified {
                        sample.gap_reason =
                            std::mem::replace(&mut watch.pending_gap, VideoGapReason::Unspecified)
                                as i32;
                    }
                    return Ok(Some((sample, (watch, demand))));
                }
            },
        );
        Ok(Box::pin(stream))
    }
    async fn serve_local(
        self: Arc<Self>,
        local: LocalConfig,
    ) -> base::net::transport::TransportResult<()> {
        let listener = local.bind().await?;
        let slots = Arc::new(Semaphore::new(MAX_SUBSCRIPTIONS));
        loop {
            let permit = tokio::select! {
                _ = self.runtime.cancel.cancelled() => break,
                permit = slots.clone().acquire_owned() => permit.expect("local slots are owned by listener"),
            };
            let connection = tokio::select! {
                _ = self.runtime.cancel.cancelled() => break,
                result = listener.accept(&self.runtime, "stream-local-frame-peer") => result?,
            };
            let service = self.clone();
            if self
                .runtime
                .spawn("stream-local-frame-delivery", async move {
                    let _permit = permit;
                    let (peer, _) = connection;
                    service.deliver_local(&peer).await;
                    if let Err(error) = peer.close_and_wait().await {
                        base::log::warn!("Stream local frame close was unconfirmed: {error}");
                    }
                })
                .is_err()
            {
                break;
            }
        }
        listener.close_and_wait().await?;
        Ok(())
    }

    async fn deliver_local(&self, connection: &ManagedLocalStream) {
        use futures_util::StreamExt;
        let Ok(Ok(request)) =
            tokio::time::timeout(Duration::from_secs(3), connection.receive()).await
        else {
            return;
        };
        if request.payload.len() > 2048 {
            return;
        }
        let Ok(open) = OpenLocalFrames::decode(request.payload) else {
            return;
        };
        let Some(key) = open.key else { return };
        let Some(subscription) = self.subscriptions.lock().get(&key.task_id).cloned() else {
            return;
        };
        if key != subscription.key {
            return;
        }
        {
            let mut current = subscription.local_ticket.lock();
            if !current.as_ref().is_some_and(|(ticket, expiry)| {
                expiry > &now_ms() && ticket.as_slice() == open.ticket.as_slice()
            }) {
                return;
            }
            current.take();
        }
        let Ok(mut samples) = self.open_watch(subscription) else {
            return;
        };
        loop {
            let content = match samples.next().await {
                Some(Ok(sample)) => local_frame_message::Content::Sample(sample),
                Some(Err(status)) => local_frame_message::Content::End(FrameEnd {
                    error: Some(ErrorDetail {
                        code: status.message().into(),
                        ..Default::default()
                    }),
                }),
                None => local_frame_message::Content::End(FrameEnd { error: None }),
            };
            let terminal = matches!(content, local_frame_message::Content::End(_));
            let message = LocalFrameMessage {
                content: Some(content),
            }
            .encode_to_vec();
            let sent =
                tokio::time::timeout(Duration::from_secs(2), connection.send(message.into())).await;
            if terminal || !matches!(sent, Ok(Ok(()))) {
                break;
            }
        }
    }
}
