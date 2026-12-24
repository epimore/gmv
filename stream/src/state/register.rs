use crate::general::cfg;
use crate::general::cfg::{ServerConf, StreamConf};
use crate::general::util::Placeholder;
use crate::io::local::mp4::{LocalStoreMp4Context, Mp4OutputInnerEvent};
use crate::media::context::event::ContextEvent;
use crate::media::context::event::muxer::{MuxerEvent, MuxerKind};
use crate::media::context::format::MuxPacketReceiver;
use crate::media::context::format::muxer::MuxerEnum;
use crate::media::rtp::RtpPacket;
use crate::state::event::{ActiveEvent, Event, EventRes, InnerEvent, OutEvent};
use crate::state::layer::converter_layer::ConverterLayer;
use crate::state::layer::muxer_layer::MuxerLayer;
use crate::state::layer::output_layer::OutputLayer;
use crate::state::msg::StreamConfig;
use crate::state::{RTP_BUFFER_SIZE, event};
use base::bus;
use base::cache::c100k;
use base::cache::c100k::CacheEvent;
use base::dashmap::DashMap;
use base::dashmap::mapref::entry::Entry;
use base::dashmap::mapref::one::Ref;
use base::err::BaseErrorCode;
use base::exception::typed::common::MessageBusError;
use base::exception::{GlobalError, GlobalResult, GlobalResultExt};
use base::logger::episode::{EpisodeDecision, FailureEpisode};
use base::net::state::Protocol;
use base::once_cell::sync::OnceCell;
use base::tokio::select;
use base::tokio::sync::oneshot::Sender;
use base::tokio::sync::{broadcast, mpsc};
use base::utils::rt::GlobalRuntime;
use gmv_domain::enums::OptAction;
use gmv_domain::info::format::{CMaf, Flv};
use gmv_domain::info::media_info::{MediaConfig, OutputAudioCodec, TranscodeConfig};
use gmv_domain::info::media_info_ext::MediaExt;
use gmv_domain::info::obj::{
    BaseStreamInfo, InTimeoutEventRes, NetSource, OutputEventRes, OutputStreamInfo,
    RegisterStreamInfo, RtpInfo, StreamKey, StreamPlayInfo, StreamState, UnknownStreamEvent,
};
use gmv_domain::info::output::{
    DashFmp4Output, HlsFmp4Output, HlsPlaylistProfile, HttpFlvOutput, OutputEnum, OutputKind,
};
use gmv_protocol::common::v1::ErrorDetail;
use log::{debug, error, info, warn};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static REGISTER: OnceCell<Register> = OnceCell::new();

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn publish_muxer_event(
    message_bus: &bus::mpsc::TypedMessageBus,
    event: MuxerEvent,
) -> Result<(), MessageBusError> {
    message_bus.try_publish(ContextEvent::Muxer(event))
}

fn shared_pipeline_matches(converter: &ConverterLayer, media_config: &MediaConfig) -> bool {
    converter.codec_config.as_ref() == media_config.codec.as_ref()
        && converter.transcode == media_config.transcode
        && converter.filter_config == media_config.filter
}

fn live_output_contract(
    output_type: &str,
) -> GlobalResult<(&'static str, OutputKind, OutputEnum, &'static str)> {
    match output_type.trim().to_ascii_lowercase().as_str() {
        "flv" | "http_flv" => Ok((
            "flv",
            OutputKind::HttpFlv(HttpFlvOutput {
                fmt: Flv::default(),
            }),
            OutputEnum::HttpFlv,
            "flv",
        )),
        "fmp4" | "dash_fmp4" => Ok((
            "fmp4",
            OutputKind::DashFmp4(DashFmp4Output {
                fmt: CMaf::default(),
            }),
            OutputEnum::DashFmp4,
            "fmp4",
        )),
        "hls" | "hls_fmp4" => Ok((
            "hls",
            OutputKind::HlsFmp4(HlsFmp4Output {
                fmt: CMaf::default(),
                playlist_profile: HlsPlaylistProfile::Standard,
            }),
            OutputEnum::HlsFmp4,
            "m3u8",
        )),
        "ll_hls" => Ok((
            "ll_hls",
            OutputKind::HlsFmp4(HlsFmp4Output {
                fmt: CMaf::default(),
                playlist_profile: HlsPlaylistProfile::LowLatency,
            }),
            OutputEnum::HlsFmp4,
            "ll.m3u8",
        )),
        _ => Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidRequest.code(),
            "output_type must be flv, fmp4, hls, or ll_hls",
            |msg| error!("{msg}: output_type={output_type}"),
        )),
    }
}

fn viewer_output_enum(output: &OutputKind) -> Option<OutputEnum> {
    match output {
        OutputKind::HttpFlv(_) => Some(OutputEnum::HttpFlv),
        OutputKind::DashFmp4(_) => Some(OutputEnum::DashFmp4),
        OutputKind::HlsFmp4(_) => Some(OutputEnum::HlsFmp4),
        _ => None,
    }
}

fn live_output_type_from_kind(output: &OutputKind) -> Option<&'static str> {
    match output {
        OutputKind::HttpFlv(_) => Some("flv"),
        OutputKind::DashFmp4(_) => Some("fmp4"),
        OutputKind::HlsFmp4(output) => match output.playlist_profile {
            HlsPlaylistProfile::Standard => Some("hls"),
            HlsPlaylistProfile::LowLatency => Some("ll_hls"),
        },
        _ => None,
    }
}

fn close_output_layers(
    output: &mut OutputLayer,
    muxer: &mut MuxerLayer,
    output_enum: OutputEnum,
) -> bool {
    if !output.remove(output_enum) {
        return false;
    }
    muxer.close_by_muxer_type(MuxerEnum::from_output_enum(output_enum));
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamOnlineStatus {
    Offline,
    Online,
    Closing,
}

pub const DEFAULT_EXPIRES: Duration = Duration::from_secs(8);
const RTP_QUEUE_RECOVERY_PACKET_COUNT: usize = 64;
const RTP_INPUT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const UNKNOWN_STREAM_CONFIRM_MS: u64 = 2_000;
const UNKNOWN_STREAM_MIN_PACKETS: u64 = 3;
const UNKNOWN_STREAM_COOLDOWN_MS: u64 = 30_000;
const UNKNOWN_STREAM_EXPIRE_MS: u64 = 30_000;
//时间偏移：用于如mpd、playlist一次加载多个媒体片段，导致提前超时
pub const DEFAULT_OFFSET_SECOND: u8 = 4;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_PULL_INPUT_KEY: AtomicU32 = AtomicU32::new(u32::MAX);

#[inline]
fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}
type CrossbeamChannel = (
    crossbeam_channel::Sender<RtpPacket>,
    crossbeam_channel::Receiver<RtpPacket>,
);
pub struct RtpChannel {
    pull_timeline: Option<Arc<crate::media::rtp::PullTimeline>>,
    pub rtp_tx: crossbeam_channel::Sender<RtpPacket>,
    pub rtp_rx: crossbeam_channel::Receiver<RtpPacket>,
    pub in_has_timeout: AtomicU8, //输入流已超时n秒
    pub wait_sign_in: AtomicBool,
    pub rtp_type: AtomicU8,
    pub media_started: AtomicBool,
    pub stream_id: Arc<str>,
    pub last_packet_at_ms: AtomicU64,
    pub packet_count: AtomicU64,
    first_packet_at: Mutex<Option<Instant>>,
    accepting: AtomicBool,
    active_refreshes: AtomicUsize,
    pub miss_pkt: AtomicUsize,
    queue_ready_streak: AtomicUsize,
    queue_full_episode: Mutex<FailureEpisode>,
}
impl RtpChannel {
    fn new(
        stream_id: Arc<str>,
        pull_timeline: Option<Arc<crate::media::rtp::PullTimeline>>,
    ) -> RtpChannel {
        let (rtp_tx, rtp_rx) = crossbeam_channel::bounded(RTP_BUFFER_SIZE * 10);
        let now_ms = unix_time_ms();
        Self {
            pull_timeline,
            rtp_tx,
            rtp_rx,
            in_has_timeout: AtomicU8::new(0),
            wait_sign_in: AtomicBool::new(true),
            rtp_type: AtomicU8::new(u8::MAX),
            media_started: AtomicBool::new(false),
            stream_id,
            last_packet_at_ms: AtomicU64::new(now_ms),
            packet_count: AtomicU64::new(0),
            first_packet_at: Mutex::new(None),
            accepting: AtomicBool::new(true),
            active_refreshes: AtomicUsize::new(0),
            miss_pkt: AtomicUsize::new(0),
            queue_ready_streak: AtomicUsize::new(0),
            queue_full_episode: Mutex::new(FailureEpisode::default()),
        }
    }
    fn get_rtp_rx(&self) -> crossbeam_channel::Receiver<RtpPacket> {
        self.rtp_rx.clone()
    }
    fn first_packet_at(&self) -> Option<Instant> {
        *self.first_packet_at.lock()
    }
    fn refresh(
        &self,
        ssrc: u32,
        rtp_type: u8,
        origin_trans: (SocketAddr, Protocol),
    ) -> GlobalResult<crossbeam_channel::Sender<RtpPacket>> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream RTP input is closing",
                |msg| base::log::trace!("{msg}: ssrc={ssrc}"),
            ));
        }
        self.active_refreshes.fetch_add(1, Ordering::AcqRel);
        let _refresh_guard = RtpRefreshGuard(&self.active_refreshes);
        if !self.accepting.load(Ordering::Acquire) {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream RTP input is closing",
                |msg| base::log::trace!("{msg}: ssrc={ssrc}"),
            ));
        }
        self.rtp_type.store(rtp_type, Ordering::Relaxed);
        if self
            .wait_sign_in
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            let accepted_at = Instant::now();
            *self.first_packet_at.lock() = Some(accepted_at);
            let registration = Register::get().inner.event_tx.try_send((
                Event::Inner(InnerEvent::StreamRegister(
                    rtp_type,
                    self.stream_id.clone(),
                    origin_trans,
                )),
                None,
            ));
            if let Err(error) = registration {
                let (level, reason) = match &error {
                    mpsc::error::TrySendError::Full(_) => (log::Level::Warn, "queue_full"),
                    mpsc::error::TrySendError::Closed(_) => (log::Level::Error, "queue_closed"),
                };
                let global_error = GlobalError::from_external_error(error, |_| {
                    let stream_id = if (1..=128).contains(&self.stream_id.len())
                        && self
                            .stream_id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
                    {
                        self.stream_id.as_ref()
                    } else {
                        "<redacted>"
                    };
                    log::log!(
                        level,
                        "action=stream_registration, stage=event_delivery, outcome=failed, reason={reason}, stream_id={stream_id}, ssrc={ssrc}"
                    );
                });
                self.wait_sign_in.store(true, Ordering::Release);
                *self.first_packet_at.lock() = None;
                return Err(global_error);
            }
            let lifecycle_generation = Register::get()
                .inner
                .stream_metadata_map
                .get(&self.stream_id)
                .map_or(0, |meta| meta.lifecycle_generation);
            info!(
                "RTP first packet accepted: action=rtp_input, stage=first_packet, outcome=accepted, stream_id={}, ssrc={}, generation={}, rtp_type={}",
                self.stream_id, ssrc, lifecycle_generation, rtp_type
            );
        }
        self.in_has_timeout.store(0, Ordering::Relaxed);
        self.last_packet_at_ms
            .store(unix_time_ms(), Ordering::Release);
        self.packet_count.fetch_add(1, Ordering::AcqRel);

        if self.rtp_tx.is_full() {
            self.queue_ready_streak.store(0, Ordering::Relaxed);
            let dropped_total = self
                .miss_pkt
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            base::log::trace!(
                "rtp input channel full: ssrc={ssrc}, dropped_since_recovery={dropped_total}"
            );
            if dropped_total == 1 || dropped_total % 64 == 0 {
                self.record_queue_full(ssrc, dropped_total);
            }
        } else {
            let dropped_total = self.miss_pkt.load(Ordering::Relaxed);
            if dropped_total > 0 {
                let ready_streak = self
                    .queue_ready_streak
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                if ready_streak >= RTP_QUEUE_RECOVERY_PACKET_COUNT {
                    let dropped_total = self.miss_pkt.swap(0, Ordering::Relaxed);
                    self.queue_ready_streak.store(0, Ordering::Relaxed);
                    self.record_queue_recovered(ssrc, dropped_total);
                }
            }
        }
        Ok(self.rtp_tx.clone())
    }

    fn record_queue_full(&self, ssrc: u32, dropped_total: usize) {
        match self
            .queue_full_episode
            .lock()
            .record_failure(Instant::now())
        {
            EpisodeDecision::Started => warn!(
                "rtp input channel state changed: state=full, previous_state=ready, ssrc={ssrc}, outcome=dropping"
            ),
            EpisodeDecision::Summary {
                total,
                since_last_summary,
                suppressed,
                duration,
            } => warn!(
                "rtp input channel remains full: state=full, outcome=ongoing, ssrc={ssrc}, dropped_since_recovery={dropped_total}, sampled_failures={total}, samples_since_last_summary={since_last_summary}, suppressed_samples={suppressed}, duration_ms={}",
                duration.as_millis()
            ),
            EpisodeDecision::Suppressed => {}
            EpisodeDecision::Recovered { .. } | EpisodeDecision::Healthy => unreachable!(),
        }
    }

    fn record_queue_recovered(&self, ssrc: u32, dropped_total: usize) {
        if let EpisodeDecision::Recovered {
            total,
            suppressed,
            duration,
        } = self
            .queue_full_episode
            .lock()
            .record_success(Instant::now())
        {
            info!(
                "rtp input channel state changed: state=ready, previous_state=full, outcome=recovered, ssrc={ssrc}, dropped_total={dropped_total}, sampled_failures={total}, suppressed_samples={suppressed}, duration_ms={}",
                duration.as_millis()
            );
        }
    }
}

