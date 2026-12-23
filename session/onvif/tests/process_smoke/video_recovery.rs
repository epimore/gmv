use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gmv_protocol::{
    avai::v1::{
        AiTaskState, CancelTaskRequest, CancelTaskResponse, CreateTaskRequest, CreateTaskResponse,
        FinalizeImageUploadRequest, FinalizeImageUploadResponse, PrepareImageUploadRequest,
        PrepareImageUploadResponse, QueryCapabilitiesRequest, QueryCapabilitiesResponse,
        QueryTaskRequest, QueryTaskResponse, VideoTaskCoordinationRequest,
        avai_control_client::AvaiControlClient,
        avai_control_server::{AvaiControl, AvaiControlServer},
    },
    common::v1::{NodeIdentity, NodeKind},
    guard::v1::{QueryRouteRequest, guard_control_client::GuardControlClient},
    session::onvif::v1::{SubscriptionRequest, onvif_live_client::OnvifLiveClient},
};
use tonic::{Request, Response, Status, transport::Channel};

use super::*;

struct Fixture<'a> {
    deployment: Deployment<'a>,
    client: Guard,
    device: Value,
    camera: Camera,
    guard: Daemon,
    session: Daemon,
    stream: Daemon,
    avai: Daemon,
    avai_config: Value,
    avai_endpoint: String,
    proxy: Option<Relay>,
    _soap: Soap,
}

