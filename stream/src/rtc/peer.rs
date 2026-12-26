use super::{
    feed::{Frame, Kind},
    *,
};
use base::tokio::net::UdpSocket;
use str0m::{
    Candidate, Event, Input, Output, Rtc,
    change::SdpOffer,
    format::Codec,
    media::Mid,
    net::{Protocol, Receive},
};

pub(super) struct Peer {
    id: String,
    video: Kind,
    state: RtcReply,
    last_seq: u64,
    offer_seq: u64,
    offer_hash: [u8; 32],
    credentials: String,
    answer: String,
    answer_until: Instant,
    timeline: Option<(Duration, Instant)>,
    wait_key: bool,
    counted: bool,
    last_connected: bool,
    event: gmv_protocol::stream::v1::RtcTransportEvent,
    event_sequence: u64,
}

fn validate_offer(text: &str) -> Result<String, Status> {
    let mut lines = text.split("\nm=");
    let session = lines.next().ok_or_else(deny)?;
    if text.lines().any(|s| {
        s.trim_start().starts_with("a=candidate:")
            || s.contains('\r')
            || matches!(s, "a=sendrecv" | "a=sendonly" | "a=inactive" | "a=ice-lite")
    }) || session.lines().any(|s| s.starts_with("m="))
    {
        return Err(deny());
    }
    let mut ice = None;
    let mut fingerprint = None;
    let mut password = None;
    for (i, m) in lines.enumerate() {
        if i > 1
            || !m.starts_with(if i == 0 { "video " } else { "audio " })
            || !m.lines().any(|l| l == format!("a=mid:{i}"))
            || !m.lines().any(|l| l == "a=recvonly")
            || !m.lines().any(|l| l == "a=rtcp-mux")
        {
            return Err(deny());
        }
        for (prefix, slot) in [
            ("a=ice-ufrag:", &mut ice),
            ("a=ice-pwd:", &mut password),
            ("a=fingerprint:sha-256 ", &mut fingerprint),
        ] {
            let mut values = m.lines().filter_map(|l| l.strip_prefix(prefix));
            let value = values.next().filter(|s| !s.is_empty()).ok_or_else(deny)?;
            if values.next().is_some() || slot.replace(value).is_some_and(|old| old != value) {
                return Err(deny());
            }
        }
    }
    let fingerprint = fingerprint.ok_or_else(deny)?;
    if fingerprint.len() != 95
        || !fingerprint
            .split(':')
            .all(|b| b.len() == 2 && b.bytes().all(|x| x.is_ascii_hexdigit()))
    {
        return Err(deny());
    }
    ice.map(str::to_owned).ok_or_else(deny)
}

impl Peer {
    pub(super) fn new(id: String, generation: u64, video: Kind) -> Self {
        Self {
            id,
            video,
            state: RtcReply {
                output_id: uuid::Uuid::new_v4().to_string(),
                input_generation: generation,
                ..Default::default()
            },
            last_seq: 0,
            offer_seq: 0,
            offer_hash: [0; 32],
            credentials: String::new(),
            answer: String::new(),
            answer_until: Instant::now(),
            timeline: None,
            wait_key: true,
            counted: false,
            last_connected: false,
            event: Default::default(),
            event_sequence: 0,
        }
    }

    fn snapshot(&self) -> RtcOutputSnapshot {
        RtcOutputSnapshot {
            output_id: self.state.output_id.clone(),
            input_generation: self.state.input_generation,
            negotiation: self.state.negotiation,
            connected: self.state.connected,
            video_packets: self.state.video_packets,
            audio_packets: self.state.audio_packets,
            observed_at_ms: now_ms(),
            expires_at_ms: self.state.expires_at_ms,
            event_sequence: self.event_sequence,
        }
    }

    pub(super) fn emit_event(&mut self, topic: &'static str) {
        use prost::Message;
        if !self.counted {
            return;
        }
        self.event_sequence += 1;
        self.event.output = Some(self.snapshot());
        crate::guard_integration::enqueue_guard_event(
            topic,
            format!("rtc-{}-{}", self.state.output_id, self.event_sequence),
            gmv_protocol::guard::v1::EventPriority::P2,
            self.event.encode_to_vec(),
        );
    }

