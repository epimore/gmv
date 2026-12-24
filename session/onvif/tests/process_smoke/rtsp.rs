use anyhow::{Context, Result, bail, ensure};
use base::bytes::{Buf as _, BytesMut};
use md5::Md5;
use regex::{Regex, bytes};
use rtsp_types::{Message, ParseError, Request, Response, StatusCode, Version, headers};
use sha2::{Digest, Sha256};
use std::{
    net::Ipv4Addr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream, tcp::OwnedReadHalf},
    process::Command,
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::{interval, timeout},
};

use super::support::{enabled, id};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Codec {
    H264,
    H265,
}

impl Codec {
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H264",
            Self::H265 => "H265",
        }
    }

    pub const fn mime(self) -> &'static str {
        match self {
            Self::H264 => "avc1.",
            Self::H265 => "hev1.",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Algorithm {
    Sha256,
    Md5,
}

impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Self::Sha256 => "SHA-256",
            Self::Md5 => "MD5",
        }
    }

    fn hash(self, value: &str) -> String {
        match self {
            Self::Sha256 => format!("{:x}", Sha256::digest(value)),
            Self::Md5 => format!("{:x}", Md5::digest(value)),
        }
    }

    pub fn ha1(self, password: &str) -> String {
        self.hash(&format!("fixture:onvif-test:{password}"))
    }
}

struct Frame {
    presentation: u32,
    payloads: Vec<Vec<u8>>,
}

impl Frame {
    fn interleaved_rtp(&self, timestamp: u32, sequence: &mut u16) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for (index, data) in self.payloads.iter().enumerate() {
            bytes.extend_from_slice(b"$\x00");
            bytes.extend_from_slice(&u16::try_from(data.len() + 12)?.to_be_bytes());
            bytes.extend_from_slice(&[
                0x80,
                0x60 | if index + 1 == self.payloads.len() {
                    0x80
                } else {
                    0
                },
            ]);
            bytes.extend_from_slice(&sequence.to_be_bytes());
            bytes.extend_from_slice(&timestamp.to_be_bytes());
            bytes.extend_from_slice(&123_456_u32.to_be_bytes());
            bytes.extend_from_slice(data);
            *sequence = sequence.wrapping_add(1);
        }
        Ok(bytes)
    }
}

pub(super) struct Camera {
    shared: Arc<State>,
    task: JoinHandle<()>,
}

struct State {
    uri: String,
    codec: Codec,
    algorithm: Algorithm,
    frames: Vec<Frame>,
    password: Mutex<String>,
    events: Mutex<Vec<String>>,
    sockets: Mutex<Vec<(String, watch::Sender<bool>)>>,
    stale: AtomicBool,
    lose_teardown: AtomicBool,
}

impl Camera {
    pub async fn start(host: Ipv4Addr, codec: Codec, password: &str) -> Result<Self> {
        let frames = sample(codec).await?;
        let listener = TcpListener::bind((host, 0)).await?;
        let state = Arc::new(State {
            uri: format!("rtsp://{}/camera/1", listener.local_addr()?),
            codec,
            frames,
            password: Mutex::new(password.to_owned()),
            algorithm: if enabled("GMV_ONVIF_LEGACY_MD5") {
                Algorithm::Md5
            } else {
                Algorithm::Sha256
            },
            events: Mutex::default(),
            sockets: Mutex::default(),
            stale: AtomicBool::new(false),
            lose_teardown: AtomicBool::new(false),
        });
        let server = state.clone();
        let task = tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = result.unwrap();
                        tasks.spawn(connection(server.clone(), socket));
                    }
                    result = tasks.join_next(), if !tasks.is_empty() => {
                        result.unwrap().unwrap();
                    }
                }
            }
        });
        Ok(Self {
            shared: state,
            task,
        })
    }

    pub fn uri(&self) -> &str {
        &self.shared.uri
    }

    pub fn count(&self, event: &str) -> usize {
        self.shared
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| *e == event)
            .count()
    }

    pub fn events(&self) -> Vec<String> {
        self.shared.events.lock().unwrap().clone()
    }

    pub fn used_stale(&self) -> bool {
        self.shared.stale.load(Ordering::Relaxed)
    }

    pub fn interrupt(&self) {
        let sockets = self.shared.sockets.lock().unwrap();
        assert_eq!(sockets.len(), 1);
        sockets[0].1.send_replace(true);
    }

    pub fn lose_teardown(&self, lose: bool) {
        self.shared.lose_teardown.store(lose, Ordering::Relaxed);
    }

    pub fn set_password(&self, password: &str) {
        password.clone_into(&mut self.shared.password.lock().unwrap());
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl State {
    fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }
}