struct RtpRefreshGuard<'a>(&'a AtomicUsize);

impl Drop for RtpRefreshGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub enum RefreshRtp {
    Ready(crossbeam_channel::Sender<RtpPacket>),
    UnknownSsrc,
    Failed(GlobalError),
}

fn stream_config_ready(
    media_ext: Option<&MediaExt>,
    origin_trans: Option<(SocketAddr, Protocol)>,
) -> bool {
    media_ext.is_some() && origin_trans.is_some()
}

#[derive(Clone, Hash, Eq, PartialEq)]
pub enum TimeScheduleKey {
    RtpGateway(u32),
    OutSession(u64),
    HlsViewer(Arc<str>, Arc<str>),
    OutputFirstSubscriber(Arc<str>, OutputEnum, u64),
    UnknownStream(Arc<str>),
}
#[derive(Clone, Hash, Eq, PartialEq)]
pub struct OutSession {
    pub addr: SocketAddr,
    pub token: Arc<str>,
    pub output_enum: OutputEnum,
    pub stream_id: Arc<str>,
}
#[derive(Clone)]
pub struct UnknownStreamObservation {
    pub ssrc: u32,
    pub remote_addr: SocketAddr,
    pub protocol: String,
    pub first_seen_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub packet_count: u64,
    pub last_notify_at_ms: u64,
}

impl UnknownStreamObservation {
    fn observe(&mut self, now_ms: u64) -> bool {
        self.last_seen_at_ms = now_ms;
        self.packet_count = self.packet_count.saturating_add(1);
        let confirmed = self.packet_count >= UNKNOWN_STREAM_MIN_PACKETS
            && now_ms.saturating_sub(self.first_seen_at_ms) >= UNKNOWN_STREAM_CONFIRM_MS;
        let cooled_down = self.last_notify_at_ms == 0
            || now_ms.saturating_sub(self.last_notify_at_ms) >= UNKNOWN_STREAM_COOLDOWN_MS;
        if confirmed && cooled_down {
            self.last_notify_at_ms = now_ms;
            true
        } else {
            false
        }
    }

