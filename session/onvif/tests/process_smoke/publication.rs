use super::*;

async fn configure(d: &mut Deployment<'_>, transport: &str) -> Result<String> {
    ensure!(enabled("GMV_ONVIF_RTC"), "set GMV_ONVIF_RTC=1");
    let mut guard = d.start_guard()?;
    let mut session = d.start_session()?;
    let api = Guard::connect(d, false, vec![&mut guard, &mut session]).await?;
    let scopes = if transport == "http" {
        vec!["streams:preview", "streams:write"]
    } else {
        vec!["streams:publish"]
    };
    let integration = api.post("/api/v2/integrations/business",json!({
        "request_id":id(),"name":"publication test","transport":transport,"inbound_enabled":true,
        "outbound_enabled":false,"enabled":true,"scopes":scopes
    })).await?;
    let owner = field(&integration, "integration_id").to_owned();
    session.stop().await?;
    guard.stop().await?;
    d.guard["guard"]["http"]["rtc"]["publish_targets"] = json!({
        "lab":{"receiver":"stream-lab","publisher":"edge","source_id":"ch-1","media_profile":"main","integration_id":owner}
    });
    Ok(owner)
}

async fn binding(api: &Guard) -> Result<Value> {
    let nodes = api.get("/api/v2/nodes").await?;
    let receiver = nodes
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == "stream-lab")
        .context("missing Stream")?;
    let now = i64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)?;
    Ok(
        json!({"publish_id":id(),"target_id":"lab","receiver_instance_id":receiver["instance_id"],
        "publisher_instance_id":id(),"source_generation":7,"expires_at_ms":now+25000}),
    )
}

#[tokio::test]
#[ignore = "requires GMV_ONVIF_RTC=1 and built Guard, Session and Stream"]
async fn signed_publication() -> Result<()> {
    let network = Network::new().await?;
    let mut d = Deployment::new(&network, true)?;
    let owner = configure(&mut d, "http").await?;
    let mut guard = d.start_guard()?;
    let mut session = d.start_session()?;
    let mut stream = d.start_stream()?;
    let api = Guard::connect(&d, true, vec![&mut guard, &mut session, &mut stream]).await?;
    let credential = api
        .post(
            &format!("/api/v2/integrations/{owner}/credentials"),
            json!({"purpose":"http_inbound_verify"}),
        )
        .await?;
    let key = field(&credential["credential"], "access_key");
    let secret = field(&credential, "secret");
    let post = |action: &str, body, request| {
        let path = format!("/openapi/v1/publications/{action}");
        signed_request(&api, key, secret, path, Some(body), request)
    };
    let b = binding(&api).await?;
    let request = id();
    let denied = post("reserve", b.clone(), id()).await.unwrap_err();
    ensure!(
        denied.to_string().contains("403"),
        "preview must not grant publication"
    );
    api.post("/api/v2/integrations/business",json!({
        "request_id":id(), "name":"publication test", "transport":"http","inbound_enabled":true,
        "outbound_enabled":false, "enabled":true, "expected_config_version":1, "scopes":["streams:publish"]
    })).await?;
    let reserved = post("reserve", b.clone(), request.clone()).await?;
    assert_eq!(reserved["state"], "reserved");
    assert_eq!(reserved["publish_id"], b["publish_id"]);
    assert!(reserved.get("endpoint").is_none());
    let mut drift = b.clone();
    drift["source_generation"] = json!(8);
    assert!(
        post("reserve", drift.clone(), request.clone())
            .await
            .is_err()
    );
    assert!(post("close", drift, id()).await.is_err());
    let mut forged = b.clone();
    forged["target_id"] = json!("unapproved");
    assert!(post("reserve", forged, id()).await.is_err());
    let query = format!(
        "/openapi/v1/publications/query?publish_id={}&receiver_instance_id={}&target_id=lab",
        field(&b, "publish_id"),
        field(&b, "receiver_instance_id")
    );
    let read = || signed_request(&api, key, secret, query.clone(), None, String::new());
    assert_eq!(read().await?["state"], "reserved");
    let close = id();
    for _ in 0..2 {
        assert_eq!(
            post("close", b.clone(), close.clone()).await?["state"],
            "closed"
        );
    }
    assert_eq!(
        post("reserve", b.clone(), request).await?["state"],
        "closed"
    );
    assert_eq!(read().await?["state"], "closed");
    let cancelled = binding(&api).await?;
    assert_eq!(
        post("close", cancelled.clone(), id()).await?["state"],
        "closed"
    );
    assert_eq!(post("reserve", cancelled, id()).await?["state"], "closed");
    let next = binding(&api).await?;
    let active = post("reserve", next.clone(), id()).await?;
    assert_eq!(active["state"], "reserved");
    stream.crash().await?;
    let mut stream = d.start_stream()?;
    let after = Guard::connect(&d, true, vec![&mut guard, &mut session, &mut stream]).await?;
    let current = binding(&after).await?;
    assert_ne!(
        current["receiver_instance_id"],
        next["receiver_instance_id"]
    );
    assert!(post("reserve", next.clone(), id()).await.is_err());
    let mut moved = next;
    moved["receiver_instance_id"] = current["receiver_instance_id"].clone();
    assert!(post("reserve", moved, id()).await.is_err());
    let new_reservation = post("reserve", current.clone(), id()).await?;
    assert_eq!(new_reservation["state"], "reserved");
    let closed = post("close", current, id()).await?;
    assert_eq!(closed["state"], "closed");
    stream.stop().await?;
    session.stop().await?;
    guard.stop().await
}

