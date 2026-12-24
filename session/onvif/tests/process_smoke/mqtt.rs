use super::*;
use base::tokio_util::sync::CancellationToken;
use base_mqtt::{
    MqttClientConfig, MqttEvent, MqttProtocolVersion, MqttPublisher, MqttQos, MqttReconnectPolicy,
    MqttRuntime, MqttSubscription,
};
use tokio::{process::Child, sync::mpsc};

pub(super) struct Client {
    publisher: MqttPublisher,
    events: mpsc::Receiver<MqttEvent>,
    pub(super) cancel: CancellationToken,
    pub(super) integration: String,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Client {
    pub(super) async fn wait(
        &mut self,
        predicate: impl Fn(&MqttEvent) -> bool,
    ) -> Result<MqttEvent> {
        timeout(Duration::from_secs(15), async {
            while let Some(event) = self.events.recv().await {
                if predicate(&event) {
                    return Ok(event);
                }
            }
            bail!("MQTT client stopped");
        })
        .await?
    }

    pub(super) fn command(
        &self,
        action: &str,
        target: &str,
        mut payload: Value,
        expired: bool,
    ) -> Value {
        payload["protocol"] = json!("onvif");
        payload["session_node_id"] = json!("camera-lab");
        let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        json!({
            "integration_id": self.integration, "command_id": id(), "action": action,
            "target": target, "payload": payload, "issued_at_ms": now - 5000,
            "expires_at_ms": if expired { now - 1000 } else { now + 30_000 },
        })
    }

    pub(super) async fn publish(&self, command: &Value) -> Result<()> {
        self.publisher
            .publish(
                format!("gmv/commands/{}", self.integration),
                serde_json::to_vec(command)?,
                MqttQos::AtLeastOnce,
                false,
            )
            .await?;
        Ok(())
    }

    pub(super) async fn rtc(&mut self, peer: &str, payload: Value) -> Result<Value> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        let cid = id();
        let cmd = json!({"command_id":cid,"integration_id":self.integration,"action":"stream.output.signal",
            "target":peer,"issued_at_ms":now,"expires_at_ms":now+15000,"payload":payload});
        let result = self.rtc_result(peer, &cmd).await?;
        if cmd["payload"]["action"] == "offer" {
            let mut changed = cmd.clone();
            changed["payload"]["action"] = json!("close");
            changed["payload"]["sequence"] =
                json!(cmd["payload"]["sequence"].as_u64().unwrap() + 1);
            changed["payload"]["output_id"] = result["output_id"].clone();
            changed["payload"].as_object_mut().unwrap().remove("offer");
            // The next identical offer is a barrier on the same ordered QoS 1 subscription.
            self.publish_rtc(&changed).await?;
            let replay = self.rtc_result(peer, &cmd).await?;
            ensure!(
                replay["closed"] == false
                    && replay["output_id"] == result["output_id"]
                    && replay["expires_at_ms"] == result["expires_at_ms"],
                "RTC MQTT replay changed binding or expiry"
            );
        }
        Ok(result)
    }

    async fn publish_rtc(&self, cmd: &Value) -> Result<()> {
        self.publisher
            .publish(
                format!("gmv/commands/{}/rtc", self.integration),
                serde_json::to_vec(cmd)?,
                MqttQos::AtLeastOnce,
                false,
            )
            .await?;
        Ok(())
    }

    async fn rtc_result(&mut self, peer: &str, cmd: &Value) -> Result<Value> {
        let reply = format!("gmv/command-results/{}/rtc/{peer}", self.integration);
        self.publish_rtc(cmd).await?;
        let event=self.wait(|e|matches!(e,MqttEvent::Publish{topic,payload,retain:false}
            if topic==&reply && serde_json::from_slice::<Value>(payload).is_ok_and(|v|v["command_id"]==cmd["command_id"]))).await?;
        let MqttEvent::Publish { payload, .. } = event else {
            unreachable!()
        };
        let mut body: Value = serde_json::from_slice(&payload)?;
        ensure!(body["status"] == 200, "RTC MQTT failed");
        Ok(body["result"].take())
    }

    async fn result(&mut self, command: &Value) -> Result<Value> {
        self.publish(command).await?;
        let event = self.wait(|event| matches!(event, MqttEvent::Publish { payload, .. }
            if serde_json::from_slice::<Value>(payload).is_ok_and(|result| result["command_id"] == command["command_id"]))).await.with_context(|| format!("waiting for MQTT result for {}", command["action"]))?;
        let MqttEvent::Publish { payload, .. } = event else {
            unreachable!()
        };
        Ok(serde_json::from_slice(&payload)?)
    }

