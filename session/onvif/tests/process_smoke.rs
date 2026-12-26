#![cfg(target_os = "linux")]

#[path = "../../../avai/tests/fixtures/onnx_cpu/temporal_package.rs"]
mod temporal_package;
#[path = "process_smoke/video.rs"]
mod video;

#[path = "process_smoke/mqtt.rs"]
mod mqtt;
#[path = "process_smoke/publication.rs"]
mod publication;
#[path = "process_smoke/preview_driver.rs"]
mod rtc;
#[path = "process_smoke/rtsp.rs"]
mod rtsp;
#[path = "process_smoke/soap.rs"]
mod soap;
#[path = "process_smoke/support.rs"]
mod support;

use anyhow::{Context, Result, bail, ensure};
use base::serde_json::{self, Value, json};
use base_db::sqlx::{self, sqlite::SqlitePoolOptions};
use base_rpc::{RpcChannelConfig, TlsFileConfig};
use gmv_protocol::session::onvif::v1::{
    PullBinding, PullConnection, pull_authority_client::PullAuthorityClient,
};
use hmac::{Hmac, Mac as _};
use prost::Message as _;
use reqwest::{Method, StatusCode, header};
use rtsp::{Algorithm, Camera, Codec};
use sha2::{Digest, Sha256};
use soap::{Profile, Soap};
use std::{
    env, fs,
    process::Stdio,
    time::{Duration, Instant},
};
use support::{
    ADMIN, Daemon, Deployment, Guard, Network, PREFIX, enabled, field, id, json_response, root,
};
use tokio::{
    io::AsyncWriteExt as _,
    process::Command,
    time::{sleep, timeout},
};
use tonic::Code;

#[tokio::test]
#[ignore = "requires built Guard and Session binaries"]
async fn onvif_catalog() -> Result<()> {
    let network = Network::new().await?;
    let deployment = Deployment::new(&network, false)?;
    let mut guard = deployment.start_guard()?;
    let mut session = deployment.start_session()?;
    let client = Guard::connect(&deployment, false, vec![&mut guard, &mut session]).await?;
    let fixture = Soap::start(
        deployment.network.camera,
        &deployment.device_password,
        false,
        vec![Profile {
            id: 1,
            source: 1,
            codec: "H264",
            uri: String::new(),
        }],
    )
    .await?;
    assert_eq!(
        client.get(&format!("{PREFIX}/credential-refs")).await?,
        json!({"credential_refs": ["camera"]})
    );
    let device = discover_enroll(&client, &fixture).await?;
    assert_eq!(device["media_version"], "media1");
    assert_eq!(device["channels"][0]["channel_id"], "sensor-1");
    assert_eq!(
        device["channels"][0]["profiles"][0]["profile_id"],
        "profile-1"
    );
    let path = format!("{PREFIX}/devices/{}", field(&device, "device_id"));
    let refresh = format!("{path}/refresh");
    let revision = json!({"expected_revision": device["revision"]});
    assert_eq!(client.get(&path).await?, device);
    let refreshed = client.post(&refresh, revision.clone()).await?;
    assert_eq!(refreshed["revision"], device["revision"]);
    assert_eq!(refreshed["stale"], false);

    fixture.set_available(false);
    assert_eq!(
        client.post_status(&refresh, revision.clone()).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let stale = client.get(&path).await?;
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["channels"], device["channels"]);
    fixture.set_available(true);
    let recovered = client.post(&refresh, revision.clone()).await?;
    assert_eq!(recovered["stale"], false);
    assert_eq!(recovered["channels"], device["channels"]);

    fixture.set_available(false);
    assert_eq!(
        client.post_status(&refresh, revision).await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    fixture.set_available(true);
    let enrolled = enroll(&client, &fixture.address).await?;
    assert_eq!(enrolled["stale"], false);
    assert_eq!(enrolled["revision"], device["revision"]);
    assert!(
        enrolled["verified_at_epoch_ms"].as_i64().unwrap()
            > device["verified_at_epoch_ms"].as_i64().unwrap()
    );
    assert_eq!(client.get(&path).await?, enrolled);
    session.stop().await?;
    guard.stop().await?;
    println!("Guard HTTP → Session mTLS → SOAP and SQLite catalog passed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires built Guard, Session, Stream and FFmpeg"]
async fn onvif_live() -> Result<()> {
    if enabled("GMV_ONVIF_ISOLATED") && env::var_os("GMV_ONVIF_NET_CHILD").is_none() {
        let status = Command::new("unshare")
            .args(["--user", "--map-root-user", "--net", "--"])
            .arg(env::current_exe()?)
            .args(["--ignored", "--exact", "onvif_live", "--nocapture"])
            .env("GMV_ONVIF_NET_CHILD", fs::read_link("/proc/self/ns/net")?)
            .kill_on_drop(true)
            .status()
            .await?;
        ensure!(status.success(), "isolated ONVIF process test failed");
        return Ok(());
    }

    let network = Network::new().await?;
    let codecs = env::var("GMV_ONVIF_CODECS").unwrap_or_else(|_| "H264 H265".to_owned());
    for codec in codecs.split_whitespace() {
        let codec = match codec {
            "H264" => Codec::H264,
            "H265" => Codec::H265,
            _ => bail!("unknown test codec"),
        };
        let mut deployment = Deployment::new(&network, true)?;
        let relay = enabled("GMV_RTC_TURN")
            .then(|| deployment.start_turn())
            .transpose()?;
        if enabled("GMV_RTC_BUS_CUT") {
            rtc::proxy_bus(&mut deployment).await?;
        }
        live(&deployment, codec).await?;
        if let Some(mut child) = relay {
            ensure!(child.try_wait()?.is_none(), "local coturn unavailable");
            child.kill().await?;
        }
    }
    Ok(())
}

async fn discover_enroll(guard: &Guard, fixture: &Soap) -> Result<Value> {
    let discovery = fixture.discovery()?;
    let found = guard
        .get(&format!("{PREFIX}/discover?interface_address=127.0.0.1"))
        .await?;
    drop(discovery);
    assert_eq!(found["interface_addresses"], json!(["127.0.0.1"]));
    assert!(found["candidates"].as_array().unwrap().iter().any(|row| {
        row["device_service_addresses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|address| address == &fixture.address)
    }));
    enroll(guard, &fixture.address).await
}

async fn enroll(guard: &Guard, address: &str) -> Result<Value> {
    guard
        .post(
            &format!("{PREFIX}/devices"),
            json!({"device_service_address": address, "credential_ref": "camera"}),
        )
        .await
}

struct Live<'a> {
    guard: &'a Guard,
    device: Value,
}

impl Live<'_> {
    fn selection(&self, subscription: &str, channel: usize, profile: usize) -> Value {
        let channel = &self.device["channels"][channel];
        let profile = &channel["profiles"][profile];
        json!({"subscription_id": subscription, "device_id": self.device["device_id"],
            "catalog_revision": self.device["revision"], "channel_id": field(channel, "channel_id"),
            "profile_id": field(profile, "profile_id")})
    }

    async fn start(&self, subscription: &str, channel: usize, profile: usize) -> Result<Value> {
        self.guard
            .post(
                &format!("{PREFIX}/live"),
                self.selection(subscription, channel, profile),
            )
            .await
    }

    async fn renew(&self, subscription: &str, output: bool) -> Result<Value> {
        self.guard
            .post(
                &format!("{PREFIX}/live/{subscription}/renew"),
                json!({"open_output": output}),
            )
            .await
    }

    async fn stop(&self, subscription: &str) -> Result<Value> {
        self.guard
            .post(&format!("{PREFIX}/live/{subscription}/stop"), json!({}))
            .await
    }

    async fn ready(
        &self,
        subscription: &str,
        accepts: impl Fn(&Value) -> bool,
        retry: bool,
    ) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            match self.renew(subscription, false).await {
                Ok(value) if value["state"] == "ready" && accepts(&value) => return Ok(value),
                Err(error) if !retry => return Err(error),
                _ => {}
            }
            ensure!(
                Instant::now() < deadline,
                "Stream video readiness timed out"
            );
            sleep(Duration::from_millis(200)).await;
        }
    }

    async fn lease_state(&self, stream: &str) -> Result<String> {
        let leases = self.guard.get("/api/v2/leases").await?;
        let lease = leases
            .as_array()
            .unwrap()
            .iter()
            .find(|lease| lease["resource_id"] == stream)
            .context("missing Guard lease")?;
        Ok(field(lease, "state").to_owned())
    }
}

