use super::*;

async fn configure_pair(
    edge: &mut Deployment<'_>,
    public: &mut Deployment<'_>,
    soap: &Soap,
) -> Result<(String, String, Value)> {
    let sender = configure(edge, "mqtt").await?;
    let receiver = configure(public, "http").await?;
    let mut guard = edge.start_guard()?;
    let mut session = edge.start_session()?;
    let api = Guard::connect(edge, false, vec![&mut guard, &mut session]).await?;
    let device = enroll(&api, &soap.address).await?;
    session.stop().await?;
    guard.stop().await?;
    let target = json!({"receiver":"stream-public","publisher":"stream-lab","source_id":device["channels"][0]["channel_id"],
        "device_id":device["device_id"],"session_node_id":"camera-lab","media_profile":device["channels"][0]["profiles"][0]["profile_id"],"integration_id":sender});
    edge.guard["guard"]["http"]["rtc"]["publish_targets"]["lab"] = target.clone();
    public.guard["guard"]["http"]["rtc"]["publish_targets"]["lab"] = target;
    public.guard["guard"]["http"]["rtc"]["publish_targets"]["lab"]["integration_id"] =
        json!(receiver);
    public.guard["guard"]["registry"]["allowed_nodes"][1]["id"] = json!("stream-public");
    public.stream["server"]["name"] = json!("stream-public");
    let endpoint = public.guard["guard"]["http"]["rtc"]["streams"]["stream-lab"].clone();
    public.guard["guard"]["http"]["rtc"]["streams"] = json!({"stream-public":endpoint});
    let directory = edge.directory.path();
    let ca = public.directory.path().join("ca.pem");
    let trust = public.directory.path().join("clients.pem");
    fs::write(
        &trust,
        [fs::read(&ca)?, fs::read(directory.join("ca.pem"))?].concat(),
    )?;
    public.stream["server"]["rtc"]["client_ca"] = json!(trust);
    public.stream["server"]["rtc"]["publisher_certificates"] =
        json!({"lab":edge.stream_fingerprint});
    edge.stream["server"]["rtc"]["publish_remotes"] = json!({"lab":{"endpoint":endpoint,"ca":ca,"media_ip":public.stream["server"]["rtc"]["media_ip"]}});
    Ok((sender, receiver, device))
}

async fn first_frame<F: Future<Output = Result<Value>>>(
    read: &impl Fn() -> F,
    client: &mut mqtt::Client,
    inspect: &Value,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(9);
    let first = loop {
        let media = read().await?["media"].clone();
        if media["receiving"] == true {
            break media;
        }
        if Instant::now() >= deadline {
            let edge = client.call(inspect).await?;
            bail!(
                "no decoded frame, edge {:?} connected={:?} frames={:?}, receiver {:?} connected={:?}",
                edge["media"]["reason"],
                edge["media"]["connected"],
                edge["media"]["video_frames"],
                media["reason"],
                media["connected"]
            )
        }
        sleep(Duration::from_millis(200)).await;
    };
    ensure!(first["first_decoded_at_ms"].as_i64().unwrap() > 0 && first["viewers"] == json!([]));
    Ok(first)
}

