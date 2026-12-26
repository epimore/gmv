use super::*;
use tokio::io::{AsyncBufReadExt as _, BufReader};

pub(super) enum Binding<'a> {
    Ui(&'a Guard),
    Signed(
        &'a Guard,
        &'a str,
        &'a str,
        Option<&'a tokio::sync::watch::Sender<bool>>,
    ),
    Mqtt(&'a mut mqtt::Client),
    GbMqtt(&'a mut mqtt::Client),
}

pub(super) async fn proxy_bus(deployment: &mut Deployment<'_>) -> Result<()> {
    use tokio::net::{TcpListener, TcpStream};
    let upstream: std::net::SocketAddr = field(&deployment.stream["guard"], "endpoint")
        .strip_prefix("http://")
        .context("expected local Bus")?
        .parse()?;
    ensure!(upstream.ip().is_loopback(), "Bus cut requires loopback");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    deployment.stream["guard"]["endpoint"] = json!(format!("http://{}", listener.local_addr()?));
    let (tx, mut stop) = tokio::sync::watch::channel(false);
    deployment.bus_cut = Some(tx);
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                v = listener.accept() => v,
                v = stop.changed() => { if v.is_err() { break; } continue; }
            };
            let Ok((mut stream, _)) = accepted else { break };
            let mut cancel = stop.clone();
            tokio::spawn(async move {
                if let Ok(mut bus) = TcpStream::connect(upstream).await {
                    tokio::select! {
                        _ = cancel.changed() => {},
                        _ = tokio::io::copy_bidirectional(&mut stream,&mut bus) => {},
                    }
                }
            });
        }
    });
    Ok(())
}

async fn verify_bus_cut(
    binding: &Binding<'_>,
    stream: &str,
    negotiation: &Value,
    input_generation: Option<u64>,
) -> Result<bool> {
    if !matches!(negotiation["action"].as_str(), Some("test_bus_cut")) {
        return Ok(false);
    }
    let Binding::Signed(client, _, _, Some(cut)) = binding else {
        bail!("missing Bus proxy")
    };
    let observations = format!("/api/v2/rtc/observations/{stream}");
    ensure!(
        client
            .get(&observations)
            .await?
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["reconciled_at"].is_null()),
        "expected no prior reconnect"
    );
    cut.send(true)?;
    let until = Instant::now() + Duration::from_secs(6);
    loop {
        sleep(Duration::from_millis(150)).await;
        let items = client.get(&observations).await?;
        if items.as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["reconciled_at"].is_number()
                    && row["current"]["connected"] == true
                    && row["current"]["input_generation"].as_u64() == input_generation
                    && row["current"]["generation"] == negotiation["negotiation"]
            })
        }) {
            println!("RTC Bus TCP cut and automatic snapshot reconciliation passed");
            return Ok(true);
        }
        if Instant::now() >= until {
            bail!(
                "RTC Bus reconnect snapshot missing, active={:?}, reconciled={:?}",
                items[0]["current"]["connected"].as_bool(),
                items[0]["reconciled_at"].is_number()
            );
        }
    }
}