async fn live(deployment: &Deployment<'_>, codec: Codec) -> Result<()> {
    let host = deployment.network.camera;
    let primary = Camera::start(host, codec, &deployment.device_password).await?;
    let mut profiles = vec![Profile {
        id: 1,
        source: 1,
        codec: codec.label(),
        uri: primary.uri().to_owned(),
    }];
    let extras = if codec == Codec::H265 {
        let second = Camera::start(host, Codec::H264, &deployment.device_password).await?;
        let alternate = Camera::start(host, Codec::H264, &deployment.device_password).await?;
        profiles.extend([
            Profile {
                id: 2,
                source: 2,
                codec: "H264",
                uri: second.uri().to_owned(),
            },
            Profile {
                id: 3,
                source: 1,
                codec: "H264",
                uri: alternate.uri().to_owned(),
            },
        ]);
        Some((second, alternate))
    } else {
        None
    };
    let fixture = Soap::start(
        host,
        &deployment.device_password,
        codec == Codec::H265,
        profiles,
    )
    .await?;
    let mut guard = deployment.start_guard()?;
    let mut session = deployment.start_session()?;
    let mut stream = deployment.start_stream()?;
    let client = Guard::connect(
        deployment,
        true,
        vec![&mut guard, &mut session, &mut stream],
    )
    .await?;
    let device = discover_enroll(&client, &fixture).await?;
    assert_eq!(
        device["media_version"],
        if codec == Codec::H264 {
            "media1"
        } else {
            "media2"
        }
    );
    let live = Live {
        guard: &client,
        device,
    };
    verify_playback(
        deployment,
        codec,
        &live,
        &fixture,
        &primary,
        extras.as_ref(),
    )
    .await?;
    verify_artifacts(deployment, &primary)?;
    if codec == Codec::H264 && enabled("GMV_ONVIF_RECOVERY") {
        (session, stream) = recovery(deployment, &live, &primary, session, stream).await?;
        verify_artifacts(deployment, &primary)?;
    }
    if codec == Codec::H264 && enabled("GMV_ONVIF_EXPIRY") {
        session = expired_hold(deployment, &live, &primary, session).await?;
        independent_devices(deployment, &live, primary.uri()).await?;
    }
    stream.stop().await?;
    session.stop().await?;
    guard.stop().await?;
    Ok(())
}

