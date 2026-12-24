use super::*;
use crate::media::context::utils::codecpar::for_each_nalu_annexb;
use base::bytes::{Bytes, BytesMut};
use rsmpeg::ffi::{self, AVCodecParameters, AVPacket};
use std::sync::{LazyLock, Weak};

type Key = (String, u64);
static FEEDS: LazyLock<Mutex<HashMap<Key, Weak<Feed>>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    H264,
    H265,
    Pcma,
    Pcmu,
    Opus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListenCodec {
    Pcma,
    Pcmu,
    Aac { index: u8, channels: u8 },
}

#[derive(Clone)]
pub(super) struct Frame {
    pub kind: Kind,
    pub clock: &'static str,
    pub pts: Duration,
    pub at: Instant,
    pub key: bool,
    pub data: Bytes,
}

struct Feed {
    send: broadcast::Sender<Frame>,
    video: Mutex<Option<Kind>>,
    aac: aac::Worker,
}

pub(super) fn subscribe(id: &str, generation: u64) -> Option<(Kind, broadcast::Receiver<Frame>)> {
    let feed = FEEDS.lock().get(&(id.to_owned(), generation))?.upgrade()?;
    let kind = (*feed.video.lock())?;
    Some((kind, feed.send.subscribe()))
}

pub(crate) struct Producer {
    key: Key,
    feed: Arc<Feed>,
    sets: [Bytes; 3],
}

impl Producer {
    pub(crate) fn attach(ssrc: u32) -> Option<Self> {
        if Register::get_server_conf().rtc.is_none() {
            return None;
        }
        let id = Register::stream_id_by_ssrc(ssrc)?;
        let observation = Register::stream_runtime_observation(&id)?;
        if observation.ssrc != ssrc || observation.closing {
            return None;
        }
        let key = (id.to_string(), observation.lifecycle_generation);
        let feed = Arc::new(Feed {
            send: broadcast::channel(16).0,
            video: Mutex::default(),
            aac: Default::default(),
        });
        FEEDS.lock().insert(key.clone(), Arc::downgrade(&feed));
        Some(Self {
            key,
            feed,
            sets: Default::default(),
        })
    }

    pub(crate) fn listen(
        id: &str,
        key: u32,
        codec: ListenCodec,
        pts: Duration,
        data: &[u8],
        mapped: bool,
    ) {
        let Some(state) =
            Register::stream_runtime_observation(id).filter(|s| s.ssrc == key && !s.closing)
        else {
            return;
        };
        let feed = FEEDS
            .lock()
            .get(&(id.to_owned(), state.lifecycle_generation))
            .and_then(Weak::upgrade);
        if let Some(feed) = feed
            && feed.send.receiver_count() > 0
        {
            let clock = if mapped { "RTCP_SR" } else { "ARRIVAL" };
            let kind = match codec {
                ListenCodec::Pcma => Kind::Pcma,
                ListenCodec::Pcmu => Kind::Pcmu,
                ListenCodec::Aac { index, channels } => {
                    if let Some(packet) = aac::wrap(index, channels, data) {
                        feed.aac.push(&feed.send, pts, packet, clock)
                    }
                    return;
                }
            };
            let _ = feed.send.send(Frame {
                kind,
                clock,
                pts,
                at: Instant::now(),
                key: false,
                data: Bytes::copy_from_slice(data),
            });
        }
    }