    fn idle_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_seen_at_ms)
    }
}
pub struct StreamMetadata {
    pub ssrc: u32,
    pub lifecycle_generation: u64,
    pub output_count: OutputCount,
    pub closing: AtomicBool,
    pub in_wait_timeout: u8,
    pub out_idle_timeout: u8,
    // 关闭muxer或流是否已回调:不以timeout立即关闭流，可能需要流保活，如用户暂停观看；
    // 0-未回调，1-回调请求中，
    // 2-保活(继续下一轮timeout事件)，3-关闭，
    // 4-首次请求异常或超时，5-隔2s第二次请求异常或超时，6-隔4s第三次请求异常或超时；若依旧异常或超时则关闭
    pub close_has_call: AtomicU8,
    pub origin_trans: Option<(SocketAddr, Protocol)>,
    pub register_ts: u64,
    pub mpsc_bus: bus::mpsc::TypedMessageBus,
    pub broadcast_bus: bus::broadcast::TypedMessageBus,
    pub converter: ConverterLayer,
    pub media_ext: Option<MediaExt>,
    actual_media_profile: Option<ActualMediaProfile>,
    audio_runtime: AudioRuntimeMetadata,
    output_media_metadata: HashMap<String, OutputMediaMetadata>,
    pub output: OutputLayer,
    pub session_hook_endpoint: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamRuntimeObservation {
    pub ssrc: u32,
    pub lifecycle_generation: u64,
    pub last_packet_at_ms: u64,
    pub packet_count: u64,
    pub input_idle_timeout_ms: u64,
    pub closing: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActualMediaProfile {
    pub video_codec: String,
    pub audio_codec: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AudioSourceRuntimeState {
    #[default]
    NotExpected,
    DeclaredUnobserved,
    DetectedUnready,
    Ready,
    Unavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutputAudioRuntimeMode {
    #[default]
    None,
    SilentPlaceholder,
    Real,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AudioRuntimeMetadata {
    pub source_state: AudioSourceRuntimeState,
    pub output_mode: OutputAudioRuntimeMode,
    pub recovery_eligible: bool,
    pub late_track_watch: bool,
    pub sample_rate: u32,
    pub channels: u32,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutputRuntimeState {
    #[default]
    Preparing,
    Ready,
    Failed,
    Closed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputMediaMetadata {
    pub state: OutputRuntimeState,
    pub video_codec: String,
    pub audio_codec: String,
    pub mime_codec: String,
    pub failure: Option<ErrorDetail>,
}

fn output_media_metadata_is_valid(metadata: &OutputMediaMetadata) -> bool {
    metadata.state != OutputRuntimeState::Ready || !metadata.mime_codec.trim().is_empty()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaEndpointBinding {
    pub endpoint_id: String,
    pub generation: u64,
    pub expected_ssrc: u32,
}

pub enum FinalizeStreamResult {
    Finalized(StreamRuntimeObservation),
    InputChanged(StreamRuntimeObservation),
}

fn validate_stream_identity(
    meta: &StreamMetadata,
    expected_ssrc: u32,
    expected_generation: u64,
    stream_id: &str,
) -> GlobalResult<()> {
    if meta.ssrc != expected_ssrc || meta.lifecycle_generation != expected_generation {
        return Err(GlobalError::new_biz_error(
            BaseErrorCode::InvalidState.code(),
            "stream identity does not match current runtime",
            |msg| {
                error!(
                    "{msg}: stream_id={stream_id}, expected_ssrc={expected_ssrc}, actual_ssrc={}, expected_generation={expected_generation}, actual_generation={}",
                    meta.ssrc, meta.lifecycle_generation
                )
            },
        ));
    }
    Ok(())
}
impl StreamMetadata {
    fn new(
        ssrc: u32,
        in_wait_timeout: u8,
        out_idle_timeout: u8,
        converter: ConverterLayer,
        output: OutputLayer,
    ) -> Self {
        StreamMetadata {
            ssrc,
            lifecycle_generation: next_id(),
            output_count: Default::default(),
            closing: AtomicBool::new(false),
            in_wait_timeout,
            out_idle_timeout,
            close_has_call: AtomicU8::new(0),
            register_ts: 0,
            origin_trans: None,
            mpsc_bus: bus::mpsc::TypedMessageBus::new(),
            broadcast_bus: bus::broadcast::TypedMessageBus::new(),
            converter,
            media_ext: None,
            actual_media_profile: None,
            audio_runtime: AudioRuntimeMetadata::default(),
            output_media_metadata: HashMap::new(),
            output,
            session_hook_endpoint: None,
        }
    }
    //云端录制在init_media时，初始化输出端
    fn build_from_output_kind(
        &self,
        output_kind: OutputKind,
        ssrc: u32,
        stream_id: Arc<str>,
        event_tx: mpsc::Sender<(Event, Option<Sender<EventRes>>)>,
    ) -> Option<ActiveEvent> {
        match output_kind {
            OutputKind::HttpFlv(_) => None,
            OutputKind::Rtmp(_) => {
                warn!("rtmp active output is not implemented: stream_id={stream_id}");
                None
            }
            OutputKind::DashFmp4(_) => None,
            OutputKind::HlsFmp4(_) => None,
            OutputKind::HlsTs(_) => None,
            OutputKind::Rtsp(_) => {
                warn!("rtsp active output is not implemented: stream_id={stream_id}");
                None
            }
            OutputKind::Gb28181Frame(_) => {
                warn!("gb28181 frame active output is not implemented: stream_id={stream_id}");
                None
            }
            OutputKind::Gb28181Ps(_) => {
                warn!("gb28181 ps active output is not implemented: stream_id={stream_id}");
                None
            }
            OutputKind::WebRtc(_) => {
                warn!("webrtc active output is not implemented: stream_id={stream_id}");
                None
            }
            OutputKind::LocalMp4(info) => {
                let file_name = info
                    .file_name
                    .filter(|value| !value.trim().is_empty())
                    .map(Arc::<str>::from)
                    .unwrap_or_else(|| stream_id.clone());
                let context = LocalStoreMp4Context {
                    path: info.path,
                    token: info.token,
                    ssrc,
                    stream_id: stream_id.clone(),
                    file_name,
                    session_hook_endpoint: self.session_hook_endpoint.clone(),
                    min_free_bytes: info.min_free_bytes,
                    pkt_rx: self.converter.muxer.get_rx(MuxerEnum::Mp4).unwrap(),
                    record_event_tx: event_tx,
                    inner_event_rx: self
                        .mpsc_bus
                        .sub_type_channel::<Mp4OutputInnerEvent>()
                        .unwrap(),
                    file_size: 0,
                    ts: 0,
                    state: 0,
                };
                Some(ActiveEvent::LocalStoreMp4(context))
            }
            OutputKind::LocalTs(_) => {
                warn!("local ts output is not implemented: stream_id={stream_id}");
                None
            }
            OutputKind::DashMp4(_) => None,
        }
    }
}
pub struct Register {
    pub inner: Arc<Inner>,
}
pub struct Inner {
    pub time_schedule: c100k::Cache<TimeScheduleKey>,
    //key:ssrc
    pub rtp_gateway_map: DashMap<u32, RtpChannel>,
    //key:stream_id
    pub stream_metadata_map: DashMap<Arc<str>, StreamMetadata>,
    pub media_endpoint_map: DashMap<Arc<str>, MediaEndpointBinding>,
    pub out_session_map: DashMap<u64, OutSession>,
    pub hls_viewer_deadline_map: DashMap<(Arc<str>, Arc<str>), Instant>,
    pub hls_lease_lock: Mutex<()>,
    pub unknown_stream_map: DashMap<Arc<str>, UnknownStreamObservation>,
    //key:(token,stream_id),value: key-OutputEnum,value-playCount
    pub user_token_map: DashMap<(Arc<str>, Arc<str>), DashMap<OutputEnum, u32>>,
    pub server_conf: ServerConf,
    pub stream_conf: StreamConf,
    pub event_tx: mpsc::Sender<(Event, Option<Sender<EventRes>>)>,
}
impl Register {
    fn get() -> &'static Register {
        REGISTER.get().expect("Register not initialized")
    }

    pub fn check_token(user_token_stream_id: &(Arc<str>, Arc<str>)) -> bool {
        Self::get()
            .inner
            .user_token_map
            .contains_key(user_token_stream_id)
    }

    fn first_subscriber_key(
        stream_id: Arc<str>,
        output_enum: OutputEnum,
        lifecycle_generation: u64,
    ) -> TimeScheduleKey {
        TimeScheduleKey::OutputFirstSubscriber(stream_id, output_enum, lifecycle_generation)
    }

    fn schedule_first_subscriber(
        inner: &Inner,
        stream_id: Arc<str>,
        output_enum: OutputEnum,
        lifecycle_generation: u64,
        out_idle_timeout: u8,
    ) {
        let timeout = out_idle_timeout.saturating_add(DEFAULT_OFFSET_SECOND);
        let _ = inner.time_schedule.insert(
            Self::first_subscriber_key(stream_id, output_enum, lifecycle_generation),
            Duration::from_secs(u64::from(timeout)),
        );
    }

    fn cancel_first_subscriber(
        inner: &Inner,
        stream_id: Arc<str>,
        output_enum: OutputEnum,
        lifecycle_generation: u64,
    ) {
        let _ = inner.time_schedule.delete(Self::first_subscriber_key(
            stream_id,
            output_enum,
            lifecycle_generation,
        ));
    }

    fn cleanup_stream_runtime(inner: &Inner, stream_id: &Arc<str>, lifecycle_generation: u64) {
        for output_enum in [
            OutputEnum::HttpFlv,
            OutputEnum::DashFmp4,
            OutputEnum::HlsFmp4,
        ] {
            Self::cancel_first_subscriber(
                inner,
                stream_id.clone(),
                output_enum,
                lifecycle_generation,
            );
        }
        let out_session_ids: Vec<u64> = inner
            .out_session_map
            .iter()
            .filter(|entry| entry.stream_id == *stream_id)
            .map(|entry| *entry.key())
            .collect();
        for expire_id in out_session_ids {
            inner.out_session_map.remove(&expire_id);
            let _ = inner
                .time_schedule
                .delete(TimeScheduleKey::OutSession(expire_id));
        }
        let hls_keys: Vec<(Arc<str>, Arc<str>)> = inner
            .hls_viewer_deadline_map
            .iter()
            .filter(|entry| entry.key().0 == *stream_id)
            .map(|entry| entry.key().clone())
            .collect();
        for (stream_id, token) in hls_keys {
            inner
                .hls_viewer_deadline_map
                .remove(&(stream_id.clone(), token.clone()));
            let _ = inner
                .time_schedule
                .delete(TimeScheduleKey::HlsViewer(stream_id, token));
        }
        inner
            .user_token_map
            .retain(|(_, token_stream_id), _| token_stream_id != stream_id);
        crate::io::media_endpoint::MediaEndpointManager::release_stream_detached(stream_id);
    }

    fn log_stream_terminal(
        inner: &Inner,
        stream_id: &Arc<str>,
        meta: &StreamMetadata,
        reason: &str,
    ) {
        let packet_count = inner
            .rtp_gateway_map
            .get(&meta.ssrc)
            .map_or(0, |channel| channel.packet_count.load(Ordering::Acquire));
        let duration_ms = if meta.register_ts == 0 {
            0
        } else {
            unix_time_ms().saturating_sub(meta.register_ts.saturating_mul(1_000))
        };
        info!(
            "stream media completed: action=media_lifecycle, stage=terminal, outcome=closed, reason={}, stream_id={}, ssrc={}, generation={}, packet_count={}, duration_ms={}",
            reason, stream_id, meta.ssrc, meta.lifecycle_generation, packet_count, duration_ms
        );
    }

    pub fn is_live_output_open(stream_id: &str, output_type: &str) -> bool {
        let Ok((_, _, output_enum, _)) = live_output_contract(output_type) else {
            return false;
        };
        Self::get()
            .inner
            .stream_metadata_map
            .get(stream_id)
            .is_some_and(|meta| {
                !meta.closing.load(Ordering::Acquire) && meta.output.contains(output_enum)
            })
    }

    pub fn stream_runtime_observation(stream_id: &str) -> Option<StreamRuntimeObservation> {
        let arc = Self::get().inner.clone();
        let meta = arc.stream_metadata_map.get(stream_id)?;
        let channel = arc.rtp_gateway_map.get(&meta.ssrc)?;
        if channel.stream_id.as_ref() != stream_id {
            return None;
        }
        Some(StreamRuntimeObservation {
            ssrc: meta.ssrc,
            lifecycle_generation: meta.lifecycle_generation,
            last_packet_at_ms: channel.last_packet_at_ms.load(Ordering::Acquire),
            packet_count: channel.packet_count.load(Ordering::Acquire),
            input_idle_timeout_ms: u64::from(meta.in_wait_timeout).saturating_mul(1_000),
            closing: meta.closing.load(Ordering::Acquire),
        })
    }

    pub fn unknown_stream_observation(ssrc: u32) -> Option<(u64, u64)> {
        let arc = Self::get().inner.clone();
        let mut last_packet_at_ms = 0_u64;
        let mut packet_count = 0_u64;
        let mut found = false;
        for entry in arc
            .unknown_stream_map
            .iter()
            .filter(|entry| entry.value().ssrc == ssrc)
        {
            found = true;
            last_packet_at_ms = last_packet_at_ms.max(entry.value().last_seen_at_ms);
            packet_count = packet_count.saturating_add(entry.value().packet_count);
        }
        found.then_some((last_packet_at_ms, packet_count))
    }

    pub fn configured_input_idle_timeout_ms() -> u64 {
        u64::from(Self::get().inner.stream_conf.in_wait_timeout).saturating_mul(1_000)
    }

    pub fn quiesce_stream_outputs(
        stream_id: &str,
        expected_ssrc: u32,
        expected_generation: u64,
    ) -> GlobalResult<StreamRuntimeObservation> {
        let arc = Self::get().inner.clone();
        let stream_id: Arc<str> = Arc::from(stream_id);
        let mut meta = arc.stream_metadata_map.get_mut(&stream_id).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "stream media is not initialized",
                |msg| error!("{msg}: stream_id={stream_id}"),
            )
        })?;
        validate_stream_identity(&meta, expected_ssrc, expected_generation, &stream_id)?;
        let channel = arc.rtp_gateway_map.get(&meta.ssrc).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream RTP input is missing",
                |msg| error!("{msg}: stream_id={stream_id}, ssrc={}", meta.ssrc),
            )
        })?;
        if channel.stream_id != stream_id {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream RTP input belongs to another stream",
                |msg| error!("{msg}: stream_id={stream_id}, ssrc={}", meta.ssrc),
            ));
        }
        let meta = &mut *meta;
        meta.closing.store(true, Ordering::Release);
        for output_enum in [
            OutputEnum::HttpFlv,
            OutputEnum::DashFmp4,
            OutputEnum::HlsFmp4,
            OutputEnum::LocalMp4,
        ] {
            if close_output_layers(&mut meta.output, &mut meta.converter.muxer, output_enum) {
                let muxer = MuxerEnum::from_output_enum(output_enum);
                Self::cancel_first_subscriber(
                    &arc,
                    stream_id.clone(),
                    output_enum,
                    meta.lifecycle_generation,
                );
                publish_muxer_event(&meta.mpsc_bus, MuxerEvent::Close(muxer))
                    .hand_log(|msg| error!("{msg}"))?;
            }
        }
        meta.output_count.clear_viewers();
        Self::cleanup_stream_runtime(&arc, &stream_id, meta.lifecycle_generation);
        Ok(StreamRuntimeObservation {
            ssrc: meta.ssrc,
            lifecycle_generation: meta.lifecycle_generation,
            last_packet_at_ms: channel.last_packet_at_ms.load(Ordering::Acquire),
            packet_count: channel.packet_count.load(Ordering::Acquire),
            input_idle_timeout_ms: u64::from(meta.in_wait_timeout).saturating_mul(1_000),
            closing: true,
        })
    }

    pub fn finalize_stream_by_id(
        stream_id: &str,
        expected_ssrc: u32,
        expected_generation: u64,
        expected_packet_count: u64,
    ) -> GlobalResult<FinalizeStreamResult> {
        let arc = Self::get().inner.clone();
        let stream_id: Arc<str> = Arc::from(stream_id);
        let meta = arc.stream_metadata_map.get(&stream_id).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "stream media is not initialized",
                |msg| error!("{msg}: stream_id={stream_id}"),
            )
        })?;
        validate_stream_identity(&meta, expected_ssrc, expected_generation, &stream_id)?;
        if !meta.closing.load(Ordering::Acquire) {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream outputs were not quiesced",
                |msg| error!("{msg}: stream_id={stream_id}"),
            ));
        }
        let in_wait_timeout = meta.in_wait_timeout;
        let channel = arc.rtp_gateway_map.get(&meta.ssrc).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream RTP input disappeared before finalize",
                |msg| error!("{msg}: stream_id={stream_id}, ssrc={}", meta.ssrc),
            )
        })?;
        if channel.stream_id != stream_id {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream RTP input belongs to another stream",
                |msg| error!("{msg}: stream_id={stream_id}, ssrc={}", meta.ssrc),
            ));
        }
        channel.accepting.store(false, Ordering::Release);
        while channel.active_refreshes.load(Ordering::Acquire) != 0 {
            std::hint::spin_loop();
        }
        let packet_count = channel.packet_count.load(Ordering::Acquire);
        if packet_count != expected_packet_count {
            let observation = StreamRuntimeObservation {
                ssrc: meta.ssrc,
                lifecycle_generation: meta.lifecycle_generation,
                last_packet_at_ms: channel.last_packet_at_ms.load(Ordering::Acquire),
                packet_count,
                input_idle_timeout_ms: u64::from(in_wait_timeout).saturating_mul(1_000),
                closing: true,
            };
            channel.accepting.store(true, Ordering::Release);
            return Ok(FinalizeStreamResult::InputChanged(observation));
        }
        drop(meta);
        let removed_meta = arc.stream_metadata_map.remove_if(&stream_id, |_, meta| {
            meta.ssrc == expected_ssrc
                && meta.lifecycle_generation == expected_generation
                && meta.closing.load(Ordering::Acquire)
        });
        let Some((_, meta)) = removed_meta else {
            channel.accepting.store(true, Ordering::Release);
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream generation changed before finalize",
                |msg| error!("{msg}: stream_id={stream_id}"),
            ));
        };
        drop(channel);
        Self::log_stream_terminal(&arc, &stream_id, &meta, "guard_finalize");
        Self::cleanup_stream_runtime(&arc, &stream_id, meta.lifecycle_generation);
        let _ = arc
            .time_schedule
            .delete(TimeScheduleKey::RtpGateway(meta.ssrc));
        let (_, channel) = arc
            .rtp_gateway_map
            .remove_if(&meta.ssrc, |_, channel| channel.stream_id == stream_id)
            .ok_or_else(|| {
                GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "stream RTP input disappeared before finalize",
                    |msg| error!("{msg}: stream_id={stream_id}, ssrc={}", meta.ssrc),
                )
            })?;
        let observation = StreamRuntimeObservation {
            ssrc: meta.ssrc,
            lifecycle_generation: meta.lifecycle_generation,
            last_packet_at_ms: channel.last_packet_at_ms.load(Ordering::Acquire),
            packet_count,
            input_idle_timeout_ms: u64::from(in_wait_timeout).saturating_mul(1_000),
            closing: true,
        };
        Ok(FinalizeStreamResult::Finalized(observation))
    }

    //插入/移除muxer使用量
    pub fn handle_stream_metadata_map_output(
        act: OptAction,
        stream_id: &Arc<str>,
        output_enum: OutputEnum,
    ) {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map
            .get(stream_id)
            .map(|meta| match act {
                OptAction::Insert => meta.output_count.add(output_enum),
                OptAction::Remove => meta.output_count.subtract(output_enum),
            });
    }
    pub fn observe_unknown_rtp(ssrc: u32, remote_addr: SocketAddr, protocol: Protocol) {
        let arc = Self::get().inner.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        let protocol = protocol.get_value().to_string();
        let key: Arc<str> = Arc::from(format!("{ssrc}|{remote_addr}|{protocol}"));
        let mut schedule_expiry = false;
        let event = match arc.unknown_stream_map.entry(key.clone()) {
            Entry::Vacant(vacant) => {
                schedule_expiry = true;
                vacant.insert(UnknownStreamObservation {
                    ssrc,
                    remote_addr,
                    protocol,
                    first_seen_at_ms: now,
                    last_seen_at_ms: now,
                    packet_count: 1,
                    last_notify_at_ms: 0,
                });
                None
            }
            Entry::Occupied(mut occupied) => {
                let observation = occupied.get_mut();
                if observation.observe(now) {
                    Some(UnknownStreamEvent {
                        media_node_id: arc.server_conf.name.clone(),
                        ssrc: observation.ssrc,
                        remote_addr: observation.remote_addr.to_string(),
                        protocol: observation.protocol.clone(),
                        first_seen_at_ms: observation.first_seen_at_ms,
                        last_seen_at_ms: observation.last_seen_at_ms,
                        packet_count: observation.packet_count,
                        reason: "unknown_ssrc_after_media_restart".to_string(),
                    })
                } else {
                    None
                }
            }
        };
        if schedule_expiry {
            let _ = arc.time_schedule.insert(
                TimeScheduleKey::UnknownStream(key),
                Duration::from_millis(UNKNOWN_STREAM_EXPIRE_MS),
            );
        }
        if let Some(event) = event {
            let _ = arc
                .event_tx
                .try_send((Event::Out(OutEvent::StreamUnknown(event)), None))
                .hand_log(|msg| error!("{msg}: ssrc={ssrc}"));
        }
    }

    pub fn expire_unknown_stream(key: Arc<str>, inner: &Inner) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        let Some(observation) = inner.unknown_stream_map.get(&key) else {
            return;
        };
        let idle_ms = observation.idle_ms(now);
        drop(observation);
        if idle_ms >= UNKNOWN_STREAM_EXPIRE_MS {
            inner.unknown_stream_map.remove(&key);
        } else {
            let _ = inner.time_schedule.insert(
                TimeScheduleKey::UnknownStream(key),
                Duration::from_millis(UNKNOWN_STREAM_EXPIRE_MS - idle_ms),
            );
        }
    }

    pub fn handle_rtp_in_timeout(ssrc: u32, inner: &Inner) {
        if let Some(rc) = inner.rtp_gateway_map.get(&ssrc) {
            if let Some(meta) = inner.stream_metadata_map.get(&rc.stream_id) {
                let timeout_count = rc
                    .in_has_timeout
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                if timeout_count < meta.in_wait_timeout {
                    let _ = inner
                        .time_schedule
                        .insert(TimeScheduleKey::RtpGateway(ssrc), RTP_INPUT_CHECK_INTERVAL)
                        .hand_log(|msg| error!("{msg}"));
                } else {
                    let stream_info = Self::build_base_stream_info(
                        &meta,
                        inner.server_conf.name.clone(),
                        inner.server_conf.http.public_url.clone(),
                        rc.stream_id.clone().to_string(),
                    );
                    let state = StreamState::new(stream_info, meta.output_count.get_out_count());
                    let _ = inner
                        .event_tx
                        .try_send((Event::Out(OutEvent::StreamInTimeout(state)), None))
                        .hand_log(|msg| error!("{msg}"));
                }
            }
        }
    }
    pub fn close_stream_by_input(state: StreamState, res: InTimeoutEventRes) {
        let arc = Self::get().inner.clone();
        match res {
            InTimeoutEventRes::KeepAlive => {
                arc.time_schedule.insert(
                    TimeScheduleKey::RtpGateway(state.base_stream_info.rtp_info.ssrc),
                    DEFAULT_EXPIRES,
                );
            }
            InTimeoutEventRes::CloseAll => {
                let stream_id = Arc::from(state.base_stream_info.stream_id);
                let removed = arc.stream_metadata_map.remove_if(&stream_id, |_, meta| {
                    Self::cleanup_stream_runtime(&arc, &stream_id, meta.lifecycle_generation);
                    true
                });
                if let Some((_, meta)) = removed {
                    Self::log_stream_terminal(&arc, &stream_id, &meta, "input_idle_timeout");
                }
                arc.rtp_gateway_map
                    .remove(&state.base_stream_info.rtp_info.ssrc);
            }
        }
    }
    pub fn close_stream_by_output(info: OutputStreamInfo, res: OutputEventRes) {
        let arc = Self::get().inner.clone();
        match res {
            OutputEventRes::KeepMuxer => {
                let expire_id = next_id();
                arc.time_schedule
                    .insert(TimeScheduleKey::OutSession(expire_id), DEFAULT_EXPIRES);
                let out_session = OutSession {
                    addr: SocketAddr::placeholder(),
                    token: Default::default(),
                    output_enum: info.play_type,
                    stream_id: Arc::from(info.base_stream_info.stream_id),
                };
                arc.out_session_map.insert(expire_id, out_session);
            }
            OutputEventRes::CloseMuxer => {
                let muxer_enum = MuxerEnum::from_output_enum(info.play_type);
                let stream_id = Arc::from(info.base_stream_info.stream_id);
                arc.stream_metadata_map.get_mut(&stream_id).map(|mut meta| {
                    let meta = &mut *meta;
                    let size = meta.output_count.get_muxer_size(info.play_type);
                    if size == 0 && meta.ssrc == info.base_stream_info.rtp_info.ssrc {
                        info!(
                            "stream output completed: action=media_output, stage=terminal, outcome=closed, reason=output_idle_timeout, stream_id={}, ssrc={}, generation={}, output={:?}",
                            stream_id,
                            meta.ssrc,
                            meta.lifecycle_generation,
                            muxer_enum
                        );
                        close_output_layers(
                            &mut meta.output,
                            &mut meta.converter.muxer,
                            info.play_type,
                        );
                        Self::cancel_first_subscriber(
                            &arc,
                            stream_id.clone(),
                            info.play_type,
                            meta.lifecycle_generation,
                        );
                        let _ = publish_muxer_event(&meta.mpsc_bus, MuxerEvent::Close(muxer_enum))
                            .hand_log(|msg| info!("{msg}"));
                    }
                });
            }
            OutputEventRes::CloseAll => {
                let stream_id = Arc::from(info.base_stream_info.stream_id);
                let removed = arc.stream_metadata_map.remove_if(&stream_id, |_, meta| {
                    if meta.output_count.get_out_count() != 0 {
                        return false;
                    }
                    Self::cleanup_stream_runtime(&arc, &stream_id, meta.lifecycle_generation);
                    true
                });
                if let Some((_, meta)) = removed {
                    Self::log_stream_terminal(&arc, &stream_id, &meta, "output_idle_timeout");
                    arc.rtp_gateway_map
                        .remove(&info.base_stream_info.rtp_info.ssrc);
                } else {
                    base::log::debug!(
                        "ignore stale stream idle close: stream_id={stream_id}, reason=active_output"
                    );
                }
            }
        }
    }

    pub fn expire_first_subscriber(
        stream_id: Arc<str>,
        output_enum: OutputEnum,
        lifecycle_generation: u64,
        inner: &Inner,
    ) {
        let Some(meta) = inner.stream_metadata_map.get(&stream_id) else {
            return;
        };
        if meta.lifecycle_generation != lifecycle_generation
            || meta.output_count.get_muxer_size(output_enum) != 0
            || !meta.output.contains(output_enum)
        {
            return;
        }
        let base_stream_info = Self::build_base_stream_info(
            &meta,
            inner.server_conf.name.clone(),
            inner.server_conf.http.public_url.clone(),
            stream_id.to_string(),
        );
        let output_stream_info = OutputStreamInfo::new(
            base_stream_info,
            output_enum,
            meta.output_count.get_out_count(),
        );
        drop(meta);
        let _ = inner
            .event_tx
            .try_send((Event::Out(OutEvent::StreamIdle(output_stream_info)), None))
            .hand_log(|msg| error!("{msg}"));
    }

    pub fn clean_hls_play_token(stream_id: Arc<str>, token: Arc<str>) {
        let arc = Self::get().inner.clone();
        let _lease_guard = arc.hls_lease_lock.lock();
        let lease_key = (stream_id.clone(), token.clone());
        if arc
            .hls_viewer_deadline_map
            .remove_if(&lease_key, |_, deadline| *deadline <= Instant::now())
            .is_none()
        {
            return;
        }
        let mut user_token = None;
        let removed = match arc.user_token_map.entry((token, stream_id.clone())) {
            Entry::Occupied(occ) => {
                let removed = occ.get().remove(&OutputEnum::HlsFmp4).is_some();
                if removed && occ.get().is_empty() {
                    let ((token, _), _) = occ.remove_entry();
                    if !token.is_empty() {
                        user_token = Some(token.to_string());
                    }
                }
                removed
            }
            Entry::Vacant(_) => false,
        };
        if !removed {
            return;
        }
        if let Some(meta) = arc.stream_metadata_map.get(&stream_id) {
            let base_stream_info = Self::build_base_stream_info(
                &meta,
                arc.server_conf.name.clone(),
                arc.server_conf.http.public_url.clone(),
                stream_id.to_string(),
            );
            if let Some(token) = user_token {
                let play_info =
                    StreamPlayInfo::new(base_stream_info.clone(), None, token, OutputEnum::HlsFmp4);
                let _ = arc
                    .event_tx
                    .try_send((Event::Out(OutEvent::OffPlay(play_info)), None))
                    .hand_log(|msg| error!("{msg}"));
            }
            if meta.output_count.subtract(OutputEnum::HlsFmp4) == 0 {
                let output_stream_info = OutputStreamInfo::new(
                    base_stream_info,
                    OutputEnum::HlsFmp4,
                    meta.output_count.get_out_count(),
                );
                let _ = arc
                    .event_tx
                    .try_send((Event::Out(OutEvent::StreamIdle(output_stream_info)), None))
                    .hand_log(|msg| error!("{msg}"));
            }
        }
    }

    pub fn clean_play_token(expire_id: u64) {
        let arc = Self::get().inner.clone();

        match arc.out_session_map.remove(&expire_id) {
            None => {}
            Some(os) => {
                let mut user_token = None;
                //清理用户
                match arc
                    .user_token_map
                    .entry((os.1.token, os.1.stream_id.clone()))
                {
                    Entry::Occupied(occ) => {
                        let to_del = match occ.get().entry(os.1.output_enum) {
                            Entry::Occupied(mut i_occ) => {
                                if *i_occ.get() == 1 {
                                    i_occ.remove();
                                    true
                                } else {
                                    *i_occ.get_mut() -= 1;
                                    false
                                }
                            }
                            Entry::Vacant(_) => false,
                        };
                        if to_del && occ.get().len() == 0 {
                            let ((token, _), _) = occ.remove_entry();
                            // event user off play
                            if !token.is_empty() {
                                user_token = Some(token.to_string());
                            }
                        }
                    }
                    Entry::Vacant(_) => {}
                }
                //清理媒体资源
                match arc.stream_metadata_map.get(&os.1.stream_id) {
                    None => {}
                    Some(meta) => {
                        let base_stream_info = Self::build_base_stream_info(
                            &meta,
                            arc.server_conf.name.clone(),
                            arc.server_conf.http.public_url.clone(),
                            os.1.stream_id.to_string(),
                        );
                        // event user off play
                        if let Some(token) = user_token {
                            let play_info = StreamPlayInfo::new(
                                base_stream_info.clone(),
                                None,
                                token,
                                os.1.output_enum,
                            );
                            let _ = arc
                                .event_tx
                                .try_send((Event::Out(OutEvent::OffPlay(play_info)), None))
                                .hand_log(|msg| error!("{msg}"));
                        }
                        if meta.output_count.subtract(os.1.output_enum) == 0 {
                            let output_stream_info = OutputStreamInfo::new(
                                base_stream_info,
                                os.1.output_enum,
                                meta.output_count.get_out_count(),
                            );
                            let _ = arc
                                .event_tx
                                .try_send((
                                    Event::Out(OutEvent::StreamIdle(output_stream_info)),
                                    None,
                                ))
                                .hand_log(|msg| error!("{msg}"));
                        }
                    }
                }
            }
        }
    }
    pub fn listen_output_timeout(
        stream_id: Arc<str>,
        output_enum: OutputEnum,
        user_token: Arc<str>,
        remote_addr: SocketAddr,
        time_offset_sec: u8,
    ) {
        let arc = Self::get().inner.clone();
        if let Some(meta) = arc.stream_metadata_map.get(&stream_id) {
            let expire_id = next_id();
            arc.out_session_map.insert(
                expire_id,
                OutSession {
                    addr: remote_addr,
                    token: user_token,
                    output_enum,
                    stream_id,
                },
            );
            let timeout_sec = time_offset_sec.saturating_add(meta.out_idle_timeout);
            arc.time_schedule.insert(
                TimeScheduleKey::OutSession(expire_id),
                Duration::from_secs(timeout_sec as u64),
            );
        }
    }

    pub fn insert_out_token(
        stream_id: Arc<str>,
        output_enum: OutputEnum,
        user_token: Arc<str>,
    ) -> GlobalResult<()> {
        let arc = Self::get().inner.clone();
        let meta = arc.stream_metadata_map.get(&stream_id).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "SSRC不存在或已超时丢弃",
                |_| {},
            )
        })?;
        if meta.closing.load(Ordering::Acquire) {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream is closing",
                |_| {},
            ));
        }
        let _hls_guard = (output_enum == OutputEnum::HlsFmp4).then(|| arc.hls_lease_lock.lock());
        let mut added = true;
        match arc
            .user_token_map
            .entry((user_token.clone(), stream_id.clone()))
        {
            Entry::Occupied(occ) => match occ.get().entry(output_enum) {
                Entry::Occupied(mut i_occ) if output_enum != OutputEnum::HlsFmp4 => {
                    *i_occ.get_mut() += 1;
                }
                Entry::Occupied(_) => added = false,
                Entry::Vacant(i_vac) => {
                    i_vac.insert(1);
                }
            },
            Entry::Vacant(vac) => {
                let map = DashMap::new();
                map.insert(output_enum, 1);
                vac.insert(map);
            }
        }
        if added {
            let count = meta.output_count.add(output_enum);
            if count == 1 {
                Self::cancel_first_subscriber(
                    &arc,
                    stream_id.clone(),
                    output_enum,
                    meta.lifecycle_generation,
                );
            }
        }
        if output_enum == OutputEnum::HlsFmp4 {
            let timeout = Duration::from_secs(u64::from(meta.out_idle_timeout));
            arc.hls_viewer_deadline_map.insert(
                (stream_id.clone(), user_token.clone()),
                Instant::now() + timeout,
            );
            let _ = arc
                .time_schedule
                .insert(TimeScheduleKey::HlsViewer(stream_id, user_token), timeout);
        }
        Ok(())
    }
    fn build_rtp_info(meta: &StreamMetadata, server_name: String, proxy_addr: String) -> RtpInfo {
        let net_source = meta
            .origin_trans
            .map(|(addr, prot)| NetSource::new(addr.to_string(), prot.get_value().to_string()));
        RtpInfo::new(meta.ssrc, net_source, server_name, proxy_addr)
    }
    fn build_base_stream_info(
        meta: &StreamMetadata,
        server_name: String,
        proxy_addr: String,
        stream_id: String,
    ) -> BaseStreamInfo {
        let play_url = format!("{}/play/{}", proxy_addr.trim_end_matches('/'), stream_id);
        let rtp_info = Self::build_rtp_info(meta, server_name, play_url);
        BaseStreamInfo::new(rtp_info, stream_id, meta.register_ts)
    }

    //返回仍可播放的 BaseStreamInfo
    pub fn get_base_stream_info_by_stream_id(stream_id: Arc<str>) -> Option<BaseStreamInfo> {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map.get(&stream_id).and_then(|meta| {
            if meta.closing.load(Ordering::Acquire) {
                return None;
            }
            let stream_info = Self::build_base_stream_info(
                &meta,
                arc.server_conf.name.clone(),
                arc.server_conf.http.public_url.clone(),
                stream_id.to_string(),
            );
            Some(stream_info)
        })
    }

    pub fn close_stream_by_id(stream_id: &str) -> bool {
        let Some(register) = REGISTER.get() else {
            return false;
        };
        let arc = register.inner.clone();
        let stream_id: Arc<str> = Arc::from(stream_id);
        let Some((_, meta)) = arc.stream_metadata_map.remove(&stream_id) else {
            return false;
        };
        Self::log_stream_terminal(&arc, &stream_id, &meta, "local_stop");
        Self::cleanup_stream_runtime(&arc, &stream_id, meta.lifecycle_generation);
        let _ = arc
            .time_schedule
            .delete(TimeScheduleKey::RtpGateway(meta.ssrc));
        arc.rtp_gateway_map
            .remove_if(&meta.ssrc, |_, channel| channel.stream_id == stream_id);
        true
    }

    pub fn is_exist(stream_key: StreamKey) -> bool {
        let StreamKey { stream_id, ssrc } = stream_key;
        let arc = Self::get().inner.clone();
        match stream_id {
            None => arc.rtp_gateway_map.contains_key(&ssrc),
            Some(stream_id) => {
                let stream_id: Arc<str> = Arc::from(stream_id);
                arc.stream_metadata_map
                    .get(&stream_id)
                    .is_some_and(|metadata| metadata.ssrc == ssrc)
                    && arc
                        .rtp_gateway_map
                        .get(&ssrc)
                        .is_some_and(|channel| channel.stream_id == stream_id)
            }
        }
    }

    pub fn online(stream_key: StreamKey) -> StreamOnlineStatus {
        let StreamKey { stream_id, ssrc } = stream_key;
        let arc = Self::get().inner.clone();
        let stream_id = match stream_id {
            Some(stream_id) => Arc::<str>::from(stream_id),
            None => match arc.rtp_gateway_map.get(&ssrc) {
                Some(channel) => channel.stream_id.clone(),
                None => return StreamOnlineStatus::Offline,
            },
        };
        let Some(metadata) = arc.stream_metadata_map.get(&stream_id) else {
            return StreamOnlineStatus::Offline;
        };
        if metadata.ssrc != ssrc {
            return StreamOnlineStatus::Offline;
        }
        if metadata.closing.load(Ordering::Acquire) {
            return StreamOnlineStatus::Closing;
        }
        if arc
            .rtp_gateway_map
            .get(&ssrc)
            .is_some_and(|channel| channel.stream_id == stream_id)
        {
            StreamOnlineStatus::Online
        } else {
            StreamOnlineStatus::Offline
        }
    }

    pub fn active_stream_count() -> usize {
        REGISTER
            .get()
            .map_or(0, |register| register.inner.stream_metadata_map.len())
    }

    pub fn stream_id_by_ssrc(ssrc: u32) -> Option<Arc<str>> {
        Self::get()
            .inner
            .rtp_gateway_map
            .get(&ssrc)
            .map(|channel| channel.stream_id.clone())
    }

    pub fn bind_media_endpoint(
        stream_id: &str,
        endpoint_id: String,
        generation: u64,
        expected_ssrc: u32,
    ) {
        let Some(register) = REGISTER.get() else {
            return;
        };
        register.inner.media_endpoint_map.insert(
            Arc::from(stream_id),
            MediaEndpointBinding {
                endpoint_id,
                generation,
                expected_ssrc,
            },
        );
    }

    pub fn media_endpoint_matches(
        stream_id: &str,
        endpoint_id: &str,
        generation: u64,
        ssrc: u32,
    ) -> bool {
        let Some(register) = REGISTER.get() else {
            return true;
        };
        register
            .inner
            .media_endpoint_map
            .get(stream_id)
            .is_some_and(|binding| {
                binding.endpoint_id == endpoint_id
                    && binding.generation == generation
                    && binding.expected_ssrc == ssrc
            })
    }

    pub fn unbind_media_endpoint(stream_id: &str, endpoint_id: &str, generation: u64) {
        let Some(register) = REGISTER.get() else {
            return;
        };
        register
            .inner
            .media_endpoint_map
            .remove_if(stream_id, |_, binding| {
                binding.endpoint_id == endpoint_id && binding.generation == generation
            });
    }

    pub fn get_event_tx() -> mpsc::Sender<(Event, Option<Sender<EventRes>>)> {
        Self::get().inner.event_tx.clone()
    }
    pub fn get_server_conf() -> &'static ServerConf {
        &Self::get().inner.server_conf
    }
    pub fn get_muxer_rx(ssrc: &u32, muxer_enum: MuxerEnum) -> GlobalResult<MuxPacketReceiver> {
        let arc = Self::get().inner.clone();
        match arc.rtp_gateway_map.get(&ssrc) {
            None => Err(GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "SSRC不存在或已超时丢弃",
                |msg| error!("ssrc={}; {msg}", ssrc),
            )),
            Some(rc) => match arc.stream_metadata_map.get(&rc.stream_id) {
                None => Err(GlobalError::new_biz_error(
                    BaseErrorCode::NotFound.code(),
                    "SSRC不存在或已超时丢弃",
                    |msg| error!("ssrc={}; {msg}", ssrc),
                )),
                Some(meta) => meta.converter.muxer.get_rx(muxer_enum),
            },
        }
    }

    pub fn get_playable_muxer_rx(
        stream_id: &str,
        muxer_enum: MuxerEnum,
    ) -> GlobalResult<Option<MuxPacketReceiver>> {
        let arc = Self::get().inner.clone();
        let Some(meta) = arc.stream_metadata_map.get(stream_id) else {
            return Ok(None);
        };
        if meta.closing.load(Ordering::Acquire) {
            return Ok(None);
        }
        Ok(meta.converter.muxer.get_rx_if_enabled(muxer_enum))
    }
    pub fn sub_bus_mpsc_channel<T>(ssrc: &u32) -> GlobalResult<bus::mpsc::TypedReceiver<T>>
    where
        T: Send + Sync + 'static,
    {
        let arc = Self::get().inner.clone();
        match arc.rtp_gateway_map.get(&ssrc) {
            None => Err(GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "SSRC不存在或已超时丢弃",
                |msg| error!("ssrc={}; {msg}", ssrc),
            )),
            Some(rc) => match arc.stream_metadata_map.get(&rc.stream_id) {
                None => Err(GlobalError::new_biz_error(
                    BaseErrorCode::NotFound.code(),
                    "SSRC不存在或已超时丢弃",
                    |msg| error!("ssrc={}; {msg}", ssrc),
                )),
                Some(meta) => {
                    let receiver = meta
                        .mpsc_bus
                        .sub_type_channel::<T>()
                        .hand_log(|msg| error!("{msg}"))?;
                    Ok(receiver)
                }
            },
        }
    }
    pub fn try_publish_mpsc<T>(ssrc: u32, t: T) -> GlobalResult<()>
    where
        T: Send + Sync + 'static,
    {
        let arc = Self::get().inner.clone();
        match arc.rtp_gateway_map.get(&ssrc) {
            None => Err(GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "SSRC不存在或已超时丢弃",
                |msg| error!("ssrc={}; {msg}", ssrc),
            )),
            Some(rc) => match arc.stream_metadata_map.get(&rc.stream_id) {
                None => Err(GlobalError::new_biz_error(
                    BaseErrorCode::NotFound.code(),
                    "SSRC不存在或已超时丢弃",
                    |msg| error!("ssrc={}; {msg}", ssrc),
                )),
                Some(meta) => meta.mpsc_bus.try_publish(t).hand_log(|msg| error!("{msg}")),
            },
        }
    }
    pub fn init_media_ext(ssrc: u32, media_ext: MediaExt) -> GlobalResult<()> {
        let arc = Self::get().inner.clone();
        match arc.rtp_gateway_map.get(&ssrc) {
            None => Err(GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "SSRC不存在或已超时丢弃",
                |msg| error!("ssrc={}; {msg}", ssrc),
            )),
            Some(rc) => {
                let stream_id = rc.stream_id.clone();
                let rtp_type = rc.rtp_type.load(Ordering::Acquire);
                drop(rc);
                match arc.stream_metadata_map.entry(stream_id.clone()) {
                    Entry::Occupied(mut occ) => {
                        occ.get_mut().media_ext = Some(media_ext);
                        drop(occ);
                        if rtp_type != u8::MAX {
                            Self::send_stream_config(rtp_type, stream_id)?;
                        }
                        Ok(())
                    }
                    Entry::Vacant(_) => Err(GlobalError::new_biz_error(
                        BaseErrorCode::NotFound.code(),
                        "SSRC不存在或已超时丢弃",
                        |msg| error!("ssrc={}; {msg}", ssrc),
                    )),
                }
            }
        }
    }
    pub fn refresh_rtp(
        ssrc: u32,
        rtp_type: u8,
        origin_trans: (SocketAddr, Protocol),
    ) -> RefreshRtp {
        match Self::get().inner.clone().rtp_gateway_map.get(&ssrc) {
            None => RefreshRtp::UnknownSsrc,
            Some(rc) if rc.pull_timeline.is_some() => RefreshRtp::UnknownSsrc,
            Some(rc) => match rc.refresh(ssrc, rtp_type, origin_trans) {
                Ok(sender) => RefreshRtp::Ready(sender),
                Err(error) => RefreshRtp::Failed(error),
            },
        }
    }

    pub fn send_stream_config(rtp_type: u8, stream_id: Arc<str>) -> GlobalResult<()> {
        let arc = Self::get().inner.clone();
        if let Some(meta) = arc.stream_metadata_map.get(&stream_id) {
            if !stream_config_ready(meta.media_ext.as_ref(), meta.origin_trans) {
                return Ok(());
            }
            if let Some(media_ext) = meta.media_ext.as_ref() {
                if media_ext.type_code == rtp_type {
                    if let Some(rtp_channel) = arc.rtp_gateway_map.get(&meta.ssrc) {
                        if rtp_channel.media_started.swap(true, Ordering::AcqRel) {
                            return Ok(());
                        }
                        let rtp_rx = rtp_channel.get_rtp_rx();
                        let converter_event_rx = match meta
                            .mpsc_bus
                            .sub_type_channel::<ContextEvent>()
                            .hand_log(|msg| error!("{msg}"))
                        {
                            Ok(receiver) => receiver,
                            Err(error) => {
                                rtp_channel.media_started.store(false, Ordering::Release);
                                return Err(error);
                            }
                        };
                        let Some(first_rtp_at) = rtp_channel.first_packet_at() else {
                            rtp_channel.media_started.store(false, Ordering::Release);
                            return Err(GlobalError::new_biz_error(
                                BaseErrorCode::InvalidState.code(),
                                "stream first RTP timestamp is unavailable",
                                |msg| error!("{msg}: stream_id={stream_id}, ssrc={}", meta.ssrc),
                            ));
                        };
                        let resolved_in_wait_timeout =
                            Duration::from_secs(u64::from(meta.in_wait_timeout));
                        let startup_io_deadline =
                            first_rtp_at + resolved_in_wait_timeout.min(Duration::from_secs(5));
                        let stream_config = StreamConfig {
                            converter: meta.converter.clone(),
                            media_ext: media_ext.clone(),
                            rtp_rx,
                            pull_timeline: rtp_channel.pull_timeline.clone(),
                            context_event_rx: converter_event_rx,
                            first_rtp_at,
                            startup_io_deadline,
                            resolved_in_wait_timeout,
                        };
                        meta.mpsc_bus
                            .try_publish(stream_config)
                            .hand_log(|msg| error!("{msg}"))
                            .inspect_err(|_| {
                                rtp_channel.media_started.store(false, Ordering::Release)
                            })?;
                        let stream_info = Self::build_base_stream_info(
                            &meta,
                            arc.server_conf.name.clone(),
                            arc.server_conf.http.public_url.clone(),
                            stream_id.to_string(),
                        );
                        let info = RegisterStreamInfo {
                            base_stream_info: stream_info,
                            code: 200,
                            msg: None,
                        };
                        arc.event_tx
                            .try_send((Event::Out(OutEvent::StreamRegister(info)), None))
                            .hand_log(|msg| error!("{msg}"))?;
                        debug!(
                            "stream media pipeline started: action=media_lifecycle, stage=converter_started, outcome=started, stream_id={}, ssrc={}, generation={}, rtp_type={}",
                            stream_id, meta.ssrc, meta.lifecycle_generation, rtp_type
                        );
                    }
                } else {
                    let stream_info = Self::build_base_stream_info(
                        &meta,
                        arc.server_conf.name.clone(),
                        arc.server_conf.http.public_url.clone(),
                        stream_id.to_string(),
                    );
                    let info = RegisterStreamInfo {
                        base_stream_info: stream_info,
                        code: BaseErrorCode::InvalidState.code(),
                        msg: Some(format!(
                            "Play type is not identical;sdp={},rtp={}",
                            media_ext.type_code, rtp_type
                        )),
                    };
                    let _ = arc
                        .event_tx
                        .try_send((Event::Out(OutEvent::StreamRegister(info)), None))
                        .hand_log(|msg| error!("{msg}"));
                    //释放媒体资源
                    let ssrc = meta.ssrc;
                    drop(meta);
                    if let Some((_, meta)) = arc.stream_metadata_map.remove(&stream_id) {
                        Self::log_stream_terminal(&arc, &stream_id, &meta, "media_type_mismatch");
                    }
                    arc.rtp_gateway_map.remove(&ssrc);
                }
            } else {
                error!("RTP 首包早于 SDP 扩展信息;ssrc = {}", meta.ssrc)
            }
        }
        Ok(())
    }

    pub fn session_hook_endpoint(stream_id: &str) -> Option<String> {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map
            .get(stream_id)
            .and_then(|meta| meta.session_hook_endpoint.clone())
    }

    pub fn stream_media_ext(stream_id: &str) -> Option<MediaExt> {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map
            .get(stream_id)
            .and_then(|meta| meta.media_ext.clone())
    }

    pub fn set_actual_media_profile(
        stream_id: &str,
        profile: ActualMediaProfile,
    ) -> GlobalResult<()> {
        if Self::try_set_actual_media_profile(stream_id, profile) {
            return Ok(());
        }
        Err(GlobalError::new_biz_error(
            BaseErrorCode::NotFound.code(),
            "stream media is not initialized",
            |msg| error!("{msg}: stream_id={stream_id}"),
        ))
    }

    pub(crate) fn try_set_actual_media_profile(
        stream_id: &str,
        profile: ActualMediaProfile,
    ) -> bool {
        let arc = Self::get().inner.clone();
        update_actual_media_profile_if_present(&arc.stream_metadata_map, stream_id, profile)
    }

    pub fn actual_media_profile(stream_id: &str) -> Option<ActualMediaProfile> {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map
            .get(stream_id)
            .and_then(|meta| meta.actual_media_profile.clone())
    }

    pub(crate) fn try_set_audio_runtime(
        stream_id: &str,
        audio_runtime: AudioRuntimeMetadata,
    ) -> bool {
        let arc = Self::get().inner.clone();
        let Some(mut metadata) = arc.stream_metadata_map.get_mut(stream_id) else {
            return false;
        };
        metadata.audio_runtime = audio_runtime;
        true
    }

    pub fn audio_runtime(stream_id: &str) -> Option<AudioRuntimeMetadata> {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map
            .get(stream_id)
            .map(|metadata| metadata.audio_runtime.clone())
    }

    pub fn set_actual_media_profile_by_ssrc(
        ssrc: u32,
        profile: ActualMediaProfile,
    ) -> GlobalResult<()> {
        let stream_id = Self::stream_id_by_ssrc(ssrc).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "stream media is not initialized",
                |msg| error!("{msg}: ssrc={ssrc}"),
            )
        })?;
        Self::set_actual_media_profile(&stream_id, profile)
    }

    pub fn set_output_media_metadata(
        stream_id: &str,
        output_type: &str,
        metadata: OutputMediaMetadata,
    ) -> GlobalResult<()> {
        if Self::try_set_output_media_metadata(stream_id, output_type, metadata)? {
            return Ok(());
        }
        Err(GlobalError::new_biz_error(
            BaseErrorCode::NotFound.code(),
            "stream media is not initialized",
            |msg| error!("{msg}: stream_id={stream_id}"),
        ))
    }

    pub(crate) fn try_set_output_media_metadata(
        stream_id: &str,
        output_type: &str,
        metadata: OutputMediaMetadata,
    ) -> GlobalResult<bool> {
        let (output_type, _, _, _) = live_output_contract(output_type)?;
        if !output_media_metadata_is_valid(&metadata) {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidRequest.code(),
                "ready output metadata requires mime_codec",
                |msg| error!("{msg}: stream_id={stream_id}, output_type={output_type}"),
            ));
        }
        let arc = Self::get().inner.clone();
        Ok(update_output_media_metadata_if_present(
            &arc.stream_metadata_map,
            stream_id,
            output_type,
            metadata,
        ))
    }

    pub fn output_media_metadata(
        stream_id: &str,
        output_type: &str,
    ) -> Option<OutputMediaMetadata> {
        let output_type = live_output_contract(output_type).ok()?.0;
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map
            .get(stream_id)
            .and_then(|meta| meta.output_media_metadata.get(output_type).cloned())
    }

    pub fn mark_muxer_failed(
        stream_id: &str,
        muxer: MuxerEnum,
        failure: ErrorDetail,
    ) -> GlobalResult<()> {
        let (output_enum, output_types): (OutputEnum, &[&str]) = match muxer {
            MuxerEnum::Flv => (OutputEnum::HttpFlv, &["flv"]),
            MuxerEnum::FMp4 => (OutputEnum::DashFmp4, &["fmp4"]),
            MuxerEnum::HlsMp4 => (OutputEnum::HlsFmp4, &["hls", "ll_hls"]),
            _ => return Ok(()),
        };
        let arc = Self::get().inner.clone();
        let stream_id: Arc<str> = Arc::from(stream_id);
        let Some(mut meta) = arc.stream_metadata_map.get_mut(&stream_id) else {
            return Ok(());
        };
        let meta = &mut *meta;
        if close_output_layers(&mut meta.output, &mut meta.converter.muxer, output_enum) {
            Self::cancel_first_subscriber(&arc, stream_id, output_enum, meta.lifecycle_generation);
        }
        mark_output_media_metadata_failed(&mut meta.output_media_metadata, output_types, &failure);
        Ok(())
    }

    pub fn set_output_media_metadata_by_ssrc(
        ssrc: u32,
        output_type: &str,
        metadata: OutputMediaMetadata,
    ) -> GlobalResult<()> {
        let stream_id = Self::stream_id_by_ssrc(ssrc).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "stream media is not initialized",
                |msg| error!("{msg}: ssrc={ssrc}"),
            )
        })?;
        Self::set_output_media_metadata(&stream_id, output_type, metadata)
    }

    pub fn build_stream_info(stream_id: Arc<str>) -> Option<BaseStreamInfo> {
        let arc = Self::get().inner.clone();
        arc.stream_metadata_map.get(&stream_id).map(|meta| {
            Self::build_base_stream_info(
                &meta,
                arc.server_conf.name.clone(),
                arc.server_conf.http.public_url.clone(),
                stream_id.to_string(),
            )
        })
    }

    pub fn create_live_output(
        stream_id: &str,
        output_type: &str,
        audio_codec: &str,
    ) -> GlobalResult<String> {
        let (output_type, output_kind, output_enum, suffix) = live_output_contract(output_type)?;
        let requested_transcode = match audio_codec.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "aac" => Some(TranscodeConfig {
                audio_codec: Some(OutputAudioCodec::Aac),
            }),
            _ => {
                return Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidRequest.code(),
                    "audio_codec must be aac",
                    |msg| error!("{msg}: stream_id={stream_id}, audio_codec={audio_codec}"),
                ));
            }
        };
        let arc = Self::get().inner.clone();
        let stream_id: Arc<str> = Arc::from(stream_id);
        let mut meta = arc.stream_metadata_map.get_mut(&stream_id).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "stream media is not initialized",
                |msg| error!("{msg}: stream_id={stream_id}"),
            )
        })?;
        if meta.closing.load(Ordering::Acquire) {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "stream is closing",
                |msg| error!("{msg}: stream_id={stream_id}"),
            ));
        }
        if requested_transcode.is_some() && meta.converter.transcode != requested_transcode {
            return Err(GlobalError::new_biz_error(
                BaseErrorCode::InvalidState.code(),
                "existing stream uses a different transcode profile",
                |msg| error!("{msg}: stream_id={stream_id}, output_type={output_type}"),
            ));
        }
        let opened = meta.output.put_if_absent(output_kind.clone());
        if opened {
            meta.converter.muxer.put_if_absent(&output_kind);
            let open = match output_kind {
                OutputKind::HttpFlv(_) => meta.converter.muxer.flv.clone().map(MuxerKind::Flv),
                OutputKind::DashFmp4(_) => meta.converter.muxer.fmp4.clone().map(MuxerKind::FMp4),
                OutputKind::HlsFmp4(_) => {
                    meta.converter.muxer.hls_mp4.clone().map(MuxerKind::HlsMp4)
                }
                _ => None,
            };
            if let Some(open) = open {
                publish_muxer_event(&meta.mpsc_bus, MuxerEvent::Open(open))
                    .hand_log(|msg| error!("{msg}"))?;
            }
            Self::schedule_first_subscriber(
                &arc,
                stream_id.clone(),
                output_enum,
                meta.lifecycle_generation,
                meta.out_idle_timeout,
            );
        }
        if opened {
            meta.output_media_metadata
                .insert(output_type.to_string(), OutputMediaMetadata::default());
        } else {
            meta.output_media_metadata
                .entry(output_type.to_string())
                .or_default();
        }
        let base = Self::build_base_stream_info(
            &meta,
            arc.server_conf.name.clone(),
            arc.server_conf.http.public_url.clone(),
            stream_id.to_string(),
        );
        Ok(format!("{}.{}", base.rtp_info.proxy_addr, suffix))
    }

    pub fn close_live_output(stream_id: &str, output_type: &str) -> GlobalResult<bool> {
        let (_, _, output_enum, _) = live_output_contract(output_type)?;
        let arc = Self::get().inner.clone();
        let stream_id: Arc<str> = Arc::from(stream_id);
        let mut meta = arc.stream_metadata_map.get_mut(&stream_id).ok_or_else(|| {
            GlobalError::new_biz_error(
                BaseErrorCode::NotFound.code(),
                "stream media is not initialized",
                |msg| error!("{msg}: stream_id={stream_id}"),
            )
        })?;
        let meta = &mut *meta;
        if !close_output_layers(&mut meta.output, &mut meta.converter.muxer, output_enum) {
            return Ok(false);
        }
        let muxer = MuxerEnum::from_output_enum(output_enum);
        Self::cancel_first_subscriber(&arc, stream_id, output_enum, meta.lifecycle_generation);
        publish_muxer_event(&meta.mpsc_bus, MuxerEvent::Close(muxer))
            .hand_log(|msg| error!("{msg}"))?;
        if let Some(metadata) = meta.output_media_metadata.get_mut(output_type) {
            metadata.state = OutputRuntimeState::Closed;
        }
        Ok(true)
    }
    pub fn insert_origin_trans(stream_id: Arc<str>, origin_trans: (SocketAddr, Protocol)) -> bool {
        let arc = Self::get().inner.clone();
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_secs();
        match arc.stream_metadata_map.entry(stream_id) {
            Entry::Occupied(mut occ) => {
                occ.get_mut().origin_trans = Some(origin_trans);
                occ.get_mut().register_ts = time;
                true
            }
            Entry::Vacant(vac) => {
                error!(
                    "stream_metadata_map: stream id dose not exist; {}",
                    vac.into_key()
                );
                false
            }
        }
    }
    pub fn init_media(media_config: MediaConfig) -> GlobalResult<u32> {
        Self::init_media_input(media_config, None)
    }

    pub(crate) fn rtc_viewer(stream_id: &str, generation: u64, add: bool) -> bool {
        let Some(meta) = Self::get().inner.stream_metadata_map.get(stream_id) else {
            return false;
        };
        if meta.lifecycle_generation != generation || meta.closing.load(Ordering::Acquire) {
            return false;
        }
        if add {
            meta.output_count.add(OutputEnum::WebRtc);
        } else {
            meta.output_count.subtract(OutputEnum::WebRtc);
        }
        true
    }

    pub fn is_pull_input(stream_id: &str) -> bool {
        let inner = &Self::get().inner;
        inner
            .stream_metadata_map
            .get(stream_id)
            .and_then(|meta| inner.rtp_gateway_map.get(&meta.ssrc))
            .is_some_and(|channel| channel.pull_timeline.is_some())
    }

    pub fn register_pull_input(
        mut config: MediaConfig,
        media: MediaExt,
        timeline: Arc<crate::media::rtp::PullTimeline>,
    ) -> GlobalResult<u32> {
        let arc = Self::get().inner.clone();
        loop {
            config.ssrc = NEXT_PULL_INPUT_KEY.fetch_sub(1, Ordering::Relaxed);
            if !arc.rtp_gateway_map.contains_key(&config.ssrc) {
                break;
            }
        }
        let key = Self::init_media_input(config, Some(timeline))?;
        Self::init_media_ext(key, media)?;
        Ok(key)
    }

    pub fn push_pull_packet(
        key: u32,
        stream_id: &str,
        payload_type: u8,
        origin: SocketAddr,
        packet: RtpPacket,
    ) -> GlobalResult<()> {
        let arc = Self::get().inner.clone();
        let channel = arc
            .rtp_gateway_map
            .get(&key)
            .filter(|channel| channel.pull_timeline.is_some() && &*channel.stream_id == stream_id)
            .ok_or_else(|| {
                GlobalError::new_biz_error(
                    BaseErrorCode::NotFound.code(),
                    "pull input is closed",
                    |_| {},
                )
            })?;
        let sender = channel.refresh(key, payload_type, (origin, Protocol::TCP))?;
        match sender.try_send(packet) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(_)) => Ok(()),
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "pull media receiver is closed",
                    |_| {},
                ))
            }
        }
    }

    fn init_media_input(
        media_config: MediaConfig,
        pull_timeline: Option<Arc<crate::media::rtp::PullTimeline>>,
    ) -> GlobalResult<u32> {
        let direct = pull_timeline.is_some();
        let ssrc = media_config.ssrc;
        let time_schedule_key = TimeScheduleKey::RtpGateway(ssrc);
        let stream_id: Arc<str> = Arc::from(media_config.stream_id.as_str());
        let arc = Self::get().inner.clone();
        let (in_wait_timeout, out_idle_timeout) = arc
            .stream_conf
            .resolve_media_timeouts(media_config.in_wait_timeout, media_config.out_idle_timeout)
            .map_err(|message| {
                GlobalError::new_biz_error(BaseErrorCode::InvalidRequest.code(), &message, |msg| {
                    error!("{msg}: stream_id={stream_id}, ssrc={ssrc}")
                })
            })?;
        if let Some(mut meta) = arc.stream_metadata_map.get_mut(&stream_id) {
            if meta.ssrc != ssrc {
                return Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "stream id and ssrc do not match existing media",
                    |msg| {
                        error!(
                            "{msg}: stream_id={stream_id}, expected={}, actual={ssrc}",
                            meta.ssrc
                        )
                    },
                ));
            }
            if !shared_pipeline_matches(&meta.converter, &media_config) {
                return Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "existing stream uses a different shared media pipeline",
                    |msg| error!("{msg}: stream_id={stream_id}, ssrc={ssrc}"),
                ));
            }
            if meta.in_wait_timeout != in_wait_timeout || meta.out_idle_timeout != out_idle_timeout
            {
                return Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "existing stream uses different media timeout values",
                    |msg| error!("{msg}: stream_id={stream_id}, ssrc={ssrc}"),
                ));
            }
            let output_kind = media_config.output;
            let live_output_type = live_output_type_from_kind(&output_kind);
            let viewer_output = viewer_output_enum(&output_kind);
            if !meta.output.put_if_absent(output_kind.clone()) {
                return Ok(ssrc);
            }
            meta.converter.muxer.put_if_absent(&output_kind);
            let open = match &output_kind {
                OutputKind::HttpFlv(_) | OutputKind::Rtmp(_) => {
                    meta.converter.muxer.flv.clone().map(MuxerKind::Flv)
                }
                OutputKind::DashFmp4(_) => meta.converter.muxer.fmp4.clone().map(MuxerKind::FMp4),
                OutputKind::HlsFmp4(_) => {
                    meta.converter.muxer.hls_mp4.clone().map(MuxerKind::HlsMp4)
                }
                OutputKind::DashMp4(_) => meta
                    .converter
                    .muxer
                    .dash_mp4
                    .clone()
                    .map(MuxerKind::DashMp4),
                OutputKind::LocalMp4(_) => meta.converter.muxer.mp4.clone().map(MuxerKind::Mp4),
                _ => None,
            };
            let active_event = meta.build_from_output_kind(
                output_kind,
                ssrc,
                stream_id.clone(),
                arc.event_tx.clone(),
            );
            if let Some(open) = open {
                publish_muxer_event(&meta.mpsc_bus, MuxerEvent::Open(open))
                    .hand_log(|msg| error!("{msg}"))?;
            }
            if let Some(output_enum) = viewer_output {
                Self::schedule_first_subscriber(
                    &arc,
                    stream_id.clone(),
                    output_enum,
                    meta.lifecycle_generation,
                    meta.out_idle_timeout,
                );
            }
            if let Some(output_type) = live_output_type {
                meta.output_media_metadata
                    .entry(output_type.to_string())
                    .or_default();
            }
            drop(meta);
            if let Some(active_event) = active_event {
                arc.event_tx
                    .try_send((Event::Active(active_event), None))
                    .hand_log(|msg| error!("{msg}"))?;
            }
            return Ok(ssrc);
        }
        let viewer_output = viewer_output_enum(&media_config.output);
        let live_output_type = live_output_type_from_kind(&media_config.output);
        let rtp_channel = RtpChannel::new(stream_id.clone(), pull_timeline);
        let converter = ConverterLayer::new(
            media_config.codec,
            media_config.transcode,
            media_config.filter,
            &media_config.output,
        );
        let output = OutputLayer::new(media_config.output.clone());
        let mut metadata =
            StreamMetadata::new(ssrc, in_wait_timeout, out_idle_timeout, converter, output);
        metadata.session_hook_endpoint = media_config.session_hook_endpoint;
        if let Some(output_type) = live_output_type {
            metadata
                .output_media_metadata
                .insert(output_type.to_string(), OutputMediaMetadata::default());
        }
        let lifecycle_generation = metadata.lifecycle_generation;
        let event = metadata.build_from_output_kind(
            media_config.output,
            ssrc,
            stream_id.clone(),
            arc.event_tx.clone(),
        );
        match arc.rtp_gateway_map.entry(ssrc) {
            Entry::Occupied(mut entry) if !direct && entry.get().pull_timeline.is_none() => {
                entry.insert(rtp_channel);
            }
            Entry::Occupied(_) => {
                return Err(GlobalError::new_biz_error(
                    BaseErrorCode::InvalidState.code(),
                    "pull media input key is already reserved",
                    |_| {},
                ));
            }
            Entry::Vacant(entry) => {
                entry.insert(rtp_channel);
            }
        }
        arc.time_schedule
            .insert(time_schedule_key, RTP_INPUT_CHECK_INTERVAL);
        arc.stream_metadata_map.insert(stream_id.clone(), metadata);
        if let Some(output_enum) = viewer_output
            && let Some(meta) = arc.stream_metadata_map.get(&stream_id)
        {
            Self::schedule_first_subscriber(
                &arc,
                stream_id.clone(),
                output_enum,
                meta.lifecycle_generation,
                meta.out_idle_timeout,
            );
        }
        //发送事件模拟触发消费输出流：如mp4录制;不监听output token,仅记录muxer资源;由rtp input超时清理资源
        if let Some(active_event) = event {
            let _ = arc
                .event_tx
                .try_send((Event::Active(active_event), None))
                .hand_log(|msg| error!("{msg}"));
        }
        info!(
            "stream media initialized: action=media_lifecycle, stage=initialized, outcome=ready, stream_id={}, ssrc={}, generation={}, input_idle_timeout_ms={}, output_idle_timeout_ms={}",
            stream_id,
            ssrc,
            lifecycle_generation,
            u64::from(in_wait_timeout).saturating_mul(1_000),
            u64::from(out_idle_timeout).saturating_mul(1_000)
        );
        Ok(ssrc)
    }
    pub fn init(runtime: &GlobalRuntime, server_conf: ServerConf) -> GlobalResult<()> {
        if REGISTER.get().is_some() {
            return Ok(());
        }
        let stream_conf = StreamConf::init_by_conf();
        let (event_tx, event_rx) = mpsc::channel(10000);
        let _enter = runtime.rt_handle.enter();
        let time_schedule = c100k::Cache::default();
        let inner = Inner {
            time_schedule,
            rtp_gateway_map: Default::default(),
            event_tx,
            stream_metadata_map: Default::default(),
            media_endpoint_map: Default::default(),
            out_session_map: Default::default(),
            hls_viewer_deadline_map: Default::default(),
            hls_lease_lock: Mutex::new(()),
            unknown_stream_map: Default::default(),
            user_token_map: Default::default(),
            server_conf,
            stream_conf,
        };
        let register = Register {
            inner: Arc::new(inner),
        };
        let arc = register.inner.clone();
        REGISTER.set(register).map_err(|_| {
            GlobalError::new_sys_error("Register already initialized", |msg| error!("{msg}"))
        })?;
        let scheduler_cancel = runtime.cancel.clone();
        let shutdown_cancel = scheduler_cancel.clone();
        runtime.spawn("stream-event-scheduler", async move {
            event::schedule_event(arc, event_rx, scheduler_cancel).await;
            if !shutdown_cancel.is_cancelled() {
                error!("stream event scheduler stopped unexpectedly");
                GlobalRuntime::request_shutdown_with_error();
            }
        })?;
        Ok(())
    }
}
//输出超时关闭：- 0 +
#[derive(Default, Debug)]
struct OutputCount {
    http_flv: AtomicU32,
    rtmp: AtomicU32,
    dash_fmp4: AtomicU32,
    dash_mp4: AtomicU32,
    hls_fmp4: AtomicU32,
    hls_ts: AtomicU32,
    rtsp: AtomicU32,
    gb28181_frame: AtomicU32,
    gb28181_ps: AtomicU32,
    web_rtc: AtomicU32,
    local_mp4: AtomicU32,
    local_ts: AtomicU32,
}
impl OutputCount {
    fn get_out_count(&self) -> u32 {
        self.http_flv.load(Ordering::Relaxed)
            + self.rtmp.load(Ordering::Relaxed)
            + self.dash_fmp4.load(Ordering::Relaxed)
            + self.dash_mp4.load(Ordering::Relaxed)
            + self.hls_fmp4.load(Ordering::Relaxed)
            + self.hls_ts.load(Ordering::Relaxed)
            + self.rtsp.load(Ordering::Relaxed)
            + self.gb28181_frame.load(Ordering::Relaxed)
            + self.gb28181_ps.load(Ordering::Relaxed)
            + self.web_rtc.load(Ordering::Relaxed)
            + self.local_mp4.load(Ordering::Relaxed)
            + self.local_ts.load(Ordering::Relaxed)
    }