    pub(super) async fn call(&mut self, command: &Value) -> Result<Value> {
        let result = self.result(command).await?;
        ensure!(
            result["state"] == "succeeded",
            "ONVIF MQTT {} failed with {}",
            command["action"],
            result["error_code"]
        );
        Ok(result["result"].clone())
    }
}

pub(super) fn broker(directory: &std::path::Path) -> Result<Child> {
    let log = fs::File::create(directory.join("mosquitto.log"))?;
    Ok(Command::new("mosquitto")
        .args(["-v", "-c"])
        .arg(directory.join("mosquitto.conf"))
        .stdout(Stdio::null())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()?)
}

#[tokio::test]
#[ignore = "requires built Guard, Session, Stream, FFmpeg, and a local Mosquitto executable"]
async fn onvif_mqtt() -> Result<()> {
    let network = Network::new().await?;
    let deployment = Deployment::new(&network, true)?;
    let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let directory = deployment.directory.path();
    fs::write(
        directory.join("mosquitto.conf"),
        format!("listener {port} 127.0.0.1\nallow_anonymous true\n"),
    )?;
    let broker_process = broker(directory)?;
    let camera = Camera::start(network.camera, Codec::H264, &deployment.device_password).await?;
    let soap = Soap::start(
        network.camera,
        &deployment.device_password,
        false,
        vec![Profile {
            id: 1,
            source: 1,
            codec: "H264",
            uri: camera.uri().to_owned(),
        }],
    )
    .await?;
    let (mut guard, mut session, mut stream) = (
        deployment.start_guard()?,
        deployment.start_session()?,
        deployment.start_stream()?,
    );
    let guard_client = Guard::connect(
        &deployment,
        true,
        vec![&mut guard, &mut session, &mut stream],
    )
    .await?;
    let device = enroll(&guard_client, &soap.address).await?;
    let value = guard_client.post("/api/v2/integrations/business", json!({
        "request_id": id(), "name": "ONVIF MQTT test", "transport": "mqtt", "inbound_enabled": true,
        "outbound_enabled": false, "enabled": true, "scopes": ["streams:preview", "streams:read", "streams:write"],
    })).await?;
    let integration = field(&value, "integration_id").to_owned();
    let runtime_path = "/api/v2/integrations/business/mqtt/runtime";
    guard_client.post(runtime_path, json!({
        "request_id": id(), "protocol_version": "v5", "broker": "127.0.0.1", "port": port,
        "client_id": id(), "tls": false, "publish_event_ttl_sec": 60, "expected_config_version": 0,
    })).await?;
    let (mut client, task) = connect_client(port, integration)?;
    client
        .wait(|event| matches!(event, MqttEvent::Connected))
        .await?;
    broker_ready(&guard_client, runtime_path, directory, &client.integration).await?;

    let (subscription, output) =
        establish_subscription(&mut client, &guard_client, &device, &camera).await?;
    let mut broker_process = verify_reconnect(
        &mut client,
        &guard_client,
        runtime_path,
        directory,
        broker_process,
        &subscription,
        &output,
    )
    .await?;
    assert_eq!(camera.count("TEARDOWN"), 1);
    assert_eq!(camera.count("disconnected"), 1);
    for action in [
        Revocation::Release,
        Revocation::Expire,
        Revocation::CloseOutput,
    ] {
        verify_playback_revocation(&mut client, &guard_client, &device, &camera, action).await?;
    }
    client.cancel.cancel();
    task.await??;
    broker_process.kill().await?;
    println!(
        "Mosquitto ONVIF: start, replay, expiry rejection, renew, media, broker restart, list, close and release"
    );
    Ok(())
}

pub(super) fn connect_client(
    port: u16,
    integration: String,
) -> Result<(
    Client,
    tokio::task::JoinHandle<Result<(), base_mqtt::MqttError>>,
)> {
    let runtime = MqttRuntime::new(
        MqttClientConfig {
            protocol_version: MqttProtocolVersion::V5,
            client_id: id(),
            host: "127.0.0.1".to_owned(),
            port,
            username: None,
            password: None,
            keep_alive: Duration::from_secs(5),
            request_capacity: 16,
            clean_start: true,
            session_expiry: None,
            tls: None,
            last_will: None,
            reconnect: MqttReconnectPolicy::default(),
        },
        vec![
            MqttSubscription {
                topic_filter: format!("gmv/command-results/{integration}/rtc/+"),
                qos: MqttQos::AtLeastOnce,
            },
            MqttSubscription {
                topic_filter: format!("gmv/command-results/{integration}"),
                qos: MqttQos::AtLeastOnce,
            },
        ],
    )?;
    let publisher = runtime.publisher();
    let (sender, events) = mpsc::channel(32);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(runtime.run(cancel.clone(), sender));
    let client = Client {
        publisher,
        events,
        cancel,
        integration,
    };
    Ok((client, task))
}