    pub(crate) unsafe fn observe(
        &mut self,
        packet: &AVPacket,
        params: &AVCodecParameters,
        pts: i64,
    ) {
        if packet.data.is_null()
            || !(1..=2_097_152).contains(&packet.size)
            || packet.flags & ffi::AV_PKT_FLAG_CORRUPT as i32 != 0
        {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(packet.data, packet.size as usize) };
        let kind = match params.codec_id {
            ffi::AVCodecID_AV_CODEC_ID_AAC => {
                if self.feed.send.receiver_count() == 0 {
                    return;
                }
                let packet = if let Some((rate, channels)) = aac::format(bytes) {
                    (rate == params.sample_rate && channels == params.ch_layout.nb_channels)
                        .then(|| bytes.to_vec())
                } else if params.extradata_size == 2
                    && !params.extradata.is_null()
                    && !bytes.starts_with(&[0xff])
                {
                    let asc = unsafe {
                        u16::from_be_bytes([*params.extradata, *params.extradata.add(1)])
                    };
                    aac::sample_index(params.sample_rate).and_then(|index| {
                        let channels = u8::try_from(params.ch_layout.nb_channels).ok()?;
                        if asc != (2 << 11) | (u16::from(index) << 7) | (u16::from(channels) << 3) {
                            return None;
                        }
                        aac::wrap(index, channels, bytes)
                    })
                } else {
                    None
                };
                if let Some(packet) = packet {
                    self.feed.aac.push(
                        &self.feed.send,
                        Duration::from_micros(pts.max(0) as u64),
                        packet,
                        "SOURCE_PTS",
                    );
                }
                return;
            }
            ffi::AVCodecID_AV_CODEC_ID_H264 => Kind::H264,
            ffi::AVCodecID_AV_CODEC_ID_HEVC => Kind::H265,
            ffi::AVCodecID_AV_CODEC_ID_PCM_ALAW => Kind::Pcma,
            ffi::AVCodecID_AV_CODEC_ID_PCM_MULAW => Kind::Pcmu,
            _ => return,
        };
        let mut key = false;
        let data = if matches!(kind, Kind::H264 | Kind::H265) {
            if self
                .feed
                .video
                .lock()
                .replace(kind)
                .is_some_and(|old| old != kind)
            {
                self.sets = Default::default()
            }
            if !bytes.starts_with(&[0, 0, 1]) && !bytes.starts_with(&[0, 0, 0, 1]) {
                return;
            }
            if self.sets[0].is_empty()
                && !params.extradata.is_null()
                && (1..=65536).contains(&params.extradata_size)
            {
                let extra = unsafe {
                    std::slice::from_raw_parts(params.extradata, params.extradata_size as usize)
                };
                self.video(kind, extra);
            }
            key = self.video(kind, bytes);
            if self.feed.send.receiver_count() == 0 {
                return;
            }
            if key {
                let count = if kind == Kind::H264 { 2 } else { 3 };
                let mut data = BytesMut::new();
                for set in &self.sets[..count] {
                    if set.is_empty() {
                        return;
                    }
                    data.extend_from_slice(&[0, 0, 0, 1]);
                    data.extend_from_slice(set);
                }
                data.extend_from_slice(bytes);
                data.freeze()
            } else {
                Bytes::copy_from_slice(bytes)
            }
        } else {
            if self.feed.send.receiver_count() == 0
                || params.sample_rate != 8000
                || params.ch_layout.nb_channels != 1
                || bytes.len() > 1200
            {
                return;
            }
            Bytes::copy_from_slice(bytes)
        };
        let _ = self.feed.send.send(Frame {
            kind,
            clock: "SOURCE_PTS",
            pts: Duration::from_micros(pts.max(0) as u64),
            at: Instant::now(),
            key,
            data,
        });
    }

    fn video(&mut self, kind: Kind, data: &[u8]) -> bool {
        let mut key = false;
        for_each_nalu_annexb(data, |nal| {
            let index = if kind == Kind::H264 {
                let n = nal[0] & 31;
                key |= n == 5;
                n.checked_sub(7).filter(|&x| x < 2)
            } else {
                let n = (nal[0] >> 1) & 63;
                key |= (16..=21).contains(&n);
                n.checked_sub(32).filter(|&x| x < 3)
            };
            if let Some(i) = index
                && nal.len() <= 21845
                && self.sets[i as usize] != nal
            {
                self.sets[i as usize] = Bytes::copy_from_slice(nal);
            }
        });
        key
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        let mut feeds = FEEDS.lock();
        if feeds
            .get(&self.key)
            .is_some_and(|f| f.ptr_eq(&Arc::downgrade(&self.feed)))
        {
            feeds.remove(&self.key);
        }
    }
}
