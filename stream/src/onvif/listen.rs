use crate::rtc::{ListenCodec, Producer};
use std::time::{Duration, Instant};

pub(super) struct Track {
    payload: u8,
    codec: ListenCodec,
    rate: u32,
    last: Option<(u32, u16, u32, Duration)>,
    video: Clock,
    audio: Clock,
}

pub(super) fn select(sdp: &sdp_types::Session) -> Option<(&str, Track)> {
    // ONVIF RTSP directions are relative to the client. Never SETUP a backchannel.
    let mut tracks = sdp.medias.iter().filter(|m| {
        m.media == "audio"
            && !m
                .attributes
                .iter()
                .chain(&sdp.attributes)
                .any(|a| matches!(a.attribute.as_str(), "sendonly" | "sendrecv" | "inactive"))
    });
    let m = tracks.next()?;
    if tracks.next().is_some() || !matches!(m.proto.as_str(), "RTP/AVP" | "RTP/AVP/TCP") {
        return None;
    }
    let mut controls = m.get_attribute_values("control").ok()?;
    let control = controls.next()??;
    if controls.next().is_some() || control.is_empty() {
        return None;
    }
    let mut formats = m.fmt.split_ascii_whitespace();
    let pt = formats.next()?;
    if formats.next().is_some() {
        return None;
    }
    let payload = pt.parse::<u8>().ok()?;
    let mut maps = m.attributes.iter().filter(|a| a.attribute == "rtpmap");
    let (codec, rate) = if let Some(map) = maps.next() {
        let (number, format) = map.value.as_ref()?.split_once(' ')?;
        if number != pt || maps.next().is_some() {
            return None;
        }
        match format.to_ascii_uppercase().as_str() {
            "PCMA/8000" | "PCMA/8000/1" if payload == 8 || (96..=127).contains(&payload) => {
                (ListenCodec::Pcma, 8000)
            }
            "PCMU/8000" | "PCMU/8000/1" if payload == 0 || (96..=127).contains(&payload) => {
                (ListenCodec::Pcmu, 8000)
            }
            name if (96..=127).contains(&payload) => {
                let mut fmt = m.attributes.iter().filter(|a| a.attribute == "fmtp");
                let (number, params) = fmt.next()?.value.as_ref()?.split_once(' ')?;
                if fmt.next().is_some() || number != pt {
                    return None;
                }
                aac_config(name, params)?
            }
            _ => return None,
        }
    } else {
        match payload {
            8 => (ListenCodec::Pcma, 8000),
            0 => (ListenCodec::Pcmu, 8000),
            _ => return None,
        }
    };
    Some((
        control,
        Track {
            payload,
            codec,
            rate,
            last: None,
            video: Clock::default(),
            audio: Clock::default(),
        },
    ))
}

fn aac_config(name: &str, params: &str) -> Option<(ListenCodec, u32)> {
    let mut fields = name.strip_prefix("MPEG4-GENERIC/")?.split('/');
    let rate = fields.next()?.parse::<u32>().ok()?;
    let channels = fields.next().unwrap_or("1").parse::<u8>().ok()?;
    if fields.next().is_some() || !matches!(channels, 1 | 2) {
        return None;
    }
    let lower = params.to_ascii_lowercase();
    let mut values = std::collections::HashMap::new();
    for field in lower.trim_end_matches(';').split(';') {
        let (key, val) = field.trim().split_once('=')?;
        if values.insert(key, val).is_some() {
            return None;
        }
        match (key, val) {
            ("mode", "aac-hbr")
            | ("sizelength", "13")
            | ("indexlength" | "indexdeltalength", "3")
            | ("streamtype", "5")
            | ("constantduration", "1024")
            | ("profile-level-id" | "config", _) => {}
            _ => return None,
        }
    }
    if !["mode", "sizelength", "indexlength", "indexdeltalength"]
        .iter()
        .all(|k| values.contains_key(k))
    {
        return None;
    }
    let hex = values.get("config")?;
    if hex.len() != 4 || !hex.bytes().all(|x| x.is_ascii_hexdigit()) {
        return None;
    }
    let config = u16::from_str_radix(hex, 16).ok()?;
    let index = ((config >> 7) & 15) as u8;
    if config >> 11 != 2
        || config & 127 != u16::from(channels) << 3
        || [48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000]
            .get(index.checked_sub(3)? as usize)
            != Some(&rate)
    {
        return None;
    }
    Some((ListenCodec::Aac { index, channels }, rate))
}

fn access_unit(data: &[u8], marker: bool) -> Option<&[u8]> {
    let (&[0, 16, hi, lo], body) = data.split_first_chunk::<4>()? else {
        return None;
    };
    (marker && !body.is_empty() && usize::from(u16::from_be_bytes([hi, lo])) == body.len() * 8)
        .then_some(body)
}