async fn verify_reconnect(
    client: &mut Client,
    guard_client: &Guard,
    runtime_path: &str,
    directory: &std::path::Path,
    mut broker_process: Child,
    subscription: &str,
    output: &Value,
) -> Result<Child> {
    broker_process.kill().await?;
    client
        .wait(|event| matches!(event, MqttEvent::Disconnected(_)))
        .await?;
    let broker_process = broker(directory)?;
    client
        .wait(|event| matches!(event, MqttEvent::Connected))
        .await?;
    broker_ready(guard_client, runtime_path, directory, &client.integration).await?;
    let close = client.command(
        "stream.output.close",
        subscription,
        json!({"output_id": output["output_id"]}),
        false,
    );
    assert_eq!(client.call(&close).await?["closed"], true);
    let list = client.command("stream.output.list", subscription, json!({}), false);
    assert_eq!(client.call(&list).await?, json!([]));
    let release = client.command("stream.release", subscription, json!({}), false);
    assert_eq!(client.call(&release).await?["state"], "stopped");
    Ok(broker_process)
}

async fn establish_subscription(
    client: &mut Client,
    guard_client: &Guard,
    device: &Value,
    camera: &Camera,
) -> Result<(String, Value)> {
    let subscription = id();
    let start = client.command(
        "stream.start",
        field(device, "device_id"),
        json!({
            "subscription_id": subscription, "channel_id": device["channels"][0]["channel_id"],
            "profile_id": device["channels"][0]["profiles"][0]["profile_id"],
            "catalog_revision": device["revision"],
        }),
        false,
    );
    let first = client.call(&start).await?;
    assert_eq!(first["subscription_id"], subscription);
    assert!(first["output"].is_null());
    client.publish(&start).await?;
    let replay = client.command(
        "stream.start",
        field(device, "device_id"),
        json!({
            "subscription_id": subscription, "channel_id": device["channels"][0]["channel_id"],
            "profile_id": device["channels"][0]["profiles"][0]["profile_id"],
            "catalog_revision": device["revision"],
        }),
        false,
    );
    let replay = client.call(&replay).await?;
    assert_eq!(replay["stream_id"], first["stream_id"]);
    assert_eq!(replay["expires_at_ms"], first["expires_at_ms"]);
    let expired = client.command("stream.release", &subscription, json!({}), true);
    client.publish(&expired).await?;
    timeout(Duration::from_secs(15), async {
        loop {
            let renew = client.command("stream.renew", &subscription, json!({}), false);
            let renewed = client.call(&renew).await?;
            assert_eq!(renewed["stream_id"], first["stream_id"]);
            if renewed["state"] == "ready" {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await??;
    assert_eq!(camera.count("connected"), 1);
    if enabled("GMV_ONVIF_RTC") {
        rtc::verify(
            rtc::Binding::Mqtt(client),
            field(&first, "stream_id"),
            &subscription,
            "H264",
        )
        .await?;
    }
    let open = client.command(
        "stream.output.create",
        &subscription,
        json!({"output_type": "fmp4"}),
        false,
    );
    let output = client.call(&open).await?;
    let mut wrong = client.command(
        "stream.output.close",
        &subscription,
        json!({"output_id": output["output_id"]}),
        false,
    );
    wrong["payload"]["protocol"] = json!("gb28181");
    assert_eq!(client.result(&wrong).await?["state"], "failed");
    let mut conflict = client.command("stream.output.close", "different-output", json!({}), false);
    conflict["payload"] =
        json!({"output_id": output["output_id"], "stream_id": output["stream_id"]});
    assert_eq!(client.result(&conflict).await?["state"], "failed");
    for extra in [
        json!({"output_id": output["output_id"]}),
        json!({"output_id": null}),
        json!({"audio_codec": null}),
    ] {
        let invalid = client.command("stream.release", &subscription, extra, false);
        assert_eq!(client.result(&invalid).await?["state"], "failed");
    }
    let token_url = field(&output, "endpoint");
    assert!(guard_client.media(token_url).await?.status().is_success());
    let list = client.command("stream.output.list", &subscription, json!({}), false);
    assert_eq!(
        client.call(&list).await?[0]["output_id"],
        output["output_id"]
    );
    Ok((subscription, output))
}

pub(super) async fn broker_ready(
    guard: &Guard,
    path: &str,
    directory: &std::path::Path,
    integration: &str,
) -> Result<()> {
    let commands = format!("gmv/commands/{integration} (QoS 1)");
    let results = format!("gmv/command-results/{integration} (QoS 1)");
    let log = directory.join("mosquitto.log");
    timeout(Duration::from_secs(15), async {
        loop {
            let subscriptions = fs::read_to_string(&log)?;
            if guard.get(path).await?["broker_connected"] == true
                && subscriptions.contains(&commands)
                && subscriptions.contains(&results)
            {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("MQTT broker did not confirm both subscriptions")?
}

#[derive(Debug, Clone, Copy)]
enum Revocation {
    Release,
    Expire,
    CloseOutput,
}

struct PlaybackBody {
    response_task: tokio::task::JoinHandle<Result<tokio::time::Instant>>,
    bytes: tokio::sync::watch::Receiver<usize>,
}

impl Drop for PlaybackBody {
    fn drop(&mut self) {
        self.response_task.abort();
    }
}

impl PlaybackBody {
    async fn open(guard: &Guard, endpoint: &str, format: &str) -> Result<Self> {
        let mut response = guard.media_for(endpoint, Duration::from_secs(100)).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut initial = Vec::new();
        timeout(Duration::from_secs(8), async {
            let signature: &[u8] = if format == "flv" { b"FLV" } else { b"ftyp" };
            while initial.len() < 4096 {
                initial.extend(
                    response
                        .chunk()
                        .await
                        .map_err(|_| anyhow::anyhow!("read initial {format} media"))?
                        .context("body ended before media arrived")?,
                );
            }
            ensure!(
                initial
                    .windows(signature.len())
                    .any(|bytes| bytes == signature),
                "bad {format} media signature"
            );
            if format == "fmp4" {
                assert!(initial.windows(4).any(|bytes| bytes == b"moof"));
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let (tx, bytes) = tokio::sync::watch::channel(initial.len());
        let response_task = tokio::spawn(async move {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("read media body"))?
            {
                tx.send_modify(|total| *total += chunk.len());
            }
            Ok(tokio::time::Instant::now())
        });
        Ok(Self {
            response_task,
            bytes,
        })
    }

    async fn ends(&mut self, revoked_at: tokio::time::Instant) -> Result<Duration> {
        let deadline = revoked_at + Duration::from_secs(5);
        let closed_at = tokio::time::timeout_at(deadline, &mut self.response_task)
            .await
            .context("revoked playback body did not finish within five seconds")???;
        ensure!(
            closed_at <= deadline,
            "revoked playback body finished after the deadline"
        );
        Ok(closed_at.saturating_duration_since(revoked_at))
    }

    async fn still_playing(&mut self) -> Result<()> {
        let current = *self.bytes.borrow_and_update();
        timeout(
            Duration::from_secs(4),
            self.bytes.wait_for(|total| *total > current),
        )
        .await
        .context("the other subscriber received no new media")??;
        Ok(())
    }
}

async fn start_hold(client: &mut Client, device: &Value) -> Result<Value> {
    let command = client.command(
        "stream.start",
        field(device, "device_id"),
        json!({
            "subscription_id": id(), "channel_id": device["channels"][0]["channel_id"],
            "profile_id": device["channels"][0]["profiles"][0]["profile_id"],
            "catalog_revision": device["revision"],
        }),
        false,
    );
    client.call(&command).await
}

async fn renew_hold(client: &mut Client, subscription: &str) -> Result<Value> {
    let renew = client.command("stream.renew", subscription, json!({}), false);
    client.call(&renew).await
}

async fn open_output(client: &mut Client, subscription: &str, format: &str) -> Result<Value> {
    let command = client.command(
        "stream.output.create",
        subscription,
        json!({"output_type": format}),
        false,
    );
    client.call(&command).await
}

async fn release_hold(client: &mut Client, subscription: &str) -> Result<Value> {
    let command = client.command("stream.release", subscription, json!({}), false);
    client.call(&command).await
}

async fn close_output(client: &mut Client, subscription: &str, output: &Value) -> Result<()> {
    let command = client.command(
        "stream.output.close",
        subscription,
        json!({"output_id": output["output_id"]}),
        false,
    );
    assert_eq!(client.call(&command).await?["closed"], true);
    Ok(())
}

async fn verify_playback_revocation(
    client: &mut Client,
    guard: &Guard,
    device: &Value,
    camera: &Camera,
    action: Revocation,
) -> Result<()> {
    let connected = camera.count("connected");
    let teardown = camera.count("TEARDOWN");
    let a = start_hold(client, device).await?;
    let b = start_hold(client, device).await?;
    let stream_id = field(&a, "stream_id");
    assert_eq!(b["stream_id"], stream_id);
    let a = field(&a, "subscription_id");
    let b = field(&b, "subscription_id");
    timeout(Duration::from_secs(10), async {
        while renew_hold(client, b).await?["state"] != "ready" {
            sleep(Duration::from_millis(200)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    let mut playback = Vec::new();
    for format in ["flv", "fmp4"] {
        let (output_a, output_b) = (
            open_output(client, a, format).await?,
            open_output(client, b, format).await?,
        );
        let close_other = client.command(
            "stream.output.close",
            a,
            json!({"output_id": output_b["output_id"]}),
            false,
        );
        assert_eq!(client.result(&close_other).await?["state"], "failed");
        let (body_a, body_b) = tokio::try_join!(
            PlaybackBody::open(guard, field(&output_a, "endpoint"), format),
            PlaybackBody::open(guard, field(&output_b, "endpoint"), format),
        )?;
        playback.push((format, output_a, body_a, body_b));
    }
    let mut hls = open_hls_outputs(client, guard, a, b).await?;
    let hold_a = renew_hold(client, a).await?;
    let hold_deadline = hold_a["expires_at_ms"]
        .as_i64()
        .context("missing hold deadline")?;
    let revoked_at = match action {
        Revocation::Release => {
            assert_eq!(release_hold(client, a).await?["state"], "stopped");
            tokio::time::Instant::now()
        }
        Revocation::Expire => {
            let till_expiry =
                Duration::from_millis(u64::try_from((hold_deadline - epoch_ms()?).max(0))?);
            let expiry = tokio::time::Instant::now() + till_expiry;
            wait_for_hold_expiry(client, guard, b, hold_deadline, &mut hls).await?;
            expiry
        }
        Revocation::CloseOutput => tokio::time::Instant::now(),
    };
    for (format, output, body_a, body_b) in &mut playback {
        let revoked_at = if matches!(action, Revocation::CloseOutput) {
            close_output(client, a, output).await?;
            tokio::time::Instant::now()
        } else {
            revoked_at
        };
        let elapsed = body_a
            .ends(revoked_at)
            .await
            .with_context(|| format!("{action:?} {format}"))?;
        assert_eq!(
            guard.media(field(output, "endpoint")).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        body_b.still_playing().await?;
        println!(
            "{action:?} {format}: A reached EOF in {} ms; old URL rejected; B received new media",
            elapsed.as_millis()
        );
    }

    verify_hls_revocation(client, guard, a, action, hls).await?;
    assert_eq!(camera.count("connected"), connected + 1);
    assert_eq!(camera.count("connected") - camera.count("disconnected"), 1);
    assert_eq!(camera.count("TEARDOWN"), teardown);
    if matches!(action, Revocation::CloseOutput) {
        assert_eq!(release_hold(client, a).await?["state"], "stopped");
        for (_, _, _, body_b) in &mut playback {
            body_b.still_playing().await?;
        }
    }
    assert_eq!(
        release_hold(client, b).await?["device_teardown"],
        "confirmed"
    );
    assert_eq!(camera.count("TEARDOWN"), teardown + 1);
    assert_eq!(camera.count("connected"), camera.count("disconnected"));
    let source = Live {
        guard,
        device: device.clone(),
    };
    assert_eq!(source.lease_state(stream_id).await?, "released");
    Ok(())
}

fn epoch_ms() -> Result<i64> {
    Ok(i64::try_from(
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
    )?)
}

async fn wait_for_hold_expiry(
    client: &mut Client,
    guard: &Guard,
    active: &str,
    hold_deadline: i64,
    hls: &mut [HlsPair],
) -> Result<()> {
    loop {
        let now = epoch_ms()?;
        if now >= hold_deadline {
            return Ok(());
        }
        assert_eq!(renew_hold(client, active).await?["state"], "ready");
        if hold_deadline - now > 1500 {
            for pair in &mut *hls {
                let low_latency = pair.format == "ll_hls";
                tokio::try_join!(
                    pair.a.refresh(guard, low_latency),
                    pair.b.refresh(guard, low_latency)
                )?;
            }
        }
        let remaining = hold_deadline - epoch_ms()?;
        if let Ok(remaining) = u64::try_from(remaining) {
            sleep(Duration::from_millis(remaining.min(5000))).await;
        }
    }
}

struct HlsOutput {
    output: Value,
    resources: Vec<reqwest::Url>,
}

impl HlsOutput {
    async fn refresh(&mut self, guard: &Guard, low_latency: bool) -> Result<()> {
        let endpoint = field(&self.output, "endpoint");
        let response = guard.media(endpoint).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let playlist = response
            .text()
            .await
            .map_err(|_| anyhow::anyhow!("read HLS playlist"))?;
        let base =
            reqwest::Url::parse(endpoint).map_err(|_| anyhow::anyhow!("parse HLS endpoint"))?;
        let quoted_uri = |prefix| {
            playlist.lines().rev().find_map(|line| {
                line.strip_prefix(prefix)?
                    .split_once("URI=\"")?
                    .1
                    .split_once('"')
                    .map(|(uri, _)| uri)
            })
        };
        let init = quoted_uri("#EXT-X-MAP:").context("missing HLS initialization URI")?;
        let Some(segment) = playlist
            .lines()
            .rfind(|line| !line.starts_with('#') && line.contains(".m4s?"))
        else {
            return Ok(());
        };
        let mut resources = vec![base.join(init)?, base.join(segment)?];
        if low_latency {
            let Some(part) = quoted_uri("#EXT-X-PART:") else {
                return Ok(());
            };
            resources.push(base.join(part)?);
        }
        self.resources = resources;
        Ok(())
    }

    async fn verify_media(&self, guard: &Guard) -> Result<()> {
        for (index, uri) in self.resources.iter().enumerate() {
            let response = guard.media(uri.as_str()).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response
                .bytes()
                .await
                .map_err(|_| anyhow::anyhow!("read HLS resource"))?;
            let marker = if index == 0 { b"ftyp" } else { b"moof" };
            assert!(bytes.windows(marker.len()).any(|data| data == marker));
        }
        Ok(())
    }

    async fn verify_revoked(&self, guard: &Guard) -> Result<()> {
        let playlist = field(&self.output, "endpoint");
        assert_eq!(
            guard.media(playlist).await?.status(),
            StatusCode::UNAUTHORIZED
        );
        for (index, uri) in self.resources.iter().enumerate() {
            let status = guard.media(uri.as_str()).await?.status();
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "revoked HLS resource index {index}"
            );
        }
        Ok(())
    }
}

struct HlsPair {
    format: &'static str,
    a: HlsOutput,
    b: HlsOutput,
}

async fn open_hls_outputs(
    client: &mut Client,
    guard: &Guard,
    a: &str,
    b: &str,
) -> Result<Vec<HlsPair>> {
    let mut pairs = Vec::new();
    for format in ["hls", "ll_hls"] {
        let mut pair = HlsPair {
            format,
            a: HlsOutput {
                output: open_output(client, a, format).await?,
                resources: vec![],
            },
            b: HlsOutput {
                output: open_output(client, b, format).await?,
                resources: vec![],
            },
        };
        let low_latency = format == "ll_hls";
        timeout(Duration::from_secs(10), async {
            while pair.a.resources.is_empty() || pair.b.resources.is_empty() {
                tokio::try_join!(
                    pair.a.refresh(guard, low_latency),
                    pair.b.refresh(guard, low_latency)
                )?;
                sleep(Duration::from_millis(150)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| format!("wait for {format} fragments"))??;
        tokio::try_join!(pair.a.verify_media(guard), pair.b.verify_media(guard))?;
        pairs.push(pair);
    }
    Ok(pairs)
}

async fn verify_hls_revocation(
    client: &mut Client,
    guard: &Guard,
    a: &str,
    action: Revocation,
    hls: Vec<HlsPair>,
) -> Result<()> {
    for mut pair in hls {
        if matches!(action, Revocation::CloseOutput) {
            close_output(client, a, &pair.a.output).await?;
        }
        pair.a
            .verify_revoked(guard)
            .await
            .with_context(|| format!("{action:?} {}", pair.format))?;
        pair.b.refresh(guard, pair.format == "ll_hls").await?;
        pair.b.verify_media(guard).await?;
        println!(
            "{action:?} {}: A playlist, initialization and media fragments rejected; B resources readable",
            pair.format
        );
    }
    Ok(())
}