impl<'a> Fixture<'a> {
    async fn start(
        network: &'a Network,
        checkpoint: Option<&str>,
        rpc: Option<Loss>,
    ) -> Result<Self> {
        let mut deployment = Deployment::new(network, true)?;
        let mut avai_config = prepare_avai(&mut deployment, false)?;
        let port = avai_config["server"]["grpc_port"]
            .as_u64()
            .context("AVAI port")?;
        let avai_endpoint = format!("http://127.0.0.1:{port}");
        let proxy = if let Some(loss) = rpc {
            avai_config["server"]["host"] = json!("127.0.0.2");
            Some(
                Relay::start(
                    format!("127.0.0.2:{port}").parse()?,
                    avai_endpoint.clone(),
                    loss,
                )
                .await?,
            )
        } else {
            None
        };
        let camera =
            Camera::start(network.camera, Codec::H264, &deployment.device_password).await?;
        let soap = Soap::start(
            network.camera,
            &deployment.device_password,
            false,
            vec![Profile {
                id: 1,
                source: 1,
                codec: "H264",
                uri: camera.uri().into(),
            }],
        )
        .await?;
        let (mut guard, mut session, mut stream, mut avai) = (
            if let Some(stage) = checkpoint {
                deployment.start_guard_at_video_checkpoint(stage)?
            } else {
                deployment.start_guard()?
            },
            deployment.start_session()?,
            deployment.start_stream()?,
            deployment.start("avai", &avai_config)?,
        );
        install_temporal_model(deployment.directory.path()).await?;
        let client = Guard::connect(
            &deployment,
            true,
            vec![&mut guard, &mut session, &mut stream, &mut avai],
        )
        .await?;
        timeout(Duration::from_secs(10), async {
            loop {
                if client
                    .get("/api/v2/ai/video-models")
                    .await?
                    .as_array()
                    .is_some_and(|models| !models.is_empty())
                {
                    return Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        let device = enroll(&client, &soap.address).await?;
        Ok(Self {
            deployment,
            client,
            device,
            camera,
            guard,
            session,
            stream,
            avai,
            avai_config,
            avai_endpoint,
            proxy,
            _soap: soap,
        })
    }

    fn input(&self, request_id: &str, mode: &str) -> Value {
        json!({
            "request_id": request_id, "capability": "video.motion.test",
            "live_video": {
                "source": {"protocol": "onvif", "session_node_id": "camera-lab",
                    "device_id": self.device["device_id"], "channel_id": self.device["channels"][0]["channel_id"],
                    "profile_id": self.device["channels"][0]["profiles"][0]["profile_id"], "catalog_revision": self.device["revision"]},
                "mode": mode, "model_id": "temporal-difference", "model_version": "1",
                "model_revision": "r1", "avai_node_id": "avai-lab", "duration_ms": 105_000
            }
        })
    }

    async fn start_task(&self, mode: &str) -> Result<String> {
        let created = self
            .client
            .post("/api/v2/ai/tasks", self.input(&id(), mode))
            .await?;
        Ok(field(&created, "task_id").into())
    }

    async fn cancel(&self, task: &str) -> Result<Value> {
        self.client
            .post(
                &format!("/api/v2/ai/tasks/{task}/cancel"),
                json!({"request_id": id()}),
            )
            .await
    }

    async fn close(self) -> Result<()> {
        self.avai.stop().await?;
        self.stream.stop().await?;
        self.session.stop().await?;
        self.guard.stop().await?;
        Ok(())
    }

    async fn record(&self, task: &str) -> Result<Value> {
        use base_db::sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};
        let mut connection = SqliteConnectOptions::new()
            .filename(self.deployment.directory.path().join("guard.db"))
            .read_only(true)
            .connect()
            .await?;
        let row: String =
            base_db::sqlx::query_scalar("SELECT intent FROM guard_live_analysis WHERE task_id=?")
                .bind(task)
                .fetch_one(&mut connection)
                .await?;
        Ok(serde_json::from_str(&row)?)
    }
}

async fn task_view(client: &Guard, task: &str, state: &str) -> Result<Value> {
    timeout(Duration::from_secs(25), async {
        loop {
            if let Ok(view) = client.get(&format!("/api/v2/ai/tasks/{task}")).await {
                if view["state"] == state {
                    return Ok::<_, anyhow::Error>(view);
                }
                ensure!(
                    view["state"] != "failed",
                    "unexpected AVAI failure: {:?}",
                    view["error_code"]
                );
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .with_context(|| format!("task {task} did not reach {state}"))?
}

async fn write_stale_grant(deployment: &Deployment<'_>, task: &str, expiry: i64) -> Result<()> {
    use base_db::sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};
    use prost::Message as _;
    let mut connection = SqliteConnectOptions::new()
        .filename(deployment.directory.path().join("guard.db"))
        .connect()
        .await?;
    let body: String =
        base_db::sqlx::query_scalar("SELECT intent FROM guard_live_analysis WHERE task_id=?")
            .bind(task)
            .fetch_one(&mut connection)
            .await?;
    let mut intent: Value = serde_json::from_str(&body)?;
    let raw: Vec<u8> = serde_json::from_value(intent["grant"].clone())?;
    let mut grant = AuthorizeFramesRequest::decode(raw.as_slice())?;
    grant.expires_at_epoch_ms = expiry;
    intent["grant"] = json!(grant.encode_to_vec());
    base_db::sqlx::query("UPDATE guard_live_analysis SET intent=? WHERE task_id=?")
        .bind(serde_json::to_string(&intent)?)
        .bind(task)
        .execute(&mut connection)
        .await?;
    Ok(())
}

fn key_from(view: &Value, task: &str) -> FrameSubscriptionKey {
    FrameSubscriptionKey {
        task_id: task.into(),
        task_generation: 1,
        avai: Some(NodeIdentity {
            node_id: field(view, "node_id").into(),
            instance_id: field(view, "instance_id").into(),
            kind: NodeKind::Avai as i32,
        }),
        ..Default::default()
    }
}

async fn fresh_window(client: &Guard, task: &str, mode: &str, previous: u64) -> Result<()> {
    timeout(Duration::from_secs(15), async {
        loop {
            let result = await_window(client, task, mode, false).await?;
            if result["video_window"]["windows_completed"]
                .as_u64()
                .unwrap()
                > previous
            {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("did not persist a fresh window")?
}

#[tokio::test]
#[ignore = "requires built GMV processes and ORT; exceeds two real lease renewal intervals"]
async fn renewed_ab_survive_guard_crash() -> Result<()> {
    let network = Network::new().await?;
    let mut run = Fixture::start(&network, None, None).await?;
    let a = run.start_task("encoded_access_units").await?;
    let b = run.start_task("decoded_frames").await?;
    let a_first = await_window(&run.client, &a, "encoded_access_units", false).await?;
    let b_first = await_window(&run.client, &b, "decoded_frames", false).await?;
    let mut frames = connect_consumer(&run.deployment, "guard").await?;
    let a_key = key_from(&a_first, &a);
    let b_key = key_from(&b_first, &b);
    let initial_a = frames
        .query_frames(a_key.clone())
        .await?
        .into_inner()
        .expires_at_epoch_ms;
    let initial_b = frames
        .query_frames(b_key.clone())
        .await?
        .into_inner()
        .expires_at_epoch_ms;
    sleep(Duration::from_secs(34)).await;
    for (task, key, initial) in [(&a, a_key, initial_a), (&b, b_key, initial_b)] {
        let actual = frames.query_frames(key).await?.into_inner();
        ensure!(
            !actual.closed && actual.expires_at_epoch_ms >= initial + 22_000,
            "at least two renewals must extend the actual lease"
        );
        let intent = run.record(task).await?;
        let persisted: Vec<u8> = serde_json::from_value(intent["grant"].clone())?;
        let saved = <AuthorizeFramesRequest as prost::Message>::decode(persisted.as_slice())?;
        assert_eq!(saved.expires_at_epoch_ms, actual.expires_at_epoch_ms);
    }
    let uncached_a = run.client.get(&format!("/api/v2/ai/tasks/{a}")).await?;
    let uncached_b = run.client.get(&format!("/api/v2/ai/tasks/{b}")).await?;
    run.guard.crash().await?;
    // Recreate a crash after Stream renewed but before Guard committed that renewal.
    write_stale_grant(&run.deployment, &a, initial_a).await?;
    let guard = run.deployment.start_guard()?;
    run.guard = guard;
    run.client = Guard::connect(
        &run.deployment,
        true,
        vec![
            &mut run.guard,
            &mut run.session,
            &mut run.stream,
            &mut run.avai,
        ],
    )
    .await?;
    fresh_window(
        &run.client,
        &a,
        "encoded_access_units",
        uncached_a["video_window"]["windows_completed"]
            .as_u64()
            .unwrap(),
    )
    .await?;
    fresh_window(
        &run.client,
        &b,
        "decoded_frames",
        uncached_b["video_window"]["windows_completed"]
            .as_u64()
            .unwrap(),
    )
    .await?;
    assert_eq!(run.camera.count("PLAY"), 1);
    assert_eq!(run.camera.count("TEARDOWN"), 0);
    assert_subscription_capacity(&mut frames, key_from(&a_first, &a)).await?;
    run.cancel(&a).await?;
    task_view(&run.client, &a, "cancelled").await?;
    assert_eq!(run.camera.count("TEARDOWN"), 0);
    run.cancel(&b).await?;
    task_view(&run.client, &b, "cancelled").await?;
    assert_eq!(run.camera.count("TEARDOWN"), 1);
    println!(
        "A/B crossed two renewals and a Guard crash, kept both task IDs and one PLAY, then released with one TEARDOWN"
    );
    run.close().await
}

#[tokio::test]
#[ignore = "requires built GMV processes, FFmpeg and ONNX Runtime"]
async fn guard_outage_preserves_existing_pull_and_both_tasks() -> Result<()> {
    let network = Network::new().await?;
    for outage in [5_u32, 8, 15] {
        let mut run = Fixture::start(&network, None, None).await?;
        let (tasks, keys) = start_ab(&run).await?;
        let preview = id();
        let video = Live {
            guard: &run.client,
            device: run.device.clone(),
        };
        video.start(&preview, 0, 0).await?;
        verify_preview(&video, &preview, &run.deployment.origin).await?;

        let connection = pull_connection(&run, &tasks[0]).await?;
        let mut authority =
            PullAuthorityClient::new(session_channel(&run.deployment, "stream").await?);
        let mut frames = connect_consumer(&run.deployment, "guard").await?;
        let mut avai = AvaiControlClient::connect(run.avai_endpoint.clone()).await?;
        let held = run.record(&tasks[0]).await?["held"].clone();
        timeout(Duration::from_secs(16), async {
            loop {
                let (deadlines, _) = ab_running(&mut avai, &mut frames, &tasks, &keys).await?;
                if deadlines.into_iter().min().unwrap() - test_epoch_ms()
                    > i64::from(outage + 6) * 1000
                {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("both original tasks must have enough lease for the test outage")??;
        run.guard.crash().await?;
        let started = tokio::time::Instant::now();
        let (deadlines, before) = ab_running(&mut avai, &mut frames, &tasks, &keys).await?;
        let expiry = offline_pull_authorization(&mut authority, &connection).await?;
        let mut session = OnvifLiveClient::new(session_channel(&run.deployment, "guard").await?);
        let renew = held_request(&held, &tasks[0])?;
        assert_eq!(
            session.renew_live(renew).await.unwrap_err().code(),
            Code::Unavailable
        );

        tokio::time::sleep_until(started + Duration::from_secs(u64::from(outage))).await;
        let rechecked = authority.validate_pull(connection).await?.into_inner();
        assert_eq!(rechecked.expires_at_epoch_ms, expiry);
        let (offline_deadlines, mut offline) =
            ab_running(&mut avai, &mut frames, &tasks, &keys).await?;
        assert_eq!(offline_deadlines, deadlines);
        assert!(
            offline
                .into_iter()
                .zip(before)
                .all(|(after, before)| after > before)
        );
        assert_one_connected(&run.camera);
        run.guard = run.deployment.start_guard()?;
        run.client = Guard::connect(
            &run.deployment,
            true,
            vec![
                &mut run.guard,
                &mut run.session,
                &mut run.stream,
                &mut run.avai,
            ],
        )
        .await?;

        if outage == 15 {
            let original_deadline = *deadlines.iter().max().unwrap();
            let remaining = (original_deadline - test_epoch_ms()).max(0).cast_unsigned();
            sleep(Duration::from_millis(remaining)).await;
            let (renewed, windows) = ab_running(&mut avai, &mut frames, &tasks, &keys).await?;
            assert!(renewed.into_iter().all(|expiry| expiry > original_deadline));
            offline = windows;
        }
        for (i, mode) in ["encoded_access_units", "decoded_frames"]
            .into_iter()
            .enumerate()
        {
            fresh_window(&run.client, &tasks[i], mode, offline[i]).await?;
        }
        let video = Live {
            guard: &run.client,
            device: run.device.clone(),
        };
        verify_preview(&video, &preview, &run.deployment.origin).await?;
        assert_one_connected(&run.camera);
        for task in &tasks {
            run.cancel(task).await?;
            task_view(&run.client, task, "cancelled").await?;
            assert_one_connected(&run.camera);
        }
        video.stop(&preview).await?;
        assert_eq!(run.camera.count("TEARDOWN"), 1);
        println!(
            "Guard offline {outage}s: original A/B wrote new windows while Guard was down; preview shared one PLAY and final TEARDOWN"
        );
        run.close().await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires built GMV processes, FFmpeg and ONNX Runtime"]
async fn guard_outage_expires_and_reclaims_the_pull() -> Result<()> {
    let network = Network::new().await?;
    let mut run = Fixture::start(&network, None, None).await?;
    let (tasks, keys) = start_ab(&run).await?;
    let connection = pull_connection(&run, &tasks[0]).await?;
    let mut authority = PullAuthorityClient::new(session_channel(&run.deployment, "stream").await?);
    let mut frames = connect_consumer(&run.deployment, "guard").await?;
    run.guard.crash().await?;
    let deadline = offline_pull_authorization(&mut authority, &connection).await?;
    timeout(Duration::from_secs(52), async {
        while run.camera.count("disconnected") == 0 {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("owner-expired RTSP connection remained open")?;
    assert!(test_epoch_ms() >= deadline);
    assert_eq!(run.camera.count("PLAY"), 1);
    assert_eq!(run.camera.count("TEARDOWN"), 1);
    let denied = authority.validate_pull(connection).await.unwrap_err();
    if denied.code() == Code::FailedPrecondition {
        assert_eq!(denied.message(), "ONVIF pull authorization expired");
    } else {
        assert_eq!(denied.code(), Code::PermissionDenied);
    }
    let mut avai = AvaiControlClient::connect(run.avai_endpoint.clone()).await?;
    for (key, task) in keys.into_iter().zip(&tasks) {
        assert!(frames.query_frames(key).await?.get_ref().closed);
        let ended = avai
            .query_task(QueryTaskRequest {
                task_id: task.clone(),
            })
            .await?
            .into_inner();
        assert_eq!(ended.state(), AiTaskState::Failed);
    }
    run.guard = run.deployment.start_guard()?;
    run.client = Guard::connect(
        &run.deployment,
        true,
        vec![
            &mut run.guard,
            &mut run.session,
            &mut run.stream,
            &mut run.avai,
        ],
    )
    .await?;
    for task in &tasks {
        let held = run.record(task).await?["held"].clone();
        assert_session_released(&run, &held, task).await?;
    }
    println!(
        "Guard remained down through the actual frame and input deadlines; one TEARDOWN, failed original tasks, released route and lease"
    );
    run.close().await
}

#[tokio::test]
#[ignore = "requires built GMV processes, FFmpeg and ONNX Runtime"]
async fn guard_outage_honors_explicit_session_revocation() -> Result<()> {
    let network = Network::new().await?;
    let run = Fixture::start(&network, None, None).await?;
    let (tasks, _) = start_ab(&run).await?;
    let held_a = run.record(&tasks[0]).await?["held"].clone();
    let held_b = run.record(&tasks[1]).await?["held"].clone();
    let connection = pull_connection(&run, &tasks[0]).await?;
    let mut authority = PullAuthorityClient::new(session_channel(&run.deployment, "stream").await?);
    let mut session = OnvifLiveClient::new(session_channel(&run.deployment, "guard").await?);
    run.guard.crash().await?;
    let deadline = offline_pull_authorization(&mut authority, &connection).await?;
    for (task, held) in [(&tasks[0], &held_a), (&tasks[1], &held_b)] {
        let stop = held_request(held, task)?;
        let result = session.stop_live(stop).await;
        if task == &tasks[0] {
            assert_one_connected(&run.camera);
        }
        // Guard-side lease reconciliation cannot complete while Guard is down.
        assert_eq!(result.unwrap_err().code(), Code::Unavailable);
    }
    assert!(test_epoch_ms() + 5_000 < deadline);
    assert_eq!(
        authority
            .validate_pull(connection)
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(run.camera.count("PLAY"), 1);
    assert_eq!(run.camera.count("TEARDOWN"), 1);
    assert_eq!(run.camera.count("disconnected"), 1);
    println!(
        "With Guard offline, Session stopped the last hold and revoked the current pull before its deadline"
    );
    run.avai.stop().await?;
    run.stream.stop().await?;
    run.session.stop().await?;
    Ok(())
}

async fn verify_preview(video: &Live<'_>, preview: &str, origin: &str) -> Result<()> {
    let output = video.renew(preview, true).await?;
    decode_media(video.guard, field(&output["output"], "endpoint"), origin).await
}

fn held_request(held: &Value, task: &str) -> Result<Request<SubscriptionRequest>> {
    let mut request = Request::new(SubscriptionRequest {
        subscription_id: field(held, "subscription_id").into(),
        consumer_id: task.into(),
    });
    request.metadata_mut().insert(
        "x-gmv-onvif-instance",
        field(held, "session_instance").parse()?,
    );
    Ok(request)
}

async fn offline_pull_authorization(
    authority: &mut PullAuthorityClient<Channel>,
    connection: &PullConnection,
) -> Result<i64> {
    let expiry = authority
        .validate_pull(connection.clone())
        .await?
        .into_inner()
        .expires_at_epoch_ms;
    let mut next = connection.clone();
    next.connection_generation += 1;
    assert_eq!(
        authority
            .acquire_target(next.clone())
            .await
            .unwrap_err()
            .code(),
        Code::Unavailable
    );
    assert_eq!(
        authority.validate_pull(next).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    Ok(expiry)
}

async fn ab_running(
    avai: &mut AvaiControlClient<Channel>,
    frames: &mut FrameConsumerClient<Channel>,
    tasks: &[String; 2],
    keys: &[FrameSubscriptionKey; 2],
) -> Result<([i64; 2], [u64; 2])> {
    let mut deadlines = [0; 2];
    let mut windows = [0; 2];
    for i in 0..2 {
        let lease = frames.query_frames(keys[i].clone()).await?.into_inner();
        assert!(!lease.closed);
        deadlines[i] = lease.expires_at_epoch_ms;
        windows[i] = active_windows(avai, &tasks[i]).await?;
    }
    Ok((deadlines, windows))
}

async fn start_ab(run: &Fixture<'_>) -> Result<([String; 2], [FrameSubscriptionKey; 2])> {
    let a = run.start_task("encoded_access_units").await?;
    let b = run.start_task("decoded_frames").await?;
    let encoded = await_window(&run.client, &a, "encoded_access_units", false).await?;
    let decoded = await_window(&run.client, &b, "decoded_frames", false).await?;
    let keys = [key_from(&encoded, &a), key_from(&decoded, &b)];
    Ok(([a, b], keys))
}

async fn pull_connection(run: &Fixture<'_>, task: &str) -> Result<PullConnection> {
    let stream_id = run.record(task).await?["held"]["stream_id"]
        .as_str()
        .context("held stream")?
        .to_owned();
    let path = run.deployment.directory.path().join("onvif.db");
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await?;
    let binding: Vec<u8> = sqlx::query_scalar("SELECT binding FROM onvif_input WHERE id = ?")
        .bind(stream_id)
        .fetch_one(&db)
        .await?;
    db.close().await;
    Ok(PullConnection {
        binding: Some(PullBinding::decode(binding.as_slice())?),
        connection_generation: 1,
    })
}

async fn active_windows(avai: &mut AvaiControlClient<Channel>, task: &str) -> Result<u64> {
    let response = avai
        .query_task(QueryTaskRequest {
            task_id: task.to_owned(),
        })
        .await?
        .into_inner();
    assert_eq!(
        response.state(),
        AiTaskState::Running,
        "{:?}",
        response.error
    );
    Ok(response
        .typed_result
        .and_then(|result| result.video_window)
        .context("persisted inference window")?
        .windows_completed)
}

fn assert_one_connected(camera: &Camera) {
    assert_eq!(camera.count("PLAY"), 1);
    assert_eq!(camera.count("TEARDOWN"), 0);
    assert_eq!(camera.count("disconnected"), 0);
}

fn test_epoch_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

async fn assert_subscription_capacity(
    frames: &mut FrameConsumerClient<Channel>,
    key: FrameSubscriptionKey,
) -> Result<()> {
    let actual = frames.query_frames(key.clone()).await?.into_inner();
    assert!(!actual.closed);
    let mut original = AuthorizeFramesRequest {
        input: actual.input,
        avai: key.avai,
        task_id: key.task_id,
        task_generation: key.task_generation,
        expires_at_epoch_ms: actual.expires_at_epoch_ms,
    };
    original
        .input
        .as_mut()
        .unwrap()
        .demand
        .as_mut()
        .unwrap()
        .max_bytes_per_second = 1_000_000;
    let mut extra = Vec::new();
    for ordinal in 0..15 {
        let mut grant = original.clone();
        grant.task_id = format!("gmv-budget-test-{ordinal}");
        let response = frames.authorize_frames(grant).await;
        if ordinal == 14 {
            let rejected = response.unwrap_err();
            assert_eq!(rejected.code(), Code::ResourceExhausted);
            assert_eq!(rejected.message(), "video_transport_budget");
        } else {
            extra.push(response?.into_inner().key.unwrap());
        }
    }
    for key in extra {
        assert!(frames.close_frames(key).await?.get_ref().closed);
    }
    println!("Stream rejected the 17th active subscription with video_transport_budget");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Guard built with live-video-fault-tests"]
async fn interrupted_admission_releases_actual_sources() -> Result<()> {
    let network = Network::new().await?;
    for stage in [
        "input_acquired",
        "input_held",
        "grant_persisted",
        "stream_authorized",
        "key_persisted",
    ] {
        let mut run = Fixture::start(&network, Some(stage), None).await?;
        let request = id();
        let task = format!("ai-{request}");
        let body = run.input(&request, "encoded_access_units");
        tokio::select! {
            result = run.client.post("/api/v2/ai/tasks", body) => bail!("create completed before fault check: {result:?}"),
            result = run.guard.video_checkpoint(stage) => result?,
        }
        let intent = run.record(&task).await?;
        let held = if stage == "input_acquired" {
            assert!(intent["held"].is_null());
            observe_unrecorded_hold(&run, &task).await?
        } else {
            intent["held"].clone()
        };
        let grant: Vec<u8> = serde_json::from_value(intent["grant"].clone())?;
        let grant = <AuthorizeFramesRequest as prost::Message>::decode(grant.as_slice())?;
        let key = grant.avai.clone().map(|avai| FrameSubscriptionKey {
            task_id: task.clone(),
            task_generation: 1,
            avai: Some(avai),
            ..Default::default()
        });
        let mut frames = connect_consumer(&run.deployment, "guard").await?;
        if let Some(key) = &key {
            let observed = frames.query_frames(key.clone()).await;
            if matches!(stage, "stream_authorized" | "key_persisted") {
                assert!(!observed?.get_ref().closed);
            } else {
                assert_eq!(observed.unwrap_err().code(), Code::NotFound);
            }
        }
        let mut avai = AvaiControlClient::connect(run.avai_endpoint.clone()).await?;
        let query = QueryTaskRequest {
            task_id: task.clone(),
        };
        assert_task_absent(&mut avai, &query).await?;
        run.guard.crash().await?;
        run.guard = run.deployment.start_guard()?;
        run.client = Guard::connect(
            &run.deployment,
            true,
            vec![
                &mut run.guard,
                &mut run.session,
                &mut run.stream,
                &mut run.avai,
            ],
        )
        .await?;
        timeout(Duration::from_secs(20), async {
            loop {
                let intent = run.record(&task).await?;
                if run.camera.count("TEARDOWN") == 1 && intent["release"] == "released" {
                    return Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(150)).await;
            }
        })
        .await
        .with_context(|| format!("{stage}: orphan not released"))??;
        assert_task_absent(&mut avai, &query).await?;
        if let Some(key) = key {
            match frames.query_frames(key).await {
                Ok(reply) => assert!(reply.get_ref().closed && reply.get_ref().revoked),
                Err(error) => assert_eq!(error.code(), Code::NotFound),
            }
        }
        if grant.input.is_some() {
            let denied = frames.authorize_frames(grant).await.unwrap_err();
            assert_eq!(denied.code(), Code::PermissionDenied);
            assert_eq!(denied.message(), "video_lease_expired_or_closed");
        }
        assert_session_released(&run, &held, &task).await?;
        println!(
            "{stage}: no AVAI task, closed or absent Stream subscription, one PLAY and one TEARDOWN"
        );
        run.close().await?;
    }
    Ok(())
}

async fn assert_task_absent(
    avai: &mut AvaiControlClient<Channel>,
    query: &QueryTaskRequest,
) -> Result<()> {
    let task = avai.query_task(query.clone()).await?.into_inner();
    assert_eq!(
        task.error.context("AVAI must report the task absent")?.code,
        "task_not_found"
    );
    Ok(())
}

async fn observe_unrecorded_hold(run: &Fixture<'_>, task: &str) -> Result<Value> {
    let leases = run.client.get("/api/v2/leases").await?;
    let lease = leases
        .as_array()
        .context("lease listing")?
        .iter()
        .find(|row| {
            row["resource_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("onvif-"))
        })
        .context("device stream lease")?;
    let nodes = run.client.get("/api/v2/nodes").await?;
    let session = nodes
        .as_array()
        .context("node list")?
        .iter()
        .find(|node| node["node_id"] == "camera-lab")
        .context("ONVIF owner")?;
    let hash = format!("{:x}", Sha256::digest(task.as_bytes()));
    let subscription = format!(
        "{}-{}-{}-{}-{}",
        &hash[0..8],
        &hash[8..12],
        &hash[12..16],
        &hash[16..20],
        &hash[20..32]
    );
    let mut rpc = OnvifLiveClient::new(session_channel(&run.deployment, "guard").await?);
    let mut request = Request::new(SubscriptionRequest {
        subscription_id: subscription.clone(),
        consumer_id: task.into(),
    });
    request.metadata_mut().insert(
        "x-gmv-onvif-instance",
        field(session, "instance_id").parse()?,
    );
    assert_eq!(
        rpc.query_live(request).await?.get_ref().stream_id,
        field(lease, "resource_id")
    );
    Ok(
        json!({"session_instance": session["instance_id"], "subscription_id": subscription,
        "route_id": lease["route_id"], "lease_id": lease["lease_id"]}),
    )
}

async fn assert_session_released(run: &Fixture<'_>, held: &Value, task: &str) -> Result<()> {
    let channel = session_channel(&run.deployment, "guard").await?;
    let mut session = OnvifLiveClient::new(channel);
    let request = held_request(held, task)?;
    assert_eq!(
        session.query_live(request).await.unwrap_err().code(),
        Code::FailedPrecondition
    );
    let mut routes =
        GuardControlClient::connect(field(&run.deployment.stream["guard"], "endpoint").to_owned())
            .await?;
    match routes
        .query_route(QueryRouteRequest {
            route_id: field(held, "route_id").into(),
        })
        .await
    {
        Ok(route) => assert_eq!(route.get_ref().state().as_str_name(), "ROUTE_STATE_CLOSED"),
        Err(error) => assert_eq!(error.code(), Code::NotFound),
    }
    let leases = run.client.get("/api/v2/leases").await?;
    assert!(
        leases
            .as_array()
            .context("lease listing")?
            .iter()
            .filter(|entry| entry["lease_id"] == held["lease_id"])
            .all(|entry| matches!(
                entry["state"].as_str(),
                Some("RELEASED" | "EXPIRED" | "released" | "expired")
            ))
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Loss {
    Create,
    CrashBeforeReply,
    Release,
}

struct Relay {
    armed: Arc<AtomicBool>,
    observed: tokio::sync::watch::Receiver<bool>,
    _server: tokio::task::JoinSet<()>,
}

#[derive(Clone)]
struct RelayService {
    real_endpoint: String,
    loss: Loss,
    armed: Arc<AtomicBool>,
    observed: tokio::sync::watch::Sender<bool>,
}

impl Relay {
    async fn start(
        address: std::net::SocketAddr,
        real_endpoint: String,
        loss: Loss,
    ) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind(address).await?;
        let incoming = base_rpc::tcp_incoming_from_std(listener.into_std()?)?;
        let armed = Arc::new(AtomicBool::new(!matches!(loss, Loss::Release)));
        let (send, observed) = tokio::sync::watch::channel(false);
        let service = RelayService {
            real_endpoint,
            loss,
            armed: armed.clone(),
            observed: send,
        };
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move {
            tonic::transport::Server::builder()
                .add_service(AvaiControlServer::new(service))
                .serve_with_incoming(incoming)
                .await
                .expect("AVAI RPC relay");
        });
        Ok(Self {
            armed,
            observed,
            _server: server,
        })
    }

    async fn observed(&self) -> Result<()> {
        let mut signal = self.observed.clone();
        timeout(
            Duration::from_secs(14),
            signal.wait_for(|received| *received),
        )
        .await
        .context("relay never saw a committed AVAI reply")??;
        Ok(())
    }
}

impl RelayService {
    async fn real(&self) -> std::result::Result<AvaiControlClient<Channel>, Status> {
        AvaiControlClient::connect(self.real_endpoint.clone())
            .await
            .map_err(|_| Status::unavailable("fixture AVAI unavailable"))
    }
}

#[tonic::async_trait]
impl AvaiControl for RelayService {
    async fn create_task(
        &self,
        request: Request<CreateTaskRequest>,
    ) -> std::result::Result<Response<CreateTaskResponse>, Status> {
        let reply = self.real().await?.create_task(request).await?;
        if matches!(self.loss, Loss::Create | Loss::CrashBeforeReply)
            && reply.get_ref().error.is_none()
            && self.armed.swap(false, Ordering::AcqRel)
        {
            self.observed.send_replace(true);
            if matches!(self.loss, Loss::CrashBeforeReply) {
                return std::future::pending().await;
            }
            return Err(Status::unavailable(
                "fixture suppressed committed CreateTask reply",
            ));
        }
        Ok(reply)
    }

    async fn confirm_video_task_release(
        &self,
        request: Request<VideoTaskCoordinationRequest>,
    ) -> std::result::Result<Response<CancelTaskResponse>, Status> {
        let reply = self
            .real()
            .await?
            .confirm_video_task_release(request)
            .await?;
        if matches!(self.loss, Loss::Release) && self.armed.swap(false, Ordering::AcqRel) {
            self.observed.send_replace(true);
            return Err(Status::unavailable(
                "fixture suppressed committed release reply",
            ));
        }
        Ok(reply)
    }

    async fn fence_video_task_submission(
        &self,
        request: Request<VideoTaskCoordinationRequest>,
    ) -> std::result::Result<Response<QueryTaskResponse>, Status> {
        self.real()
            .await?
            .fence_video_task_submission(request)
            .await
    }

    async fn cancel_task(
        &self,
        request: Request<CancelTaskRequest>,
    ) -> std::result::Result<Response<CancelTaskResponse>, Status> {
        self.real().await?.cancel_task(request).await
    }

    async fn query_task(
        &self,
        request: Request<QueryTaskRequest>,
    ) -> std::result::Result<Response<QueryTaskResponse>, Status> {
        self.real().await?.query_task(request).await
    }

    async fn query_capabilities(
        &self,
        request: Request<QueryCapabilitiesRequest>,
    ) -> std::result::Result<Response<QueryCapabilitiesResponse>, Status> {
        self.real().await?.query_capabilities(request).await
    }

    async fn prepare_image_upload(
        &self,
        request: Request<PrepareImageUploadRequest>,
    ) -> std::result::Result<Response<PrepareImageUploadResponse>, Status> {
        self.real().await?.prepare_image_upload(request).await
    }

    async fn finalize_image_upload(
        &self,
        request: Request<FinalizeImageUploadRequest>,
    ) -> std::result::Result<Response<FinalizeImageUploadResponse>, Status> {
        self.real().await?.finalize_image_upload(request).await
    }
}

#[tokio::test]
#[ignore = "requires built GMV processes and ORT"]
async fn avai_create_rpc_reply_loss_keeps_one_task() -> Result<()> {
    let network = Network::new().await?;
    for loss in [Loss::Create, Loss::CrashBeforeReply] {
        let mut run = Fixture::start(&network, None, Some(loss)).await?;
        let request_id = id();
        let task_id = format!("ai-{request_id}");
        let body = run.input(&request_id, "encoded_access_units");
        if matches!(loss, Loss::CrashBeforeReply) {
            tokio::select! {
                result = run.client.post("/api/v2/ai/tasks", body.clone()) => bail!("Guard received a reply before crash: {result:?}"),
                result = run.proxy.as_ref().unwrap().observed() => result?,
            }
            let mut avai = AvaiControlClient::connect(run.avai_endpoint.clone()).await?;
            let task = avai
                .query_task(QueryTaskRequest {
                    task_id: task_id.clone(),
                })
                .await?
                .into_inner();
            assert_eq!(task.task_id, task_id);
            assert!(task.error.is_none());
            run.guard.crash().await?;
            run.guard = run.deployment.start_guard()?;
            run.client = Guard::connect(
                &run.deployment,
                true,
                vec![
                    &mut run.guard,
                    &mut run.session,
                    &mut run.stream,
                    &mut run.avai,
                ],
            )
            .await?;
            task_view(&run.client, &task_id, "running").await?;
        } else {
            let accepted = run.client.post("/api/v2/ai/tasks", body.clone()).await?;
            assert_eq!(accepted["task_id"], task_id);
            run.proxy.as_ref().unwrap().observed().await?;
        }
        assert_eq!(
            run.client.post("/api/v2/ai/tasks", body).await?["task_id"],
            task_id
        );
        await_window(&run.client, &task_id, "encoded_access_units", false).await?;
        assert_eq!(run.camera.count("PLAY"), 1);
        run.cancel(&task_id).await?;
        task_view(&run.client, &task_id, "cancelled").await?;
        assert_eq!(run.camera.count("TEARDOWN"), 1);
        assert_session_released(&run, &run.record(&task_id).await?["held"], &task_id).await?;
        println!(
            "{loss:?}: observed AVAI commit before discarding the RPC response, reconciled the same task and released it"
        );
        run.close().await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires built GMV processes and ORT"]
async fn cancelling_waits_for_stream_and_survives_cleanup_restarts() -> Result<()> {
    let network = Network::new().await?;
    for restart in ["guard", "avai"] {
        let mut run = Fixture::start(&network, None, Some(Loss::Release)).await?;
        let a = run.start_task("encoded_access_units").await?;
        let b = run.start_task("decoded_frames").await?;
        let _ = await_window(&run.client, &a, "encoded_access_units", false).await?;
        let b_first = await_window(&run.client, &b, "decoded_frames", false).await?;
        run.cancel(&b).await?;
        task_view(&run.client, &b, "cancelled").await?;
        assert_eq!(run.camera.count("TEARDOWN"), 0);
        let relay = run.proxy.as_ref().unwrap();
        relay.armed.store(true, Ordering::Release);
        run.stream.suspend(true)?;
        let first = run.cancel(&a).await?;
        assert!(matches!(
            first["state"].as_str(),
            Some("cancelling" | "releasing")
        ));
        let repeated = run.cancel(&a).await?;
        assert!(matches!(
            repeated["state"].as_str(),
            Some("cancelling" | "releasing")
        ));
        sleep(Duration::from_millis(2600)).await;
        let stopped = run.client.get(&format!("/api/v2/ai/tasks/{a}")).await?;
        assert!(matches!(
            stopped["state"].as_str(),
            Some("cancelling" | "releasing")
        ));
        assert_ne!(stopped["resource_release"], "released");
        assert_eq!(run.camera.count("TEARDOWN"), 0);
        if restart == "guard" {
            run.guard.crash().await?;
            run.guard = run.deployment.start_guard()?;
        } else {
            run.avai.crash().await?;
            run.avai = run.deployment.start("avai", &run.avai_config)?;
        }
        run.stream.suspend(false)?;
        run.client = Guard::connect(
            &run.deployment,
            true,
            vec![
                &mut run.guard,
                &mut run.session,
                &mut run.stream,
                &mut run.avai,
            ],
        )
        .await?;
        let cancelled = task_view(&run.client, &a, "cancelled").await?;
        assert_eq!(cancelled["resource_release"], "released");
        assert_eq!(cancelled["video_window"], stopped["video_window"]);
        relay.observed().await?;
        let mut frames = connect_consumer(&run.deployment, "guard").await?;
        let b_grant: Vec<u8> = serde_json::from_value(run.record(&b).await?["grant"].clone())?;
        let b_saved = <AuthorizeFramesRequest as prost::Message>::decode(b_grant.as_slice())?;
        assert_eq!(b_saved.avai, key_from(&b_first, &b).avai);
        assert!(
            frames
                .query_frames(key_from(&b_first, &b))
                .await?
                .get_ref()
                .closed
        );
        assert_eq!(run.camera.count("TEARDOWN"), 1);
        assert_eq!(run.cancel(&a).await?["state"], "cancelled");
        assert_session_released(&run, &run.record(&a).await?["held"], &a).await?;
        println!(
            "Stream suspension held cancellation open; {restart} restart and lost cleanup RPC reply converged"
        );
        run.close().await?;
    }
    Ok(())
}