#[derive(Clone, Copy)]
struct Report {
    ntp: i64,
    rtp: u32,
    at: Instant,
}

#[derive(Default)]
struct Clock {
    report: Option<Report>,
    consistent: bool,
}

fn ticks(new: u32, old: u32, rate: u32) -> i64 {
    i64::from(new.wrapping_sub(old) as i32) * 1_000_000 / i64::from(rate)
}

impl Clock {
    fn observe(&mut self, data: &[u8], ssrc: u32, rate: u32, at: Instant) {
        if data.len() < 28
            || data[0] & 0xe0 != 0x80
            || data[1] != 200
            || data[4..8] != ssrc.to_be_bytes()
        {
            return;
        }
        let size = 4 * (1 + usize::from(u16::from_be_bytes([data[2], data[3]])));
        if size != 28 + 24 * usize::from(data[0] & 31) || size > data.len() {
            return;
        }
        let ntp = u64::from_be_bytes(data[8..16].try_into().unwrap());
        if ntp == 0 {
            return;
        }
        let ntp = ((u128::from(ntp) * 1_000_000) >> 32) as i64;
        let rtp = u32::from_be_bytes(data[16..20].try_into().unwrap());
        if let Some(old) = self.report {
            if old.ntp == ntp && old.rtp == rtp {
                return;
            }
            let delta = ntp - old.ntp;
            self.consistent = (100_000..=15_000_000).contains(&delta)
                && ticks(rtp, old.rtp, rate).abs_diff(delta) <= 5_000
                && (at.duration_since(old.at).as_micros() as i64).abs_diff(delta) < 500_000;
        }
        self.report = Some(Report { ntp, rtp, at });
    }
    fn current(&self, now: Instant) -> Option<Report> {
        self.report
            .filter(|r| self.consistent && now.duration_since(r.at) < Duration::from_secs(15))
    }
}

