mod fixture;

use std::io::{self, BufRead, ErrorKind, IsTerminal, Read};
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn send(rtc: &mut Rtc, mid: Mid, start: Instant, elapsed: Duration, data: &[u8]) -> Result<()> {
    let writer = rtc.writer(mid).ok_or("missing writer")?;
    let pt = writer
        .payload_params()
        .next()
        .ok_or("no common codec")?
        .pt();
    writer.write(pt, start + elapsed, elapsed.into(), data)?;
    Ok(())
}

fn read_description() -> Result<String> {
    let mut line = String::new();
    io::stdin().lock().take(65537).read_line(&mut line)?;
    if line.len() > 65536 || !line.ends_with('\n') {
        return Err("invalid answer".into());
    }
    Ok(line)
}

fn browser_offer(rtc: &mut Rtc) -> Result<()> {
    let offer: SdpOffer = serde_json::from_str(&read_description()?)?;
    let answer = rtc.sdp_api().accept_offer(offer)?;
    println!("{}", serde_json::to_string(&answer)?);
    Ok(())
}

fn answer(rtc: &mut Rtc, pending: SdpPendingOffer) -> Result<bool> {
    let line = read_description()?;
    if line.trim() == "reject" {
        return Ok(false);
    }
    let answer: SdpAnswer = serde_json::from_str(&line)?;
    rtc.sdp_api().accept_answer(pending, answer)?;
    Ok(true)
}

fn run() -> Result<()> {
    if io::stdout().is_terminal() {
        return Err("pipe required".into());
    }
    let args: Vec<_> = std::env::args().collect();
    if args.len() < 6 {
        return Err("use the local lab runner".into());
    }
    let ip: Ipv4Addr = args[1].parse()?;
    if !ip.is_private() && !ip.is_loopback() {
        return Err("local lab only".into());
    }
    let hevc = args[2] == "H265";
    let audio = args[3].as_str();
    let talk = args[4] == "talk";
    let stop_at = if matches!(args[5].as_str(), "switch" | "warm") {
        710
    } else {
        310
    };
    let video = fixture::video(hevc, args.get(6).map(String::as_str))?;
    let sound = fixture::audio(audio)?;
    str0m::crypto::from_feature_flags().install_process_default();
    let socket = UdpSocket::bind((ip, 0))?;
    let local = socket.local_addr()?;
    let mut rtc = Rtc::builder()
        .clear_codecs()
        .enable_h264(!hevc)
        .enable_h265(hevc)
        .enable_opus(audio == "AAC", false)
        .enable_pcma(audio == "PCMA", false)
        .enable_pcmu(audio == "PCMU", false)
        .set_ice_lite(std::env::var("LAB_ICE_LITE").as_deref() == Ok("1"))
        .build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp")?)
        .ok_or("candidate")?;
    let browser_initiates = std::env::var("LAB_BROWSER_OFFER").as_deref() == Ok("1");
    let (video_mid, audio_mid) = if browser_initiates {
        browser_offer(&mut rtc)?;
        // The lab browser creates video first, then optional audio, and verifies both MIDs.
        (Mid::from("0"), (!sound.is_empty()).then(|| Mid::from("1")))
    } else {
        let mut change = rtc.sdp_api();
        let video_mid = change.add_media(
            MediaKind::Video,
            Direction::SendOnly,
            Some("camera".into()),
            None,
            None,
        );
        let audio_mid = (!sound.is_empty()).then(|| {
            change.add_media(
                MediaKind::Audio,
                if talk {
                    Direction::SendRecv
                } else {
                    Direction::SendOnly
                },
                Some("camera".into()),
                None,
                None,
            )
        });
        let (offer, pending) = change.apply().ok_or("missing offer")?;
        println!("{}", serde_json::to_string(&offer)?);
        if !answer(&mut rtc, pending)? {
            return Ok(());
        }
        (video_mid, audio_mid)
    };
    let deadline = Instant::now() + Duration::from_secs(18);
    let mut buf = [0u8; 4096];
    let mut start = None;
    let mut tick = 0;
    let mut restarted = false;
    let mut upstream = [0_u32; 2];
    let mut discarded = 0_u32;
    while Instant::now() < deadline {
        let now = Instant::now();
        if rtc.is_connected() {
            let origin = *start.get_or_insert(now);
            let elapsed = Duration::from_millis(tick * 20);
            if now >= origin + elapsed {
                if tick >= 175 && !restarted {
                    restarted = true;
                    if browser_initiates {
                        println!("true");
                        browser_offer(&mut rtc)?;
                        continue;
                    }
                    let mut change = rtc.sdp_api();
                    if let Some(mid) = audio_mid.filter(|_| talk) {
                        change.set_direction(mid, Direction::SendOnly);
                    }
                    change.ice_restart(true);
                    let (offer, pending) = change.apply().ok_or("missing restart")?;
                    println!("{}", serde_json::to_string(&offer)?);
                    if !answer(&mut rtc, pending)? {
                        return Ok(());
                    }
                    continue;
                }
                // Leave a visible gap. Never resend the missed packets after restart.
                let current = (now - origin).as_millis() as u64 / 20;
                let video_due = tick.div_ceil(5) <= current / 5;
                tick = current;
                if tick >= stop_at {
                    rtc.disconnect();
                    println!(
                        "{}",
                        serde_json::json!({"upstream":upstream, "discarded":discarded})
                    );
                    return Ok(());
                }
                let ts = Duration::from_millis(tick * 20);
                if !(150..200).contains(&tick) {
                    if video_due {
                        let frame = &video[(tick as usize / 5) % 20];
                        let pts = Duration::from_millis(tick / 100 * 2000 + frame.pts * 100);
                        send(&mut rtc, video_mid, origin, pts, &frame.data)?;
                    }
                    if let Some(mid) = audio_mid {
                        send(&mut rtc, mid, origin, ts, &sound[tick as usize % 50].data)?;
                    }
                }
                tick += 1;
            }
        }
        let wake = match rtc.poll_output()? {
            Output::Transmit(packet) => {
                socket.send_to(&packet.contents, packet.destination)?;
                continue;
            }
            Output::Event(Event::MediaData(data)) => {
                if !talk || Some(data.mid) != audio_mid {
                    return Err("unexpected upstream media".into());
                }
                if restarted {
                    discarded += 1;
                    if tick >= 200 {
                        return Err("uplink still active after restart".into());
                    }
                    continue;
                }
                // The fixture uses two presses separated by a quiet interval.
                let phase = usize::from(tick >= 100);
                if data.data.windows(2).any(|w| w[0] != w[1]) {
                    upstream[phase] += 1;
                }
                continue;
            }
            Output::Event(_) => continue,
            Output::Timeout(at) => at,
        };
        let wait = wake
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(4));
        if wait.is_zero() {
            rtc.handle_input(Input::Timeout(Instant::now()))?;
            continue;
        }
        socket.set_read_timeout(Some(wait))?;
        let input = match socket.recv_from(&mut buf) {
            Ok((len, source)) => Input::Receive(
                Instant::now(),
                Receive {
                    proto: Protocol::Udp,
                    source,
                    destination: local,
                    contents: buf[..len].try_into()?,
                },
            ),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Input::Timeout(Instant::now())
            }
            Err(e) => return Err(e.into()),
        };
        rtc.handle_input(input)?;
    }
    Err("media deadline".into())
}

fn main() {
    if run().is_err() {
        eprintln!("RTC lab sender failed");
        std::process::exit(1);
    }
}
