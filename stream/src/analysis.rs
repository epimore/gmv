use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use base::{
    bytes::{Bytes, BytesMut},
    tokio::sync::broadcast,
};
use gmv_protocol::stream::v1::{
    CaptureTimeConfidence, EncodedVideoSample, VideoBitstreamFormat, VideoCodec, VideoGapReason,
    VideoSample, VideoTimeBase, video_sample,
};
use parking_lot::Mutex;
use rsmpeg::ffi::{self, AVCodecParameters, AVPacket, AVRational};

use crate::{
    media::{context::utils::codecpar::for_each_nalu_annexb, rtp::RtpReadControl},
    state::register::Register,
};

mod service;

pub(crate) use service::Config;

const MAX_ENCODED: usize = 2 * 1024 * 1024;
const MAX_PARAMETER_SETS: usize = 64 * 1024;
const MEDIA_AGE_MS: i64 = 2_000;
const QUEUE_SAMPLES: usize = 4;
type Key = (String, u64);
static SOURCES: OnceLock<Mutex<HashMap<Key, Weak<MediaFeed>>>> = OnceLock::new();

struct MediaFeed {
    encoded: broadcast::Sender<VideoSample>,
    decoded_sequence: Arc<AtomicU64>,
    profile: Mutex<Option<(VideoCodec, u32, u32)>>,
}

pub(crate) struct Producer {
    key: Key,
    feed: Arc<MediaFeed>,
    read_control: Arc<RtpReadControl>,
    loss_epoch: u64,
    parameter_sets: [Bytes; 3],
    revision: u64,
    sequence: u64,
    gap: VideoGapReason,
    video_format: Option<(i32, u32, u32)>,
}

impl Producer {
    pub(crate) fn attach(id: &str, ssrc: u32, read_control: Arc<RtpReadControl>) -> Option<Self> {
        let sources = SOURCES.get()?;
        let observation = Register::stream_runtime_observation(id)?;
        if observation.ssrc != ssrc || observation.closing {
            return None;
        }
        let key = (id.to_string(), observation.lifecycle_generation);
        let feed = Arc::new(MediaFeed {
            encoded: broadcast::channel(QUEUE_SAMPLES).0,
            decoded_sequence: Arc::default(),
            profile: Mutex::default(),
        });
        sources.lock().insert(key.clone(), Arc::downgrade(&feed));
        Some(Self {
            key,
            feed,
            read_control,
            loss_epoch: 0,
            parameter_sets: Default::default(),
            revision: 0,
            sequence: 0,
            gap: VideoGapReason::Unspecified,
            video_format: None,
        })
    }

