use std::io::Write;
use std::process::{Command, Stdio};

use super::Result;

pub struct Packet {
    pub pts: u64,
    pub data: Vec<u8>,
}

// The tee outputs are the encoded payload and its per-packet timing/size, in decode order.
fn packets(args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<Packet>> {
    let mut cmd = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "quiet"])
        .args(args)
        .args(["-f", "tee", "[f=data]pipe:1|[f=framecrc]pipe:2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(input) = input {
        cmd.stdin.take().ok_or("stdin")?.write_all(&input)?;
    }
    let out = cmd.wait_with_output()?;
    if !out.status.success() {
        return Err("fixture mux".into());
    }
    let mut bytes = out.stdout.as_slice();
    let mut packets = Vec::new();
    let mut first = None;
    for line in std::str::from_utf8(&out.stderr)?
        .lines()
        .filter(|line| line.starts_with("0,"))
    {
        let mut fields = line.split(',').map(str::trim);
        let pts = fields.nth(2).ok_or("pts")?.parse::<i64>()?;
        let size = fields.nth(1).ok_or("size")?.parse::<usize>()?;
        let data = bytes.split_off(..size).ok_or("packet")?.to_vec();
        let pts = (pts - *first.get_or_insert(pts)).try_into()?;
        packets.push(Packet { pts, data });
    }
    if !bytes.is_empty() {
        return Err("unframed bytes".into());
    }
    Ok(packets)
}

pub fn video(hevc: bool, path: Option<&str>) -> Result<Vec<Packet>> {
    let frames = if let Some(path) = path {
        let filter = if hevc {
            "hevc_mp4toannexb"
        } else {
            "h264_mp4toannexb"
        };
        packets(
            &[
                "-protocol_whitelist",
                "file",
                "-f",
                "mp4",
                "-i",
                path,
                "-map",
                "0:v:0",
                "-frames:v",
                "20",
                "-c:v",
                "copy",
                "-bsf:v",
                filter,
            ],
            None,
        )?
    } else {
        let (encoder, option, params) = if hevc {
            (
                "libx265",
                "-x265-params",
                "bframes=0:repeat-headers=1:pools=1:frame-threads=1:log-level=error",
            )
        } else {
            ("libx264", "-x264-params", "repeat-headers=1")
        };
        packets(
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=192x128:rate=10",
                "-map",
                "0:v",
                "-vf",
                "drawbox=x=0:y=0:w=64:h=64:color=white:t=fill:enable='eq(mod(n,10),0)'",
                "-frames:v",
                "20",
                "-threads",
                "1",
                "-c:v",
                encoder,
                "-preset",
                "ultrafast",
                "-g",
                "10",
                "-bf",
                "0",
                option,
                params,
            ],
            None,
        )?
    };
    let mut pts: Vec<_> = frames.iter().map(|frame| frame.pts).collect();
    pts.sort_unstable();
    if !pts.into_iter().eq(0..20) {
        return Err("expected two seconds at 10 fps".into());
    }
    Ok(frames)
}

pub fn audio(codec: &str) -> Result<Vec<Packet>> {
    let tone = "aevalsrc=if(lt(t\\,0.1)\\,0.5*sin(2*PI*800*t)\\,0):s=48000:d=1";
    let frames = match codec {
        "none" => return Ok(vec![]),
        "PCMA" | "PCMU" => {
            let law = if codec == "PCMA" {
                "pcm_alaw"
            } else {
                "pcm_mulaw"
            };
            packets(
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    tone,
                    "-map",
                    "0:a",
                    "-af",
                    "aresample=8000,asetnsamples=n=160",
                    "-c:a",
                    law,
                ],
                None,
            )?
        }
        "AAC" => {
            let aac = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    tone,
                    "-c:a",
                    "aac",
                    "-profile:a",
                    "aac_low",
                    "-f",
                    "adts",
                    "pipe:1",
                ])
                .output()?;
            if !aac.status.success() {
                return Err("encode AAC-LC".into());
            }
            packets(
                &[
                    "-f",
                    "aac",
                    "-i",
                    "pipe:0",
                    "-map",
                    "0:a",
                    "-frames:a",
                    "50",
                    "-c:a",
                    "libopus",
                    "-ar",
                    "48000",
                    "-frame_duration",
                    "20",
                ],
                Some(aac.stdout),
            )?
        }
        _ => return Err("unknown audio fixture".into()),
    };
    let step = if codec == "AAC" { 960 } else { 160 };
    if !frames.iter().map(|p| p.pts).eq((0..50).map(|i| i * step)) {
        return Err("audio cadence".into());
    }
    Ok(frames)
}