async fn connection(state: Arc<State>, socket: TcpStream) {
    let session = id();
    let (disconnect, mut interrupted) = watch::channel(false);
    state
        .sockets
        .lock()
        .unwrap()
        .push((session.clone(), disconnect));
    state.record("connected");
    tokio::select! {
        _ = interrupted.changed() => {}
        _ = serve(&state, socket, &session) => {}
    }
    state
        .sockets
        .lock()
        .unwrap()
        .retain(|(key, _)| key != &session);
    state.record("disconnected");
}

async fn serve(state: &State, socket: TcpStream, session: &str) -> Result<()> {
    let (mut input, mut output) = socket.into_split();
    let mut buffer = BytesMut::new();
    let mut nonce = id();
    let mut highest = 0;
    let mut frame = 0;
    let mut sequence = 100_u16;
    let mut timestamp_base = 90_000_u32;
    let mut audio = ListenFixture::new(state.codec);
    let mut streaming = false;
    let mut tick = interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let message = tokio::select! {
            result = read_wire(&mut input, &mut buffer) => result?,
            _ = tick.tick(), if streaming => {
                let sample = &state.frames[frame];
                let timestamp = timestamp_base.wrapping_add(9_000 * sample.presentation);
                let mut bytes = sample.interleaved_rtp(timestamp, &mut sequence)?;
                audio.append(&mut bytes,timestamp);
                timeout(Duration::from_secs(3), output.write_all(&bytes)).await??;
                frame += 1;
                if frame == state.frames.len() {
                    frame = 0;
                    timestamp_base = timestamp_base.wrapping_add(9_000 * u32::try_from(state.frames.len())?);
                }
                continue;
            }
        };
        let request = match message {
            Message::Data(data) if data.channel_id() == 1 => {
                state.record("RTCP");
                continue;
            }
            Message::Request(request) => request,
            _ => bail!("unexpected RTSP fixture input"),
        };
        let method = <&str>::from(request.method());
        let cseq = request
            .header(&headers::CSEQ)
            .context("RTSP CSeq")?
            .as_str();
        let mut body = Vec::new();
        let count = verify_digest(&request, state, &nonce).filter(|count| *count > highest);
        let response = if let Some(count) = count {
            if method == "GET_PARAMETER" && !state.stale.swap(true, Ordering::Relaxed) {
                nonce = id();
                highest = 0;
                Response::builder(Version::V1_0, StatusCode::Unauthorized).header(
                    headers::WWW_AUTHENTICATE,
                    challenge(state.algorithm, &nonce, true),
                )
            } else {
                highest = count;
                let listen = validate_target(&request, state, session)?;
                state.record(method);
                let reply = Response::builder(Version::V1_0, StatusCode::Ok);
                match method {
                    "DESCRIBE" => {
                        body = format!("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=fixture\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\na=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 {}/90000\r\na=framerate:10\r\na=control:trackID=1\r\n", state.codec.label()).into_bytes();
                        audio.describe(&mut body);
                        reply
                            .header(headers::CONTENT_TYPE, "application/sdp")
                            .header(headers::CONTENT_BASE, format!("{}/", state.uri))
                    }
                    "SETUP" if listen => {
                        audio.active = true;
                        reply
                            .header(headers::SESSION, session)
                            .header(headers::TRANSPORT, "RTP/AVP/TCP;unicast;interleaved=2-3")
                    }
                    "SETUP" => reply
                        .header(headers::SESSION, format!("{session};timeout=30"))
                        .header(headers::TRANSPORT, "RTP/AVP/TCP;unicast;interleaved=0-1"),
                    "PLAY" => {
                        streaming = true;
                        tick.reset_immediately();
                        reply.header(headers::SESSION, session)
                    }
                    "TEARDOWN" if state.lose_teardown.load(Ordering::Relaxed) => return Ok(()),
                    _ => reply.header(headers::SESSION, session),
                }
            }
        } else {
            state.record(format!("401:{method}"));
            Response::builder(Version::V1_0, StatusCode::Unauthorized).header(
                headers::WWW_AUTHENTICATE,
                challenge(state.algorithm, &nonce, false),
            )
        };
        let reply = response.header(headers::CSEQ, cseq).build(body);
        let mut bytes = Vec::new();
        reply.write(&mut bytes)?;
        timeout(Duration::from_secs(3), output.write_all(&bytes)).await??;
        if method == "TEARDOWN" && reply.status() == StatusCode::Ok {
            return Ok(());
        }
    }
}