    fn command(&mut self, r: RtcRequest, rtc: &mut Rtc) -> Result<RtcReply, Status> {
        let action = r.action();
        let initial = r.negotiation == 1
            && r.output_id.is_empty()
            && matches!(action, RtcAction::Offer | RtcAction::Close);
        if (!initial && r.output_id != self.state.output_id) || r.expires_at_ms <= now_ms() {
            return Err(deny());
        }
        if self.state.closed || (self.state.negotiation > 0 && self.state.expires_at_ms <= now_ms())
        {
            return Err(deny());
        }
        if action == RtcAction::Close {
            if r.sequence <= self.last_seq
                || r.negotiation < self.state.negotiation
                || r.negotiation > self.state.negotiation + 1
            {
                return Err(deny());
            }
            self.state.closed = true;
            self.state.connected = false;
            return Ok(self.state.clone());
        }
        let mut response = self.state.clone();
        match action {
            RtcAction::Offer => {
                let hash: [u8; 32] = Sha256::digest(r.offer.as_bytes()).into();
                if r.negotiation == self.state.negotiation
                    && hash == self.offer_hash
                    && r.sequence == self.offer_seq
                {
                    return Ok(response);
                }
                if r.negotiation != self.state.negotiation + 1 || r.sequence <= self.last_seq {
                    return Err(deny());
                }
                let ice = validate_offer(&r.offer)?;
                if ice == self.credentials {
                    return Err(deny());
                }
                let wanted = if self.video == Kind::H264 {
                    "H264/90000"
                } else {
                    "H265/90000"
                };
                if !r
                    .offer
                    .split("\nm=audio ")
                    .next()
                    .unwrap_or_default()
                    .lines()
                    .any(|line| {
                        line.starts_with("a=rtpmap:")
                            && line
                                .split_whitespace()
                                .nth(1)
                                .is_some_and(|v| v.eq_ignore_ascii_case(wanted))
                    })
                {
                    return Err(Status::failed_precondition("rtc_codec_unavailable"));
                }
                let offer = SdpOffer::from_sdp_string(&r.offer).map_err(|_| deny())?;
                let answer = rtc
                    .sdp_api()
                    .accept_offer(offer)
                    .map_err(|_| deny())?
                    .to_sdp_string();
                let video = answer.split("\nm=audio ").next().unwrap_or_default();
                if !video
                    .lines()
                    .any(|l| l.starts_with("m=video ") && !l.starts_with("m=video 0 "))
                    || !video.lines().any(|l| l == "a=sendonly")
                    || !video.lines().any(|l| {
                        l.starts_with("a=rtpmap:")
                            && l.split_whitespace()
                                .nth(1)
                                .is_some_and(|v| v.eq_ignore_ascii_case(wanted))
                    })
                {
                    return Err(Status::failed_precondition("rtc_codec_unavailable"));
                }
                self.answer = answer;
                self.answer_until = Instant::now() + Duration::from_secs(20);
                self.offer_hash = hash;
                self.offer_seq = r.sequence;
                self.credentials = ice;
                self.wait_key = true;
                self.state.negotiation = r.negotiation;
                if self.counted {
                    self.emit_event("webrtc.recovering");
                } else {
                    self.event.stream_id = self.id.clone();
                    self.event.subscription_id = r.subscription_id;
                    self.event.peer_id = r.peer_id;
                }
            }
            RtcAction::Answer
                if r.negotiation == self.state.negotiation
                    && Instant::now() < self.answer_until =>
            {
                response.answer = self.answer.clone();
                return Ok(response);
            }
            RtcAction::Renew
                if r.negotiation == self.state.negotiation
                    && r.sequence >= self.last_seq
                    && r.sequence != self.offer_seq =>
            {
                if r.sequence == self.last_seq {
                    return Ok(response);
                }
            }
            _ => return Err(deny()),
        }
        self.last_seq = r.sequence;
        self.state.expires_at_ms = r.expires_at_ms;
        Ok(self.state.clone())
    }

