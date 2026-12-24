use super::{
    feed::{Frame, Kind},
    *,
};
use opus::{Application, Channels, Encoder};
use rsmpeg::{
    avcodec::{AVCodec, AVCodecContext, AVPacket},
    avutil::av_get_default_channel_layout,
    ffi,
    swresample::SwrContext,
};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};

// One AAC-LC raw block, no CRC, no explicit frequency or program configuration.
pub(super) fn sample_index(rate: i32) -> Option<u8> {
    [48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000]
        .iter()
        .position(|r| *r == rate)
        .and_then(|i| u8::try_from(i + 3).ok())
}

pub(super) fn format(data: &[u8]) -> Option<(i32, i32)> {
    if data.len() <= 7
        || data[0] != 0xff
        || data[1] & 0xf7 != 0xf1
        || data[2] >> 6 != 1
        || data[6] & 3 != 0
    {
        return None;
    }
    let rate = *[48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000]
        .get(((data[2] >> 2) & 15).checked_sub(3)? as usize)?;
    let channels = ((data[2] & 1) << 2) | (data[3] >> 6);
    let len = usize::from(
        (u16::from(data[3] & 3) << 11) | (u16::from(data[4]) << 3) | u16::from(data[5] >> 5),
    );
    (data.len() == len && matches!(channels, 1 | 2)).then_some((rate, channels.into()))
}

pub(super) fn wrap(index: u8, channels: u8, data: &[u8]) -> Option<Vec<u8>> {
    let len = data.len() + 7;
    if !(8..=8191).contains(&len) || !(3..=11).contains(&index) || !matches!(channels, 1 | 2) {
        return None;
    }
    let mut packet = vec![
        0xff,
        0xf1,
        0x40 | (index << 2),
        (channels << 6) | ((len >> 11) as u8),
        (len >> 3) as u8,
        ((len & 7) as u8) << 5 | 31,
        0xfc,
    ];
    packet.extend_from_slice(data);
    Some(packet)
}