#[tokio::test]
#[ignore = "requires GMV_ONVIF_RTC=1, built services and local Mosquitto"]
async fn mqtt_publication() -> Result<()> {
    let network = Network::new().await?;
    let mut d = Deployment::new(&network, true)?;
    let owner = configure(&mut d, "mqtt").await?;
    let [port] = support::ports();
    let directory = d.directory.path();
    fs::write(
        directory.join("mosquitto.conf"),
        format!("listener {port} 127.0.0.1\nallow_anonymous true\n"),
    )?;
    let mut broker = mqtt::broker(directory)?;
    let mut guard = d.start_guard()?;
    let mut session = d.start_session()?;
    let mut stream = d.start_stream()?;
    let api = Guard::connect(&d, true, vec![&mut guard, &mut session, &mut stream]).await?;
    let path = "/api/v2/integrations/business/mqtt/runtime";
    api.post(
        path,
        json!({"request_id":id(),"protocol_version":"v5","broker":"127.0.0.1","port":port,
        "client_id":id(),"tls":false,"publish_event_ttl_sec":60,"expected_config_version":0}),
    )
    .await?;
    let (mut client, task) = mqtt::connect_client(port, owner.clone())?;
    mqtt::broker_ready(&api, path, directory, &owner).await?;
    let mut b = binding(&api).await?;
    let target = b.as_object_mut().unwrap().remove("publish_id").unwrap();
    let query = json!({"target_id":"lab","receiver_instance_id":b["receiver_instance_id"]});
    for (action, expected) in [
        ("reserve", "reserved"),
        ("reserve", "reserved"),
        ("query", "reserved"),
        ("close", "closed"),
        ("query", "closed"),
    ] {
        let now =
            i64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)?;
        let cmd = json!({"integration_id":owner,"command_id":id(),"issued_at_ms":now,"expires_at_ms":now+30_000,
            "action":format!("stream.publish.{action}"),"target":target,"payload":if action=="query"{&query}else{&b}});
        let result = client.call(&cmd).await?;
        assert_eq!(result["state"], expected);
        assert_eq!(result["publish_id"], target);
    }
    client.cancel.cancel();
    task.await??;
    stream.stop().await?;
    session.stop().await?;
    guard.stop().await?;
    broker.kill().await?;
    Ok(())
}

#[path = "distribution.rs"]
mod distribution;