async fn verify_playback(
    deployment: &Deployment<'_>,
    codec: Codec,
    live: &Live<'_>,
    fixture: &Soap,
    primary: &Camera,
    extras: Option<&(Camera, Camera)>,
) -> Result<()> {
    let (first, second) = (id(), id());
    let (one, two) = tokio::try_join!(live.start(&first, 0, 0), live.start(&second, 0, 0))?;
    assert_eq!(one["stream_id"], two["stream_id"]);
    assert_eq!(
        live.start(&first, 0, 0).await?["stream_id"],
        one["stream_id"]
    );
    let main = field(&one, "stream_id");
    live.ready(&first, |_| true, false)
        .await
        .with_context(|| format!("RTSP camera events: {:?}", primary.events()))?;
    assert_eq!(live.renew(&second, false).await?["state"], "ready");

    if codec == Codec::H264 || enabled("GMV_RTC_HEVC") {
        signed_routes(live, main, codec, deployment).await?;
        assert_eq!(primary.count("connected"), 1);
        assert_eq!(primary.count("TEARDOWN"), 0);
    }
    if let Some((camera, _)) = extras {
        let side = id();
        assert_ne!(live.start(&side, 1, 0).await?["stream_id"], main);
        let side_ready = live.ready(&side, |_| true, false).await?;
        assert!(field(&side_ready, "codec").eq_ignore_ascii_case("h264"));
        assert_eq!(camera.count("PLAY"), 1);
        assert_eq!(primary.count("PLAY"), 1);
        assert_eq!(live.stop(&side).await?["device_teardown"], "confirmed");
        assert_eq!(camera.count("TEARDOWN"), 1);
        assert_eq!(primary.count("TEARDOWN"), 0);
    }

    let output = live.renew(&second, true).await?["output"].clone();
    assert!(field(&output, "mime_codec").starts_with("video/mp4;"));
    assert!(field(&output, "mime_codec").contains(codec.mime()));
    let endpoint = field(&output, "endpoint");
    assert!(endpoint.starts_with(&deployment.stream_origin));
    decode_sample(
        live.guard,
        endpoint,
        &deployment.origin,
        Some(&format!("onvif-{}", codec.label())),
    )
    .await?;
    if enabled("GMV_ONVIF_BROWSER") {
        browser(deployment, codec, field(&output, "mime_codec")).await?;
    }
    verify_output_binding(live, &second, &first, &output).await?;
    revoke_first(live, &first).await?;
    assert_eq!(primary.count("connected"), 1);
    assert_eq!(primary.count("TEARDOWN"), 0);
    assert_eq!(live.renew(&second, false).await?["state"], "ready");
    let alternate = if extras.is_some() {
        let subscription = id();
        assert_ne!(live.start(&subscription, 0, 1).await?["stream_id"], main);
        live.ready(&subscription, |_| true, false).await?;
        Some(subscription)
    } else {
        None
    };
    assert_eq!(live.stop(&second).await?["device_teardown"], "confirmed");
    assert_eq!(live.stop(&second).await?["device_teardown"], "confirmed");
    assert_eq!(primary.count("TEARDOWN"), 1);
    assert_eq!(primary.count("disconnected"), 1);
    assert!(primary.used_stale());
    for method in [
        "DESCRIBE",
        "SETUP",
        "PLAY",
        "GET_PARAMETER",
        "TEARDOWN",
        "RTCP",
    ] {
        assert!(primary.count(method) > 0, "missing RTSP activity: {method}");
    }
    assert_eq!(live.lease_state(main).await?, "released");
    println!(
        "{codec:?}: real Digest, fMP4 decode, viewer revocation and last-consumer teardown passed"
    );

    if let Some(((camera, alternate_camera), alternate)) = extras.zip(alternate) {
        assert_eq!(live.renew(&alternate, false).await?["state"], "ready");
        assert_eq!(alternate_camera.count("PLAY"), 1);
        assert_eq!(alternate_camera.count("TEARDOWN"), 0);
        assert_eq!(live.stop(&alternate).await?["device_teardown"], "confirmed");
        verify_profile_changes(live, fixture).await?;
        assert_eq!(primary.count("PLAY"), 1);
        assert_eq!(camera.count("PLAY"), 1);
        println!(
            "Media2: two-channel pull, profile switch, old stop fencing, reorder and removal passed"
        );
    }

    Ok(())
}

