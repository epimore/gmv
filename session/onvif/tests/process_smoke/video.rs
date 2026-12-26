use std::path::PathBuf;

use base::base64::Engine as _;
use gmv_protocol::stream::v1::{
    AuthorizeFramesRequest, FrameSubscriptionKey, VideoGapReason, VideoInputMode, VideoPixelFormat,
    frame_consumer_client::FrameConsumerClient, video_sample,
};

use super::*;

#[path = "gb_video.rs"]
mod gb_video;
#[path = "video_recovery.rs"]
mod recovery;

#[tokio::test]
#[ignore = "requires Guard, Session, Stream and AVAI binaries, FFmpeg and ONNX Runtime"]
async fn onvif_live_video_analysis() -> Result<()> {
    if enabled("GMV_ONVIF_ISOLATED") && env::var_os("GMV_ONVIF_NET_CHILD").is_none() {
        let status = Command::new("unshare")
            .args(["--user", "--map-root-user", "--net", "--"])
            .arg(env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "video::onvif_live_video_analysis",
                "--nocapture",
            ])
            .env("GMV_ONVIF_NET_CHILD", fs::read_link("/proc/self/ns/net")?)
            .kill_on_drop(true)
            .status()
            .await?;
        ensure!(status.success(), "isolated live video process test failed");
        return Ok(());
    }
    let network = Network::new().await?;
    if env::var_os("GMV_VIDEO_CRASH_OWNER").is_some() || enabled("GMV_VIDEO_BREAK_TRANSPORT") {
        return run_analysis(&network, Codec::H264, false, false).await;
    }
    let source_types = if enabled("GMV_VIDEO_FULL_MATRIX") {
        &[false, true][..]
    } else {
        &[false][..]
    };
    for &nvr in source_types {
        for codec in [Codec::H264, Codec::H265] {
            run_analysis(
                &network,
                codec,
                nvr || (codec == Codec::H265 && !enabled("GMV_VIDEO_FULL_MATRIX")),
                false,
            )
            .await?;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires GMV binaries, H.265 FFmpeg fixture and ONNX Runtime"]
async fn execution_environment_hevc_and_video_capacity() -> Result<()> {
    run_analysis(&Network::new().await?, Codec::H265, false, true).await
}

#[tokio::test]
#[ignore = "requires a real cgroup CPU quota, GMV binaries and ONNX Runtime"]
async fn execution_environment_cpu_quota() -> Result<()> {
    use gmv_protocol::avai::model_management::v1::{
        QueryExecutionEnvironmentRequest, avai_model_management_client::AvaiModelManagementClient,
    };
    let expected: u32 = env::var("GMV_TEST_AVAI_CPU_MILLICORES")?.parse()?;
    let network = Network::new().await?;
    let mut deployment = Deployment::new(&network, true)?;
    let config = prepare_avai(&mut deployment, false)?;
    let guard = deployment.start_guard()?;
    let avai = deployment.start("avai", &config)?;
    let mut node = AvaiModelManagementClient::new(
        model_management_channel(deployment.directory.path()).await?,
    );
    let snapshot = timeout(Duration::from_secs(15), async {
        loop {
            match node
                .query_execution_environment(QueryExecutionEnvironmentRequest {
                    contract_version: 1,
                })
                .await
            {
                Ok(result) => break Ok::<_, tonic::Status>(result.into_inner()),
                Err(error) if error.code() == tonic::Code::Unavailable => {
                    sleep(Duration::from_millis(100)).await;
                }
                Err(error) => break Err(error),
            }
        }
    })
    .await??;
    assert_eq!(snapshot.available_cpu_millicores, expected);
    println!(
        "P2-01 AVAI reports {} millicores under real cgroup CPUQuota",
        snapshot.available_cpu_millicores
    );
    avai.stop().await?;
    guard.stop().await?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn run_analysis(
    network: &Network,
    codec: Codec,
    nvr: bool,
    environment_test: bool,
) -> Result<()> {
    let mut deployment = Deployment::new(network, true)?;
    let break_transport = enabled("GMV_VIDEO_BREAK_TRANSPORT");
    let local = codec == Codec::H264 && !enabled("GMV_ONVIF_ISOLATED") && !break_transport;
    let mut config = prepare_avai(&mut deployment, local)?;
    if environment_test {
        config["server"]["encoded_hevc_enabled"] = json!(false);
        config["server"]["task_worker_count"] = json!(2);
    }
    let relay = if break_transport {
        let configured = field(&config["server"]["analysis"]["streams"], "stream-lab");
        let target = configured
            .strip_prefix("https://")
            .context("analysis origin")?;
        let relay = cuttable_relay(target.parse()?).await?;
        config["server"]["analysis"]["streams"]["stream-lab"] =
            json!(format!("https://{}", relay.address));
        Some(relay)
    } else {
        None
    };
    let camera = Camera::start(network.camera, codec, &deployment.device_password).await?;
    let second_camera = if nvr {
        Some(Camera::start(network.camera, Codec::H264, &deployment.device_password).await?)
    } else {
        None
    };
    let mut profiles = vec![Profile {
        id: 1,
        source: 1,
        codec: codec.label(),
        uri: camera.uri().into(),
    }];
    if let Some(second) = &second_camera {
        profiles.push(Profile {
            id: 2,
            source: 2,
            codec: "H264",
            uri: second.uri().into(),
        });
    }
    let soap = Soap::start(
        network.camera,
        &deployment.device_password,
        codec == Codec::H265,
        profiles,
    )
    .await?;
    let (mut guard, mut session, mut stream, mut avai) = (
        deployment.start_guard()?,
        deployment.start_session()?,
        deployment.start_stream()?,
        deployment.start("avai", &config)?,
    );
    install_temporal_model(deployment.directory.path())
        .await
        .context("install signed temporal model")?;
    let mut client = Guard::connect(
        &deployment,
        true,
        vec![&mut guard, &mut session, &mut stream, &mut avai],
    )
    .await?;
    timeout(Duration::from_secs(20), async {
        loop {
            if client
                .get("/api/v2/ai/video-models")
                .await?
                .as_array()
                .is_some_and(|models| !models.is_empty())
            {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("AVAI temporal model did not become ready")??;
    let device = enroll(&client, &soap.address).await?;
    let crash_owner = env::var("GMV_VIDEO_CRASH_OWNER").ok();
    let mut broker = if codec == Codec::H264
        && !enabled("GMV_VIDEO_RESTART_GUARD")
        && !enabled("GMV_ONVIF_ISOLATED")
        && !break_transport
        && crash_owner.is_none()
    {
        Some(
            test_broker(
                &client,
                deployment.directory.path(),
                &["ai:read", "ai:write"],
            )
            .await
            .context("start MQTT analysis broker")?,
        )
    } else {
        None
    };
    let input = |mode: &str, limit: u32| {
        json!({
            "source": {"protocol": "onvif", "session_node_id": "camera-lab",
                "device_id": device["device_id"], "channel_id": device["channels"][0]["channel_id"],
                "profile_id": device["channels"][0]["profiles"][0]["profile_id"], "catalog_revision": device["revision"]},
            "mode": mode, "model_id": "temporal-difference", "model_version": "1",
            "model_revision": "r1", "avai_node_id": "avai-lab", "duration_ms": 45_000, "max_windows": limit
        })
    };
    let create = |mode, limit| {
        json!({
            "request_id": id(), "capability": "video.motion.test", "live_video": input(mode, limit),
        })
    };

    if environment_test {
        use gmv_protocol::avai::model_management::v1::{
            EnvironmentProbeState, QueryExecutionEnvironmentRequest,
            avai_model_management_client::AvaiModelManagementClient,
        };
        use gmv_protocol::stream::v1::VideoCodec;
        let mut node = AvaiModelManagementClient::new(
            model_management_channel(deployment.directory.path()).await?,
        );
        let query = QueryExecutionEnvironmentRequest {
            contract_version: 1,
        };
        let snapshot = node.query_execution_environment(query).await?.into_inner();
        assert!(snapshot.decoded_rgb24_enabled);
        assert_eq!(snapshot.video_slots_available, 1);
        if let Ok(limit) = env::var("GMV_TEST_AVAI_MEMORY_LIMIT_BYTES") {
            assert_eq!(snapshot.memory_limit_bytes, Some(limit.parse()?));
        }
        println!(
            "AVAI process memory limit {:?}, available {:?}, temporal slots {}",
            snapshot.memory_limit_bytes,
            snapshot.memory_available_bytes,
            snapshot.video_slots_available
        );
        assert!(
            snapshot
                .decoders
                .iter()
                .any(|item| item.codec == VideoCodec::H265 as i32
                    && item.state == EnvironmentProbeState::Disabled as i32)
        );
        let error = node
            .query_execution_environment(QueryExecutionEnvironmentRequest {
                contract_version: 2,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        let response = client
            .post("/api/v2/ai/tasks", create("encoded_access_units", 1))
            .await;
        if let Ok(task) = response {
            let task_id = field(&task, "task_id");
            timeout(Duration::from_secs(15), async {
                loop {
                    let detail = client.get(&format!("/api/v2/ai/tasks/{task_id}")).await?;
                    assert_ne!(detail["state"], "succeeded");
                    if detail["state"] == "failed" {
                        assert!(
                            detail.to_string().contains("unsupported_video_codec"),
                            "{detail}"
                        );
                        break Ok::<_, anyhow::Error>(());
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await??;
        } else {
            let error = response.unwrap_err().to_string();
            assert!(error.contains("unsupported_video_codec"), "{error}");
            assert_eq!(camera.count("PLAY"), 1);
        }
        let request_one = create("decoded_frames", 0);
        let request_two = create("decoded_frames", 0);
        let (first, second) = tokio::join!(
            client.post("/api/v2/ai/tasks", request_one),
            client.post("/api/v2/ai/tasks", request_two),
        );
        let (first, second) = (first?, second?);
        let tasks = [field(&first, "task_id"), field(&second, "task_id")];
        let (winner, loser) = timeout(Duration::from_secs(25), async {
            loop {
                let first = client
                    .get(&format!("/api/v2/ai/tasks/{}", tasks[0]))
                    .await?;
                let second = client
                    .get(&format!("/api/v2/ai/tasks/{}", tasks[1]))
                    .await?;
                if first["state"] == "failed" {
                    break Ok::<_, anyhow::Error>((tasks[1], first));
                }
                if second["state"] == "failed" {
                    break Ok((tasks[0], second));
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        assert!(
            loser.to_string().contains("video_execution_capacity"),
            "{loser}"
        );
        let result = await_window(&client, winner, "decoded_frames", false).await?;
        assert_eq!(result["actual_model_id"], "temporal-difference");
        client
            .post(
                &format!("/api/v2/ai/tasks/{winner}/cancel"),
                json!({"request_id": id()}),
            )
            .await?;
        let replacement = client
            .post("/api/v2/ai/tasks", create("decoded_frames", 1))
            .await?;
        await_window(
            &client,
            field(&replacement, "task_id"),
            "decoded_frames",
            true,
        )
        .await?;
        println!(
            "3C HEVC A rejected, independently requested B yielded signed four-frame ONNX outputs; 3D two B tasks contended for one execution slot and a task succeeded after release"
        );
        avai.stop().await?;
        stream.stop().await?;
        session.stop().await?;
        guard.stop().await?;
        return Ok(());
    }

    // Start A without a player. Its persistent result proves actual AVAI inference.
    let started = Instant::now();
    let request = create("encoded_access_units", 0);
    let a = if enabled("GMV_VIDEO_ASSERT_AUTHORIZATION") {
        create_without_response(&client, request).await?
    } else {
        client.post("/api/v2/ai/tasks", request).await?
    };
    let a_id = field(&a, "task_id");
    let first = await_window(&client, a_id, "encoded_access_units", false)
        .await
        .context("no-player mode A")?;
    assert_eq!(first["actual_model_id"], "temporal-difference");
    let first_window = started.elapsed();
    assert_eq!(camera.count("PLAY"), 1);

    if let Some(relay) = &relay {
        let a_gaps = first["video_window"]["gaps"].as_u64().unwrap();
        let a_completed = first["video_window"]["windows_completed"].as_u64().unwrap();
        let b = client
            .post("/api/v2/ai/tasks", create("decoded_frames", 0))
            .await?;
        let b_id = field(&b, "task_id");
        let b_first = await_window(&client, b_id, "decoded_frames", false).await?;
        let b_gaps = b_first["video_window"]["gaps"].as_u64().unwrap();
        let b_completed = b_first["video_window"]["windows_completed"]
            .as_u64()
            .unwrap();
        relay.cut.send_replace(1);
        timeout(Duration::from_secs(15), async {
            loop {
                let a = await_window(&client, a_id, "encoded_access_units", false).await?;
                let b = await_window(&client, b_id, "decoded_frames", false).await?;
                if a["video_window"]["gaps"].as_u64().unwrap() > a_gaps
                    && b["video_window"]["gaps"].as_u64().unwrap() > b_gaps
                    && a["video_window"]["windows_completed"].as_u64().unwrap() > a_completed
                    && b["video_window"]["windows_completed"].as_u64().unwrap() > b_completed
                {
                    assert_eq!(
                        a["video_window"]["subscription_generation"],
                        first["video_window"]["subscription_generation"]
                    );
                    assert_eq!(
                        b["video_window"]["subscription_generation"],
                        b_first["video_window"]["subscription_generation"]
                    );
                    break Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("original A/B tasks did not resume after media transport loss")??;
        assert_eq!(camera.count("PLAY"), 1);
        assert_eq!(camera.count("TEARDOWN"), 0);
        client
            .post(
                &format!("/api/v2/ai/tasks/{b_id}/cancel"),
                json!({"request_id": id()}),
            )
            .await?;
        println!("A/B resumed after the TCP relay cut their authenticated media connections");
    }

    if let Some(owner) = crash_owner {
        let recovery = Instant::now();
        match owner.as_str() {
            "avai" => {
                avai.crash().await?;
                avai = deployment.start("avai", &config)?;
            }
            "stream" => {
                stream.crash().await?;
                stream = deployment.start_stream()?;
            }
            "session" => {
                session.crash().await?;
                session = deployment.start_session()?;
            }
            _ => bail!("GMV_VIDEO_CRASH_OWNER must be avai, stream or session"),
        }
        verify_owner_recovery(&client, &camera, a_id, create("decoded_frames", 1)).await?;
        println!(
            "{owner} crash fenced the old task and restored real video in {} ms",
            recovery.elapsed().as_millis()
        );
        avai.stop().await?;
        stream.stop().await?;
        session.stop().await?;
        guard.stop().await?;
        return Ok(());
    }

    if enabled("GMV_VIDEO_RESTART_GUARD") {
        eprintln!(
            "Crash Guard after its first persisted {} window",
            codec.label()
        );
        guard.crash().await?;
        guard = deployment.start_guard()?;
        client = Guard::connect(
            &deployment,
            true,
            vec![&mut guard, &mut session, &mut stream, &mut avai],
        )
        .await?;
        let completed = first["video_window"]["windows_completed"].as_u64().unwrap();
        timeout(Duration::from_secs(12), async {
            loop {
                let observed = await_window(&client, a_id, "encoded_access_units", false)
                    .await
                    .with_context(|| {
                        format!(
                            "existing A task after Guard crash, upstream PLAY={}, TEARDOWN={}",
                            camera.count("PLAY"),
                            camera.count("TEARDOWN")
                        )
                    })?;
                assert_eq!(observed["state"], "running");
                assert_eq!(camera.count("PLAY"), 1);
                if observed["video_window"]["windows_completed"]
                    .as_u64()
                    .unwrap()
                    > completed
                {
                    return Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("original task must persist fresh inference after Guard restarts")??;
    }

    let video = Live {
        guard: &client,
        device: device.clone(),
    };
    let preview = id();
    video
        .start(&preview, 0, 0)
        .await
        .context("start shared preview")?;
    let playback = video.renew(&preview, true).await?["output"].clone();

    // Keep two independent decoded consumers alive on the same source.
    let b = if let Some((mqtt, _, _)) = &mut broker {
        let command = mqtt.command(
            "ai.start",
            field(&device, "device_id"),
            json!({
                "capability": "video.motion.test", "live_video": input("decoded_frames", 0),
            }),
            false,
        );
        let accepted = mqtt.call(&command).await?;
        mqtt.publish(&command).await?;
        let task_id = field(&accepted, "task_id");
        let result = mqtt
            .call(&mqtt.command("ai.get", task_id, json!({}), false))
            .await?;
        assert_eq!(result["task_id"], task_id);
        accepted
    } else {
        client
            .post("/api/v2/ai/tasks", create("decoded_frames", 0))
            .await?
    };
    let c = client
        .post("/api/v2/ai/tasks", create("decoded_frames", 2))
        .await?;
    let b_id = field(&b, "task_id");
    let c_id = field(&c, "task_id");
    await_window(&client, b_id, "decoded_frames", false)
        .await
        .context("concurrent mode B")?;
    let second = await_window(&client, c_id, "decoded_frames", true)
        .await
        .context("finite mode B")?;
    assert_eq!(second["video_window"]["windows_completed"], 2);
    let endpoint = field(&playback, "endpoint");
    decode_media(&client, endpoint, &deployment.origin).await?;
    video.stop(&preview).await?;
    assert_eq!(camera.count("PLAY"), 1);
    assert_eq!(camera.count("TEARDOWN"), 0);
    client
        .post(
            &format!("/api/v2/ai/tasks/{b_id}/cancel"),
            json!({"request_id": id()}),
        )
        .await?;
    if enabled("GMV_VIDEO_ASSERT_AUTHORIZATION") {
        verify_frame_authority(&deployment, &client, a_id).await?;
    }
    let a_path = format!("/api/v2/ai/tasks/{a_id}");
    let still_running = client.get(&a_path).await?;
    assert_eq!(still_running["state"], "running");
    let cancelled = Instant::now();
    client
        .post(&format!("{a_path}/cancel"), json!({"request_id": id()}))
        .await?;
    timeout(Duration::from_secs(15), async {
        loop {
            let state = client.get(&a_path).await?;
            if state["state"] == "cancelled"
                && state["resource_release"] == "released"
                && camera.count("disconnected") == 1
            {
                assert_eq!(camera.count("TEARDOWN"), 1);
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("final analysis hold did not release the real RTSP connection")??;

    if let Some(second) = second_camera {
        assert_eq!(device["channels"].as_array().unwrap().len(), 2);
        assert_eq!(second.count("PLAY"), 0);
    }
    println!(
        "{} A/B one upstream, first persisted window {} ms, last connection release {} ms, latest inference {} ms",
        codec.label(),
        first_window.as_millis(),
        cancelled.elapsed().as_millis(),
        first["video_window"]["inference_ms"],
    );
    println!(
        "Peak RSS KiB Guard={} Session={} Stream={} AVAI={}; RGB24 window measured fps={} ({}x{})",
        guard.peak_rss_kib()?,
        session.peak_rss_kib()?,
        stream.peak_rss_kib()?,
        avai.peak_rss_kib()?,
        second["video_window"]["frame_rate"],
        second["video_window"]["frame_width"],
        second["video_window"]["frame_height"],
    );
    if let Some((mqtt, task, mut broker)) = broker {
        mqtt.cancel.cancel();
        task.await??;
        broker.kill().await?;
    }
    avai.stop().await?;
    stream.stop().await?;
    session.stop().await?;
    guard.stop().await?;
    Ok(())
}

struct CuttableRelay {
    address: std::net::SocketAddr,
    cut: tokio::sync::watch::Sender<u32>,
    _task: tokio::task::JoinSet<()>,
}

async fn cuttable_relay(target: std::net::SocketAddr) -> Result<CuttableRelay> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (cut, generation) = tokio::sync::watch::channel(0);
    let mut task = tokio::task::JoinSet::new();
    task.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = connections.join_next(), if !connections.is_empty() => {}
                result = listener.accept() => {
                    let Ok((mut client, _)) = result else { return };
                    let mut generation = generation.clone();
                    generation.borrow_and_update();
                    connections.spawn(async move {
                        let relay = async {
                            let mut server = tokio::net::TcpStream::connect(target).await?;
                            tokio::io::copy_bidirectional(&mut client, &mut server).await
                        };
                        tokio::select! {
                            _ = generation.changed() => {}
                            _ = relay => {}
                        }
                    });
                }
            }
        }
    });
    Ok(CuttableRelay {
        address,
        cut,
        _task: task,
    })
}

async fn create_without_response(client: &Guard, request: Value) -> Result<Value> {
    let target = format!("ai-{}", field(&request, "request_id"));
    client
        .post_until_timeout("/api/v2/ai/tasks", &request)
        .await?;
    let query = format!("/api/v2/ai/tasks/{target}");
    timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(observed) = client.get(&query).await {
                assert_eq!(field(&observed, "task_id"), target);
                break;
            }
            sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .context("timed-out create did not persist the original task")?;
    let replay = client.post("/api/v2/ai/tasks", request.clone()).await?;
    assert_eq!(field(&replay, "task_id"), target);
    let mut conflicting = request;
    conflicting["live_video"]["mode"] = json!("decoded_frames");
    assert_eq!(
        client.post_status("/api/v2/ai/tasks", conflicting).await?,
        reqwest::StatusCode::CONFLICT
    );
    Ok(replay)
}

async fn verify_owner_recovery(
    client: &Guard,
    camera: &Camera,
    task_id: &str,
    replacement_request: Value,
) -> Result<()> {
    let query = format!("/api/v2/ai/tasks/{task_id}");
    let old = timeout(Duration::from_secs(55), async {
        loop {
            if let Ok(task) = client.get(&query).await
                && task["state"] == "failed"
                && task["resource_release"] == "released"
                && camera.count("disconnected") >= 1
            {
                return task;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("old task must fail and release its connection after owner crash")?;
    let replacement = client.post("/api/v2/ai/tasks", replacement_request).await?;
    let replacement_id = field(&replacement, "task_id");
    assert_ne!(replacement_id, task_id);
    await_window(client, replacement_id, "decoded_frames", true).await?;
    let old_after = client.get(&query).await?;
    assert_eq!(old_after["state"], "failed");
    assert_eq!(old_after["video_window"], old["video_window"]);
    timeout(Duration::from_secs(15), async {
        loop {
            let state = client
                .get(&format!("/api/v2/ai/tasks/{replacement_id}"))
                .await?;
            if state["resource_release"] == "released" && camera.count("disconnected") >= 2 {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("replacement task did not release its real RTSP connection")??;
    Ok(())
}

pub(super) async fn await_window(
    client: &Guard,
    task: &str,
    mode: &str,
    terminal: bool,
) -> Result<Value> {
    timeout(Duration::from_secs(18), async {
        loop {
            let result = client.get(&format!("/api/v2/ai/tasks/{task}")).await?;
            ensure!(
                result["state"] != "failed",
                "live analysis {task} failed with {}: {}",
                result["error_code"],
                result["error_message"]
            );
            if result["video_window"]["mode"] == mode
                && (!terminal || result["state"] == "succeeded")
            {
                assert_eq!(result["video_window"]["frame_count"], 4);
                assert!(result["result"]["outputs"][0]["data"][0].as_f64().is_some());
                return Ok(result);
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("no durable temporal result")?
}

pub(super) fn prepare_avai(deployment: &mut Deployment<'_>, use_local: bool) -> Result<Value> {
    let [grpc_port, upload_port, consumer_port] = support::ports();
    let directory = deployment.directory.path();
    let binary = env::var_os("GMV_TEST_BIN_DIR")
        .map_or_else(|| root().join("target/debug"), PathBuf::from)
        .join("avai");
    let library = PathBuf::from(
        env::var_os("AVAI_TEST_ORT_LIBRARY").context("AVAI_TEST_ORT_LIBRARY is required")?,
    );
    let release = directory.join("avai-release");
    let runtime = release.join("lib/onnxruntime/1.28.0");
    fs::create_dir_all(&runtime)?;
    fs::create_dir_all(release.join("bin"))?;
    fs::copy(binary, release.join("bin/avai"))?;
    fs::copy(&library, runtime.join("libonnxruntime.so.1.28.0"))?;
    let import = directory.join("model-import");
    let stage = import.join("temporal");
    temporal_package::write_temporal_package(&stage, 10, 192, 128);
    let trust = temporal_package::public_key();
    let database = directory.join("avai-model.db");
    let models = directory.join("models");

    let origin = format!("https://{}:{consumer_port}", deployment.network.stream);
    let guard_fingerprint = deployment.session_guard_fingerprint().to_string();
    let socket = json!({"socket_root": directory, "socket_path": directory.join("video.sock")});
    deployment.stream["server"]["analysis"] = json!({
        "listen": format!("{}:{consumer_port}", deployment.network.stream), "advertised": origin,
        "certificate": "stream.pem", "private_key": "stream.key", "client_ca": "ca.pem",
        "guard_certificate_sha256": guard_fingerprint, "avai_certificates_sha256": {"avai-lab": deployment.avai_fingerprint},
    });
    if use_local {
        deployment.stream["server"]["analysis"]["local"] = socket.clone();
    }
    deployment.guard["guard"]["http"]["analysis"] = json!({
        "ca": "ca.pem", "certificate": "guard.pem", "private_key": "guard.key", "streams": {"stream-lab": origin},
    });
    deployment.guard["guard"]["registry"]["allowed_nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "avai-lab", "kind": "avai"}));
    let mut config = json!({
        "log": {"file": false, "level": "warn"},
        "feedback": {},
        "guard": {"endpoint": deployment.stream["guard"]["endpoint"]},
        "server": {
            "installation_id": "onvif-smoke", "host_id": "onvif-smoke", "node_id": "avai-lab",
            "host": "127.0.0.1", "grpc_port": grpc_port, "grpc_bind_ip": "127.0.0.1", "task_worker_count": 4,
            "upload_listen_addr": format!("127.0.0.1:{upload_port}"),
            "upload_public_url": format!("http://127.0.0.1:{upload_port}/"),
            "management_socket": directory.join("avai-manager.sock"),
            "analysis": {"ca": "ca.pem", "certificate": "avai.pem", "private_key": "avai.key",
                "streams": {"stream-lab": origin}},
        },
        "model": {
            "database_path": database, "root": models, "trusted_import_root": import,
            "allowed_runtime_ids": ["onnx-cpu"], "allowed_accelerators": ["cpu"], "approved_spdx": ["Apache-2.0"],
            "allowed_result_schemas": [{"name": "gmv.tensor.outputs", "version": 1}],
            "trusted_signing_keys": {"test-key": base::base64::engine::general_purpose::STANDARD.encode(trust)},
        },
    });
    if use_local {
        config["server"]["analysis"]["local_streams"]["stream-lab"] = socket;
    }
    Ok(config)
}

async fn model_management_channel(
    directory: &std::path::Path,
) -> Result<tonic::transport::Channel> {
    let socket = directory.join("avai-manager.sock");
    timeout(Duration::from_secs(10), async {
        loop {
            let path = socket.clone();
            let endpoint = tonic::transport::Endpoint::from_static("http://[::]:50051");
            if let Ok(channel) = endpoint
                .connect_with_connector(tower::service_fn(move |_| {
                    let path = path.clone();
                    async move {
                        gmv_nodec::component_management::local_transport::connect_stream(&path)
                            .await
                            .map(hyper_util::rt::TokioIo::new)
                    }
                }))
                .await
            {
                return channel;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("AVAI did not start the local model management socket")
}

pub(super) async fn install_temporal_model(directory: &std::path::Path) -> Result<()> {
    use gmv_protocol::{
        avai::model_management::v1::{
            ActivateModelRequest, ImportStagedModelRequest, ModelIdentity, ModelOperationOutcome,
            PreloadModelRequest, avai_model_management_client::AvaiModelManagementClient,
        },
        common::v1::{ModelDeliveryCorrelation, ModelVariantSelector, OperationRef},
    };
    let channel = model_management_channel(directory).await?;
    let mut avai = AvaiModelManagementClient::new(channel);
    let identity = ModelIdentity {
        model_id: "temporal-difference".into(),
        version: "1".into(),
        revision: "r1".into(),
    };
    let operation = |operation: &str| {
        Some(OperationRef {
            operation_id: operation.into(),
            idempotency_key: operation.into(),
        })
    };
    let deadline = || time::OffsetDateTime::now_utc().unix_timestamp() * 1_000 + 30_000;
    let sha256 = format!(
        "{:x}",
        Sha256::digest(fs::read(
            directory.join("model-import/temporal/manifest.yaml")
        )?)
    );
    let imported = avai
        .import_staged_model(ImportStagedModelRequest {
            operation: operation("import-live-video-fixture"),
            deadline_epoch_ms: deadline(),
            stage_id: "temporal".into(),
            expected_identity: Some(identity.clone()),
            expected_manifest_sha256: sha256,
            correlation: Some(ModelDeliveryCorrelation {
                deployment_id: "onvif-smoke".into(),
                target_ordinal: 0,
                assignment_id: "temporal".into(),
                installation_id: "onvif-smoke".into(),
                host_id: "onvif-smoke".into(),
                component_id: "avai".into(),
            }),
            expected_selector: Some(ModelVariantSelector {
                runtime: "onnx-cpu".into(),
                runtime_contract_version: 1,
                architecture: std::env::consts::ARCH.into(),
                accelerator: "cpu".into(),
            }),
        })
        .await?
        .into_inner();
    ensure!(
        imported.outcome() == ModelOperationOutcome::Succeeded,
        "temporal fixture import failed: {:?}",
        imported.error
    );
    let preloaded = avai
        .preload_model(PreloadModelRequest {
            operation: operation("preload-live-video-fixture"),
            deadline_epoch_ms: deadline(),
            identity: Some(identity.clone()),
        })
        .await?
        .into_inner();
    ensure!(
        preloaded.outcome() == ModelOperationOutcome::Succeeded,
        "temporal fixture preload failed: {:?}",
        preloaded.error
    );
    let activated = avai
        .activate_model(ActivateModelRequest {
            operation: operation("activate-live-video-fixture"),
            deadline_epoch_ms: deadline(),
            identity: Some(identity),
        })
        .await?
        .into_inner();
    ensure!(
        activated.outcome() == ModelOperationOutcome::Succeeded,
        "temporal fixture activation failed: {:?}",
        activated.error
    );
    Ok(())
}

async fn test_broker(
    client: &Guard,
    directory: &std::path::Path,
    scopes: &[&str],
) -> Result<(
    mqtt::Client,
    tokio::task::JoinHandle<Result<(), base_mqtt::MqttError>>,
    tokio::process::Child,
)> {
    let [port] = support::ports();
    fs::write(
        directory.join("mosquitto.conf"),
        format!("listener {port} 127.0.0.1\nallow_anonymous true\n"),
    )?;
    let broker = mqtt::broker(directory)?;
    let integration = client
        .post(
            "/api/v2/integrations/business",
            json!({
                "request_id": id(), "name": "Media MQTT test", "transport": "mqtt",
                "inbound_enabled": true, "outbound_enabled": false, "enabled": true,
                "scopes": scopes,
            }),
        )
        .await?;
    let runtime_path = "/api/v2/integrations/business/mqtt/runtime";
    client.post(runtime_path, json!({
        "request_id": id(), "protocol_version": "v5", "broker": "127.0.0.1", "port": port,
        "client_id": id(), "tls": false, "publish_event_ttl_sec": 60, "expected_config_version": 0,
    })).await?;
    let (mut mqtt, task) =
        mqtt::connect_client(port, field(&integration, "integration_id").into())?;
    mqtt.wait(|event| matches!(event, base_mqtt::MqttEvent::Connected))
        .await?;
    mqtt::broker_ready(client, runtime_path, directory, &mqtt.integration).await?;
    Ok((mqtt, task, broker))
}

async fn connect_consumer(
    deployment: &Deployment<'_>,
    role: &str,
) -> Result<FrameConsumerClient<tonic::transport::Channel>> {
    let configured = deployment.guard["guard"]["http"]["analysis"]["streams"]["stream-lab"]
        .as_str()
        .context("missing frame consumer origin")?;
    let directory = deployment.directory.path();
    let mut config = RpcChannelConfig::new(configured);
    config.tls = Some(base_rpc::load_client_tls_from_files(&TlsFileConfig {
        ca_certificate_path: Some(directory.join("ca.pem")),
        client_certificate_path: Some(directory.join(format!("{role}.pem"))),
        client_private_key_path: Some(directory.join(format!("{role}.key"))),
        ..TlsFileConfig::default()
    })?);
    Ok(FrameConsumerClient::new(
        base_rpc::connect_channel(&config).await?,
    ))
}

async fn verify_frame_authority(
    deployment: &Deployment<'_>,
    guard: &Guard,
    task_id: &str,
) -> Result<()> {
    use gmv_protocol::common::v1::{NodeIdentity, NodeKind};
    let detail = guard.get(&format!("/api/v2/ai/tasks/{task_id}")).await?;
    let avai = NodeIdentity {
        node_id: field(&detail, "node_id").into(),
        instance_id: field(&detail, "instance_id").into(),
        kind: NodeKind::Avai as i32,
    };
    let lookup = FrameSubscriptionKey {
        task_id: task_id.into(),
        task_generation: 1,
        avai: Some(avai.clone()),
        ..Default::default()
    };
    let mut authority = connect_consumer(deployment, "guard").await?;
    let active = authority.query_frames(lookup.clone()).await?.into_inner();
    assert!(!active.closed);
    let mut grant = AuthorizeFramesRequest {
        input: active.input.clone(),
        avai: Some(avai),
        task_id: task_id.into(),
        task_generation: 1,
        expires_at_epoch_ms: 1,
    };
    let expired = authority.authorize_frames(grant.clone()).await.unwrap_err();
    assert_eq!(expired.code(), Code::PermissionDenied);
    let mut stranger = connect_consumer(deployment, "onvif").await?;
    assert_eq!(
        stranger
            .subscribe_frames(lookup.clone())
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let mut worker = connect_consumer(deployment, "avai").await?;
    let mut stale = lookup.clone();
    stale.avai.as_mut().unwrap().instance_id = id();
    assert_eq!(
        worker.subscribe_frames(stale).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    let mut wrong_task = lookup.clone();
    wrong_task.task_id = id();
    assert_eq!(
        worker
            .subscribe_frames(wrong_task)
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    let mut wrong_generation = active.key.unwrap();
    wrong_generation.subscription_generation += 1;
    assert_eq!(
        worker
            .subscribe_frames(wrong_generation)
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );

    grant.expires_at_epoch_ms = active.expires_at_epoch_ms;
    grant.task_id = format!("test-revocation-{task_id}");
    let mut input = grant.input.take().unwrap();
    let demand = input.demand.as_mut().unwrap();
    let original_mode = demand.mode;
    demand.mode = i32::MAX;
    grant.input = Some(input.clone());
    let mode = authority.authorize_frames(grant.clone()).await.unwrap_err();
    assert_eq!(mode.message(), "unsupported_video_mode");
    let demand = input.demand.as_mut().unwrap();
    demand.mode = original_mode;
    let max_payload = demand.max_payload_bytes;
    demand.max_payload_bytes = u32::MAX;
    grant.input = Some(input.clone());
    let budget = authority.authorize_frames(grant.clone()).await.unwrap_err();
    assert_eq!(budget.message(), "video_transport_budget");
    input.demand.as_mut().unwrap().max_payload_bytes = max_payload;
    grant.input = Some(input);
    verify_revocation(&mut authority, &mut worker, grant.clone()).await?;
    let mut throttled = grant;
    throttled.task_id = format!("test-throttle-{task_id}");
    let demand = throttled.input.as_mut().unwrap().demand.as_mut().unwrap();
    demand.mode = VideoInputMode::DecodedFrames as i32;
    demand.accepted_codecs.clear();
    demand.pixel_format = VideoPixelFormat::Rgb24 as i32;
    demand.max_frames_per_second = 1;
    demand.max_payload_bytes = demand.max_width * demand.max_height * 3;
    demand.max_bytes_per_second = u64::from(demand.max_payload_bytes);
    verify_slow_consumer(&mut authority, &mut worker, throttled).await?;
    let after = guard.get(&format!("/api/v2/ai/tasks/{task_id}")).await?;
    assert!(
        after["video_window"]["windows_completed"].as_u64()
            > detail["video_window"]["windows_completed"].as_u64()
    );
    assert!(!authority.query_frames(lookup).await?.into_inner().closed);
    Ok(())
}

async fn verify_revocation(
    authority: &mut FrameConsumerClient<tonic::transport::Channel>,
    worker: &mut FrameConsumerClient<tonic::transport::Channel>,
    grant: AuthorizeFramesRequest,
) -> Result<()> {
    let key = authority
        .authorize_frames(grant)
        .await?
        .into_inner()
        .key
        .unwrap();
    worker.subscribe_frames(key.clone()).await?;
    let mut data = worker.watch_frames(key.clone()).await?.into_inner();
    let received = timeout(Duration::from_secs(3), data.message())
        .await??
        .context("revocation fixture never received media")?;
    let bytes = |sample: &gmv_protocol::stream::v1::VideoSample| {
        u64::from(sample.payload_length)
            + match sample.format.as_ref() {
                Some(video_sample::Format::Encoded(format)) => format.parameter_sets.len() as u64,
                _ => 0,
            }
    };
    let started = Instant::now();
    let payload = timeout(Duration::from_secs(4), async {
        let mut payload = bytes(&received);
        for _ in 0..10 {
            let sample = data
                .message()
                .await?
                .context("encoded consumer stopped early")?;
            payload += bytes(&sample);
        }
        Ok::<_, anyhow::Error>(payload)
    })
    .await??;
    println!(
        "Encoded media {payload} payload bytes in {:?}, 11 access units",
        started.elapsed()
    );
    let drained = async { while let Ok(Some(_)) = data.message().await {} };
    let (closed, ended) = tokio::join!(
        authority.close_frames(key.clone()),
        timeout(Duration::from_secs(3), drained)
    );
    assert!(closed?.into_inner().closed);
    ended.context("revoked media connection kept delivering data")?;
    assert_eq!(
        worker.watch_frames(key).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    Ok(())
}

async fn verify_slow_consumer(
    authority: &mut FrameConsumerClient<tonic::transport::Channel>,
    worker: &mut FrameConsumerClient<tonic::transport::Channel>,
    grant: AuthorizeFramesRequest,
) -> Result<()> {
    let key = authority
        .authorize_frames(grant)
        .await?
        .into_inner()
        .key
        .unwrap();
    worker.subscribe_frames(key.clone()).await?;
    let mut data = worker.watch_frames(key.clone()).await?.into_inner();
    let first = timeout(Duration::from_secs(3), data.message())
        .await??
        .context("decoded consumer received no media")?;
    assert!(matches!(
        first.format,
        Some(video_sample::Format::Decoded(_))
    ));

    // Stop reading while the source keeps producing at 10 fps and this subscriber
    // is limited to 1 fps. Other subscriptions keep their own budgets.
    sleep(Duration::from_secs(2)).await;
    let gap = timeout(Duration::from_secs(4), async {
        loop {
            let sample = data
                .message()
                .await?
                .context("decoded consumer ended during overload")?;
            if sample.gap_reason == VideoGapReason::ConsumerLag as i32 {
                return Ok::<_, anyhow::Error>(sample);
            }
        }
    })
    .await
    .context("slow decoded consumer never saw a gap")??;
    let stats = authority.query_frames(key.clone()).await?.into_inner();
    assert!(stats.dropped_samples > 0);
    assert!(!stats.closed);
    println!(
        "Paused decoded consumer dropped {} samples, newest RGB24 payload {} bytes",
        stats.dropped_samples, gap.payload_length
    );
    let drained = async { while let Ok(Some(_)) = data.message().await {} };
    let (closed, ended) = tokio::join!(
        authority.close_frames(key),
        timeout(Duration::from_secs(3), drained),
    );
    assert!(closed?.into_inner().closed);
    ended?;
    Ok(())
}
