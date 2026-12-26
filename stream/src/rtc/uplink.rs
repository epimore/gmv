use super::{
    feed::{Frame, Kind},
    *,
};
use base::{
    bytes::Bytes,
    tokio::{net::UdpSocket, sync::watch},
};
use gmv_protocol::stream::v1::{
    PublishBinding, PublishMedia, PublishOffer, VideoCodec,
    publish_ingress_client::PublishIngressClient,
};
use std::sync::Weak;
use str0m::{
    Candidate, Event, Input, Output, Rtc,
    change::{SdpAnswer, SdpOffer},
    format::Codec,
    media::{Direction, MediaKind, Mid},
    net::{Protocol, Receive},
};

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(super) struct Destination {
    endpoint: String,
    ca: PathBuf,
    media_ip: Ipv4Addr,
}

#[derive(Clone)]
pub(crate) struct Remote {
    channel: base_rpc::RpcChannelConfig,
    ip: Ipv4Addr,
}

impl Destination {
    pub(super) fn remote(&self, config: &Config) -> Result<Remote, &'static str> {
        let error = "invalid publication destination";
        let url = url::Url::parse(&self.endpoint).map_err(|_| error)?;
        if url.scheme() != "https"
            || url.host().is_none()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || self.media_ip.is_unspecified()
            || self.media_ip.is_multicast()
            || self.media_ip.is_broadcast()
        {
            return Err(error);
        }
        let mut channel = base_rpc::RpcChannelConfig::new(&self.endpoint);
        channel.tls = Some(
            base_rpc::load_client_tls_from_files(&TlsFileConfig {
                ca_certificate_path: Some(self.ca.clone()),
                client_certificate_path: Some(config.certificate.clone()),
                client_private_key_path: Some(config.private_key.clone()),
                ..Default::default()
            })
            .map_err(|_| error)?,
        );
        channel.connect_timeout = Duration::from_secs(2);
        channel.request_timeout = Duration::from_secs(4);
        Ok(Remote {
            channel,
            ip: self.media_ip,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Link {
    pub binding: PublishBinding,
    pub negotiation: u64,
    pub cancelled: bool,
    pub input: Option<(String, String)>,
    pub answer: Option<([u8; 32], String, Instant)>,
    stop: watch::Sender<bool>,
    finished: watch::Sender<bool>,
    until: watch::Sender<i64>,
    media: Arc<Mutex<PublishMedia>>,
    viewers: Arc<Mutex<Vec<Weak<Mutex<RtcOutputSnapshot>>>>>,
    video: Option<(Kind, broadcast::Sender<Frame>)>,
}

impl Link {
    pub fn new(binding: PublishBinding, negotiation: u64, input: Option<(String, String)>) -> Self {
        Self {
            until: watch::channel(binding.expires_at_ms).0,
            binding,
            negotiation,
            cancelled: false,
            input,
            answer: None,
            stop: watch::channel(false).0,
            finished: watch::channel(true).0,
            media: Arc::new(Mutex::new(PublishMedia {
                negotiation,
                ..Default::default()
            })),
            viewers: Default::default(),
            video: None,
        }
    }
    pub fn stop(&self, reason: &str) {
        let mut m = self.media.lock();
        if m.reason.is_empty() {
            m.reason = reason.into();
        }
        m.connected = false;
        self.stop.send_replace(true);
    }
    pub async fn wait_closed(&self) -> Result<(), Status> {
        let mut finished = self.finished.subscribe();
        let pending = || Status::unavailable("publication_close_pending");
        tokio::time::timeout(Duration::from_secs(1), finished.wait_for(|f| *f))
            .await
            .map_err(|_| pending())?
            .map_err(|_| pending())?;
        Ok(())
    }
    pub fn until(&self) -> i64 {
        *self.until.borrow()
    }
    pub fn renew(&self, negotiation: u64, until: i64) -> Result<(), Status> {
        let now = now_ms();
        let current = self.until();
        if negotiation != self.negotiation
            || !self.running()
            || now >= current
            || until < current
            || until > now + 30000
        {
            return Err(deny());
        }
        if until > current {
            self.until.send_replace(until);
        }
        Ok(())
    }
    pub fn running(&self) -> bool {
        !*self.stop.borrow()
    }
    pub fn ready(&self, now: i64) -> bool {
        let m = self.media.lock();
        m.connected
            && now < self.until()
            && m.first_decoded_at_ms > 0
            && m.first_decoded_at_ms <= m.last_media_at_ms
            && now.abs_diff(m.last_media_at_ms) < 3000
            && m.reason.is_empty()
    }
    pub fn snapshot(&self) -> PublishMedia {
        let mut m = self.media.lock().clone();
        m.authorized_until_ms = self.until();
        m.viewers = self
            .viewers
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .map(|v| v.lock().clone())
            .filter(|v| v.negotiation > 0 && v.expires_at_ms > now_ms() && self.running())
            .collect();
        m
    }
    pub(super) fn subscribe(
        &self,
        view: &Arc<Mutex<RtcOutputSnapshot>>,
    ) -> Result<(Kind, broadcast::Receiver<Frame>, watch::Receiver<bool>), Status> {
        let (kind, tx) = self.video.as_ref().ok_or_else(deny)?;
        let revoked = self.stop.subscribe();
        if *revoked.borrow() || !self.ready(now_ms()) {
            return Err(deny());
        }
        let mut viewers = self.viewers.lock();
        viewers.retain(|v| v.strong_count() > 0);
        viewers.push(Arc::downgrade(view));
        Ok((*kind, tx.subscribe(), revoked))
    }

    pub fn receive(
        &mut self,
        runtime: &GlobalRuntime,
        ip: Ipv4Addr,
        offer: &str,
    ) -> Result<String, Status> {
        if offer.len() > 65536
            || offer.lines().filter(|l| l.starts_with("m=")).count() != 1
            || !offer.lines().any(|l| l.starts_with("m=video "))
            || !offer.lines().any(|l| l == "a=sendonly")
            || offer.lines().any(|l| {
                l.trim_start().starts_with("a=candidate:")
                    || matches!(l, "a=recvonly" | "a=sendrecv" | "a=ice-lite" | "a=inactive")
            })
        {
            return Err(deny());
        }
        let kind = match (offer.contains("H264/90000"), offer.contains("H265/90000")) {
            (true, false) => Kind::H264,
            (false, true) => Kind::H265,
            _ => return Err(deny()),
        };
        let mut io = Transport::open(ip, kind, true)?;
        let answer = io
            .rtc
            .sdp_api()
            .accept_offer(SdpOffer::from_sdp_string(offer).map_err(|_| deny())?)
            .map_err(|_| deny())?
            .to_sdp_string();
        if !answer.lines().any(|s| s == "a=recvonly") || answer.contains("m=video 0 ") {
            return Err(deny());
        }
        self.video = Some((kind, broadcast::channel(16).0));
        self.launch(runtime, io, None)?;
        self.answer = Some((Sha256::digest(offer).into(), answer.clone(), Instant::now()));
        Ok(answer)
    }

    pub fn send(
        &self,
        runtime: &GlobalRuntime,
        ip: Ipv4Addr,
        remote: Remote,
        mut revoked: watch::Receiver<bool>,
    ) -> Result<(), Status> {
        let (stream, _) = self.input.as_ref().ok_or_else(deny)?;
        let generation = self.binding.source_generation;
        Register::stream_runtime_observation(stream)
            .filter(|s| !s.closing && s.lifecycle_generation == generation)
            .ok_or_else(deny)?;
        let (kind, frames) = feed::subscribe(stream, generation)
            .ok_or_else(|| Status::failed_precondition("publish_video_pending"))?;
        if *revoked.borrow() {
            return Err(deny());
        }
        let io = Transport::open(ip, kind, false)?;
        let mut stopped = self.stop.subscribe();
        let link = self.clone();
        runtime
            .spawn("publication-subscription", async move {
                tokio::select! {
                    _=revoked.changed()=>link.stop("subscription_released"),
                    _=stopped.changed()=>{}
                }
            })
            .map_err(|_| deny())?;
        let result = self.launch(runtime, io, Some((remote, frames)));
        if result.is_err() {
            self.stop("start_failed")
        }
        result
    }

    fn launch(
        &self,
        runtime: &GlobalRuntime,
        mut io: Transport,
        source: Option<(Remote, broadcast::Receiver<Frame>)>,
    ) -> Result<(), Status> {
        self.media.lock().video_codec = if io.kind == Kind::H264 {
            "H264"
        } else {
            "H265"
        }
        .into();
        let link = self.clone();
        let rt = runtime.clone();
        let mut stopped = self.stop.subscribe();
        self.finished.send_replace(false);
        let mut lease = self.until.subscribe();
        let deadline = async move {
            loop {
                let remaining = (*lease.borrow_and_update() - now_ms()).clamp(0, 30000);
                if tokio::time::timeout(Duration::from_millis(remaining as u64), lease.changed())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        };
        runtime
            .spawn("publication-media", async move {
                let reason = tokio::select! {
                    biased;
                    _=rt.cancel.cancelled()=>"draining",
                    _=stopped.wait_for(|v|*v)=>"stopped",
                    _=deadline=>"expired",
                    outcome=io.run(&link,&rt,source)=>outcome.err().unwrap_or("disconnected")
                };
                io.rtc.disconnect();
                drop(io);
                link.stop(reason);
                link.finished.send_replace(true);
            })
            .map_err(|_| Status::unavailable("publication_start_failed"))?;
        Ok(())
    }
}

struct Transport {
    socket: UdpSocket,
    local: SocketAddr,
    kind: Kind,
    rtc: Rtc,
}

impl Transport {
    fn open(ip: Ipv4Addr, kind: Kind, lite: bool) -> Result<Self, Status> {
        let error = || Status::unavailable("publish_socket");
        let socket = std::net::UdpSocket::bind((ip, 0)).map_err(|_| error())?;
        socket.set_nonblocking(true).map_err(|_| error())?;
        let socket = UdpSocket::from_std(socket).map_err(|_| error())?;
        let local = socket.local_addr().map_err(|_| error())?;
        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(kind == Kind::H264)
            .enable_h265(kind == Kind::H265)
            .set_ice_lite(lite)
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|_| error())?)
            .ok_or_else(error)?;
        Ok(Self {
            socket,
            local,
            rtc,
            kind,
        })
    }

    async fn negotiate(
        &mut self,
        link: &Link,
        remote: &Remote,
    ) -> Result<(Mid, PublishIngressClient<tonic::transport::Channel>), ()> {
        let mut change = self.rtc.sdp_api();
        let mid = change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        let (offer, pending) = change.apply().ok_or(())?;
        let offer = offer
            .to_sdp_string()
            .lines()
            .filter(|l| !l.starts_with("a=candidate:"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        let channel = base_rpc::connect_channel(&remote.channel)
            .await
            .map_err(|_| ())?;
        let mut client = PublishIngressClient::new(channel).max_decoding_message_size(70 * 1024);
        let response = client
            .accept(PublishOffer {
                binding: Some(link.binding.clone()),
                negotiation: link.negotiation,
                offer,
            })
            .await
            .map_err(|_| ())?
            .into_inner();
        if response.publish_id != link.binding.key.as_ref().ok_or(())?.publish_id
            || response.negotiation != link.negotiation
            || !response.answer.lines().any(|l| l == "a=recvonly")
            || response
                .answer
                .lines()
                .filter(|l| l.starts_with("m="))
                .count()
                != 1
        {
            return Err(());
        }
        let answer = SdpAnswer::from_sdp_string(&response.answer).map_err(|_| ())?;
        self.rtc
            .sdp_api()
            .accept_answer(pending, answer)
            .map_err(|_| ())?;
        Ok((mid, client))
    }

    async fn run(
        &mut self,
        link: &Link,
        rt: &GlobalRuntime,
        mut source: Option<(Remote, broadcast::Receiver<Frame>)>,
    ) -> Result<(), &'static str> {
        let negotiated = if let Some((remote, _)) = &source {
            Some(
                self.negotiate(link, remote)
                    .await
                    .map_err(|_| "negotiation_failed")?,
            )
        } else {
            None
        };
        let (mid, client) = negotiated.unzip();
        // The edge must stop even if a revoked or restarted receiver silently drops UDP.
        let permit = async {
            let Some(mut client) = client else {
                return std::future::pending::<()>().await;
            };
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let request = gmv_protocol::stream::v1::PublishCheck {
                    binding: Some(link.binding.clone()),
                    negotiation: link.negotiation,
                };
                let Ok(reply) = client.check(request).await else {
                    break;
                };
                let reply = reply.into_inner();
                if reply.negotiation != link.negotiation || reply.authorized_until_ms <= now_ms() {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _ = permit => Err("receiver_unconfirmed"),
            result = self.transfer(link, rt, mid, &mut source) => result,
        }
    }

    async fn transfer(
        &mut self,
        link: &Link,
        rt: &GlobalRuntime,
        mid: Option<Mid>,
        source: &mut Option<(Remote, broadcast::Receiver<Frame>)>,
    ) -> Result<(), &'static str> {
        let codec = if self.kind == Kind::H264 {
            Codec::H264
        } else {
            Codec::H265
        };
        let mut buffer = [0; 4096];
        let mut key_needed = true;
        let mut origin = None;
        let mut last = Instant::now();
        while self.rtc.is_alive() && link.running() {
            if link.until() <= now_ms() {
                return Err("expired");
            }
            let connected = self.rtc.is_connected();
            {
                let mut media = link.media.lock();
                if !media.reason.is_empty() {
                    break;
                }
                media.connected = connected;
            }
            if last.elapsed() > Duration::from_secs(10) {
                return Err("media_timeout");
            }
            let wake = match self.rtc.poll_output().map_err(|_| "rtc_failed")? {
                Output::Transmit(p) => {
                    if let Some((remote, _)) = source.as_ref()
                        && p.destination.ip() != remote.ip
                    {
                        return Err("destination_rejected");
                    }
                    self.socket
                        .send_to(&p.contents, p.destination)
                        .await
                        .map_err(|_| "send_failed")?;
                    continue;
                }
                Output::Event(Event::MediaData(d)) => {
                    if source.is_some()
                        || d.params.spec().codec != codec
                        || d.data.len() > 2_097_152
                    {
                        return Err("unexpected_track");
                    }
                    let key = d.is_keyframe();
                    if !d.contiguous || last.elapsed() > Duration::from_secs(3) {
                        key_needed = true;
                    }
                    if key_needed && !key {
                        continue;
                    }
                    let data = Bytes::copy_from_slice(&d.data);
                    if key_needed {
                        let bytes = data.clone();
                        let video = if codec == Codec::H264 {
                            VideoCodec::H264
                        } else {
                            VideoCodec::H265
                        };
                        let decoded = rt
                            .spawn_blocking("publication-keyframe", move || {
                                let mut decoder = gmv_video_decode::VideoDecoder::new(
                                    video,
                                    (1, 90000),
                                    4096,
                                    4096,
                                )?;
                                Ok::<_, std::io::Error>(
                                    !decoder.decode(&bytes, &[], 0, 0)?.is_empty()
                                        || !decoder.finish()?.is_empty(),
                                )
                            })
                            .map_err(|_| "decoder_unavailable")?
                            .await
                            .map_err(|_| "decoder_failed")?;
                        if !matches!(decoded, Ok(true)) {
                            continue;
                        }
                        if !link.running() || link.until() <= now_ms() {
                            return Err("expired");
                        }
                        let mut m = link.media.lock();
                        if m.first_decoded_at_ms == 0 {
                            m.first_decoded_at_ms = now_ms();
                        }
                        key_needed = false;
                    }
                    last = Instant::now();
                    let mut m = link.media.lock();
                    m.video_frames += 1;
                    m.video_bytes += data.len() as u64;
                    m.last_media_at_ms = now_ms();
                    let _ = link.video.as_ref().ok_or("missing_feed")?.1.send(Frame {
                        kind: self.kind,
                        clock: "RTP",
                        at: last,
                        pts: d.time.into(),
                        key,
                        data,
                    });
                    continue;
                }
                Output::Event(_) => continue,
                Output::Timeout(t) => t.min(Instant::now() + Duration::from_millis(500)),
            };
            tokio::select! {
                _=tokio::time::sleep_until(wake.into())=>self.rtc.handle_input(Input::Timeout(Instant::now())).map_err(|_|"rtc_timeout")?,
                read=self.socket.recv_from(&mut buffer)=>{
                    let (n,addr)=read.map_err(|_|"read_failed")?;
                    if let Some((remote,_))=source.as_ref() && addr.ip()!=remote.ip {continue}
                    if let Ok(contents)=buffer[..n].try_into(){
                        let input=Input::Receive(Instant::now(),Receive{proto:Protocol::Udp,source:addr,destination:self.local,contents});
                        if self.rtc.accepts(&input){self.rtc.handle_input(input).map_err(|_|"receive_failed")?}
                    }
                }
                frame=async{source.as_mut().unwrap().1.recv().await},if source.is_some()=>{
                    let f=match frame{
                        Ok(f)=>f,
                        Err(broadcast::error::RecvError::Lagged(_))=>{key_needed=true;continue}
                        Err(_)=>return Err("input_closed")
                    };
                    if f.kind!=self.kind {continue}
                    if !connected || f.at.elapsed()>Duration::from_millis(500){key_needed=true;continue}
                    if key_needed && !f.key {continue}
                    let writer=self.rtc.writer(mid.ok_or("missing_mid")?).ok_or("missing_writer")?;
                    let pt=writer.payload_params().find(|p|p.spec().codec==codec).map(|p|p.pt()).ok_or("codec_mismatch")?;
                    let (pts,start)=*origin.get_or_insert((f.pts,Instant::now()));
                    let elapsed=f.pts.saturating_sub(pts);
                    writer.write(pt,start.checked_add(elapsed).ok_or("invalid_pts")?,elapsed.into(),f.data.as_ref()).map_err(|_|"write_failed")?;
                    key_needed=false;
                    last=Instant::now();
                    let mut m=link.media.lock();
                    m.video_frames+=1;
                    m.video_bytes+=f.data.len() as u64;
                    m.last_media_at_ms=now_ms();
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_requires_fresh_decoded_video_and_current_lease() {
        let now = now_ms();
        let mut link = Link::new(
            PublishBinding {
                expires_at_ms: now + 10000,
                ..Default::default()
            },
            2,
            None,
        );
        link.video = Some((Kind::H264, broadcast::channel(16).0));
        let view = Arc::new(Mutex::new(RtcOutputSnapshot::default()));
        {
            let mut media = link.media.lock();
            media.connected = true;
            media.last_media_at_ms = now;
        }
        assert!(link.subscribe(&view).is_err());
        link.media.lock().first_decoded_at_ms = now + 1;
        assert!(!link.ready(now));
        link.media.lock().first_decoded_at_ms = now;
        assert!(link.ready(now));
        assert!(!link.ready(now + 3000));
        assert!(link.renew(1, now + 20000).is_err());
        assert!(link.renew(2, now + 20000).is_ok());
        link.media.lock().last_media_at_ms = now + 20000;
        assert!(!link.ready(now + 20000));
        let expired = Link::new(
            PublishBinding {
                expires_at_ms: now,
                ..Default::default()
            },
            2,
            None,
        );
        assert!(expired.renew(2, now + 20000).is_err());
    }

    #[test]
    fn slow_viewer_lags_independently_and_revocation_closes_both() {
        let now = now_ms();
        let mut link = Link::new(
            PublishBinding {
                expires_at_ms: now + 10000,
                ..Default::default()
            },
            1,
            None,
        );
        let (tx, _) = broadcast::channel(16);
        link.video = Some((Kind::H264, tx.clone()));
        {
            let mut media = link.media.lock();
            media.connected = true;
            media.first_decoded_at_ms = now;
            media.last_media_at_ms = now;
        }
        let viewer = || {
            Arc::new(Mutex::new(RtcOutputSnapshot {
                negotiation: 1,
                expires_at_ms: now + 5000,
                ..Default::default()
            }))
        };
        let (a, b) = (viewer(), viewer());
        let (_, mut fast, fast_stop) = link.subscribe(&a).unwrap();
        let (_, mut slow, slow_stop) = link.subscribe(&b).unwrap();
        for i in 0..32 {
            let pts = Duration::from_millis(i);
            assert_eq!(
                tx.send(Frame {
                    kind: Kind::H264,
                    clock: "RTP",
                    pts,
                    at: Instant::now(),
                    key: i % 8 == 0,
                    data: Bytes::new(),
                })
                .ok(),
                Some(2)
            );
            assert_eq!(fast.try_recv().unwrap().pts, pts);
        }
        assert!(matches!(
            slow.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(16))
        ));
        assert!(slow.try_recv().unwrap().key);
        assert_eq!(link.snapshot().viewers.len(), 2);
        link.stop("revoked");
        link.stop("disconnected");
        assert!(*fast_stop.borrow() && *slow_stop.borrow());
        assert_eq!(link.snapshot().reason, "revoked");
        assert!(link.snapshot().viewers.is_empty());
        assert!(link.subscribe(&a).is_err());
        assert!(link.renew(1, now + 15000).is_err());
    }
}
