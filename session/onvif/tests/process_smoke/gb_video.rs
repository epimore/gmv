use std::{
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use gmv_protocol::session::v1::{
    DeviceStreamResponse, SessionHookRequest, StartDeviceStreamRequest, StopDeviceStreamRequest,
    session_control_client::SessionControlClient, session_hook_client::SessionHookClient,
};
use gmv_protocol::stream::v1::{
    QueryStreamRequest, StopReceiveRequest, StreamState, stream_control_client::StreamControlClient,
};
use tokio::{net::UdpSocket, task::JoinSet};

use super::*;

const PLATFORM: &str = "34020000002000000001";
const DOMAIN: &str = "3402000000";
const DEVICE: &str = "34020000001110000009";
const CHANNEL: &str = "34020000001320000102";
const STARTUP_FAULTS: [StartupFault; 5] = [
    StartupFault::EarlyRegistration,
    StartupFault::InvalidAnswer,
    StartupFault::ReceiveRemoved,
    StartupFault::InputTimeout,
    StartupFault::Cancelled,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupFault {
    EarlyRegistration,
    InvalidAnswer,
    ReceiveRemoved,
    InputTimeout,
    Cancelled,
    AuthorizationExpired,
}

impl StartupFault {
    fn early_registration(self) -> bool {
        matches!(
            self,
            Self::EarlyRegistration | Self::InvalidAnswer | Self::ReceiveRemoved
        )
    }
}

#[derive(Default)]
struct MediaCounts {
    invites: AtomicUsize,
    byes: AtomicUsize,
    packets: AtomicUsize,
    startup_faults: &'static [StartupFault],
    startup_gate: tokio::sync::Notify,
}

#[tokio::test]
#[ignore = "requires built Guard, both Sessions, Stream and FFmpeg"]
async fn mixed_catalog_preview_profiles() -> Result<()> {
    let network = Network::new().await?;
    let mut deployment = Deployment::new(&network, true)?;
    let (sip_port, config) = gb_config(&mut deployment);
    let mut guard = deployment.start_guard()?;
    let mut onvif = deployment.start_session()?;
    let mut gb = deployment.start("gmv-session-gb28181", &config)?;
    let mut stream = deployment.start_stream()?;
    let client = Guard::connect(
        &deployment,
        true,
        vec![&mut guard, &mut onvif, &mut gb, &mut stream],
    )
    .await?;
    verify_catalog_camera(&client, &network, &deployment).await?;
    let codec = if enabled("GMV_RTC_HEVC") {
        Codec::H265
    } else {
        Codec::H264
    };
    let (stats, mut device) = register_camera(&client, &deployment, sip_port, codec, &[]).await?;
    let contract = client.get("/api-docs/openapi.json").await?;
    let preview = &contract["paths"]["/openapi/v1/gb28181/devices/{device_id}/channels/{channel_id}/preview"]
        ["post"];
    let profiles = &preview["requestBody"]["content"]["application/json"]["schema"]["properties"]["stream_profile"];
    assert_eq!(profiles["default"], "main");
    let sub = profiles["enum"]
        .as_array()
        .context("preview profiles")?
        .iter()
        .find(|v| *v == "sub")
        .and_then(Value::as_str)
        .context("sub profile")?;
    let mut streams = Vec::new();
    for profile in [None, Some(sub)] {
        streams.push(check_preview(&client, &deployment.origin, profile, codec, false).await?);
        timeout(Duration::from_secs(25), async {
            while stats.byes.load(Ordering::Relaxed) < streams.len() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("released preview did not close its dialog")?;
    }
    assert_ne!(streams[0], streams[1]);
    assert_eq!(stats.invites.load(Ordering::Relaxed), 2);
    assert_eq!(stats.byes.load(Ordering::Relaxed), 2);
    if enabled("GMV_ONVIF_RTC") {
        mqtt_preview(&client, deployment.directory.path(), codec).await?;
        timeout(Duration::from_secs(25), async {
            while stats.byes.load(Ordering::Relaxed) < 3 {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        assert_eq!(stats.invites.load(Ordering::Relaxed), 3);
    }
    device.shutdown().await;
    stream.stop().await?;
    gb.stop().await?;
    onvif.stop().await?;
    guard.stop().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires built Guard, GB28181 Session, Stream, AVAI, FFmpeg and ONNX Runtime"]
async fn gb_live_video_analysis() -> Result<()> {
    let network = Network::new().await?;
    for codec in [Codec::H264, Codec::H265] {
        run_gb(&network, codec, &[])
            .await
            .with_context(|| format!("{codec:?} GB28181"))?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires built Guard, GB28181 Session, Stream, AVAI, FFmpeg and ONNX Runtime"]
async fn gb_stream_start_order_and_cleanup() -> Result<()> {
    run_gb(&Network::new().await?, Codec::H264, &STARTUP_FAULTS).await
}

#[tokio::test]
#[ignore = "requires built Guard, GB28181 Session, Stream, AVAI, FFmpeg and ONNX Runtime"]
async fn gb_expired_analysis_hold_cleanup() -> Result<()> {
    run_gb(
        &Network::new().await?,
        Codec::H264,
        &[StartupFault::AuthorizationExpired],
    )
    .await
}

fn gb_config(deployment: &mut Deployment<'_>) -> (u16, Value) {
    deployment.guard["guard"]["registry"]["allowed_nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": PLATFORM, "kind": "session-gb28181"}));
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

async fn register_camera(
    client: &Guard,
    deployment: &Deployment<'_>,
    sip_port: u16,
    codec: Codec,
    startup_faults: &'static [StartupFault],
) -> Result<(Arc<MediaCounts>, JoinSet<Result<()>>)> {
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
    let stats = Arc::new(MediaCounts {
        startup_faults,
        ..MediaCounts::default()
    });
    let mut device = JoinSet::new();
    device.spawn(serve_device(sip_port, Arc::new(fixture), stats.clone()));
    await_gb_catalog(client, &mut device).await?;
    Ok((stats, device))
}

async fn run_gb(
    network: &Network,
    codec: Codec,
    startup_faults: &'static [StartupFault],
) -> Result<()> {
    let mut deployment = Deployment::new(network, false)?;
    let (sip_port, session_config) = gb_config(&mut deployment);
    let avai_config = prepare_avai(&mut deployment, codec == Codec::H264)?;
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
    let (stats, mut device) =
        register_camera(&client, &deployment, sip_port, codec, startup_faults).await?;
    if !startup_faults.is_empty() {
        check_start_cleanup(&deployment, &client, &session_config, &stats).await?;
    }

    let a = start_gb_analysis_task(&client, "encoded_access_units").await?;
    let a_id = field(&a, "task_id");
    let b = start_gb_analysis_task(&client, "decoded_frames").await?;
    let b_id = field(&b, "task_id");
    if startup_faults.contains(&StartupFault::AuthorizationExpired) {
        check_reused_hold_failure(&client, &session_config, &stats, a_id, b_id).await?;
    }
    check_preview(&client, &deployment.origin, Some("main"), codec, true).await?;
    let before = await_window(&client, b_id, "decoded_frames", false).await?;
    assert_eq!(
        stats.invites.load(Ordering::Relaxed),
        stats.startup_faults.len() + 1
    );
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
            assert_eq!(
                stats.byes.load(Ordering::Relaxed),
                stats.startup_faults.len()
            );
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

async fn start_gb_analysis_task(guard: &Guard, mode: &str) -> Result<Value> {
    let task = guard
        .post("/api/v2/ai/tasks", json!({
            "request_id": id(), "capability": "video.motion.test", "live_video": {
                "source": {"protocol": "gb28181", "session_node_id": PLATFORM, "device_id": DEVICE, "channel_id": CHANNEL, "profile": "main"},
                "mode": mode, "model_id": "temporal-difference", "model_version": "1",
                "model_revision": "r1", "avai_node_id": "avai-lab", "duration_ms": 45_000, "max_windows": 0
            }
        }))
        .await?;
    await_window(guard, field(&task, "task_id"), mode, false).await?;
    Ok(task)
}

fn analysis_start(
    identity: &gmv_protocol::common::v1::NodeIdentity,
    hold_ms: i64,
) -> StartDeviceStreamRequest {
    StartDeviceStreamRequest {
        device_id: DEVICE.into(),
        channel_id: CHANNEL.into(),
        token: id(),
        output_type: "fmp4".into(),
        expected_session: Some(identity.clone()),
        analysis_input_expires_at_ms: base::chrono::Utc::now().timestamp_millis() + hold_ms,
        ..Default::default()
    }
}

fn assert_hold_rejected(response: &DeviceStreamResponse) {
    let error = response
        .error
        .as_ref()
        .expect("analysis hold unexpectedly succeeded");
    assert!(
        error
            .message
            .contains("live analysis input hold is unavailable"),
        "{error:?}"
    );
}

async fn check_reused_hold_failure(
    guard: &Guard,
    session_config: &Value,
    stats: &MediaCounts,
    a_id: &str,
    b_id: &str,
) -> Result<()> {
    let identity = session_identity(guard).await?;
    let endpoint = field(&session_config["server"]["grpc"], "advertised_url").to_owned();
    let mut session = SessionControlClient::connect(endpoint).await?;
    let mut added = Vec::new();
    for _ in 0..16 {
        let mut request = analysis_start(&identity, 45_000);
        request.output_type.clear();
        let token = request.token.clone();
        let response = session.start_live(request).await?.into_inner();
        if response.error.is_some() {
            assert_hold_rejected(&response);
            break;
        }
        added.push((response.stream_id, token));
    }
    // The original two A/B holds occupy the first two of the 16 entries.
    assert_eq!(added.len(), 14);
    let invites = stats.startup_faults.len() + 1;
    let byes = stats.startup_faults.len();
    assert_eq!(stats.invites.load(Ordering::Relaxed), invites);
    assert_eq!(stats.byes.load(Ordering::Relaxed), byes);
    let a = await_window(guard, a_id, "encoded_access_units", false).await?;
    let b = await_window(guard, b_id, "decoded_frames", false).await?;
    for (task_id, mode, previous) in [
        (a_id, "encoded_access_units", a),
        (b_id, "decoded_frames", b),
    ] {
        let previous_count = previous["video_window"]["windows_completed"].as_u64();
        timeout(Duration::from_secs(8), async {
            loop {
                let current = await_window(guard, task_id, mode, false).await?;
                assert_eq!(current["state"], "running");
                if current["video_window"]["windows_completed"].as_u64() > previous_count {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("original consumer did not advance after shared authorization failure")??;
    }
    for (stream_id, token) in added {
        let response = session
            .stop_device_stream(StopDeviceStreamRequest {
                stream_id,
                subscription_id: token,
                ..Default::default()
            })
            .await?
            .into_inner();
        assert!(response.error.is_none(), "{:?}", response.error);
    }
    assert_eq!(stats.byes.load(Ordering::Relaxed), byes);
    println!("GB28181 original A/B consumers continued after a reused-stream hold was rejected");
    Ok(())
}

async fn check_start_cleanup(
    deployment: &Deployment<'_>,
    guard: &Guard,
    session_config: &Value,
    stats: &MediaCounts,
) -> Result<()> {
    let session_endpoint = field(&session_config["server"]["grpc"], "advertised_url").to_owned();
    let session = SessionControlClient::connect(session_endpoint.clone()).await?;
    let mut hook = SessionHookClient::connect(session_endpoint).await?;
    let mut stream = StreamControlClient::connect(deployment.stream_rpc.clone()).await?;
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            deployment.directory.path().join("gb.db").display()
        ))
        .await?;
    let identity = session_identity(guard).await?;

    for (attempt, &fault) in stats.startup_faults.iter().enumerate() {
        let mut requester = session.clone();
        let hold_ms = if fault == StartupFault::AuthorizationExpired {
            650
        } else {
            45_000
        };
        let start = analysis_start(&identity, hold_ms);
        let token = start.token.clone();
        let expires = start.analysis_input_expires_at_ms;
        let request = tokio::spawn(async move { requester.start_live(start).await });
        let wanted = if fault.early_registration() {
            "INVITING"
        } else {
            "ESTABLISHED"
        };
        let (stream_id, ssrc) = wait_start_dialog(&db, wanted).await?;
        if fault.early_registration() {
            timeout(Duration::from_secs(5), async {
                while stats.invites.load(Ordering::Relaxed) <= attempt {
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("fixture did not receive INVITE")?;
        }
        let registration = register_hook(&stream_id, &ssrc, &deployment.stream_origin)?;
        if fault.early_registration() {
            send_early_registration(
                fault,
                &mut stream,
                &mut hook,
                &stream_id,
                &registration,
                stats,
            )
            .await?;
        }
        if fault == StartupFault::AuthorizationExpired {
            while base::chrono::Utc::now().timestamp_millis() <= expires {
                sleep(Duration::from_millis(20)).await;
            }
            stats.startup_gate.notify_one();
        }
        let expected_reason = finish_start_challenge(
            fault,
            request,
            &mut session.clone(),
            &stream_id,
            token,
            stats,
        )
        .await?;
        wait_start_cleanup(
            &db,
            guard,
            stats,
            &stream_id,
            attempt + 1,
            fault,
            expected_reason,
        )
        .await?;
        assert!(hook.handle_hook(registration).await?.into_inner().accepted);
        let media = stream
            .query_stream(QueryStreamRequest { stream_id })
            .await?
            .into_inner();
        assert_eq!(media.state(), StreamState::Stopped);
        assert!(!media.input_observed);
        assert!(!media.media_ready);
        assert_eq!(media.viewer_count, 0);
        if matches!(
            fault,
            StartupFault::EarlyRegistration | StartupFault::AuthorizationExpired
        ) {
            assert!(stats.packets.swap(0, Ordering::Relaxed) > 0);
        } else {
            assert_eq!(stats.packets.load(Ordering::Relaxed), 0);
        }
        println!(
            "GB28181 startup {fault:?} verified: one BYE, durable TERMINATED, Stream stopped, lease reclaimed"
        );
    }
    Ok(())
}

async fn send_early_registration(
    fault: StartupFault,
    stream: &mut StreamControlClient<tonic::transport::Channel>,
    hook: &mut SessionHookClient<tonic::transport::Channel>,
    stream_id: &str,
    registration: &SessionHookRequest,
    stats: &MediaCounts,
) -> Result<()> {
    if fault == StartupFault::ReceiveRemoved {
        let stopped = stream
            .stop_receive(StopReceiveRequest {
                stream_id: stream_id.to_owned(),
                ..Default::default()
            })
            .await?
            .into_inner();
        assert_eq!(stopped.state(), StreamState::Stopped);
        assert!(stopped.input_removed);
    }
    for _ in 0..2 {
        assert!(
            hook.handle_hook(registration.clone())
                .await?
                .into_inner()
                .accepted
        );
    }
    stats.startup_gate.notify_one();
    Ok(())
}

async fn session_identity(guard: &Guard) -> Result<gmv_protocol::common::v1::NodeIdentity> {
    use gmv_protocol::common::v1::{NodeIdentity, NodeKind};
    let nodes = guard.get("/api/v2/nodes").await?;
    let node = nodes
        .as_array()
        .context("nodes")?
        .iter()
        .find(|node| node["node_id"] == PLATFORM)
        .context("session identity")?;
    Ok(NodeIdentity {
        node_id: PLATFORM.into(),
        instance_id: field(node, "instance_id").into(),
        kind: NodeKind::Session as i32,
    })
}

// The fixture holds the SIP answer until the Session hook acknowledges this event.
fn register_hook(stream_id: &str, ssrc: &str, proxy_addr: &str) -> Result<SessionHookRequest> {
    Ok(SessionHookRequest {
        event_type: "stream.registered".into(),
        payload_json: serde_json::to_vec(&json!({
            "base_stream_info": {
                "stream_id": stream_id, "in_time": 1, "rtp_info": {
                    "ssrc": ssrc.parse::<u32>()?, "origin_trans": null,
                    "server_name": "stream-lab", "proxy_addr": proxy_addr,
                },
            },
            "code": 200, "msg": null,
        }))?,
        ..Default::default()
    })
}

async fn finish_start_challenge(
    fault: StartupFault,
    request: tokio::task::JoinHandle<Result<tonic::Response<DeviceStreamResponse>, tonic::Status>>,
    session: &mut SessionControlClient<tonic::transport::Channel>,
    stream_id: &str,
    token: String,
    stats: &MediaCounts,
) -> Result<Option<&'static str>> {
    Ok(match fault {
        StartupFault::EarlyRegistration => {
            let response = timeout(Duration::from_secs(5), request)
                .await???
                .into_inner();
            assert!(response.error.is_none(), "{:?}", response.error);
            assert_eq!(response.stream_id, stream_id);
            stats.startup_gate.notify_one();
            timeout(Duration::from_secs(5), async {
                while stats.packets.load(Ordering::Relaxed) == 0 {
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("fixture did not send RTP after the SIP answer")?;
            let stopped = session
                .stop_device_stream(StopDeviceStreamRequest {
                    stream_id: stream_id.to_owned(),
                    subscription_id: token,
                    force: true,
                    ..Default::default()
                })
                .await?
                .into_inner();
            assert!(stopped.error.is_none(), "{:?}", stopped.error);
            None
        }
        StartupFault::AuthorizationExpired => {
            let response = timeout(Duration::from_secs(12), request)
                .await???
                .into_inner();
            assert_hold_rejected(&response);
            let rejected_at = Instant::now();
            timeout(Duration::from_secs(5), async {
                while stats.byes.load(Ordering::Relaxed) == 0 {
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("expired startup authorization did not trigger immediate SIP BYE")?;
            println!(
                "GB28181 sent BYE {} ms after rejecting the expired hold",
                rejected_at.elapsed().as_millis()
            );
            Some("analysis_hold_registration_failed")
        }
        StartupFault::Cancelled => {
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
            Some("stream_start_cancelled")
        }
        StartupFault::InvalidAnswer | StartupFault::ReceiveRemoved | StartupFault::InputTimeout => {
            let response = timeout(Duration::from_secs(14), request)
                .await???
                .into_inner();
            let error = response
                .error
                .context("faulty start unexpectedly succeeded")?;
            if fault == StartupFault::InvalidAnswer {
                assert!(error.message.contains("invalid device SDP answer"));
                Some("start_commit_failed")
            } else if fault == StartupFault::ReceiveRemoved {
                assert!(
                    error.message.contains("receive endpoint is stale"),
                    "{}",
                    error.message
                );
                Some("stream_transport_not_ready")
            } else {
                assert_eq!(
                    error
                        .metadata
                        .get(gmv_nodec::error::META_GLOBAL_CODE)
                        .map(String::as_str),
                    Some("1210")
                );
                assert!(error.message.contains("未接收到监控推流"));
                Some("stream_input_timeout")
            }
        }
    })
}

async fn wait_start_cleanup(
    db: &sqlx::SqlitePool,
    guard: &Guard,
    stats: &MediaCounts,
    stream_id: &str,
    expected_byes: usize,
    fault: StartupFault,
    expected_reason: Option<&str>,
) -> Result<()> {
    let reason = timeout(Duration::from_secs(22), async {
        loop {
            let dialog = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT state, terminal_reason FROM gb28181_sip_dialog_session WHERE stream_id=?",
            )
            .bind(stream_id)
            .fetch_one(db)
            .await?;
            if dialog.0 == "TERMINATED" && stats.byes.load(Ordering::Relaxed) == expected_byes {
                return Ok::<_, anyhow::Error>(dialog.1);
            }
            ensure!(
                dialog.0 != "ORPHAN",
                "startup cleanup ended as orphan: {dialog:?}"
            );
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("startup cleanup did not terminate the dialog for {fault:?}"))??;
    if let Some(expected_reason) = expected_reason {
        assert_eq!(reason.as_deref(), Some(expected_reason));
    }
    timeout(Duration::from_secs(5), async {
        loop {
            let leases = guard.get("/api/v2/leases").await?;
            let leases = leases.as_array().context("guard leases")?;
            let terminal = leases.iter().any(|lease| {
                lease["resource_id"] == stream_id
                    && matches!(lease["state"].as_str(), Some("released" | "failed"))
            });
            if terminal {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("startup lease was not reclaimed")??;
    Ok(())
}

async fn wait_start_dialog(db: &sqlx::SqlitePool, state: &str) -> Result<(String, String)> {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(dialog) = sqlx::query_as::<_, (String, String)>(
                "SELECT stream_id, ssrc FROM gb28181_sip_dialog_session WHERE state=?",
            )
            .bind(state)
            .fetch_optional(db)
            .await?
            {
                return Ok::<_, sqlx::Error>(dialog);
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("no SIP dialog at the startup checkpoint")?
    .map_err(Into::into)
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
            if stats.byes.load(Ordering::Relaxed) == stats.startup_faults.len() + 1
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
            if channels.as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["device_id"] == DEVICE && row["channel_id"] == CHANNEL)
            }) {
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

async fn verify_catalog_camera(
    client: &Guard,
    network: &Network,
    deployment: &Deployment<'_>,
) -> Result<()> {
    let camera = Camera::start(network.camera, Codec::H264, &deployment.device_password).await?;
    let soap = Soap::start(
        network.camera,
        &deployment.device_password,
        true,
        vec![
            Profile {
                id: 9,
                source: 7,
                codec: "H264",
                uri: camera.uri().into(),
            },
            Profile {
                id: 4,
                source: 3,
                codec: "H265",
                uri: String::new(),
            },
        ],
    )
    .await?;
    let enrolled = enroll(client, &soap.address).await?;
    let device = client
        .get(&format!(
            "{PREFIX}/devices/{}",
            field(&enrolled, "device_id")
        ))
        .await?;
    let channel = device["channels"]
        .as_array()
        .context("NVR channels")?
        .iter()
        .position(|ch| ch["profiles"][0]["encoding"] == "H264")
        .context("H264 channel")?;
    let profile = &device["channels"][channel]["profiles"][0];
    assert_eq!(profile.get("bitrate_kbps"), Some(&Value::Null));
    assert_eq!(profile.get("frame_rate"), Some(&Value::Null));
    let live = Live {
        guard: client,
        device,
    };
    let subscription = id();
    live.start(&subscription, channel, 0).await?;
    live.ready(&subscription, |_| true, false).await?;
    assert_eq!(camera.count("PLAY"), 1);
    assert_eq!(
        live.stop(&subscription).await?["device_teardown"],
        "confirmed"
    );

    Ok(())
}

async fn mqtt_preview(guard: &Guard, directory: &std::path::Path, codec: Codec) -> Result<()> {
    let (mut client, task, mut broker) = test_broker(
        guard,
        directory,
        &["streams:preview", "streams:read", "streams:write"],
    )
    .await?;
    let mut start = client.command("stream.start", DEVICE, json!({}), false);
    start["payload"] =
        json!({"channel_id":CHANNEL,"session_node_id":PLATFORM,"output_type":"fmp4"});
    if enabled("GMV_GB_LISTEN") {
        start["payload"]["audio_codec"] = json!("aac");
    }
    let live = client.call(&start).await?;
    let stream = field(&live, "stream_id");
    let subscription = field(&live, "subscription_id");
    crate::rtc::verify(
        crate::rtc::Binding::GbMqtt(&mut client),
        stream,
        subscription,
        codec.label(),
    )
    .await?;
    let samples = guard
        .get(&format!("/api/v2/rtc/observations/{stream}"))
        .await?;
    ensure!(
        samples
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["history"]
                    .as_array()
                    .is_some_and(|events| events.iter().any(|e| e["generation"] == 2
                        && e["closed"] == true
                        && e["video"].as_u64().unwrap_or_default() > 0)))),
        "missing MQTT RTC observations"
    );
    let mut release = client.command("stream.release", stream, json!({}), false);
    release["payload"] = json!({"subscription_id":subscription});
    client.call(&release).await?;
    client.cancel.cancel();
    task.await??;
    broker.kill().await?;
    Ok(())
}

async fn check_preview(
    client: &Guard,
    origin: &str,
    profile: Option<&str>,
    codec: Codec,
    capture: bool,
) -> Result<String> {
    let devices = client.get("/api/v2/devices").await?;
    let device = devices
        .as_array()
        .context("device list")?
        .iter()
        .find(|d| d["session_node_id"] == PLATFORM && d["device_id"] == DEVICE)
        .context("GB28181 device")?;
    let device_id = field(device, "device_id");
    let channel_id = device["channels"][0].as_str().context("GB28181 channel")?;
    assert_eq!(channel_id, CHANNEL);
    let mut request = json!({
        "request_id": id(), "session_node_id": device["session_node_id"], "output_type": "fmp4",
    });
    if enabled("GMV_GB_LISTEN") {
        request["audio_codec"] = json!("aac");
    }
    if let Some(profile) = profile {
        request["stream_profile"] = json!(profile);
    }
    let accepted = client
        .post(
            &format!("/api/v2/gb28181/devices/{device_id}/channels/{channel_id}/preview"),
            request,
        )
        .await?;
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
    let expected = profile.unwrap_or("main");
    assert_eq!(preview["session_node_id"], device["session_node_id"]);
    assert_eq!(preview["device_id"], device_id);
    assert_eq!(preview["channel_id"], channel_id);
    assert_eq!(preview["requested_stream_profile"], expected);
    assert_eq!(preview["effective_stream_profile"], expected);
    assert_eq!(
        preview["stream_profile_verification"],
        if expected == "sub" {
            "confirmed"
        } else {
            "unverified"
        }
    );
    let sample = capture.then(|| format!("gb28181-{}", codec.label()));
    decode_sample(
        client,
        field(&preview, "endpoint"),
        origin,
        sample.as_deref(),
    )
    .await?;
    let stream_id = field(&preview, "stream_id");
    if enabled("GMV_ONVIF_RTC") && !capture {
        crate::rtc::verify(
            crate::rtc::Binding::Ui(client),
            stream_id,
            field(&preview, "subscription_id"),
            codec.label(),
        )
        .await?;
    }
    client
        .post(
            &format!("/api/v2/streams/{stream_id}/release"),
            json!({
                "request_id": id(), "subscription_id": preview["subscription_id"],
            }),
        )
        .await?;
    Ok(stream_id.to_owned())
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
    let low_delay = enabled("GMV_GB_NO_B_FRAMES");
    let params = if low_delay {
        params.replace("bframes=2", "bframes=0")
    } else {
        params.to_owned()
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
            &params,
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
        access_units.iter().map(|unit| unit.pts).is_sorted() == low_delay,
        "unexpected GB28181 presentation order"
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
    if enabled("GMV_GB_LISTEN") {
        psm[5] += 4;
        psm[11] += 4;
        psm.extend_from_slice(&[if enabled("GMV_RTC_AAC") { 0x0f } else { 0x90 }, 0xc0, 0, 0]);
    }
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
    let listen = enabled("GMV_GB_LISTEN");
    let mut next_aac = None;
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
        if listen && enabled("GMV_RTC_AAC") {
            let at = next_aac.get_or_insert(scr);
            while *at < scr + 9000 {
                pes.extend_from_slice(&[0, 0, 1, 0xc0, 0, 19, 0x84, 0x80, 5]);
                timestamp(&mut pes, 0x20, *at);
                pes.extend_from_slice(&[0xff, 0xf1, 0x60, 0x40, 1, 0x7f, 0xfc, 1, 24, 32, 7]);
                *at += 5760;
            }
        } else if listen {
            for n in 0..5 {
                pes.extend_from_slice(&[0, 0, 1, 0xc0, 0, 168, 0x84, 0x80, 5]);
                timestamp(&mut pes, 0x20, scr + 1800 * n);
                pes.extend_from_slice(&[0xd5; 160]);
            }
        }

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
                        let invite_number = stats.invites.fetch_add(1, Ordering::Relaxed) + 1;
                        let port = message.lines().find_map(|line| line.strip_prefix("m=video "))
                            .and_then(|rest| rest.split_ascii_whitespace().next()).context("SDP media port")?.parse()?;
                        let ip: Ipv4Addr = message.lines().find_map(|line| line.strip_prefix("c=IN IP4 ")).context("SDP media IP")?.parse()?;
                        let ssrc: u32 = message.lines().find_map(|line| line.strip_prefix("y=")).context("SDP media SSRC")?.parse()?;
                        let fault = stats.startup_faults.get(invite_number - 1).copied();
                        if fault.is_some_and(StartupFault::early_registration) {
                            stats.startup_gate.notified().await;
                        }
                        let stream_number = message.lines().find_map(|line| line.strip_prefix("a=streamnumber:"))
                            .context("missing live profile")?;
                        let echo = match stream_number {
                            "0" => "",
                            "1" => "a=streamnumber:1\r\n",
                            _ => bail!("unexpected live profile"),
                        };
                        let answer_ssrc = if fault == Some(StartupFault::InvalidAnswer) { ssrc + 1 } else { ssrc };
                        let audio=if enabled("GMV_GB_LISTEN") && enabled("GMV_RTC_AAC") {"f=v//5/10/1/256a/6/8/3\r\n"}else if enabled("GMV_GB_LISTEN") {"f=v//5/10/1/256a/1/8/1\r\n"}else{""};
                        let sdp = format!("v=0\r\no={DEVICE} 0 0 IN IP4 127.0.0.1\r\ns=Play\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 30000 RTP/AVP 96\r\na=sendonly\r\na=rtpmap:96 PS/90000\r\n{echo}y={answer_ssrc:010}\r\n{audio}");
                        respond(&sip, remote, message, &format!("Contact: {contact}\r\nContent-Type: application/sdp\r\n"), &sdp).await?;
                        if matches!(fault, Some(StartupFault::EarlyRegistration | StartupFault::AuthorizationExpired)) {
                            stats.startup_gate.notified().await;
                        }
                        if matches!(fault, Some(StartupFault::EarlyRegistration | StartupFault::AuthorizationExpired) | None) {
                            media.spawn(send_program_video(fixture.clone(), SocketAddr::from((ip, port)), ssrc, stats.clone()));
                        }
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