    fn write(&mut self, rtc: &mut Rtc, f: Frame) -> Result<(), ()> {
        if !rtc.is_connected() || f.at.elapsed() > Duration::from_millis(500) {
            self.wait_key = true;
            return Ok(());
        }
        if self.wait_key && !f.key {
            return Ok(());
        }
        let (mid, codec) = match f.kind {
            Kind::H264 => (Mid::from("0"), Codec::H264),
            Kind::H265 => (Mid::from("0"), Codec::H265),
            Kind::Pcma => (Mid::from("1"), Codec::PCMA),
            Kind::Pcmu => (Mid::from("1"), Codec::PCMU),
            Kind::Opus => (Mid::from("1"), Codec::Opus),
        };
        let video = matches!(f.kind, Kind::H264 | Kind::H265);
        if video && self.video != f.kind {
            return Err(());
        }
        let Some(writer) = rtc.writer(mid) else {
            return Ok(());
        };
        let Some(pt) = writer
            .payload_params()
            .find(|p| p.spec().codec == codec)
            .map(|p| p.pt())
        else {
            return Ok(());
        };
        let (origin, start) = *self.timeline.get_or_insert((f.pts, Instant::now()));
        if !video && f.pts < origin {
            return Ok(());
        }
        let elapsed = f.pts.saturating_sub(origin);
        let reference = start.checked_add(elapsed).ok_or(())?;
        writer
            .write(pt, reference, elapsed.into(), f.data.as_ref())
            .map_err(|_| ())?;
        if video {
            self.state.video_packets += 1;
            self.wait_key = false;
        } else {
            self.state.audio_packets += 1;
            let codec = match f.kind {
                Kind::Opus => "OPUS",
                Kind::Pcma => "PCMA",
                Kind::Pcmu => "PCMU",
                _ => unreachable!(),
            };
            codec.clone_into(&mut self.state.audio_codec);
            f.clock.clone_into(&mut self.state.audio_clock);
        }
        Ok(())
    }

    pub(super) fn terminal(&self) -> Option<RtcReply> {
        if !self.counted {
            return None;
        }
        let mut reply = self.state.clone();
        reply.connected = false;
        reply.closed = true;
        reply.answer.clear();
        Some(reply)
    }