async fn verify_before_close(
    binding: &Binding<'_>,
    stream: &str,
    request: &Value,
    input_generation: Option<u64>,
    generation: u64,
    unreachable: bool,
) -> Result<bool> {
    if request["action"] != "test_before_close" {
        return Ok(false);
    }
    ensure!(
        request["negotiation"] == generation && generation == if unreachable { 1 } else { 2 },
        "wrong closing generation"
    );
    if stream.starts_with("publish:") {
        return Ok(true);
    }
    if let Binding::Signed(client, ..) | Binding::Ui(client) = binding {
        let observations = format!("/api/v2/rtc/observations/{stream}");
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let items = client.get(&observations).await?;
            if let Some(row) = items
                .as_array()
                .context("missing RTC outputs")?
                .iter()
                .find(|row| {
                    let current = &row["current"];
                    current["generation"] == generation
                        && current["connected"] == true
                        && current["video"].as_u64().unwrap_or_default() > 0
                })
            {
                ensure!(
                    input_generation.is_some()
                        && row["current"]["input_generation"].as_u64() == input_generation,
                    "snapshot input generation mismatch"
                );
                let events = row["transport"]
                    .as_array()
                    .context("missing RTC transport history")?;
                ensure!(events.iter().any(|v| v["topic"] == "webrtc.connected")
                    && (unreachable || events.iter().any(|v| v["topic"] == "webrtc.recovering" && v["generation"] == 2)),
                    "RTC Bus connection or restart event missing");
                break;
            }
            ensure!(Instant::now() < deadline, "missing active Stream snapshot");
            sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(true)
}

#[derive(Default)]
struct Playback {
    input_generation: Option<u64>,
    generation: u64,
    stopped: bool,
    output: String,
    mode: &'static str,
    clock: &'static str,
}

impl Playback {
    fn observe(&mut self, r: &Value, result: &Value) -> Result<()> {
        let answer = r["action"] == "answer";
        ensure!(
            answer == result["answer"].is_string(),
            "unexpected RTC response material"
        );
        ensure!(
            result.get("turn").is_some() == (answer && enabled("GMV_RTC_TURN")),
            "unexpected relay authorization scope"
        );
        let current = result["input_generation"]
            .as_u64()
            .context("missing input generation")?;
        ensure!(
            current > 0 && *self.input_generation.get_or_insert(current) == current,
            "RTC input generation changed"
        );
        if self.output.is_empty() {
            field(result, "output_id").clone_into(&mut self.output);
        }
        ensure!(
            result["output_id"] == self.output && result["negotiation"] == r["negotiation"],
            "RTC binding mismatch"
        );
        if answer {
            self.generation = result["negotiation"].as_u64().unwrap_or_default();
        }
        self.stopped = result["closed"] == true;
        if field(r, "stream_id").starts_with("publish:") {
            ensure!(result["audio_packets"] == 0, "unexpected public audio");
        }
        if self.mode != "video" && self.stopped {
            ensure!(
                result["audio_codec"] == self.mode
                    && result["audio_clock"] == self.clock
                    && result["audio_packets"].as_u64().unwrap_or_default() > 0,
                "unexpected RTC audio codec, clock or packet count"
            );
        }

        Ok(())
    }
}

fn playback_profile(onvif: bool, listen: bool, codec: &str) -> (&'static str, &'static str) {
    let mode = if !listen {
        "video"
    } else if enabled("GMV_RTC_AAC") {
        "OPUS"
    } else if onvif && codec.eq_ignore_ascii_case("H265") {
        "PCMU"
    } else {
        "PCMA"
    };
    let clock = if !onvif {
        "SOURCE_PTS"
    } else if enabled("GMV_RTC_SR") {
        "RTCP_SR"
    } else {
        "ARRIVAL"
    };
    (mode, clock)
}

pub(super) async fn verify(
    mut binding: Binding<'_>,
    stream: &str,
    subscription: &str,
    codec: &str,
) -> Result<()> {
    let peer = id();
    let public = stream.starts_with("publish:");
    let subscription = if public { &peer } else { subscription };
    let onvif = !public && matches!(binding, Binding::Signed(..) | Binding::Mqtt(_));
    let listen = onvif || (!public && enabled("GMV_GB_LISTEN"));
    let (mode, clock) = playback_profile(onvif, listen, codec);
    let mut child = Command::new("node")
        .current_dir(root().join("guard/ui"))
        .args(["tests-live/preview-driver.mjs", &peer, codec, mode])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().context("player pipe")?;
    let mut lines = BufReader::new(child.stdout.take().context("signal pipe")?).lines();
    let mut playback = Playback {
        mode,
        clock,
        ..Default::default()
    };
    let mut checked_active = false;
    let unreachable = enabled("GMV_RTC_UNREACHABLE");
    timeout(
        Duration::from_secs(if unreachable { 33 } else { 22 }),
        async {
            while let Some(line) = lines.next_line().await? {
                let mut r: Value = serde_json::from_str(&line)?;
                ensure!(r["peer_id"] == peer, "unexpected peer");
                r["stream_id"] = json!(stream);
                r["subscription_id"] = json!(subscription);
                if onvif {
                    r["session_node_id"] = json!("camera-lab");
                }
                if verify_bus_cut(&binding, stream, &r, playback.input_generation).await? {
                    input.write_all(b"{}\n").await?;
                    continue;
                }
                if verify_before_close(
                    &binding,
                    stream,
                    &r,
                    playback.input_generation,
                    playback.generation,
                    unreachable,
                )
                .await?
                {
                    checked_active = true;
                    input.write_all(b"{}\n").await?;
                    continue;
                }
                if r["action"] == "close" {
                    ensure!(checked_active, "missing pre-close observation");
                }
                let answer = r["action"] == "answer";
                if answer {
                    r.as_object_mut().unwrap().remove("sequence");
                }
                let path = signal_path(&r, answer);
                let result = exchange(
                    &mut binding,
                    &peer,
                    &r,
                    answer,
                    path,
                    playback.input_generation,
                )
                .await?;
                playback.observe(&r, &result)?;
                input.write_all(&serde_json::to_vec(&result)?).await?;
                input.write_all(b"\n").await?;
            }
            ensure!(
                child.wait().await?.success() && playback.stopped && playback.generation == 2,
                "RTC playback incomplete at generation {}",
                playback.generation
            );
            Ok::<_, anyhow::Error>(())
        },
    )
    .await
    .with_context(|| {
        format!(
            "RTC browser timeout after generation {}",
            playback.generation
        )
    })??;
    if unreachable {
        println!("RTC lab all paths unavailable, bounded failure and close passed");
        return Ok(());
    }
    println!(
        "RTC lab {codec} listen={mode} clock={clock} real frames, ICE restart, recovery and close passed"
    );
    Ok(())
}

fn signal_path(r: &Value, answer: bool) -> String {
    if answer {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for name in [
            "negotiation",
            "output_id",
            "peer_id",
            "policy",
            "session_node_id",
            "stream_id",
            "subscription_id",
        ] {
            if let Some(v) = r.get(name) {
                query.append_pair(
                    name,
                    &v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                );
            }
        }
        format!("/rtc/answer?{}", query.finish())
    } else {
        "/rtc".to_owned()
    }
}

async fn verify_close_snapshot(
    client: &Guard,
    observations: &str,
    result: &Value,
    input: Option<u64>,
    unreachable: bool,
    cut: bool,
) -> Result<()> {
    ensure!(
        result["input_generation"].as_u64() == input,
        "RTC snapshot generation mismatch"
    );
    let rows = client
        .get(observations)
        .await?
        .as_array()
        .cloned()
        .context("missing RTC history")?;
    if unreachable {
        let phases = rows
            .iter()
            .flat_map(|row| row["history"].as_array().unwrap())
            .flat_map(|batch| batch["player"].as_array().unwrap())
            .filter_map(|event| event["phase"].as_str())
            .collect::<Vec<_>>();
        ensure!(
            phases.contains(&"recovering")
                && !phases.contains(&"recovered")
                && phases.ends_with(&["failed", "closed"]),
            "RTC failure timeline incomplete"
        );
    } else {
        let recovered = rows
            .iter()
            .flat_map(|row| row["history"].as_array().unwrap())
            .flat_map(|batch| batch["player"].as_array().unwrap())
            .find(|event| event["phase"] == "recovered" && event["negotiation"] == 2)
            .context("missing RTC playback recovery report")?;
        ensure!(
            recovered["firstFrameMs"].is_number()
                && recovered["maxFrameGapMs"].is_number()
                && recovered["muted"] == true
                && recovered["recoveryMs"].is_number()
                && recovered["frames"].as_u64().unwrap_or_default() > 0,
            "missing RTC playback metrics"
        );
        if enabled("GMV_RTC_INITIAL_OUTAGE") {
            ensure!(
                recovered["path"] == "TURN_RELAY"
                    && recovered["switches"] == 0
                    && recovered["switchMs"].is_null(),
                "RTC initial fallback counted as a switch"
            );
            println!("RTC lab automatic first frame via TURN without a path switch passed");
        }
        if cut {
            ensure!(
                recovered["path"] == "TURN_RELAY"
                    && recovered["switches"] == 1
                    && recovered["switchMs"].is_number()
                    && recovered["switchMs"].as_u64() <= recovered["recoveryMs"].as_u64(),
                "missing RTC path transition timing"
            );
        }
        println!(
            "RTC lab max_gap_ms={} first_frame_ms={} switch_ms={} recovery_ms={} freezes={} freeze_ms={}",
            recovered["maxFrameGapMs"],
            recovered["firstFrameMs"],
            recovered["switchMs"],
            recovered["recoveryMs"],
            recovered["freezes"],
            recovered["freezeMs"]
        );
    }
    ensure!(
        rows.iter().all(|row| row["current"].is_null())
            && rows.iter().any(|row| row["history"]
                .as_array()
                .and_then(|h| h.last())
                .is_some_and(|last| last["closed"] == true)),
        "RTC active snapshot or terminal history mismatch"
    );
    Ok(())
}

async fn exchange(
    binding: &mut Binding<'_>,
    peer: &str,
    r: &Value,
    answer: bool,
    path: String,
    input: Option<u64>,
) -> Result<Value> {
    let observations = format!("/api/v2/rtc/observations/{}", field(r, "stream_id"));
    let snapshot_client = match binding {
        Binding::Ui(client) | Binding::Signed(client, ..) if r["action"] == "close" => {
            Some(*client)
        }
        _ => None,
    };
    let result = match binding {
        Binding::Ui(client) if answer => client.get(&format!("/api/v2{path}")).await?,
        Binding::Ui(client) => client.post("/api/v2/rtc", r.clone()).await?,
        Binding::Signed(client, key, secret, _) => {
            let url = format!("/openapi/v1{path}");
            let op = if answer { String::new() } else { id() };
            let body = (!answer).then(|| r.clone());
            if answer {
                let mut altered = r.clone();
                altered["policy"] = if r["policy"] == "AUTO" {
                    json!("DIRECT_ONLY")
                } else {
                    json!("AUTO")
                };
                let wrong = format!("/openapi/v1{}", signal_path(&altered, true));
                let denied = signed_request(client, key, secret, wrong, None, String::new()).await;
                ensure!(
                    denied.is_err_and(|e| e.to_string().contains("403")),
                    "cross-policy RTC answer not rejected"
                );
            }
            let result = signed_request(client, key, secret, url.clone(), body, op.clone()).await?;
            if r["action"] == "close" {
                let replay =
                    signed_request(client, key, secret, url.clone(), Some(r.clone()), id()).await?;
                ensure!(
                    replay == result,
                    "RTC duplicate close changed terminal response"
                );
                for (name, value) in [("output_id", json!(id())), ("negotiation", json!(1))] {
                    let mut wrong = r.clone();
                    wrong[name] = value;
                    wrong["progress"] = json!([]);
                    let denied =
                        signed_request(client, key, secret, url.clone(), Some(wrong), id()).await;
                    ensure!(
                        denied.is_err_and(|e| e.to_string().contains("403")),
                        "wrong terminal binding accepted"
                    );
                }
            }
            if r["action"] == "offer" {
                let mut altered = r.clone();
                altered["peer_id"] = json!(id());
                let conflict =
                    signed_request(client, key, secret, url.clone(), Some(altered), op.clone())
                        .await;
                ensure!(
                    conflict.is_err_and(|e| e.to_string().contains("409")),
                    "signed RTC request ID conflict not rejected"
                );
                let replay = signed_request(client, key, secret, url, Some(r.clone()), op).await?;
                ensure!(
                    replay["output_id"] == result["output_id"],
                    "RTC replay changed output"
                );
            }
            result
        }
        Binding::Mqtt(client) | Binding::GbMqtt(client) => client.rtc(peer, r.clone()).await?,
    };
    if let Some(client) = snapshot_client
        && !field(r, "stream_id").starts_with("publish:")
    {
        verify_close_snapshot(
            client,
            &observations,
            &result,
            input,
            enabled("GMV_RTC_UNREACHABLE"),
            enabled("GMV_RTC_CUT"),
        )
        .await?;
    }
    Ok(result)
}