    fn clear_viewers(&self) {
        self.http_flv.store(0, Ordering::Release);
        self.dash_fmp4.store(0, Ordering::Release);
        self.hls_fmp4.store(0, Ordering::Release);
    }

    //获取复用器调用数量
    fn get_muxer_size(&self, output: OutputEnum) -> u32 {
        match output {
            OutputEnum::HttpFlv => self.http_flv.load(Ordering::Relaxed),
            OutputEnum::Rtmp => self.rtmp.load(Ordering::Relaxed),
            OutputEnum::DashFmp4 => self.dash_fmp4.load(Ordering::Relaxed),
            OutputEnum::HlsFmp4 => self.hls_fmp4.load(Ordering::Relaxed),
            OutputEnum::HlsTs => self.hls_ts.load(Ordering::Relaxed),
            OutputEnum::Rtsp => self.rtsp.load(Ordering::Relaxed),
            OutputEnum::Gb28181Frame => self.gb28181_frame.load(Ordering::Relaxed),
            OutputEnum::Gb28181Ps => self.gb28181_ps.load(Ordering::Relaxed),
            OutputEnum::WebRtc => self.web_rtc.load(Ordering::Relaxed),
            OutputEnum::LocalMp4 => self.local_mp4.load(Ordering::Relaxed),
            OutputEnum::LocalTs => self.local_ts.load(Ordering::Relaxed),
            OutputEnum::DashMp4 => self.dash_mp4.load(Ordering::Relaxed),
        }
    }