impl Track {
    pub(super) fn video_report(&mut self, data: &[u8], ssrc: u32) {
        self.video.observe(data, ssrc, 90000, Instant::now());
    }
    pub(super) fn audio_report(&mut self, data: &[u8]) {
        if let Some((ssrc, ..)) = self.last {
            self.audio.observe(data, ssrc, self.rate, Instant::now())
        }
    }
    fn mapped(&self, first: u32, ts: u32, now: Instant, elapsed: Duration) -> Option<Duration> {
        let v = self.video.current(now)?;
        let a = self.audio.current(now)?;
        let offset = a.ntp - v.ntp + ticks(ts, a.rtp, self.rate);
        if offset.unsigned_abs() > 16_000_000 {
            return None;
        }
        // Unwrap the 90 kHz counter around the current video epoch, including long sessions.
        let elapsed_us = i64::try_from(elapsed.as_micros()).ok()?;
        let expected = first.wrapping_add((elapsed.as_micros() * 9 / 100) as u32);
        let pts = elapsed_us + ticks(v.rtp, expected, 90000) + offset;
        (pts >= 0 && pts.abs_diff(elapsed_us) <= 500_000).then(|| Duration::from_micros(pts as u64))
    }
    pub(super) fn receive(
        &mut self,
        data: &[u8],
        start: Instant,
        first: Option<u32>,
        id: &str,
        key: u32,
    ) {
        let Ok(packet) = rtp_types::RtpPacket::parse(data) else {
            return;
        };
        if packet.payload_type() != self.payload || !(1..=1200).contains(&packet.payload_len()) {
            return;
        }
        let offset = packet.payload_offset();
        let mut body = &data[offset..offset + packet.payload_len()];
        if matches!(self.codec, ListenCodec::Aac { .. }) {
            let Some(au) = access_unit(body, packet.marker_bit()) else {
                return;
            };
            body = au;
        }
        let (ssrc, seq, ts) = (packet.ssrc(), packet.sequence_number(), packet.timestamp());
        let at = Instant::now();
        let now = at.duration_since(start);
        let mapped = first.and_then(|origin| self.mapped(origin, ts, at, now));
        let pts = if let Some((old, n, t, at)) = self.last {
            let delta = ts.wrapping_sub(t);
            if old != ssrc || !(1..32768).contains(&seq.wrapping_sub(n)) || delta == 0 {
                return;
            }
            let next =
                at + Duration::from_nanos(u64::from(delta) * 1_000_000_000 / u64::from(self.rate));
            if next.abs_diff(now) > Duration::from_millis(500) {
                if now <= at {
                    return;
                }
                self.audio = Clock::default();
                self.last = Some((ssrc, seq, ts, now));
                return;
            }
            if let Some(target) = mapped {
                let correction = target.abs_diff(next).min(Duration::from_micros(500));
                if target > next {
                    next + correction
                } else {
                    next.saturating_sub(correction)
                        .max(at + Duration::from_nanos(1))
                }
            } else {
                next
            }
        } else {
            now
        };
        self.last = Some((ssrc, seq, ts, pts));
        Producer::listen(id, key, self.codec, pts, body, mapped.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_reports_require_current_consistent_ssrc_and_handle_wrap() {
        let mut track = Track {
            payload: 8,
            codec: ListenCodec::Pcma,
            rate: 8000,
            last: None,
            video: Clock::default(),
            audio: Clock::default(),
        };
        let start = Instant::now();
        let report = |ssrc: u32, seconds: u32, rtp: u32| {
            let mut bytes = [0; 28];
            bytes[..4].copy_from_slice(&[128, 200, 0, 6]);
            bytes[4..8].copy_from_slice(&ssrc.to_be_bytes());
            bytes[8..12].copy_from_slice(&seconds.to_be_bytes());
            bytes[16..20].copy_from_slice(&rtp.to_be_bytes());
            bytes
        };
        let origin = u32::MAX - 45_000;
        let sec = Duration::from_secs(1);
        track.video.observe(&report(1, 10, origin), 1, 90000, start);
        track
            .audio
            .observe(&report(2, 10, u32::MAX - 3999), 2, 8000, start);
        track.video.observe(
            &report(1, 11, origin.wrapping_add(90000)),
            1,
            90000,
            start + sec,
        );
        track
            .audio
            .observe(&report(3, 11, 4000), 2, 8000, start + sec);
        track
            .audio
            .observe(&report(2, 11, 4000)[..24], 2, 8000, start + sec);
        assert!(track.mapped(origin, 4000, start + sec, sec).is_none());
        track
            .audio
            .observe(&report(2, 11, 4000), 2, 8000, start + sec);
        assert_eq!(
            track.mapped(origin, 4160, start + sec, sec),
            Some(Duration::from_millis(1020))
        );
        assert!(track.mapped(origin, 4160, start + sec * 17, sec).is_none());
        track
            .audio
            .observe(&report(2, 12, 80), 2, 8000, start + sec * 2);
        assert!(track.audio.current(start + sec * 2).is_none());
    }
    #[test]
    fn aac_hbr_requires_matching_lc_and_a_complete_single_access_unit() {
        let fmt = "mode=AAC-hbr;sizeLength=13;indexLength=3;indexDeltaLength=3;config=1408";
        let name = "MPEG4-GENERIC/16000/1";
        assert_eq!(
            aac_config(name, fmt),
            Some((
                ListenCodec::Aac {
                    index: 8,
                    channels: 1
                },
                16000
            ))
        );
        for config in [
            "1208",
            "1410",
            "140c",
            "2c08",
            "1408;config=1408",
            "1408;ctsdeltalength=8",
        ] {
            assert!(aac_config(name, &fmt.replace("1408", config)).is_none());
        }
        assert_eq!(access_unit(&[0, 16, 0, 8, 1], true), Some(&[1][..]));
        assert!(access_unit(&[0, 16, 0, 8, 1], false).is_none());
        for bad in [
            &[0, 16, 0][..],
            &[0, 16, 0, 9, 1],
            &[0, 16, 0, 16, 1],
            &[0, 32, 0, 8, 1],
        ] {
            assert!(access_unit(bad, true).is_none());
        }
    }

    #[test]
    fn only_one_unambiguous_receive_track_is_admitted() {
        let parse = |body: &str| {
            let text = format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=fixture\r\nt=0 0\r\nm=audio 0 RTP/AVP {body}\r\na=control:mic\r\n"
            );
            let s = sdp_types::Session::parse(text.as_bytes()).unwrap();
            select(&s).map(|(_, track)| track.codec)
        };
        assert_eq!(parse("8"), Some(ListenCodec::Pcma));
        assert_eq!(
            parse("97\r\na=rtpmap:97 PCMU/8000/1\r\na=recvonly"),
            Some(ListenCodec::Pcmu)
        );
        for invalid in [
            "0\r\na=sendonly",
            "8\r\na=inactive",
            "8 0",
            "8\r\na=rtpmap:8 PCMU/8000",
            "8\r\na=control:other",
            "8\r\na=rtpmap:8 PCMA/16000",
            "8\r\na=control:a\r\nm=audio 0 RTP/AVP 0",
        ] {
            assert!(parse(invalid).is_none());
        }
    }
}