    /// Called with a live demuxer packet and codec parameter snapshot.
    pub(crate) unsafe fn observe(
        &mut self,
        packet: &AVPacket,
        params: &AVCodecParameters,
        base: AVRational,
    ) {
        let codec = match params.codec_id {
            ffi::AVCodecID_AV_CODEC_ID_H264 => VideoCodec::H264,
            ffi::AVCodecID_AV_CODEC_ID_HEVC => VideoCodec::H265,
            _ => return,
        };
        *self.feed.profile.lock() = Some((
            codec,
            params.width.max(0) as u32,
            params.height.max(0) as u32,
        ));
        if base.num <= 0 || base.den <= 0 {
            return;
        }
        let format = (codec as i32, base.num as u32, base.den as u32);
        if self
            .video_format
            .replace(format)
            .is_some_and(|previous| previous != format)
        {
            self.parameter_sets = Default::default();
            self.gap = VideoGapReason::FormatChange;
        }
        let loss_epoch = self.read_control.video_loss_epoch.load(Ordering::Relaxed);
        if loss_epoch != self.loss_epoch || packet.flags & ffi::AV_PKT_FLAG_CORRUPT as i32 != 0 {
            self.loss_epoch = loss_epoch;
            self.gap = VideoGapReason::UpstreamLoss;
            return;
        }
        if packet.data.is_null() || packet.size <= 0 || packet.size as usize > MAX_ENCODED {
            self.gap = VideoGapReason::UpstreamLoss;
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(packet.data, packet.size as usize) };
        if !bytes.starts_with(&[0, 0, 1]) && !bytes.starts_with(&[0, 0, 0, 1]) {
            self.gap = VideoGapReason::FormatChange;
            return;
        }
        let before = self.parameter_sets.clone();
        if !params.extradata.is_null()
            && (1..=MAX_PARAMETER_SETS as i32).contains(&params.extradata_size)
            && self.parameter_sets[0].is_empty()
        {
            let extradata = unsafe {
                std::slice::from_raw_parts(params.extradata, params.extradata_size as usize)
            };
            for_each_nalu_annexb(extradata, |nal| {
                self.remember(codec, nal);
            });
        }
        let mut random_access = false;
        let mut has_picture = false;
        for_each_nalu_annexb(bytes, |nal| {
            let kind = self.remember(codec, nal);
            match codec {
                VideoCodec::H264 => {
                    random_access |= kind == 5;
                    has_picture |= (1..=5).contains(&kind);
                }
                VideoCodec::H265 => {
                    random_access |= (16..=21).contains(&kind);
                    has_picture |= kind <= 31;
                }
                VideoCodec::Unspecified => {}
            }
        });
        if before != self.parameter_sets || self.revision == 0 {
            if self.revision != 0 {
                self.gap = VideoGapReason::FormatChange;
            }
            self.revision += 1;
        }
        if !has_picture {
            return;
        }
        self.sequence += 1;
        if self.feed.encoded.receiver_count() == 0 {
            return;
        }
        let count = if codec == VideoCodec::H264 { 2 } else { 3 };
        let sets = &self.parameter_sets[..count];
        if sets.iter().any(Bytes::is_empty)
            || packet.pts == ffi::AV_NOPTS_VALUE
            || packet.dts == ffi::AV_NOPTS_VALUE
        {
            self.gap = VideoGapReason::UpstreamLoss;
            return;
        }
        let mut parameters = BytesMut::new();
        if random_access {
            for nal in sets {
                parameters.extend_from_slice(&[0, 0, 0, 1]);
                parameters.extend_from_slice(nal);
            }
        }
        let observed = now_ms();
        let sample = VideoSample {
            version: 1,
            input_generation: self.key.1,
            sequence: self.sequence,
            pts: Some(packet.pts),
            time_base: Some(VideoTimeBase {
                numerator: format.1,
                denominator: format.2,
            }),
            capture_time_confidence: CaptureTimeConfidence::Unspecified as i32,
            observed_at_epoch_ms: observed,
            expires_at_epoch_ms: observed + MEDIA_AGE_MS,
            gap_reason: std::mem::replace(&mut self.gap, VideoGapReason::Unspecified) as i32,
            payload_length: bytes.len() as u32,
            payload: Bytes::copy_from_slice(bytes),
            format: Some(video_sample::Format::Encoded(EncodedVideoSample {
                codec: codec as i32,
                profile: params.profile,
                bitstream_format: VideoBitstreamFormat::AnnexB as i32,
                parameter_revision: self.revision,
                parameter_sets: parameters.freeze(),
                random_access,
                dts: packet.dts,
            })),
            ..VideoSample::default()
        };
        // A disappearing last subscriber has no effect on the demuxer.
        if self.feed.encoded.send(sample).is_err() {}
    }

    fn remember(&mut self, codec: VideoCodec, nal: &[u8]) -> u8 {
        let (kind, index) = if codec == VideoCodec::H264 {
            let kind = nal[0] & 31;
            (kind, kind.checked_sub(7).filter(|index| *index < 2))
        } else {
            let kind = (nal[0] >> 1) & 63;
            (kind, kind.checked_sub(32).filter(|index| *index < 3))
        };
        if let Some(index) = index
            && nal.len() < MAX_PARAMETER_SETS / 3
            && self.parameter_sets[index as usize] != nal
        {
            self.parameter_sets[index as usize] = Bytes::copy_from_slice(nal);
        }
        kind
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        if let Some(sources) = SOURCES.get() {
            let mut sources = sources.lock();
            if sources
                .get(&self.key)
                .is_some_and(|weak| weak.ptr_eq(&Arc::downgrade(&self.feed)))
            {
                sources.remove(&self.key);
            }
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