    //增加@OutputEnum点播数量，返回该output的当前点播数量
    fn add(&self, output: OutputEnum) -> u32 {
        (match output {
            OutputEnum::HttpFlv => self.http_flv.fetch_add(1, Ordering::Relaxed),
            OutputEnum::Rtmp => self.rtmp.fetch_add(1, Ordering::Relaxed),
            OutputEnum::DashFmp4 => self.dash_fmp4.fetch_add(1, Ordering::Relaxed),
            OutputEnum::HlsFmp4 => self.hls_fmp4.fetch_add(1, Ordering::Relaxed),
            OutputEnum::HlsTs => self.hls_ts.fetch_add(1, Ordering::Relaxed),
            OutputEnum::Rtsp => self.rtsp.fetch_add(1, Ordering::Relaxed),
            OutputEnum::Gb28181Frame => self.gb28181_frame.fetch_add(1, Ordering::Relaxed),
            OutputEnum::Gb28181Ps => self.gb28181_ps.fetch_add(1, Ordering::Relaxed),
            OutputEnum::WebRtc => self.web_rtc.fetch_add(1, Ordering::Relaxed),
            OutputEnum::LocalMp4 => self.local_mp4.fetch_add(1, Ordering::Relaxed),
            OutputEnum::LocalTs => self.local_ts.fetch_add(1, Ordering::Relaxed),
            OutputEnum::DashMp4 => self.dash_mp4.fetch_add(1, Ordering::Relaxed),
        }) + 1
    }
    //减少@OutputEnum点播数据，并判断该@OutputEnum对应的MuxerEnum是否已无输出使用
    //返回（@OutputEnum的点播数量、None在使用/Some无输出使用）
    //返回single_mux_play_count
    fn subtract(&self, output_enum: OutputEnum) -> u32 {
        match output_enum {
            OutputEnum::HttpFlv => {
                let last = self.http_flv.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.http_flv.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::Rtmp => {
                let last = self.rtmp.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.rtmp.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::DashFmp4 => {
                let last = self.dash_fmp4.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.dash_fmp4.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::HlsFmp4 => {
                let last = self.hls_fmp4.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.hls_fmp4.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::HlsTs => {
                let last = self.hls_ts.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.hls_ts.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::Rtsp => {
                let last = self.rtsp.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.rtsp.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::Gb28181Frame => {
                let last = self.gb28181_frame.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.gb28181_frame.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::Gb28181Ps => {
                let last = self.gb28181_ps.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.gb28181_ps.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::WebRtc => {
                let last = self.web_rtc.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.web_rtc.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::LocalMp4 => {
                let last = self.local_mp4.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.local_mp4.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::LocalTs => {
                let last = self.local_ts.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.local_ts.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
            OutputEnum::DashMp4 => {
                let last = self.dash_mp4.fetch_sub(1, Ordering::Relaxed);
                if last == 1 {
                    0
                } else if last == u32::MIN {
                    self.dash_mp4.store(u32::MIN, Ordering::Relaxed);
                    0
                } else {
                    last - 1
                }
            }
        }
    }
}

fn update_output_media_metadata_if_present(
    stream_metadata_map: &DashMap<Arc<str>, StreamMetadata>,
    stream_id: &str,
    output_type: &str,
    metadata: OutputMediaMetadata,
) -> bool {
    let Some(mut stream_metadata) = stream_metadata_map.get_mut(stream_id) else {
        return false;
    };
    stream_metadata
        .output_media_metadata
        .insert(output_type.to_string(), metadata);
    true
}

fn mark_output_media_metadata_failed(
    metadata_by_type: &mut HashMap<String, OutputMediaMetadata>,
    output_types: &[&str],
    failure: &ErrorDetail,
) {
    for output_type in output_types {
        let Some(metadata) = metadata_by_type.get_mut(*output_type) else {
            continue;
        };
        let mut output_failure = failure.clone();
        output_failure
            .metadata
            .insert("output_type".to_string(), (*output_type).to_string());
        metadata.state = OutputRuntimeState::Failed;
        metadata.failure = Some(output_failure);
    }
}

fn update_actual_media_profile_if_present(
    stream_metadata_map: &DashMap<Arc<str>, StreamMetadata>,
    stream_id: &str,
    profile: ActualMediaProfile,
) -> bool {
    let Some(mut stream_metadata) = stream_metadata_map.get_mut(stream_id) else {
        return false;
    };
    stream_metadata.actual_media_profile = Some(profile);
    true
}

#[cfg(test)]
mod unknown_stream_tests {
    use super::{
        ActualMediaProfile, ContextEvent, MuxerEnum, MuxerEvent, OutputMediaMetadata,
        OutputRuntimeState, RtpChannel, StreamMetadata, UNKNOWN_STREAM_COOLDOWN_MS,
        UNKNOWN_STREAM_EXPIRE_MS, UnknownStreamObservation, close_output_layers,
        live_output_contract, mark_output_media_metadata_failed, output_media_metadata_is_valid,
        publish_muxer_event, shared_pipeline_matches, stream_config_ready,
        update_actual_media_profile_if_present, update_output_media_metadata_if_present,
    };
    use crate::state::layer::converter_layer::ConverterLayer;
    use crate::state::layer::muxer_layer::MuxerLayer;
    use crate::state::layer::output_layer::OutputLayer;
    use base::bus::mpsc::TypedMessageBus;
    use base::dashmap::DashMap;
    use base::net::state::Protocol;
    use gmv_domain::info::codec::Codec;
    use gmv_domain::info::filter::{Capture, Filter};
    use gmv_domain::info::media_info::{MediaConfig, OutputAudioCodec, TranscodeConfig};
    use gmv_domain::info::media_info_ext::MediaExt;
    use gmv_domain::info::output::{HlsFmp4Output, HlsPlaylistProfile, HttpFlvOutput, OutputKind};
    use gmv_protocol::common::v1::ErrorDetail;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    fn observation() -> UnknownStreamObservation {
        UnknownStreamObservation {
            ssrc: 200_000_001,
            remote_addr: "127.0.0.1:9000".parse::<SocketAddr>().unwrap(),
            protocol: "UDP".to_string(),
            first_seen_at_ms: 1_000,
            last_seen_at_ms: 1_000,
            packet_count: 1,
            last_notify_at_ms: 0,
        }
    }

    #[test]
    fn unknown_stream_requires_duration_and_packet_count() {
        let mut observation = observation();
        assert!(!observation.observe(1_500));
        assert!(observation.observe(3_000));
    }

    #[test]
    fn unknown_stream_notification_is_cooled_down() {
        let mut observation = observation();
        assert!(!observation.observe(1_500));
        assert!(observation.observe(3_000));
        assert!(!observation.observe(3_001));
        assert!(observation.observe(3_000 + UNKNOWN_STREAM_COOLDOWN_MS));
    }

    #[test]
    fn unknown_stream_observation_expires_after_idle_window() {
        let observation = observation();
        assert!(observation.idle_ms(1_000 + UNKNOWN_STREAM_EXPIRE_MS) >= UNKNOWN_STREAM_EXPIRE_MS);
    }

    #[test]
    fn stream_config_waits_for_both_rtp_and_media_ext() {
        let origin = Some((
            "127.0.0.1:9000".parse::<SocketAddr>().unwrap(),
            Protocol::UDP,
        ));
        let mut media_ext = MediaExt::default();
        media_ext.type_code = 96;

        assert!(!stream_config_ready(None, origin));
        assert!(!stream_config_ready(Some(&media_ext), None));
        assert!(stream_config_ready(Some(&media_ext), origin));
    }

    #[test]
    fn shared_pipeline_ignores_muxer_but_rejects_codec_transcode_or_filter_changes() {
        let transcode = Some(TranscodeConfig {
            audio_codec: Some(OutputAudioCodec::Aac),
        });
        let converter = ConverterLayer::new(
            Some(Codec::H264),
            transcode.clone(),
            Filter::default(),
            &OutputKind::HlsFmp4(HlsFmp4Output {
                fmt: Default::default(),
                playlist_profile: HlsPlaylistProfile::Standard,
            }),
        );
        let mut requested = MediaConfig {
            ssrc: 200_000_021,
            stream_id: "shared-pipeline".to_string(),
            in_wait_timeout: None,
            out_idle_timeout: None,
            codec: Some(Codec::H264),
            transcode,
            filter: Filter::default(),
            output: OutputKind::HttpFlv(HttpFlvOutput {
                fmt: Default::default(),
            }),
            session_hook_endpoint: None,
        };

        assert!(shared_pipeline_matches(&converter, &requested));

        requested.codec = Some(Codec::H265);
        assert!(!shared_pipeline_matches(&converter, &requested));
        requested.codec = Some(Codec::H264);
        requested.transcode = None;
        assert!(!shared_pipeline_matches(&converter, &requested));
        requested.transcode = converter.transcode.clone();
        requested.filter = Filter {
            capture: Some(Capture {}),
        };
        assert!(!shared_pipeline_matches(&converter, &requested));
    }

    #[test]
    fn ready_output_metadata_requires_actual_mime_codec() {
        let mut metadata = OutputMediaMetadata {
            state: OutputRuntimeState::Ready,
            ..Default::default()
        };
        assert!(!output_media_metadata_is_valid(&metadata));

        metadata.mime_codec = "video/mp4; codecs=\"hvc1.1.6.L123.B0\"".to_string();
        assert!(output_media_metadata_is_valid(&metadata));
        assert!(output_media_metadata_is_valid(
            &OutputMediaMetadata::default()
        ));
    }

    #[test]
    fn shared_hls_muxer_failure_marks_each_logical_output() {
        let mut metadata = HashMap::from([
            ("hls".to_string(), OutputMediaMetadata::default()),
            ("ll_hls".to_string(), OutputMediaMetadata::default()),
        ]);
        mark_output_media_metadata_failed(
            &mut metadata,
            &["hls", "ll_hls"],
            &ErrorDetail {
                code: "output_format_unsupported".to_string(),
                message: "unsupported codec".to_string(),
                metadata: HashMap::new(),
            },
        );

        for output_type in ["hls", "ll_hls"] {
            let output = &metadata[output_type];
            assert_eq!(output.state, OutputRuntimeState::Failed);
            let failure = output.failure.as_ref().unwrap();
            assert_eq!(failure.code, "output_format_unsupported");
            assert_eq!(failure.metadata["output_type"], output_type);
        }
    }

    #[test]
    fn media_start_is_claimed_once() {
        let channel = RtpChannel::new(Arc::from("stream-a"), None);
        assert!(!channel.media_started.swap(true, Ordering::AcqRel));
        assert!(channel.media_started.swap(true, Ordering::AcqRel));
    }

    #[test]
    fn late_output_metadata_update_is_idempotent_after_finalize() {
        let stream_metadata_map: DashMap<Arc<str>, StreamMetadata> = DashMap::new();

        assert!(!update_output_media_metadata_if_present(
            &stream_metadata_map,
            "finalized-stream",
            "flv",
            OutputMediaMetadata::default(),
        ));
        assert!(!update_actual_media_profile_if_present(
            &stream_metadata_map,
            "finalized-stream",
            ActualMediaProfile::default(),
        ));
    }

    #[test]
    fn finalized_rtp_channel_rejects_late_packets() {
        let channel = RtpChannel::new(Arc::from("stream-finalizing"), None);
        channel.wait_sign_in.store(false, Ordering::Release);
        let origin = (
            "127.0.0.1:9000".parse::<SocketAddr>().unwrap(),
            Protocol::UDP,
        );

        channel.refresh(200_000_011, 96, origin).unwrap();
        assert_eq!(channel.packet_count.load(Ordering::Acquire), 1);

        channel.accepting.store(false, Ordering::Release);
        assert!(channel.refresh(200_000_011, 96, origin).is_err());
        assert_eq!(channel.packet_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn muxer_events_use_the_context_event_channel() {
        let message_bus = TypedMessageBus::new();
        let mut receiver = message_bus.sub_type_channel::<ContextEvent>().unwrap();

        publish_muxer_event(&message_bus, MuxerEvent::Close(MuxerEnum::HlsMp4)).unwrap();

        assert!(matches!(
            receiver.try_recv().unwrap(),
            ContextEvent::Muxer(MuxerEvent::Close(MuxerEnum::HlsMp4))
        ));
    }

    #[test]
    fn live_outputs_can_reopen_after_idle_close() {
        for output_type in ["flv", "fmp4", "hls", "ll_hls"] {
            let (_, output_kind, output_enum, _) = live_output_contract(output_type).unwrap();
            let mut output = OutputLayer::new(output_kind.clone());
            let mut muxer = MuxerLayer::new(&output_kind);

            assert!(close_output_layers(&mut output, &mut muxer, output_enum));
            assert!(!output.contains(output_enum));
            assert!(output.put_if_absent(output_kind.clone()));
            assert!(output.contains(output_enum));
            muxer.put_if_absent(&output_kind);

            assert!(
                muxer
                    .get_rx(MuxerEnum::from_output_enum(output_enum))
                    .is_ok(),
                "{output_type} muxer should reopen after idle close"
            );
        }
    }

    #[test]
    fn hls_profiles_share_muxer_but_keep_distinct_playlist_endpoints() {
        let (_, standard, standard_enum, standard_suffix) = live_output_contract("hls").unwrap();
        let (_, low_latency, low_latency_enum, low_latency_suffix) =
            live_output_contract("ll_hls").unwrap();

        assert_eq!(standard_enum, low_latency_enum);
        assert_eq!(standard_suffix, "m3u8");
        assert_eq!(low_latency_suffix, "ll.m3u8");
        assert!(matches!(
            standard,
            OutputKind::HlsFmp4(HlsFmp4Output {
                playlist_profile: HlsPlaylistProfile::Standard,
                ..
            })
        ));
        assert!(matches!(
            low_latency,
            OutputKind::HlsFmp4(HlsFmp4Output {
                playlist_profile: HlsPlaylistProfile::LowLatency,
                ..
            })
        ));
    }
}