async fn read_wire(socket: &mut OwnedReadHalf, buffer: &mut BytesMut) -> Result<Message<Vec<u8>>> {
    loop {
        match Message::parse(buffer.as_ref()) {
            Ok((message, size)) => {
                buffer.advance(size);
                return Ok(message);
            }
            Err(ParseError::Incomplete(_)) if buffer.len() < 256 * 1024 => {}
            Err(_) => bail!("invalid RTSP fixture request"),
        }
        ensure!(
            socket.read_buf(buffer).await? != 0,
            "RTSP fixture peer closed"
        );
    }
}

fn challenge(algorithm: Algorithm, nonce: &str, stale: bool) -> String {
    let suffix = if stale { ", stale=true" } else { "" };
    format!(
        r#"Digest realm="onvif-test", nonce="{nonce}", algorithm={}, qop="auth"{suffix}"#,
        algorithm.name()
    )
}

fn verify_digest(request: &Request<Vec<u8>>, state: &State, nonce: &str) -> Option<u32> {
    static FIELDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(\w+)=(?:"([^"]*)"|([^ ,]*))"#).unwrap());
    let header = request
        .header(&headers::AUTHORIZATION)?
        .as_str()
        .strip_prefix("Digest ")?;
    let fields = FIELDS
        .captures_iter(header)
        .filter_map(|capture| {
            Some((
                capture.get(1)?.as_str(),
                capture.get(2).or_else(|| capture.get(3))?.as_str(),
            ))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let uri = request.request_uri()?.as_str();
    for (key, expected) in [
        ("realm", "onvif-test"),
        ("username", "fixture"),
        ("nonce", nonce),
        ("uri", uri),
        ("qop", "auth"),
        ("algorithm", state.algorithm.name()),
    ] {
        if fields.get(key).copied() != Some(expected) {
            return None;
        }
    }
    let nc = fields.get("nc")?;
    let ha1 = state.algorithm.ha1(&state.password.lock().unwrap());
    let ha2 = state
        .algorithm
        .hash(&format!("{}:{uri}", <&str>::from(request.method())));
    let response = state.algorithm.hash(&format!(
        "{ha1}:{nonce}:{nc}:{}:auth:{ha2}",
        fields.get("cnonce")?
    ));
    if response
        .as_bytes()
        .ct_eq(fields.get("response")?.as_bytes())
        .into()
    {
        u32::from_str_radix(nc, 16).ok()
    } else {
        None
    }
}

pub(super) fn ffmpeg() -> Command {
    let mut command = Command::new(std::env::var_os("FFMPEG").unwrap_or_else(|| "ffmpeg".into()));
    command.kill_on_drop(true);
    command
}

async fn sample(codec: Codec) -> Result<Vec<Frame>> {
    let b_frames = std::env::var("GMV_ONVIF_B_FRAMES").unwrap_or_else(|_| "0".to_owned());
    let count = b_frames.parse::<u8>()?;
    let hevc_params = format!("aud=1:repeat-headers=1:pools=1:frame-threads=1:bframes={count}");
    let (encoder, format, params) = match codec {
        Codec::H264 => (
            "libx264",
            "h264",
            ["-x264-params", "aud=1:repeat-headers=1"],
        ),
        Codec::H265 => ("libx265", "hevc", ["-x265-params", hevc_params.as_str()]),
    };
    let sample = timeout(
        Duration::from_secs(15),
        ffmpeg()
            .args([
                "-nostdin",
                "-v",
                "verbose",
                "-debug_ts",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x128:rate=10",
                "-t",
                "2",
                "-threads",
                "1",
                "-c:v",
                encoder,
                "-preset",
                "ultrafast",
                "-g",
                "10",
                "-bf",
                &b_frames,
            ])
            .args(params)
            .args(["-f", format, "pipe:1"])
            .output(),
    )
    .await??;
    ensure!(
        sample.status.success(),
        "generate video sample for {codec:?}"
    );
    let start_code = bytes::Regex::new(r"(?-u:\x00\x00(?:\x00)?\x01)")?;
    let mut groups = Vec::<Vec<Vec<u8>>>::new();
    for nal in start_code
        .split(&sample.stdout)
        .skip(1)
        .filter(|nal| !nal.is_empty())
    {
        let aud = match codec {
            Codec::H264 => nal[0] & 31 == 9,
            Codec::H265 => (nal[0] >> 1) & 63 == 35,
        };
        if aud || groups.is_empty() {
            groups.push(Vec::new());
        }
        groups.last_mut().unwrap().extend(payloads(nal, codec));
    }
    let pts = bytes::Regex::new(r"muxer <- (?:type:video )?(?:pkt_)?pts:(\d+) (?:pkt_)?pts_time:")?;
    let presentation = pts
        .captures_iter(&sample.stderr)
        .map(|capture| {
            std::str::from_utf8(&capture[1])?
                .parse::<u32>()
                .map_err(anyhow::Error::from)
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        presentation.len() == groups.len() && groups.len() >= 10,
        "generated access units match timestamps"
    );
    ensure!(
        (count == 0) == presentation.is_sorted(),
        "unexpected presentation order for requested B-frame count"
    );
    Ok(presentation
        .into_iter()
        .zip(groups)
        .map(|(presentation, payloads)| Frame {
            presentation,
            payloads,
        })
        .collect())
}

fn payloads(nal: &[u8], codec: Codec) -> Vec<Vec<u8>> {
    if nal.len() <= 1200 {
        return vec![nal.to_vec()];
    }
    let (header, kind, body) = match codec {
        Codec::H264 => (vec![(nal[0] & 0xe0) | 0x1c], nal[0] & 31, &nal[1..]),
        Codec::H265 => (
            vec![(nal[0] & 0x81) | (49 << 1), nal[1]],
            (nal[0] >> 1) & 63,
            &nal[2..],
        ),
    };
    let chunks = body.chunks(1100);
    let count = chunks.len();
    chunks
        .enumerate()
        .map(|(index, bytes)| {
            let mut payload = header.clone();
            payload.push(
                kind | if index == 0 {
                    0x80
                } else if index + 1 == count {
                    0x40
                } else {
                    0
                },
            );
            payload.extend_from_slice(bytes);
            payload
        })
        .collect()
}

fn validate_target(request: &Request<Vec<u8>>, state: &State, session: &str) -> Result<bool> {
    let method = <&str>::from(request.method());
    let audio = enabled("GMV_ONVIF_RTC");
    let listen = audio
        && method == "SETUP"
        && request
            .request_uri()
            .is_some_and(|uri| uri.as_str().ends_with("/trackID=2"));
    let target = if listen {
        ensure!(
            request
                .header(&headers::SESSION)
                .is_some_and(|v| v.as_str() == session),
            "audio session mismatch"
        );
        format!("{}/trackID=2", state.uri)
    } else if method == "SETUP" {
        format!("{}/trackID=1", state.uri)
    } else {
        state.uri.clone()
    };
    ensure!(
        request
            .request_uri()
            .is_some_and(|uri| uri.as_str() == target),
        "fixture target mismatch"
    );

    Ok(listen)
}

struct ListenFixture {
    active: bool,
    payload: u8,
    sequence: u16,
    timestamp: u32,
    remaining: u32,
    ticks: u32,
}
impl ListenFixture {
    fn new(codec: Codec) -> Self {
        Self {
            active: false,
            remaining: 0,
            ticks: 0,
            payload: if enabled("GMV_RTC_AAC") {
                97
            } else if codec == Codec::H264 {
                8
            } else {
                0
            },
            sequence: 0,
            timestamp: u32::MAX - 800,
        }
    }
    fn describe(&self, body: &mut Vec<u8>) {
        let pt = self.payload;
        let law = match pt {
            8 => "PCMA/8000",
            0 => "PCMU/8000",
            _ => {
                "MPEG4-GENERIC/16000/1\r\na=fmtp:97 streamtype=5;mode=AAC-hbr;config=1408;sizeLength=13;indexLength=3;indexDeltaLength=3"
            }
        };
        if enabled("GMV_ONVIF_RTC") {
            body.extend_from_slice(format!("m=audio 0 RTP/AVP {pt}\r\na=rtpmap:{pt} {law}\r\na=recvonly\r\na=control:trackID=2\r\nm=audio 0 RTP/AVP 8\r\na=sendonly\r\na=control:trackID=3\r\n").as_bytes());
        }
    }
    fn append(&mut self, bytes: &mut Vec<u8>, video: u32) {
        let pt = self.payload;
        if self.active && enabled("GMV_RTC_SR") && self.ticks.is_multiple_of(10) {
            let ntp = 3_900_000_000u32 + self.ticks / 10;
            for (channel, ssrc, rtp) in [
                (1, 123_456u32, video),
                (3, 654_321, self.timestamp.wrapping_add(self.remaining)),
            ] {
                bytes.extend_from_slice(&[b'$', channel, 0, 28, 128, 200, 0, 6]);
                bytes.extend_from_slice(&ssrc.to_be_bytes());
                bytes.extend_from_slice(&ntp.to_be_bytes());
                bytes.extend_from_slice(&[0; 4]);
                bytes.extend_from_slice(&rtp.to_be_bytes());
                bytes.extend_from_slice(&[0; 8]);
            }
        }
        self.ticks += 1;
        let silence = if pt == 8 { 0xd5 } else { 0xff };
        if self.active && pt == 97 {
            self.remaining += 1600;
            while self.remaining >= 1024 {
                self.remaining -= 1024;
                bytes.extend_from_slice(&[b'$', 2, 0, 20, 0x80, 0x80 | pt]);
                bytes.extend_from_slice(&self.sequence.to_be_bytes());
                bytes.extend_from_slice(&self.timestamp.to_be_bytes());
                bytes.extend_from_slice(&654_321_u32.to_be_bytes());
                bytes.extend_from_slice(&[0, 16, 0, 32, 1, 24, 32, 7]);
                self.timestamp = self.timestamp.wrapping_add(1024);
                self.sequence = self.sequence.wrapping_add(1);
            }
        } else if self.active {
            for _ in 0..5 {
                bytes.extend_from_slice(&[b'$', 2, 0, 172, 0x80, pt]);
                bytes.extend_from_slice(&self.sequence.to_be_bytes());
                bytes.extend_from_slice(&self.timestamp.to_be_bytes());
                bytes.extend_from_slice(&654_321_u32.to_be_bytes());
                bytes.extend_from_slice(&[silence; 160]);
                self.sequence = self.sequence.wrapping_add(1);
                self.timestamp = self.timestamp.wrapping_add(160);
            }
        }
    }
}