    pub(super) async fn run(
        &mut self,
        ip: Ipv4Addr,
        mut frames: broadcast::Receiver<Frame>,
        mut cmds: mpsc::Receiver<Command>,
        snapshot: Arc<Mutex<RtcOutputSnapshot>>,
    ) -> Result<(), ()> {
        let socket = UdpSocket::bind((ip, 0)).await.map_err(|_| ())?;
        let local = socket.local_addr().map_err(|_| ())?;
        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(self.video == Kind::H264)
            .enable_h265(self.video == Kind::H265)
            .enable_opus(true, false)
            .enable_pcma(true, false)
            .enable_pcmu(true, false)
            .set_stats_interval(Some(Duration::from_secs(5)))
            .set_ice_lite(true)
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|_| ())?)
            .ok_or(())?;
        let mut buf = [0; 4096];
        let mut deadline = Instant::now() + Duration::from_secs(3);
        let mut sample_at = Instant::now();
        while rtc.is_alive() && Instant::now() < deadline {
            if self.counted && self.state.expires_at_ms <= now_ms() {
                break;
            }
            if self.answer_until <= Instant::now() {
                self.answer.clear()
            }
            self.state.connected = rtc.is_connected();
            if self.state.connected != self.last_connected {
                self.emit_event(if self.state.connected {
                    "webrtc.connected"
                } else {
                    "webrtc.degraded"
                });
                self.last_connected = self.state.connected;
            }
            if self.counted && Instant::now() >= sample_at {
                *snapshot.lock() = self.snapshot();
                sample_at = Instant::now() + Duration::from_millis(500);
            }
            let wake = match rtc.poll_output().map_err(|_| ())? {
                Output::Transmit(packet) => {
                    socket
                        .send_to(&packet.contents, packet.destination)
                        .await
                        .map_err(|_| ())?;
                    continue;
                }
                Output::Event(Event::MediaData(_)) => break,
                Output::Event(Event::PeerStats(stats)) => {
                    self.event.media_bytes = stats.bytes_tx;
                    self.event.rtt_ms = stats.rtt.and_then(|d| d.as_millis().try_into().ok());
                    self.event.loss_per_mille = stats
                        .egress_loss_fraction
                        .filter(|v| (0.0..=1.0).contains(v))
                        .map(|v| (v * 1000.0).round() as u32);
                    self.emit_event("webrtc.quality");
                    continue;
                }
                Output::Event(_) => continue,
                Output::Timeout(at) => {
                    if self.counted {
                        at.min(deadline).min(sample_at)
                    } else {
                        at.min(deadline)
                    }
                }
            };
            tokio::select! {
                biased;
                cmd=cmds.recv()=>{
                    let Some((r,reply))=cmd else {break};
                    let first=self.state.negotiation==0;
                    let offer = r.action()==RtcAction::Offer;
                    let result=self.command(r,&mut rtc);
                    if result.is_ok() && !self.state.closed {
                        if first {
                            if !self.id.starts_with("publish:") && !Register::rtc_viewer(&self.id,self.state.input_generation,true){let _=reply.send(Err(deny()));break}
                            self.counted=true;
                        }
                        sample_at=Instant::now();
                        deadline=Instant::now()+Duration::from_millis((self.state.expires_at_ms-now_ms()).max(0) as u64);
                    }
                    let stop=self.state.closed || (first && result.is_err()) || (offer && result.as_ref().is_err_and(|s| s.code()==tonic::Code::FailedPrecondition));
                    if self.state.closed {rtc.disconnect();drop(socket);let _=reply.send(result);return Ok(())}
                    let _=reply.send(result);
                    if stop {break}
                }
                _=tokio::time::sleep_until(wake.into())=>rtc.handle_input(Input::Timeout(Instant::now())).map_err(|_|())?,
                datagram=socket.recv_from(&mut buf)=>{
                    let (n,source)=datagram.map_err(|_|())?;
                    if let Ok(contents)=buf[..n].try_into(){
                        let input=Input::Receive(Instant::now(),Receive{proto:Protocol::Udp,source,destination:local,contents});
                        if rtc.accepts(&input){rtc.handle_input(input).map_err(|_|())?}
                    }
                }
                frame=frames.recv()=>match frame{
                    Ok(f)=>self.write(&mut rtc,f)?,
                    Err(broadcast::error::RecvError::Lagged(_))=>self.wait_key=true,
                    Err(broadcast::error::RecvError::Closed)=>break,
                },
            }
        }
        rtc.disconnect();
        Ok(())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if self.counted {
            if !self.id.starts_with("publish:") {
                Register::rtc_viewer(&self.id, self.state.input_generation, false);
            }
            self.state.connected = false;
            self.emit_event("webrtc.closed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn description() -> String {
        format!(
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\na=recvonly\r\na=rtcp-mux\r\na=ice-ufrag:test\r\na=ice-pwd:fixture\r\na=fingerprint:sha-256 {}\r\na=rtpmap:96 H264/90000\r\n",
            ["00"; 32].join(":")
        )
    }

    #[test]
    fn preview_only_accepts_downlink_and_no_browser_candidates() {
        let offer = description();
        assert!(validate_offer(&offer).is_ok());
        for extra in [
            "a=candidate:invalid",
            "a=sendonly",
            "a=sendrecv",
            "a=inactive",
            "a=ice-lite",
            "m=application 9",
            "a=ice-ufrag:other",
            "a=ice-pwd:other",
        ] {
            assert!(validate_offer(&format!("{offer}{extra}\r\n")).is_err());
        }
        assert!(validate_offer(&offer.replace("sha-256", "sha-1")).is_err());
    }

    #[test]
    fn late_commands_cannot_close_or_extend_a_new_negotiation() {
        str0m::crypto::from_feature_flags().install_process_default();
        let mut rtc = Rtc::builder().build(Instant::now());
        let mut peer = Peer::new("preview".into(), 1, Kind::H265);
        let mut command = RtcRequest {
            offer: description(),
            action: RtcAction::Offer as i32,
            sequence: 1,
            negotiation: 1,
            expires_at_ms: now_ms() + 10000,
            ..Default::default()
        };
        assert_eq!(
            peer.command(command.clone(), &mut rtc)
                .err()
                .unwrap()
                .code(),
            tonic::Code::FailedPrecondition
        );
        peer.state.negotiation = 2;
        peer.state.expires_at_ms = now_ms() + 5000;
        peer.last_seq = 3;
        peer.offer_seq = 3;
        command.offer.clear();
        command.output_id = peer.state.output_id.clone();
        command.sequence = 4;
        for action in [RtcAction::Renew, RtcAction::Close, RtcAction::Answer] {
            command.action = action as i32;
            assert!(peer.command(command.clone(), &mut rtc).is_err());
        }
        assert!(!peer.state.closed);
        command.action = RtcAction::Renew as i32;
        command.negotiation = 2;
        command.sequence = 3;
        assert!(peer.command(command.clone(), &mut rtc).is_err());
        command.sequence = 4;
        let renewed = peer.command(command.clone(), &mut rtc).unwrap();
        command.expires_at_ms += 1000;
        assert_eq!(
            peer.command(command.clone(), &mut rtc)
                .unwrap()
                .expires_at_ms,
            renewed.expires_at_ms
        );
        peer.answer_until = Instant::now();
        command.action = RtcAction::Answer as i32;
        assert!(peer.command(command.clone(), &mut rtc).is_err());
        command.action = RtcAction::Close as i32;
        command.sequence = 5;
        assert!(peer.command(command, &mut rtc).unwrap().closed);
    }
}