async fn verify_profile_changes(live: &Live<'_>, fixture: &Soap) -> Result<()> {
    let refresh = format!(
        "{PREFIX}/devices/{}/refresh",
        field(&live.device, "device_id")
    );
    fixture.reverse_profiles();
    let reordered = live
        .guard
        .post(
            &refresh,
            json!({"expected_revision": live.device["revision"]}),
        )
        .await?;
    assert_eq!(reordered["channels"], live.device["channels"]);
    assert_eq!(reordered["revision"], live.device["revision"]);
    let path = format!("{PREFIX}/live");
    let mut wrong_channel = live.selection(&id(), 0, 0);
    wrong_channel["channel_id"] = reordered["channels"][1]["channel_id"].clone();
    assert_eq!(
        live.guard.post_status(&path, wrong_channel).await?,
        StatusCode::NOT_FOUND
    );
    fixture.set_encoding(2, "H265");
    assert_eq!(
        live.guard
            .post_status(&path, live.selection(&id(), 1, 0))
            .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    fixture.remove_profile(2);
    let changed = live
        .guard
        .post(
            &refresh,
            json!({"expected_revision": reordered["revision"]}),
        )
        .await?;
    assert_eq!(changed["channels"].as_array().unwrap().len(), 1);
    assert_eq!(changed["channels"][0]["channel_id"], "sensor-1");
    assert_eq!(
        live.guard
            .post_status(&path, live.selection(&id(), 0, 0))
            .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut selection = live.selection(&id(), 1, 0);
    selection["catalog_revision"] = changed["revision"].clone();
    assert_eq!(
        live.guard
            .post_status(&format!("{PREFIX}/live"), selection)
            .await?,
        StatusCode::NOT_FOUND
    );
    fixture.move_profiles(2);
    let revision = &changed["revision"];
    let batch = ["profile-1", "profile-3"].map(|profile_id| json!({
        "profile_id": profile_id, "previous_channel_id": "sensor-1", "new_channel_id": "sensor-2"
    }));
    for confirmation in [&[][..], &batch[..1]] {
        assert_eq!(
            live.guard
                .post_status(
                    &refresh,
                    json!({
                        "expected_revision": revision, "confirm_rebinds": confirmation
                    })
                )
                .await?,
            StatusCode::CONFLICT
        );
    }
    let committed = live
        .guard
        .post(
            &refresh,
            json!({
                "expected_revision": revision, "confirm_rebinds": batch
            }),
        )
        .await?;
    assert_eq!(
        committed["revision"].as_i64().unwrap(),
        revision.as_i64().unwrap() + 1
    );
    assert_eq!(committed["channels"][0]["channel_id"], "sensor-2");
    assert_eq!(
        committed["channels"][0]["profiles"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    println!(
        "Media2 batch rebind rejected partial confirmation and committed both mappings together"
    );
    Ok(())
}

async fn verify_output_binding(
    live: &Live<'_>,
    held: &str,
    other: &str,
    output: &Value,
) -> Result<()> {
    let stream_id = field(output, "stream_id");
    let output_id = field(output, "output_id");
    assert_eq!(
        live.renew(held, true).await?["output"]["output_id"],
        output_id
    );
    for path in [
        format!("{PREFIX}/live/{other}/outputs/{output_id}/close"),
        format!("{PREFIX}/live/{held}/outputs/out-fmp4-{held}/close"),
    ] {
        assert_eq!(
            live.guard.post_status(&path, json!({})).await?,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        live.guard
            .post_status(
                &format!("/api/v2/streams/{stream_id}/outputs/{output_id}/close"),
                json!({})
            )
            .await?,
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

async fn reopen_output(live: &Live<'_>, held: &str, output_id: &str) -> Result<Value> {
    assert_eq!(
        live.guard
            .post(
                &format!("{PREFIX}/live/{held}/outputs/{output_id}/close"),
                json!({}),
            )
            .await?["closed"],
        true
    );
    let reopened = live.renew(held, true).await?;
    assert_ne!(reopened["output"]["output_id"], output_id);
    assert_eq!(
        live.guard
            .post_status(
                &format!("{PREFIX}/live/{held}/outputs/{output_id}/close"),
                json!({})
            )
            .await?,
        StatusCode::FORBIDDEN
    );
    Ok(reopened)
}

async fn revoke_first(live: &Live<'_>, first: &str) -> Result<()> {
    let original = live.renew(first, true).await?;
    let reopened = reopen_output(live, first, field(&original["output"], "output_id")).await?;
    assert!(
        live.guard
            .media(field(&original["output"], "endpoint"))
            .await?
            .status()
            .is_client_error()
    );
    let endpoint = field(&reopened["output"], "endpoint");
    let mut media = live.guard.media(endpoint).await?;
    let mut init = Vec::new();
    while init.len() < 1024 {
        init.extend(
            media
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("media read failed"))?
                .context("media EOF")?,
        );
    }
    assert!(init.windows(4).any(|window| window == b"ftyp"));
    assert!(live.stop(first).await?["device_teardown"].is_null());
    assert!(
        timeout(Duration::from_secs(6), async {
            while media
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("media read failed"))?
                .is_some()
            {}
            Ok::<(), anyhow::Error>(())
        })
        .await?
        .is_ok()
    );
    assert_eq!(
        live.guard.media(endpoint).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

async fn decode_media(guard: &Guard, endpoint: &str, origin: &str) -> Result<()> {
    decode_sample(guard, endpoint, origin, None).await
}

async fn decode_sample(
    guard: &Guard,
    endpoint: &str,
    origin: &str,
    sample: Option<&str>,
) -> Result<()> {
    let mut response = guard.media(endpoint).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        origin
    );
    let capture = sample.zip(env::var_os("GMV_RTC_LAB_SAMPLES"));
    let mut data = Vec::new();
    let minimum = if capture.is_some() { 96 } else { 48 };
    while data.len() < minimum * 1024 {
        data.extend(
            response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("media read failed"))?
                .context("media EOF")?,
        );
    }
    assert!(data.windows(4).any(|window| window == b"ftyp"));
    assert!(data.windows(4).any(|window| window == b"moof"));
    let mut decoder = rtsp::ffmpeg()
        .args([
            "-v",
            "quiet",
            "-f",
            "mp4",
            "-i",
            "pipe:0",
            "-frames:v",
            "5",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = decoder.stdin.take().context("decoder stdin")?;
    let writer = async {
        stdin.write_all(&data).await?;
        drop(stdin);
        Ok::<(), std::io::Error>(())
    };
    let (written, output) = timeout(Duration::from_secs(8), async {
        tokio::join!(writer, decoder.wait_with_output())
    })
    .await?;
    written?;
    let output = output?;
    assert!(output.status.success());
    assert!(
        output.stdout.len() >= 5 * 192 * 128 * 3 / 2,
        "fewer than five decoded frames"
    );
    if let Some((name, directory)) = capture {
        let path = std::path::PathBuf::from(directory).join(format!("{name}.mp4"));
        let mut file = tokio::fs::File::create_new(path).await?;
        file.write_all(&data).await?;
        file.flush().await?;
    }
    Ok(())
}

async fn browser(deployment: &Deployment<'_>, codec: Codec, mime: &str) -> Result<()> {
    let status = timeout(
        Duration::from_secs(45),
        Command::new("pnpm")
            .args([
                "test:e2e:live",
                "onvif-preview.spec.ts",
                "--workers=1",
                "--reporter=line",
                "--output",
            ])
            .arg(deployment.directory.path().join("playwright"))
            .current_dir(root().join("guard/ui"))
            .envs([
                ("GMV_ONVIF_WEB", deployment.origin.as_str()),
                ("GMV_ONVIF_USER", ADMIN),
                ("GMV_ONVIF_TEST_PASS", deployment.admin_password.as_str()),
                ("GMV_ONVIF_TEST_CODEC", codec.label()),
                ("GMV_ONVIF_TEST_MIME", mime),
            ])
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    ensure!(status.success(), "Chromium ONVIF preview failed");
    Ok(())
}

async fn signed_routes(
    live: &Live<'_>,
    stream: &str,
    codec: Codec,
    deployment: &Deployment<'_>,
) -> Result<()> {
    let integration = live
        .guard
        .post(
            "/api/v2/integrations/business",
            json!({
                "request_id": id(), "name": "ONVIF test", "transport": "http",
                "inbound_enabled": true, "outbound_enabled": false, "enabled": true,
                "scopes": ["streams:preview", "streams:read", "streams:write"]
            }),
        )
        .await?;
    let credential = live
        .guard
        .post(
            &format!(
                "/api/v2/integrations/{}/credentials",
                field(&integration, "integration_id")
            ),
            json!({"purpose": "http_inbound_verify"}),
        )
        .await?;
    let key = field(&credential["credential"], "access_key");
    let secret = field(&credential, "secret");
    let path = PREFIX.replacen("/api/v2", "/openapi/v1", 1) + "/live";
    let subscription = id();
    let selection = live.selection(&subscription, 0, 0);
    let operation = id();
    let signed = |path: String, body, operation: String| {
        signed_request(live.guard, key, secret, path, body, operation)
    };
    let held = signed(path.clone(), Some(selection.clone()), operation.clone()).await?;
    assert_eq!(held["stream_id"], stream);
    assert!(held["output"].is_null());
    assert_eq!(
        signed(path.clone(), Some(selection.clone()), operation.clone()).await?,
        held
    );
    if enabled("GMV_ONVIF_RTC") {
        rtc::verify(
            rtc::Binding::Signed(live.guard, key, secret, deployment.bus_cut.as_ref()),
            stream,
            &subscription,
            codec.label(),
        )
        .await?;
    }
    let subscription_path = format!("{path}/{subscription}");
    let outputs = format!("{subscription_path}/outputs");
    assert_eq!(
        signed(outputs.clone(), None, String::new()).await?,
        json!([])
    );
    let opened = signed(
        format!("{subscription_path}/renew"),
        Some(json!({"open_output": true})),
        id(),
    )
    .await?;
    let listed = signed(outputs.clone(), None, String::new()).await?;
    let replayed = signed(path, Some(selection), operation).await?;
    assert_eq!(replayed["expires_at_ms"], opened["expires_at_ms"]);
    assert_eq!(replayed["subscription_id"], subscription);
    assert_eq!(opened["output"]["output_type"], "fmp4");
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["output_id"], opened["output"]["output_id"]);
    assert_eq!(listed[0]["endpoint"], "");
    assert_eq!(
        signed(
            format!("{outputs}/{}/close", field(&listed[0], "output_id")),
            Some(json!({})),
            id()
        )
        .await?["closed"],
        true
    );
    assert_eq!(signed(outputs, None, String::new()).await?, json!([]));
    assert_eq!(
        signed(format!("{subscription_path}/stop"), Some(json!({})), id()).await?["state"],
        "stopped"
    );
    println!("Signed HTTP: input-only hold, replay, output create/list/close and release passed");
    Ok(())
}

async fn signed_request(
    guard: &Guard,
    key: &str,
    secret: &str,
    path: String,
    payload: Option<Value>,
    operation: String,
) -> Result<Value> {
    let method = if payload.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let body = payload
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()?
        .unwrap_or_default();
    let stamp = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).to_string();
    let nonce = id();
    let digest = format!("{:x}", Sha256::digest(&body));
    let (route, query) = path.split_once('?').unwrap_or((&path, ""));
    let canonical = [
        "GMV-HMAC-SHA256-V1",
        key,
        &stamp,
        &nonce,
        method.as_str(),
        route,
        query,
        &operation,
        &digest,
    ]
    .join("\n");
    let mut signature = Hmac::<Sha256>::new_from_slice(secret.as_bytes())?;
    signature.update(canonical.as_bytes());
    let mut request = guard
        .unsigned(method, &path)
        .header("x-gmv-access-key", key)
        .header("x-gmv-timestamp", stamp)
        .header("x-gmv-nonce", nonce)
        .header("x-gmv-content-sha256", digest)
        .header(
            "x-gmv-signature",
            format!("{:x}", signature.finalize().into_bytes()),
        );
    if payload.is_some() {
        request = request
            .header("x-gmv-request-id", operation)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
    }
    json_response(request.send().await?).await
}

async fn recovery(
    deployment: &Deployment<'_>,
    live: &Live<'_>,
    camera: &Camera,
    mut session: Daemon,
    mut stream: Daemon,
) -> Result<(Daemon, Daemon)> {
    let subscription = id();
    let old = live.start(&subscription, 0, 0).await?;
    let old_id = field(&old, "stream_id");
    live.ready(&subscription, |_| true, false).await?;
    let connection = verify_authority(deployment, old_id).await?;

    let connected = camera.count("connected");
    let plays = camera.count("PLAY");
    camera.interrupt();
    let same = live
        .ready(&subscription, |_| camera.count("PLAY") > plays, false)
        .await?;
    assert_eq!(same["stream_id"], old_id);
    assert_eq!(camera.count("connected"), connected + 1);
    println!("Fault injection: RTSP transport reconnection preserved the subscription");

    session.stop().await?;
    session = deployment.start_session()?;
    let current = live
        .ready(&subscription, |value| value["stream_id"] != old_id, true)
        .await?;
    assert_eq!(camera.count("connected"), connected + 2);
    assert_eq!(camera.count("disconnected"), connected + 1);
    assert_eq!(live.lease_state(old_id).await?, "released");
    camera.lose_teardown(true);
    let stopped = live.stop(&subscription).await?;
    assert_eq!(stopped["device_teardown"], "unconfirmed");
    assert_eq!(
        live.stop(&subscription).await?["device_teardown"],
        "unconfirmed"
    );
    assert_eq!(
        acquire(deployment, "stream", connection).await?,
        Code::PermissionDenied
    );
    assert_eq!(camera.count("disconnected"), camera.count("connected"));
    assert_eq!(
        live.lease_state(field(&current, "stream_id")).await?,
        "released"
    );
    println!(
        "Fault injection: Session restart fenced the old input and missing TEARDOWN remained unconfirmed"
    );

    verify_wrong_password(live, camera, &deployment.device_password).await?;
    camera.lose_teardown(false);
    let subscription = id();
    live.start(&subscription, 0, 0).await?;
    let old = live.ready(&subscription, |_| true, false).await?;
    stream.stop().await?;
    stream = deployment.start_stream()?;
    let current = live
        .ready(
            &subscription,
            |value| value["stream_id"] != old["stream_id"],
            true,
        )
        .await?;
    assert_eq!(camera.count("connected") - camera.count("disconnected"), 1);
    assert_eq!(
        live.stop(&subscription).await?["device_teardown"],
        "confirmed"
    );
    let state = live.lease_state(field(&old, "stream_id")).await?;
    assert!(["released", "failed", "expired"].contains(&state.as_str()));
    assert_eq!(
        live.lease_state(field(&current, "stream_id")).await?,
        "released"
    );
    println!(
        "Fault injection: Stream restart retired the old lease ({state}) and released the new lease"
    );

    Ok((session, stream))
}

async fn verify_wrong_password(live: &Live<'_>, camera: &Camera, password: &str) -> Result<()> {
    camera.set_password(&id());
    let wrong = id();
    let challenges = camera.count("401:DESCRIBE");
    let denied = live.start(&wrong, 0, 0).await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while live
        .guard
        .post_status(&format!("{PREFIX}/live/{wrong}/renew"), json!({}))
        .await?
        != StatusCode::UNPROCESSABLE_ENTITY
    {
        ensure!(
            Instant::now() < deadline,
            "wrong RTSP password did not reach an error"
        );
        sleep(Duration::from_millis(150)).await;
    }
    live.stop(&wrong).await?;
    assert_eq!(camera.count("401:DESCRIBE") - challenges, 2);
    assert_eq!(camera.count("disconnected"), camera.count("connected"));
    assert_eq!(
        live.lease_state(field(&denied, "stream_id")).await?,
        "released"
    );
    println!("Fault injection: wrong RTSP password produced bounded 401 retry and lease release");

    camera.set_password(password);
    Ok(())
}

async fn verify_authority(deployment: &Deployment<'_>, old_id: &str) -> Result<PullConnection> {
    let url = format!(
        "sqlite://{}",
        deployment.directory.path().join("onvif.db").display()
    );
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let binding: Vec<u8> = sqlx::query_scalar("SELECT binding FROM onvif_input WHERE id = ?")
        .bind(old_id)
        .fetch_one(&db)
        .await?;
    db.close().await;
    let mut connection = PullConnection {
        binding: Some(PullBinding::decode(binding.as_slice())?),
        connection_generation: 1,
    };
    assert_eq!(
        acquire(deployment, "stream", connection.clone()).await?,
        Code::Ok
    );
    assert_eq!(
        acquire(deployment, "guard", connection.clone()).await?,
        Code::PermissionDenied
    );
    let mut wrong = connection.clone();
    "wrong-stream-instance".clone_into(&mut wrong.binding.as_mut().unwrap().stream_instance_id);
    assert_eq!(
        acquire(deployment, "stream", wrong).await?,
        Code::PermissionDenied
    );
    connection.connection_generation = 3;
    assert_eq!(
        acquire(deployment, "stream", connection.clone()).await?,
        Code::PermissionDenied
    );
    connection.connection_generation = 1;
    println!("Fault injection: wrong certificate, instance and connection generation rejected");

    Ok(connection)
}

async fn acquire(
    deployment: &Deployment<'_>,
    certificate: &str,
    connection: PullConnection,
) -> Result<Code> {
    let mut authority = PullAuthorityClient::new(session_channel(deployment, certificate).await?);
    Ok(authority
        .acquire_target(connection)
        .await
        .map_or_else(|error| error.code(), |_| Code::Ok))
}

async fn session_channel(
    deployment: &Deployment<'_>,
    certificate: &str,
) -> Result<tonic::transport::Channel> {
    let directory = deployment.directory.path();
    let mut config = RpcChannelConfig::new(&deployment.session_endpoint);
    config.tls = Some(
        base_rpc::load_client_tls_from_files(&TlsFileConfig {
            ca_certificate_path: Some(directory.join("ca.pem")),
            client_certificate_path: Some(directory.join(format!("{certificate}.pem"))),
            client_private_key_path: Some(directory.join(format!("{certificate}.key"))),
            ..TlsFileConfig::default()
        })
        .map_err(|_| anyhow::anyhow!("load test client TLS"))?,
    );
    base_rpc::connect_channel(&config)
        .await
        .map_err(|_| anyhow::anyhow!("connect test Session"))
}

async fn expired_hold(
    deployment: &Deployment<'_>,
    live: &Live<'_>,
    camera: &Camera,
    session: Daemon,
) -> Result<Daemon> {
    use gmv_protocol::stream::v1::{
        GetPlaybackEndpointsRequest, stream_control_client::StreamControlClient,
    };
    let mut stream = StreamControlClient::connect(deployment.stream_rpc.clone()).await?;
    let (expired, held) = (id(), id());
    live.start(&expired, 0, 0).await?;
    live.ready(&expired, |_| true, false).await?;
    let owner = live.renew(&expired, true).await?;
    let db = open_live_db(deployment).await?;
    inject_lost_release_confirmation(&db, &expired).await?;
    let old_deadline = owner["expires_at_ms"].as_i64().unwrap();
    let endpoint = field(&owner["output"], "endpoint");
    let stream_id = field(&owner, "stream_id");

    sleep(Duration::from_secs(10)).await;
    let other = live.start(&held, 0, 0).await?;
    assert_eq!(other["stream_id"], stream_id);
    assert!(other["expires_at_ms"].as_i64().unwrap() - old_deadline >= 9_000);
    assert_eq!(
        live.start(&expired, 0, 0).await?["expires_at_ms"],
        old_deadline
    );
    verify_subscription_deadlines(deployment, live, &expired, &held, old_deadline).await?;
    let connected = camera.count("connected");

    let other = live.renew(&held, true).await?;
    let query = GetPlaybackEndpointsRequest {
        stream_id: stream_id.to_owned(),
    };
    assert_eq!(
        stream
            .get_playback_endpoints(query.clone())
            .await?
            .into_inner()
            .outputs
            .len(),
        2
    );
    wait_for_expired_output(
        live,
        &held,
        field(&other["output"], "endpoint"),
        &mut stream,
        &query,
    )
    .await?;
    assert_eq!(
        live.guard
            .post_status(&format!("{PREFIX}/live/{expired}/renew"), json!({}))
            .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert!(live.guard.media(endpoint).await?.status().is_client_error());
    let reopened = reopen_output(live, &held, field(&other["output"], "output_id")).await?;
    let next = id();
    live.start(&next, 0, 0).await?;
    live.renew(&next, true).await?;
    assert_eq!(
        stream
            .get_playback_endpoints(query.clone())
            .await?
            .into_inner()
            .outputs
            .len(),
        2
    );
    sqlx::query("UPDATE onvif_hold SET expires = CAST(unixepoch('subsec') * 1000 AS INTEGER) + 1500 WHERE id = ?")
        .bind(&next).execute(&db).await?;
    wait_for_expired_output(
        live,
        &held,
        field(&reopened["output"], "endpoint"),
        &mut stream,
        &query,
    )
    .await?;
    assert_eq!(camera.count("connected"), connected);
    assert_eq!(camera.count("connected") - camera.count("disconnected"), 1);
    recover_release(
        deployment,
        live,
        camera,
        session,
        &db,
        (&expired, &held, stream_id),
    )
    .await
}

async fn inject_lost_release_confirmation(db: &sqlx::SqlitePool, subscription: &str) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE test_lost_confirmation (id TEXT PRIMARY KEY);
         CREATE TRIGGER lose_release_confirmation BEFORE UPDATE OF released ON onvif_hold
         WHEN NEW.released = 1 AND NEW.id IN (SELECT id FROM test_lost_confirmation)
         BEGIN SELECT RAISE(ABORT, 'injected confirmation loss'); END;",
    )
    .execute(db)
    .await?;
    sqlx::query("INSERT INTO test_lost_confirmation (id) VALUES (?)")
        .bind(subscription)
        .execute(db)
        .await?;
    Ok(())
}

async fn verify_subscription_deadlines(
    deployment: &Deployment<'_>,
    live: &Live<'_>,
    expired: &str,
    held: &str,
    old_deadline: i64,
) -> Result<()> {
    let nodes = live.guard.get("/api/v2/nodes").await?;
    let instance = nodes
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["node_id"] == "camera-lab")
        .context("missing ONVIF Session")?;
    let mut query_a = tonic::Request::new(gmv_protocol::session::onvif::v1::SubscriptionRequest {
        subscription_id: expired.to_owned(),
        consumer_id: ADMIN.to_owned(),
    });
    query_a.metadata_mut().insert(
        "x-gmv-onvif-instance",
        field(instance, "instance_id").parse()?,
    );
    let mut session_client =
        gmv_protocol::session::onvif::v1::onvif_live_client::OnvifLiveClient::new(
            session_channel(deployment, "guard").await?,
        );
    assert_eq!(
        session_client
            .query_live(query_a)
            .await?
            .into_inner()
            .expires_at_epoch_ms,
        old_deadline
    );
    let (renewed_a, renewed_b) =
        tokio::try_join!(live.renew(expired, false), live.renew(held, false))?;
    assert_eq!(
        live.start(expired, 0, 0).await?["expires_at_ms"],
        renewed_a["expires_at_ms"]
    );
    assert_eq!(
        live.start(held, 0, 0).await?["expires_at_ms"],
        renewed_b["expires_at_ms"]
    );
    Ok(())
}

type StreamClient =
    gmv_protocol::stream::v1::stream_control_client::StreamControlClient<tonic::transport::Channel>;

async fn wait_for_expired_output(
    live: &Live<'_>,
    held: &str,
    endpoint: &str,
    stream: &mut StreamClient,
    query: &gmv_protocol::stream::v1::GetPlaybackEndpointsRequest,
) -> Result<()> {
    let mut media = live
        .guard
        .media_for(endpoint, Duration::from_secs(65))
        .await?;
    assert_eq!(media.status(), StatusCode::OK);
    let read = async {
        while media
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("remaining subscription media read failed"))?
            .is_some()
        {}
        bail!("remaining subscription lost media during expiry")
    };
    let poll = async {
        let deadline = Instant::now() + Duration::from_secs(55);
        loop {
            let outputs = stream
                .get_playback_endpoints(query.clone())
                .await?
                .into_inner()
                .outputs;
            if outputs.len() == 1 {
                assert_eq!(outputs[0].subscription_id, held);
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Stream listed {} outputs after expiry",
                outputs.len()
            );
            let current = live.renew(held, false).await?;
            assert_eq!(current["stream_id"], query.stream_id);
            assert_eq!(current["state"], "ready");
            sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    };
    tokio::select! {
        result = poll => result,
        result = read => result,
    }
}

async fn recover_release(
    deployment: &Deployment<'_>,
    live: &Live<'_>,
    camera: &Camera,
    session: Daemon,
    db: &sqlx::SqlitePool,
    subscriptions: (&str, &str, &str),
) -> Result<Daemon> {
    use gmv_protocol::stream::v1::GetPlaybackEndpointsRequest;
    let (expired, held, stream_id) = subscriptions;
    let mut stream = StreamClient::connect(deployment.stream_rpc.clone()).await?;
    let reconciled = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM onvif_hold WHERE id = ? AND released = 1)",
        )
        .bind(expired)
        .fetch_one(db)
        .await
    };
    assert!(!reconciled().await?);
    session.stop().await?;
    sqlx::query("DROP TRIGGER lose_release_confirmation")
        .execute(db)
        .await?;
    let session = deployment.start_session()?;
    let recovered = live
        .ready(held, |reply| reply["stream_id"] != stream_id, true)
        .await?;
    timeout(Duration::from_secs(10), async {
        while !reconciled().await? {
            sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let retired = stream
        .get_playback_endpoints(GetPlaybackEndpointsRequest {
            stream_id: stream_id.to_owned(),
        })
        .await?
        .into_inner();
    assert_eq!(retired.outputs.len(), 0);
    assert_eq!(live.stop(held).await?["device_teardown"], "confirmed");
    assert_eq!(camera.count("connected"), camera.count("disconnected"));
    assert_eq!(live.lease_state(stream_id).await?, "released");
    assert_eq!(
        live.lease_state(field(&recovered, "stream_id")).await?,
        "released"
    );
    println!(
        "Staggered expiry reclaimed the old output; Session reconciled lost release confirmation after restart"
    );
    Ok(session)
}

async fn independent_devices(
    deployment: &Deployment<'_>,
    live: &Live<'_>,
    uri: &str,
) -> Result<()> {
    let make_soap = || {
        Soap::start(
            deployment.network.camera,
            &deployment.device_password,
            false,
            vec![Profile {
                id: 1,
                source: 1,
                codec: "H264",
                uri: uri.to_owned(),
            }],
        )
    };
    let (soap_a, soap_b, soap_d) = tokio::try_join!(make_soap(), make_soap(), make_soap())?;
    let (a, b, d) = tokio::try_join!(
        enroll(live.guard, &soap_a.address),
        enroll(live.guard, &soap_b.address),
        enroll(live.guard, &soap_d.address),
    )?;
    let [a, b, d] = [a, b, d].map(|device| Live {
        guard: live.guard,
        device,
    });
    let (hold_a, hold_b, hold_c, hold_d, expiring_d, remaining_d) =
        (id(), id(), id(), id(), id(), id());
    let d_input = d.start(&hold_d, 0, 0).await?;
    d.ready(&hold_d, |_| true, false).await?;
    assert_eq!(
        d.start(&expiring_d, 0, 0).await?["stream_id"],
        d_input["stream_id"]
    );
    assert_eq!(
        d.start(&remaining_d, 0, 0).await?["stream_id"],
        d_input["stream_id"]
    );
    live.start(&hold_c, 0, 0).await?;
    live.ready(&hold_c, |_| true, false).await?;

    let db = open_live_db(deployment).await?;
    soap_a.block_stream_uri();
    let start_a = a.start(&hold_a, 0, 0);
    tokio::pin!(start_a);
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            () = soap_a.stream_uri_entered() => Ok(()),
            result = &mut start_a => bail!("blocked SOAP returned before release: {result:?}"),
        }
    })
    .await??;
    let other_devices = async {
        sqlx::query("UPDATE onvif_hold SET expires = CAST(unixepoch('subsec') * 1000 AS INTEGER) + 100 WHERE id = ?")
            .bind(&expiring_d).execute(&db).await?;
        let (started, renewed, stopped) = tokio::try_join!(
            b.start(&hold_b, 0, 0),
            live.renew(&hold_c, false),
            d.stop(&hold_d),
        )?;
        assert_eq!(renewed["state"], "ready");
        assert_eq!(stopped["state"], "stopped");
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM onvif_hold WHERE id = ? AND released = 1)",
        )
        .bind(&expiring_d)
        .fetch_one(&db)
        .await?
        {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(started)
    };
    timeout(Duration::from_secs(8), async {
        tokio::select! {
            result = other_devices => result,
            result = &mut start_a => bail!("blocked SOAP returned before other devices finished: {result:?}"),
        }
    }).await??;
    soap_a.resume_stream_uri();
    start_a.await?;
    a.ready(&hold_a, |_| true, false).await?;
    b.ready(&hold_b, |_| true, false).await?;
    for (device, hold) in [
        (&a, &hold_a),
        (&b, &hold_b),
        (live, &hold_c),
        (&d, &remaining_d),
    ] {
        assert_eq!(device.stop(hold).await?["state"], "stopped");
    }
    assert_eq!(
        d.lease_state(field(&d_input, "stream_id")).await?,
        "released"
    );
    println!(
        "Blocked GetStreamUri on device A did not block B start, C renew or D stop and expiry"
    );
    Ok(())
}

async fn open_live_db(deployment: &Deployment<'_>) -> Result<sqlx::SqlitePool> {
    Ok(SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            deployment.directory.path().join("onvif.db").display()
        ))
        .await?)
}

fn verify_artifacts(deployment: &Deployment<'_>, camera: &Camera) -> Result<()> {
    let sensitive = [
        deployment.device_password.as_bytes().to_vec(),
        camera.uri().as_bytes().to_vec(),
        b"Digest username=\"fixture\"".to_vec(),
        Algorithm::Sha256
            .ha1(&deployment.device_password)
            .into_bytes(),
        Algorithm::Md5.ha1(&deployment.device_password).into_bytes(),
    ];
    for item in fs::read_dir(deployment.directory.path())? {
        let path = item?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                [".log", ".yml", ".db", "-wal"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            })
        {
            let contents = fs::read(&path)?;
            ensure!(
                sensitive.iter().all(|secret| !contents
                    .windows(secret.len())
                    .any(|window| window == secret)),
                "sensitive test device data persisted in {:?}",
                path.file_name()
            );
        }
    }
    Ok(())
}