struct Block {
    clock: &'static str,
    pts: Duration,
    at: Instant,
    data: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Worker(Mutex<Option<SyncSender<Block>>>);

impl Worker {
    pub(super) fn push(
        &self,
        output: &broadcast::Sender<Frame>,
        pts: Duration,
        data: Vec<u8>,
        clock: &'static str,
    ) {
        let mut slot = self.0.lock();
        let mut block = Block {
            clock,
            pts,
            at: Instant::now(),
            data,
        };
        if let Some(sender) = slot.as_ref() {
            match sender.try_send(block) {
                Ok(()) | Err(TrySendError::Full(_)) => return,
                Err(TrySendError::Disconnected(b)) => block = b,
            }
        }
        let (tx, rx) = sync_channel::<Block>(4);
        let out = output.downgrade();
        if std::thread::Builder::new()
            .name("rtc-aac".into())
            .spawn(move || {
                let mut pipeline: Option<Pipeline> = None;
                while let Ok(b) = rx.recv_timeout(Duration::from_secs(1)) {
                    let Some(output) = out.upgrade().filter(|o| o.receiver_count() > 0) else {
                        break;
                    };
                    if b.at.elapsed() > Duration::from_millis(250) {
                        pipeline = None;
                        continue;
                    }
                    let Some(layout) = format(&b.data) else {
                        continue;
                    };
                    if pipeline.as_ref().is_none_or(|p| {
                        p.layout != layout || p.expected.abs_diff(b.pts) > Duration::from_millis(5)
                    }) {
                        pipeline = Pipeline::new(layout, b.pts);
                    }
                    if let Some(p) = pipeline.as_mut()
                        && p.process(b, &output).is_none()
                    {
                        pipeline = None
                    }
                }
            })
            .is_ok()
        {
            let _ = tx.try_send(block);
            *slot = Some(tx);
        }
    }
}

struct Pipeline {
    layout: (i32, i32),
    decoder: AVCodecContext,
    resampler: SwrContext,
    encoder: Encoder,
    expected: Duration,
    next: Duration,
    pending: Vec<i16>,
}
impl Pipeline {
    fn new(layout: (i32, i32), pts: Duration) -> Option<Self> {
        let codec = AVCodec::find_decoder(ffi::AVCodecID_AV_CODEC_ID_AAC)?;
        let mut decoder = AVCodecContext::new(&codec);
        decoder.open(None).ok()?;
        let mut resampler = SwrContext::new(
            av_get_default_channel_layout(1) as u64,
            ffi::AVSampleFormat_AV_SAMPLE_FMT_S16,
            48000,
            av_get_default_channel_layout(layout.1) as u64,
            ffi::AVSampleFormat_AV_SAMPLE_FMT_FLTP,
            layout.0,
        )?;
        resampler.init().ok()?;
        let mut encoder = Encoder::new(48000, Channels::Mono, Application::Audio).ok()?;
        encoder.set_bitrate(opus::Bitrate::Bits(32000)).ok()?;
        Some(Self {
            layout,
            decoder,
            resampler,
            encoder,
            expected: pts,
            next: pts,
            pending: Vec::with_capacity(7200),
        })
    }
    fn process(&mut self, b: Block, output: &broadcast::Sender<Frame>) -> Option<()> {
        let mut packet = AVPacket::new();
        // av_new_packet supplies the zero padding required by the native decoder.
        unsafe {
            if ffi::av_new_packet(packet.as_mut_ptr(), b.data.len().try_into().ok()?) < 0 {
                return None;
            }
            std::ptr::copy_nonoverlapping(b.data.as_ptr(), packet.data, b.data.len());
        }
        self.decoder.send_packet(Some(&packet)).ok()?;
        let frame = self.decoder.receive_frame().ok()?;
        if (frame.sample_rate, frame.ch_layout.nb_channels) != self.layout
            || frame.nb_samples != 1024
            || frame.format != ffi::AVSampleFormat_AV_SAMPLE_FMT_FLTP
            || self.decoder.profile != ffi::FF_PROFILE_AAC_LOW as i32
        {
            return None;
        }
        let mut samples = [0i16; 6400];
        let mut dst = samples.as_mut_ptr().cast::<u8>();
        let count = unsafe {
            self.resampler.convert_raw(
                &mut dst,
                samples.len() as i32,
                frame.extended_data.cast(),
                frame.nb_samples,
            )
        }
        .ok()?;
        self.pending.extend_from_slice(&samples[..count as usize]);
        self.expected = b.pts + Duration::from_secs_f64(1024.0 / self.layout.0 as f64);
        let mut chunks = self.pending.chunks_exact(960);
        for chunk in chunks.by_ref() {
            let data = self.encoder.encode_vec(chunk, 1200).ok()?;
            output
                .send(Frame {
                    kind: Kind::Opus,
                    clock: b.clock,
                    pts: self.next,
                    at: b.at,
                    key: false,
                    data: data.into(),
                })
                .ok()?;
            self.next += Duration::from_millis(20);
        }
        self.pending
            .drain(..self.pending.len() - chunks.remainder().len());
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lc_to_mono_opus_keeps_partial_samples_and_source_time() {
        let (output, mut frames) = broadcast::channel(16);
        let data = wrap(8, 1, &[1, 24, 32, 7]).unwrap();
        let mut p = Pipeline::new(format(&data).unwrap(), Duration::from_secs(2)).unwrap();
        for _ in 0..4 {
            p.process(
                Block {
                    clock: "SOURCE_PTS",
                    pts: p.expected,
                    at: Instant::now(),
                    data: data.clone(),
                },
                &output,
            )
            .unwrap();
        }
        let mut decoder = opus::Decoder::new(48000, Channels::Mono).unwrap();
        for i in 0..12 {
            let f = frames.try_recv().unwrap();
            assert_eq!(f.pts, Duration::from_millis(2000 + 20 * i));
            assert_eq!(decoder.decode(&f.data, &mut [0; 960], false).unwrap(), 960);
        }
        assert!(frames.try_recv().is_err());
        assert!(p.pending.len() < 960);
    }
    #[test]
    fn drop_invalid_headers_before_decode() {
        let data = wrap(8, 1, &[1, 24, 32, 7]).unwrap();
        for (index, mask) in [(0, 1), (1, 1), (2, 64), (3, 64), (4, 1), (6, 1)] {
            let mut invalid = data.clone();
            invalid[index] ^= mask;
            assert!(format(&invalid).is_none());
        }
    }
}