async fn viewers(p: &Guard, key: &str, secret: &str, publish: &str, until: i64) -> Result<()> {
    let name = format!("publish:lab:{publish}");
    let viewer = || {
        rtc::verify(
            rtc::Binding::Signed(p, key, secret, None),
            &name,
            "",
            "H264",
        )
    };
    let timeline = async {
        let mut counts = vec![0];
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let media = p
                .get(&format!("/api/v2/rtc/publications/lab/{publish}"))
                .await?["media"]
                .clone();
            ensure!(
                media["negotiation"] == 1 && media["receiving"] == true,
                "uplink interrupted"
            );
            let count = media["viewers"].as_array().context("viewers")?.len();
            if counts.last() != Some(&count) {
                counts.push(count);
            }
            if counts == [0, 1, 2, 1, 0] {
                break;
            }
            ensure!(Instant::now() < deadline, "viewer counts {counts:?}");
            sleep(Duration::from_millis(120)).await;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(
        viewer(),
        async {
            sleep(Duration::from_millis(1200)).await;
            viewer().await
        },
        timeline
    )?;
    let view = p
        .get(&format!("/api/v2/rtc/publications/lab/{publish}"))
        .await?;
    assert_eq!(view["media"]["viewers"], json!([]));
    assert_eq!(view["media"]["authorized_until_ms"], until);
    Ok(())
}

async fn start_input(
    client: &mut mqtt::Client,
    device: &Value,
    p: &Guard,
) -> Result<(Value, String)> {
    let subscription = id();
    let start=client.command("stream.start",field(device,"device_id"),json!({"subscription_id":subscription,"channel_id":device["channels"][0]["channel_id"],
        "profile_id":device["channels"][0]["profiles"][0]["profile_id"],"catalog_revision":device["revision"]}),false);
    let held = client.call(&start).await?;
    let stream = field(&held, "stream_id");
    timeout(Duration::from_secs(12), async {
        loop {
            let renew = client.command("stream.renew", &subscription, json!({}), false);
            if client.call(&renew).await?["state"] == "ready" {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await??;
    let nodes = p.get("/api/v2/nodes").await?;
    let instance = field(
        nodes
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["node_id"] == "stream-public")
            .context("receiver")?,
        "instance_id",
    );
    let source = json!({"target_id":"lab","stream_id":stream,"subscription_id":subscription});
    Ok((source, instance.to_owned()))
}

async fn transfer(
    client: &mut mqtt::Client,
    sender: &str,
    p: &Guard,
    cred: &Value,
    local: &str,
    device: &Value,
) -> Result<String> {
    let key = field(&cred["credential"], "access_key");
    let secret = field(cred, "secret");
    let (source, instance) = start_input(client, device, p).await?;
    let stream = field(&source, "stream_id");
    let subscription = field(&source, "subscription_id");
    let mut wrong = source.clone();
    wrong["subscription_id"] = json!(local);
    let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    ensure!(client.call(&json!({"integration_id":sender,"command_id":id(),"issued_at_ms":now,"expires_at_ms":now+30000,"action":"stream.publish.source","target":id(),"payload":wrong})).await.is_err(),"foreign subscriber accepted");
    verify_output(client, sender, p, (key, secret), &instance, &source, false).await?;
    let release = client.command("stream.release", subscription, json!({}), false);
    client.call(&release).await?;
    Ok(stream.to_owned())
}

async fn verify_revocation(client: &mut mqtt::Client, inspect: &Value, stop: &Value) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(7);
    loop {
        let mut next = inspect.clone();
        reissue(&mut next);
        let status = client.call(&next).await?;
        if status["state"] == "closed" {
            assert_eq!(status["media"]["reason"], "receiver_unconfirmed");
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "edge still sending after revocation"
        );
        sleep(Duration::from_millis(250)).await;
    }
    for _ in 0..2 {
        let mut next = stop.clone();
        reissue(&mut next);
        assert_eq!(client.call(&next).await?["state"], "closed");
    }
    let mut revive = stop.clone();
    reissue(&mut revive);
    revive["payload"]["operation"] = json!("start");
    revive["payload"]["negotiation"] = json!(2);
    ensure!(
        client
            .call(&revive)
            .await
            .is_err_and(|err| err.to_string().contains("failed with")),
        "revoked publication restarted with a later negotiation"
    );
    Ok(())
}

async fn create_output(
    client: &mut mqtt::Client,
    start: Value,
    input: &Value,
    publish: &str,
) -> Result<()> {
    let mut create = start.clone();
    create["command_id"] = json!(id());
    create["action"] = json!("stream.output.create");
    create["target"] = input["stream_id"].clone();
    create["payload"]
        .as_object_mut()
        .unwrap()
        .remove("operation");
    create["payload"]["output_type"] = json!("publish");
    create["payload"]["publish_id"] = json!(publish);
    assert_eq!(client.call(&create).await?["state"], "reserved");
    assert_eq!(client.call(&start).await?["state"], "reserved");
    Ok(())
}

fn epoch_ms() -> Result<i64> {
    Ok(i64::try_from(
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
    )?)
}

async fn verify_output(
    client: &mut mqtt::Client,
    sender: &str,
    p: &Guard,
    (key, secret): (&str, &str),
    instance: &str,
    input: &Value,
    faults: bool,
) -> Result<Value> {
    let publish = id();
    let command = |op: &str, payload: Value| {
        let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        json!({"integration_id":sender,"command_id":id(),"issued_at_ms":now,"expires_at_ms":now+30000,"action":format!("stream.publish.{op}"),"target":publish,"payload":payload})
    };

    let probe = client.call(&command("source", input.clone())).await?;
    let now = epoch_ms()?;
    let b = json!({"publish_id":publish,"target_id":"lab","receiver_instance_id":instance,"publisher_instance_id":probe["publisher_instance_id"],
        "source_generation":probe["source_generation"],"expires_at_ms":now+10000});
    let post = |action: &str| {
        signed_request(
            p,
            key,
            secret,
            format!("/openapi/v1/publications/{action}"),
            Some(b.clone()),
            id(),
        )
    };
    let read = || {
        signed_request(
            p,
            key,
            secret,
            format!(
                "/openapi/v1/publications/query?publish_id={publish}&receiver_instance_id={instance}&target_id=lab"
            ),
            None,
            String::new(),
        )
    };
    assert!(post("reserve").await?["media"].is_null());
    let output = |op: &str| {
        let mut body = b.clone();
        body.as_object_mut().unwrap().remove("publish_id");
        body["stream_id"] = input["stream_id"].clone();
        body["subscription_id"] = input["subscription_id"].clone();
        body["negotiation"] = json!(1);
        body["operation"] = json!(op);
        command("output", body)
    };
    create_output(client, output("start"), input, &publish).await?;
    let first = first_frame(&read, client, &output("inspect")).await?;
    let until = now + 29500;
    let mut renew = b.clone();
    renew["negotiation"] = json!(2);
    renew["renew_until_ms"] = json!(until);
    let extend = |body| {
        signed_request(
            p,
            key,
            secret,
            "/openapi/v1/publications/reserve".into(),
            Some(body),
            id(),
        )
    };
    ensure!(
        extend(renew.clone()).await.is_err(),
        "foreign negotiation extended the lease"
    );
    renew["negotiation"] = json!(1);
    for _ in 0..2 {
        assert_eq!(
            extend(renew.clone()).await?["media"]["authorized_until_ms"],
            until
        );
        let mut renew = output("renew");
        renew["payload"]["renew_until_ms"] = json!(until);
        assert_eq!(
            client.call(&renew).await?["media"]["authorized_until_ms"],
            until
        );
    }
    if faults {
        return Ok(output("inspect"));
    }
    tokio::try_join!(
        viewers(p, key, secret, &publish, until),
        rtc::verify(
            rtc::Binding::Mqtt(client),
            field(input, "stream_id"),
            field(input, "subscription_id"),
            "H264"
        ),
    )?;
    let remaining = (now + 10300 - epoch_ms()?).max(0).try_into()?;
    sleep(Duration::from_millis(remaining)).await;
    let last = read().await?;
    assert_eq!(last["media"]["receiving"], true);
    ensure!(last["media"]["video_frames"].as_u64() > first["video_frames"].as_u64());

    assert_eq!(post("close").await?["state"], "closed");
    verify_revocation(client, &output("inspect"), &output("stop")).await?;
    ensure!(extend(renew).await.is_err(), "revoked publication revived");
    let result = client.call(&output("inspect")).await?;
    assert_eq!(result["state"], "closed");
    Ok(result)
}

#[tokio::test]
#[ignore = "requires GMV_ONVIF_RTC=1, two local deployments, Mosquitto, FFmpeg and Chromium"]
async fn simultaneous_viewers() -> Result<()> {
    run_pair(false).await
}

async fn fixture(edge: &Deployment<'_>, camera: &Camera) -> Result<Soap> {
    let channels = if enabled("GMV_VIDEO_FULL_MATRIX") {
        2
    } else {
        1
    };
    let profiles = (1..=channels)
        .map(|id| Profile {
            id,
            source: id,
            codec: "H264",
            uri: camera.uri().into(),
        })
        .collect();
    Soap::start(edge.network.camera, &edge.device_password, false, profiles).await
}

fn setup_turn(
    edge: &mut Deployment<'_>,
    public: &mut Deployment<'_>,
    faults: bool,
) -> Result<Option<tokio::process::Child>> {
    let relay = (enabled("GMV_RTC_TURN") && !faults)
        .then(|| public.start_turn())
        .transpose()?;
    if relay.is_some() {
        edge.guard["guard"]["http"]["rtc"]["turn"] =
            public.guard["guard"]["http"]["rtc"]["turn"].clone();
        edge.guard["guard"]["http"]["rtc"]["turn"]["secret_file"] =
            json!(public.directory.path().join("turn.key"));
    }
    Ok(relay)
}

async fn run_pair(faults: bool) -> Result<()> {
    let network = Network::new().await?;
    let mut edge = Deployment::new(&network, true)?;
    let mut public = Deployment::new(&network, true)?;
    let camera = Camera::start(network.camera, Codec::H264, &edge.device_password).await?;
    let soap = fixture(&edge, &camera).await?;
    let (sender, receiver, device) = configure_pair(&mut edge, &mut public, &soap).await?;
    let avai_config = env::var_os("AVAI_TEST_ORT_LIBRARY")
        .filter(|_| !faults)
        .map(|_| video::prepare_avai(&mut edge, true))
        .transpose()?;
    let mut relay = setup_turn(&mut edge, &mut public, faults)?;
    let directory = edge.directory.path();
    let [port] = support::ports();
    fs::write(
        directory.join("mosquitto.conf"),
        format!("listener {port} 127.0.0.1\nallow_anonymous true\n"),
    )?;
    let mut broker = mqtt::broker(directory)?;
    let (mut eg, mut es, mut et) = (
        edge.start_guard()?,
        edge.start_session()?,
        edge.start_stream()?,
    );
    let avai = avai_config
        .as_ref()
        .map(|cfg| edge.start("avai", cfg))
        .transpose()?;
    let (mut pg, mut ps, mut pt) = (
        public.start_guard()?,
        public.start_session()?,
        public.start_stream()?,
    );
    let e = Guard::connect(&edge, true, vec![&mut eg, &mut es, &mut et]).await?;
    let p = Guard::connect(&public, true, vec![&mut pg, &mut ps, &mut pt]).await?;
    for (api, transport) in [(&e, "mqtt"), (&p, "http")] {
        api.post("/api/v2/integrations/business",json!({"request_id":id(),"name":"publication test","transport":transport,"inbound_enabled":true,
            "outbound_enabled":false,"enabled":true,"expected_config_version":1,"scopes":["streams:publish","streams:preview","streams:write"]})).await?;
    }
    let cred = p
        .post(
            &format!("/api/v2/integrations/{receiver}/credentials"),
            json!({"purpose":"http_inbound_verify"}),
        )
        .await?;
    let path = "/api/v2/integrations/business/mqtt/runtime";
    e.post(
        path,
        json!({"request_id":id(),"protocol_version":"v5","broker":"127.0.0.1","port":port,
        "client_id":id(),"tls":false,"publish_event_ttl_sec":60,"expected_config_version":0}),
    )
    .await?;
    let (mut client, task) = mqtt::connect_client(port, sender.clone())?;
    mqtt::broker_ready(&e, path, directory, &sender).await?;
    if faults {
        (pg, pt, et) = recover_publication(
            (&edge, &public),
            (pg, pt, et),
            (&e, &p),
            &mut client,
            &sender,
            &cred,
            &device,
        )
        .await?;
    } else {
        let playback = Box::pin(consumers(
            &e,
            &edge.origin,
            &device,
            &camera,
            &mut client,
            &sender,
            (&p, &cred),
        ));
        if let Some(avai) = avai {
            video::install_temporal_model(directory).await?;
            verify_analysis(&e, &device, &camera, playback).await?;
            avai.stop().await?;
        } else {
            playback.await?;
            assert_eq!(camera.count("TEARDOWN"), 1);
        }
    }
    client.cancel.cancel();
    task.await??;
    if let Some(turn) = relay.as_mut() {
        turn.kill().await?;
    }
    for daemon in [et, pt, es, ps, eg, pg] {
        daemon.stop().await?;
    }
    broker.kill().await?;
    Ok(())
}

async fn consumers(
    e: &Guard,
    origin: &str,
    device: &Value,
    camera: &Camera,
    client: &mut mqtt::Client,
    sender: &str,
    (p, cred): (&Guard, &Value),
) -> Result<()> {
    let live = Live {
        guard: e,
        device: device.clone(),
    };
    let local = id();
    live.start(&local, 0, 0)
        .await
        .context("local preview start")?;
    live.ready(&local, |_| true, false).await?;
    let output = live.renew(&local, true).await?;
    let endpoint = field(&output["output"], "endpoint");
    let (stream, ()) =
        tokio::try_join!(transfer(client, sender, p, cred, &local, device), async {
            sleep(Duration::from_secs(3)).await;
            decode_sample(e, endpoint, origin, None)
                .await
                .context("local fMP4")
        })?;
    assert_eq!(camera.count("PLAY"), 1);
    assert_eq!(live.renew(&local, false).await?["stream_id"], stream);
    assert_eq!(camera.count("TEARDOWN"), 0);
    live.stop(&local).await?;
    Ok(())
}

async fn verify_analysis(
    e: &Guard,
    device: &Value,
    camera: &Camera,
    playback: impl Future<Output = Result<()>>,
) -> Result<()> {
    timeout(Duration::from_secs(20), async {
        loop {
            let nodes = e.get("/api/v2/nodes").await?;
            if nodes.as_array().is_some_and(|ns| {
                ns.iter().any(|n| {
                    n["node_id"] == "avai-lab"
                        && n["health"] == "READY"
                        && n["scheduling"] == "ENABLED"
                        && n["capabilities"]
                            .as_array()
                            .is_some_and(|caps| caps.iter().any(|c| c == "video.motion.test"))
                })
            }) && e
                .get("/api/v2/ai/video-models")
                .await?
                .as_array()
                .is_some_and(|v| !v.is_empty())
            {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("AVAI readiness")??;
    let task=e.post("/api/v2/ai/tasks",json!({"request_id":id(),"capability":"video.motion.test",
        "live_video":{"source":{"protocol":"onvif","session_node_id":"camera-lab","device_id":device["device_id"],
            "channel_id":device["channels"][0]["channel_id"],"profile_id":device["channels"][0]["profiles"][0]["profile_id"],
            "catalog_revision":device["revision"]},"mode":"encoded_access_units","model_id":"temporal-difference",
            "model_version":"1","model_revision":"r1","avai_node_id":"avai-lab","duration_ms":45000,"max_windows":0}})).await.context("start AVAI")?;
    let task = field(&task, "task_id");
    let first = video::await_window(e, task, "encoded_access_units", false).await?;
    playback.await?;
    let last = video::await_window(e, task, "encoded_access_units", false).await?;
    assert_eq!(last["state"], "running");
    assert!(
        last["video_window"]["windows_completed"].as_u64()
            > first["video_window"]["windows_completed"].as_u64()
    );
    assert_eq!(camera.count("TEARDOWN"), 0);
    e.post(
        &format!("/api/v2/ai/tasks/{task}/cancel"),
        json!({"request_id":id()}),
    )
    .await?;
    timeout(Duration::from_secs(15), async {
        loop {
            let current = e.get(&format!("/api/v2/ai/tasks/{task}")).await?;
            if current["state"] == "cancelled"
                && current["resource_release"] == "released"
                && camera.count("TEARDOWN") == 1
            {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await?
}

#[tokio::test]
#[ignore = "requires GMV_ONVIF_RTC=1 and two local deployments"]
async fn process_recovery() -> Result<()> {
    run_pair(true).await
}

fn reissue(command: &mut Value) {
    let now = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    command["command_id"] = json!(id());
    command["issued_at_ms"] = json!(now);
    command["expires_at_ms"] = json!(now + 30000);
}

async fn recover_publication(
    (edge, public): (&Deployment<'_>, &Deployment<'_>),
    (mut guard, mut receiver, mut publisher): (Daemon, Daemon, Daemon),
    (e, p): (&Guard, &Guard),
    client: &mut mqtt::Client,
    sender: &str,
    cred: &Value,
    device: &Value,
) -> Result<(Daemon, Daemon, Daemon)> {
    let auth = (
        field(&cred["credential"], "access_key"),
        field(cred, "secret"),
    );
    let (source, instance) = start_input(client, device, p).await?;
    let inspect = verify_output(client, sender, p, auth, &instance, &source, true).await?;
    let path = format!("/api/v2/rtc/publications/lab/{}", field(&inspect, "target"));
    let before = p.get(&path).await?;
    guard.crash().await?;
    guard = public.start_guard()?;
    let p = Guard::connect(public, true, vec![&mut guard, &mut receiver]).await?;
    let after = p
        .get(&path)
        .await
        .context("reconnect Guard during publication")?;
    assert_eq!(after["receiver_instance_id"], instance);
    assert_eq!(after["media"]["receiving"], true);
    assert!(after["media"]["video_frames"].as_u64() > before["media"]["video_frames"].as_u64());
    receiver.crash().await?;
    receiver = public.start_stream()?;
    let p = Guard::connect(public, true, vec![&mut guard, &mut receiver]).await?;
    ensure!(p.get(&path).await.is_err(), "old receiver snapshot reused");
    let mut stop = inspect.clone();
    stop["payload"]["operation"] = json!("stop");
    verify_revocation(client, &inspect, &stop)
        .await
        .context("edge after receiver restart")?;
    let (new_source, new_instance) = start_input(client, device, &p).await?;
    assert_ne!(new_instance, instance);
    assert_eq!(new_source["stream_id"], source["stream_id"]);
    let mut current =
        verify_output(client, sender, &p, auth, &new_instance, &new_source, true).await?;
    let path = format!("/api/v2/rtc/publications/lab/{}", field(&current, "target"));
    reissue(&mut stop);
    client
        .call(&stop)
        .await
        .context("late stop for former instance")?;
    assert_eq!(p.get(&path).await?["media"]["receiving"], true);
    let old = field(&current["payload"], "publisher_instance_id").to_owned();
    publisher.crash().await?;
    publisher = edge.start_stream()?;
    timeout(Duration::from_secs(16), async {
        loop {
            let nodes = e.get("/api/v2/nodes").await?;
            let new = nodes.as_array().unwrap().iter().any(|node| {
                node["node_id"] == "stream-lab"
                    && node["instance_id"] != old
                    && node["connection"] == "CONNECTED"
            });
            let snapshot = p.get(&path).await?;
            if new
                && snapshot["media"]["receiving"] == false
                && snapshot["media"]["connected"] == false
            {
                assert_eq!(snapshot["media"]["viewers"], json!([]));
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("receiver still live after publisher restart")??;
    reissue(&mut current);
    ensure!(
        client
            .call(&current)
            .await
            .is_err_and(|err| err.to_string().contains("failed with")),
        "old publisher instance accepted"
    );
    let mut close = current["payload"].clone();
    for field in ["negotiation", "stream_id", "subscription_id", "operation"] {
        close.as_object_mut().unwrap().remove(field);
    }
    close["publish_id"] = current["target"].clone();
    let closed = signed_request(
        &p,
        auth.0,
        auth.1,
        "/openapi/v1/publications/close".into(),
        Some(close),
        id(),
    )
    .await?;
    assert_eq!(closed["state"], "closed");
    Ok((guard, receiver, publisher))
}
