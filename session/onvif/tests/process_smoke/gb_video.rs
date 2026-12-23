use std::{
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use tokio::{net::UdpSocket, task::JoinSet};

use super::*;

const PLATFORM: &str = "34020000002000000001";
const DOMAIN: &str = "3402000000";
const DEVICE: &str = "34020000001110000009";
const CHANNEL: &str = "34020000001320000102";

#[derive(Default)]
struct MediaCounts {
    invites: AtomicUsize,
    byes: AtomicUsize,
    packets: AtomicUsize,
}

#[tokio::test]
#[ignore = "requires built Guard, GB28181 Session, Stream, AVAI, FFmpeg and ONNX Runtime"]
async fn gb_live_video_analysis() -> Result<()> {
    let network = Network::new().await?;
    for codec in [Codec::H264, Codec::H265] {
        run_gb(&network, codec)
            .await
            .with_context(|| format!("{codec:?} GB28181"))?;
    }
    Ok(())
}

fn gb_config(deployment: &Deployment<'_>) -> (u16, Value) {
    let [sip, http, grpc] = support::ports();
    let session_config = json!({
        "log": {"file": false, "level": "warn"},
        "http": {"listen_addr": format!("127.0.0.1:{http}"), "public_url": format!("http://127.0.0.1:{http}"), "image_source_local": {"enabled": false}},
        "guard": {"endpoint": deployment.stream["guard"]["endpoint"]},
        "db": {"backend": "sqlite", "sqlite": {"path": deployment.directory.path().join("gb.db")}},
        "server": {
            "alarm": {"enable": false},
            "download": {"storage_path": deployment.directory.path().join("recordings")},
            "pics": {"storage_path": deployment.directory.path().join("pics")},
            "grpc": {"listen_addr": format!("127.0.0.1:{grpc}"), "advertised_url": format!("http://127.0.0.1:{grpc}")},
            "session": {"installation_id": "onvif-smoke", "domain": DOMAIN, "domain_id": PLATFORM,
                "lan_ip": "127.0.0.1", "wan_ip": "127.0.0.1", "lan_port": sip, "wan_port": sip}
        }
    });
    (sip, session_config)
}

async fn run_gb(network: &Network, codec: Codec) -> Result<()> {
    let mut deployment = Deployment::new(network, false)?;
    deployment.guard["guard"]["registry"]["allowed_nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": PLATFORM, "kind": "session-gb28181"}));
    let avai_config = prepare_avai(&mut deployment, codec == Codec::H264)?;
    let (sip_port, session_config) = gb_config(&deployment);
    let (mut guard, mut gb, mut stream, mut avai) = (
        deployment.start_guard()?,
        deployment.start("gmv-session-gb28181", &session_config)?,
        deployment.start_stream()?,
        deployment.start("avai", &avai_config)?,
    );
    install_temporal_model(deployment.directory.path()).await?;
    let client = Guard::connect_gb(
        &deployment,
        PLATFORM,
        vec![&mut guard, &mut gb, &mut stream, &mut avai],
    )
    .await?;
    client
        .post(
            "/api/v2/gb28181/devices",
            json!({
                "device_id": DEVICE, "session_node_id": PLATFORM, "domain_id": PLATFORM,
                "domain": DOMAIN, "pwd_check": 0, "heartbeat_sec": 10
            }),
        )
        .await?;
    let path = deployment.directory.path().join("camera.ts");
    let fixture = create_program_video(codec, &path).await?;
    let stats = Arc::new(MediaCounts::default());
    let mut device = JoinSet::new();
    device.spawn(serve_device(sip_port, Arc::new(fixture), stats.clone()));
    await_gb_catalog(&client, &mut device).await?;

    let start = |mode| {
        json!({"request_id": id(), "capability": "video.motion.test", "live_video": {
            "source": {"protocol": "gb28181", "session_node_id": PLATFORM, "device_id": DEVICE, "channel_id": CHANNEL, "profile": "main"},
            "mode": mode, "model_id": "temporal-difference", "model_version": "1",
            "model_revision": "r1", "avai_node_id": "avai-lab", "duration_ms": 45_000, "max_windows": 0
        }})
    };
    let a = client
        .post("/api/v2/ai/tasks", start("encoded_access_units"))
        .await?;
    let a_id = field(&a, "task_id");
    await_window(&client, a_id, "encoded_access_units", false).await?;
    let b = client
        .post("/api/v2/ai/tasks", start("decoded_frames"))
        .await?;
    let b_id = field(&b, "task_id");
    await_window(&client, b_id, "decoded_frames", false).await?;
    check_preview(&client, &deployment.origin).await?;
    let before = await_window(&client, b_id, "decoded_frames", false).await?;
    assert_eq!(stats.invites.load(Ordering::Relaxed), 1);
    for task in [a_id, b_id] {
        client
            .post(
                &format!("/api/v2/ai/tasks/{task}/cancel"),
                json!({"request_id": id()}),
            )
            .await?;
        if task == a_id {
            timeout(Duration::from_secs(8), async {
                loop {
                    let updated = await_window(&client, b_id, "decoded_frames", false).await?;
                    assert_eq!(updated["state"], "running");
                    if updated["video_window"]["windows_completed"].as_u64()
                        > before["video_window"]["windows_completed"].as_u64()
                    {
                        return Ok::<(), anyhow::Error>(());
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("decoded consumer did not progress after cancelling encoded consumer")??;
            assert_eq!(stats.byes.load(Ordering::Relaxed), 0);
        }
    }
    await_gb_release(&client, &stats, b_id, codec).await?;
    device.shutdown().await;
    avai.stop().await?;
    stream.stop().await?;
    gb.stop().await?;
    guard.stop().await?;
    Ok(())
}

async fn await_gb_release(
    client: &Guard,
    stats: &MediaCounts,
    b_id: &str,
    codec: Codec,
) -> Result<()> {
    timeout(Duration::from_secs(25), async {
        loop {
            let task = client.get(&format!("/api/v2/ai/tasks/{b_id}")).await?;
            if stats.byes.load(Ordering::Relaxed) == 1
                && task["resource_release"] == "released"
                && task["state"] == "cancelled"
            {
                break Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("GB28181 final hold did not release the SIP dialog")??;
    let packet_count = stats.packets.load(Ordering::Relaxed);
    sleep(Duration::from_millis(350)).await;
    assert_eq!(stats.packets.load(Ordering::Relaxed), packet_count);
    assert!(packet_count > 0);
    println!(
        "GB28181 {} A/B one SIP INVITE, one BYE, {packet_count} real RTP packets",
        codec.label()
    );
    Ok(())
}

async fn await_gb_catalog(client: &Guard, device: &mut JoinSet<Result<()>>) -> Result<()> {
    timeout(Duration::from_secs(20), async {
        loop {
            let channels = client
                .get(&format!(
                    "/api/v2/gb28181/devices/{DEVICE}/channels?session_node_id={PLATFORM}"
                ))
                .await?;
            if channels.to_string().contains(CHANNEL) {
                break Ok::<(), anyhow::Error>(());
            }
            if let Some(result) = device.try_join_next() {
                result??;
                bail!("GB28181 device stopped before the catalog was available");
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("GB28181 Catalog did not contain the fixture channel")??;
    Ok(())
}

async fn check_preview(client: &Guard, origin: &str) -> Result<()> {
    let accepted = client.post(&format!("/api/v2/gb28181/devices/{DEVICE}/channels/{CHANNEL}/preview"), json!({
        "request_id": id(), "session_node_id": PLATFORM, "stream_profile": "main", "output_type": "fmp4",
    })).await?;
    let operation = field(&accepted, "operation_id");
    let preview = timeout(Duration::from_secs(15), async {
        loop {
            let status = client
                .get(&format!("/api/v2/media/operations/{operation}"))
                .await?;
            if !status["error"].is_null() {
                bail!("GB28181 preview failed: {}", status["error"]["code"]);
            }
            if status["result"]["endpoint"]
                .as_str()
                .is_some_and(|url| !url.is_empty())
            {
                return Ok::<_, anyhow::Error>(status["result"].clone());
            }
            sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .context("GB28181 preview did not become ready")??;
    decode_media(client, field(&preview, "endpoint"), origin).await?;
    let stream_id = field(&preview, "stream_id");
    client
        .post(
            &format!("/api/v2/streams/{stream_id}/release"),
            json!({
                "request_id": id(), "subscription_id": preview["subscription_id"],
            }),
        )
        .await?;
    Ok(())
}

struct AccessUnit {
    pts: u64,
    dts: u64,
    bytes: Vec<u8>,
}

struct Program {
    stream_type: u8,
    access_units: Vec<AccessUnit>,
}

async fn create_program_video(codec: Codec, path: &std::path::Path) -> Result<Program> {
    let (encoder, options, params) = match codec {
        Codec::H264 => (
            "libx264",
            "-x264-params",
            "keyint=10:bframes=2:scenecut=0:repeat-headers=1",
        ),
        Codec::H265 => (
            "libx265",
            "-x265-params",
            "keyint=10:bframes=2:scenecut=0:repeat-headers=1:pools=none:frame-threads=1:log-level=error",
        ),
    };
    let result = rtsp::ffmpeg()
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=192x128:rate=10",
            "-t",
            "3",
            "-c:v",
            encoder,
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            options,
            params,
        ])
        .arg(path)
        .output()
        .await?;
    ensure!(
        result.status.success(),
        "GB28181 fixture encoder failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let access_units = probe_access_units(path).await?;
    ensure!(
        access_units.len() == 30,
        "GB28181 fixture is three seconds at 10 fps"
    );
    ensure!(
        access_units
            .windows(2)
            .any(|pair| pair[1].pts < pair[0].pts),
        "GB28181 fixture must contain B frames"
    );
    Ok(Program {
        stream_type: if codec == Codec::H264 { 0x1b } else { 0x24 },
        access_units,
    })
}

async fn probe_access_units(path: &std::path::Path) -> Result<Vec<AccessUnit>> {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_data",
        ])
        .arg(path)
        .output()
        .await?;
    ensure!(probe.status.success(), "ffprobe GB28181 sample");
    let data: Value = serde_json::from_slice(&probe.stdout)?;
    let packets = data["packets"]
        .as_array()
        .context("GB28181 sample packets")?;
    packets
        .iter()
        .map(|packet| {
            let mut bytes = Vec::new();
            for line in packet["data"].as_str().context("packet data")?.lines() {
                let Some((_, hex)) = line.split_once(": ") else {
                    continue;
                };
                let hex = hex.split("  ").next().context("packet hex")?;
                for word in hex.split_ascii_whitespace() {
                    for digit in word.as_bytes().as_chunks::<2>().0 {
                        bytes.push(u8::from_str_radix(std::str::from_utf8(digit)?, 16)?);
                    }
                }
            }
            ensure!(
                bytes.len() == field(packet, "size").parse::<usize>()?,
                "packet size"
            );
            Ok(AccessUnit {
                pts: packet["pts"].as_u64().context("PES PTS")?,
                dts: packet["dts"].as_u64().context("PES DTS")?,
                bytes,
            })
        })
        .collect()
}

// Each cast packs one byte of the 33-bit MPEG timestamp.
#[allow(clippy::cast_possible_truncation)]
fn timestamp(out: &mut Vec<u8>, bits: u8, value: u64) {
    let value = value & ((1 << 33) - 1);
    out.push(bits | (((value >> 30) as u8 & 7) << 1) | 1);
    out.push((value >> 22) as u8);
    out.push((((value >> 15) as u8 & 127) << 1) | 1);
    out.push((value >> 7) as u8);
    out.push(((value as u8 & 127) << 1) | 1);
}

fn program_stream_map(stream_type: u8) -> Vec<u8> {
    let mut psm = vec![
        0,
        0,
        1,
        0xbc,
        0,
        14,
        0xc1,
        0xff,
        0,
        0,
        0,
        4,
        stream_type,
        0xe0,
        0,
        0,
    ];
    let mut crc = u32::MAX;
    for &byte in &psm {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1)
                ^ if crc & 0x8000_0000 != 0 {
                    0x04c1_1db7
                } else {
                    0
                };
        }
    }
    psm.extend_from_slice(&crc.to_be_bytes());
    psm
}

// MPEG-PS encodes the SCR as fields spanning individual bytes.
#[allow(clippy::cast_possible_truncation)]
fn pack_header(scr: u64) -> [u8; 14] {
    [
        0,
        0,
        1,
        0xba,
        0x44 | (((scr >> 30) as u8 & 7) << 3) | ((scr >> 28) as u8 & 3),
        (scr >> 20) as u8,
        (((scr >> 15) as u8 & 31) << 3) | 4 | ((scr >> 13) as u8 & 3),
        (scr >> 5) as u8,
        ((scr as u8 & 31) << 3) | 4,
        1,
        0,
        8,
        3,
        0xf8,
    ]
}

async fn send_program_video(
    program: Arc<Program>,
    endpoint: SocketAddr,
    ssrc: u32,
    stats: Arc<MediaCounts>,
) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut sequence = 0_u16;
    let mut interval = tokio::time::interval(Duration::from_millis(100));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let psm = program_stream_map(program.stream_type);
    for (index, frame) in program.access_units.iter().cycle().enumerate() {
        interval.tick().await;
        let offset = (index / program.access_units.len()) as u64 * 270_000;
        let scr = frame.dts + offset;
        let pack = pack_header(scr);
        let len = u16::try_from(frame.bytes.len() + 13)?;
        let mut pes = pack.to_vec();
        if index % 10 == 0 {
            pes.extend_from_slice(&psm);
        }
        pes.extend_from_slice(&[0, 0, 1, 0xe0]);
        pes.extend_from_slice(&len.to_be_bytes());
        pes.extend_from_slice(&[0x84, 0xc0, 10]);
        timestamp(&mut pes, 0x30, frame.pts + offset);
        timestamp(&mut pes, 0x10, scr);
        pes.extend_from_slice(&frame.bytes);

        for (fragment, payload) in pes.chunks(1200).enumerate() {
            sequence = sequence.wrapping_add(1);
            let mut packet = Vec::with_capacity(12 + payload.len());
            let marker = fragment + 1 == pes.len().div_ceil(1200);
            packet.extend_from_slice(&[0x80, if marker { 0xe0 } else { 0x60 }]);
            packet.extend_from_slice(&sequence.to_be_bytes());
            let rtp_timestamp = u32::try_from((frame.pts + offset) & u64::from(u32::MAX))?;
            packet.extend_from_slice(&rtp_timestamp.to_be_bytes());
            packet.extend_from_slice(&ssrc.to_be_bytes());
            packet.extend_from_slice(payload);
            socket.send_to(&packet, endpoint).await?;
            stats.packets.fetch_add(1, Ordering::Relaxed);
        }
    }
    unreachable!("the controlled source loops until BYE")
}

async fn serve_device(port: u16, fixture: Arc<Program>, stats: Arc<MediaCounts>) -> Result<()> {
    let platform = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let sip = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let contact = format!("<sip:{DEVICE}@{}>", sip.local_addr()?);
    let mut sequence = 0_u32;
    let mut input = [0_u8; 16_384];
    let mut media = JoinSet::new();
    let mut schedule = tokio::time::interval(Duration::from_secs(5));
    sip.send_to(format!(
        "REGISTER sip:{DOMAIN}@{platform} SIP/2.0\r\nVia: SIP/2.0/UDP {};branch=z9hG4bK-registration;rport\r\nFrom: <sip:{DEVICE}@{DOMAIN}>;tag=registration\r\nTo: <sip:{DEVICE}@{DOMAIN}>\r\nCall-ID: registration-fixture\r\nCSeq: 1 REGISTER\r\nContact: {contact}\r\nExpires: 3600\r\nMax-Forwards: 70\r\nContent-Length: 0\r\n\r\n",
        sip.local_addr()?,
    ).as_bytes(), platform).await?;
    loop {
        tokio::select! {
            result = media.join_next(), if !media.is_empty() => {
                if let Some(result) = result {
                    result??;
                    bail!("GB28181 media producer ended before BYE");
                }
            }
            _ = schedule.tick() => {
                let xml = format!("<Notify><CmdType>Keepalive</CmdType><SN>1</SN><DeviceID>{DEVICE}</DeviceID><Status>OK</Status></Notify>");
                send_xml(&sip, platform, &contact, &xml, &mut sequence).await?;
            }
            result = sip.recv_from(&mut input) => {
                let (len, remote) = result?;
                let message = std::str::from_utf8(&input[..len])?;
                match message.split_ascii_whitespace().next().unwrap_or_default() {
                    "MESSAGE" => {
                        respond(&sip, remote, message, "", "").await?;
                        if message.contains("<CmdType>Catalog</CmdType>") {
                            let sn = message.split("<SN>").nth(1).and_then(|value| value.split("</SN>").next()).context("Catalog sequence")?;
                            let xml = format!("<Response><CmdType>Catalog</CmdType><SN>{sn}</SN><DeviceID>{DEVICE}</DeviceID><SumNum>1</SumNum><DeviceList Num=\"1\"><Item><DeviceID>{CHANNEL}</DeviceID><Name>Fixture camera</Name><Parental>0</Parental><ParentID>{DEVICE}</ParentID><Status>ON</Status></Item></DeviceList></Response>");
                            send_xml(&sip, platform, &contact, &xml, &mut sequence).await?;
                        }
                    }
                    "SUBSCRIBE" => respond(&sip, remote, message, &format!("Contact: {contact}\r\nExpires: 3600\r\n"), "").await?,
                    "INVITE" => {
                        stats.invites.fetch_add(1, Ordering::Relaxed);
                        let port = message.lines().find_map(|line| line.strip_prefix("m=video "))
                            .and_then(|rest| rest.split_ascii_whitespace().next()).context("SDP media port")?.parse()?;
                        let ip: Ipv4Addr = message.lines().find_map(|line| line.strip_prefix("c=IN IP4 ")).context("SDP media IP")?.parse()?;
                        let ssrc: u32 = message.lines().find_map(|line| line.strip_prefix("y=")).context("SDP media SSRC")?.parse()?;
                        let sdp = format!("v=0\r\no={DEVICE} 0 0 IN IP4 127.0.0.1\r\ns=Play\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 30000 RTP/AVP 96\r\na=sendonly\r\na=rtpmap:96 PS/90000\r\ny={ssrc:010}\r\n");
                        respond(&sip, remote, message, &format!("Contact: {contact}\r\nContent-Type: application/sdp\r\n"), &sdp).await?;
                        media.spawn(send_program_video(fixture.clone(), SocketAddr::from((ip, port)), ssrc, stats.clone()));
                    }
                    "BYE" => {
                        respond(&sip, remote, message, "", "").await?;
                        media.shutdown().await;
                        stats.byes.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn send_xml(
    sip: &UdpSocket,
    platform: SocketAddr,
    contact: &str,
    body: &str,
    seq: &mut u32,
) -> Result<()> {
    *seq += 1;
    let request = format!(
        "MESSAGE sip:{PLATFORM}@{platform} SIP/2.0\r\nVia: SIP/2.0/UDP {};branch=z9hG4bK-message-{seq};rport\r\nFrom: <sip:{DEVICE}@{DOMAIN}>;tag=messages\r\nTo: <sip:{PLATFORM}@{DOMAIN}>\r\nCall-ID: gb-fixture-{seq}\r\nCSeq: {seq} MESSAGE\r\nContact: {contact}\r\nMax-Forwards: 70\r\nContent-Type: Application/MANSCDP+xml\r\nContent-Length: {}\r\n\r\n{body}",
        sip.local_addr()?,
        body.len(),
    );
    sip.send_to(request.as_bytes(), platform).await?;
    Ok(())
}

async fn respond(
    sip: &UdpSocket,
    peer: SocketAddr,
    request: &str,
    extra: &str,
    body: &str,
) -> Result<()> {
    let mut reply = String::from("SIP/2.0 200 OK\r\n");
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        let value = request
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then_some(value.trim())
            })
            .with_context(|| format!("SIP request lacks {name}"))?;
        reply.push_str(name);
        reply.push_str(": ");
        reply.push_str(value);
        if name == "To" && !value.contains(";tag=") {
            reply.push_str(";tag=fixture-device");
        }
        reply.push_str("\r\n");
    }
    reply.push_str(extra);
    write!(reply, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    sip.send_to(reply.as_bytes(), peer).await?;
    Ok(())
}
