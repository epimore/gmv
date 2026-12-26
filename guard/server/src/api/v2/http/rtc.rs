use super::*;
pub(crate) mod publication;
use base::serde::Deserialize;
use base::serde_json::{Value, json};
use base_rpc::{RpcChannelConfig, TlsFileConfig};
use gmv_protocol::{
    session::onvif::v1::SubscriptionRequest,
    stream::v1::{RtcAction, RtcRequest, RtcSnapshotRequest, rtc_preview_client::RtcPreviewClient},
};
use onvif::{CatalogConnection, live::LiveControl};
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct Config {
    ca: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
    streams: BTreeMap<String, String>,
    turn: Option<TurnConfig>,
    #[serde(default)]
    publish_targets: BTreeMap<String, publication::Target>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct TurnConfig {
    address: std::net::SocketAddr,
    secret_file: PathBuf,
}

#[derive(Clone)]
struct Turn {
    address: std::net::SocketAddr,
    mac: hmac::Hmac<sha1::Sha1>,
}

impl Turn {
    fn credentials(&self, output: &str, generation: u64, expires: i64) -> Value {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use hmac::Mac;
        let username = format!("{}:{output}:{generation}", expires / 1000);
        let mut mac = self.mac.clone();
        mac.update(username.as_bytes());
        let credential = STANDARD.encode(mac.finalize().into_bytes());
        json!({"urls":[format!("turn:{}?transport=udp",self.address),format!("turn:{}?transport=tcp", self.address)],
               "username":username,"credential":credential,"expires_at_ms":expires/1000*1000})
    }
}

#[derive(Clone)]
pub(crate) struct Dispatch {
    streams: BTreeMap<String, RpcChannelConfig>,
    turn: Option<Turn>,
    publish_targets: std::sync::Arc<BTreeMap<String, publication::Target>>,
    mqtt_live: std::sync::Arc<parking_lot::Mutex<BTreeMap<(String, String), MqttLive>>>,
    reconciling: std::sync::Arc<parking_lot::Mutex<BTreeMap<String, u64>>>,
    samples: std::sync::Arc<parking_lot::Mutex<BTreeMap<String, Sample>>>,
}

#[derive(Deserialize, base::serde::Serialize)]
#[serde(crate = "base::serde", deny_unknown_fields, rename_all = "camelCase")]
struct Progress {
    phase: String,
    path: Option<String>,
    ice: Option<String>,
    negotiation: u64,
    switches: u32,
    frames: u64,
    audio_packets: u64,
    audio_codec: Option<String>,
    jitter_ms: Option<u32>,
    rtt_ms: Option<u32>,
    first_frame_ms: Option<u32>,
    max_frame_gap_ms: Option<u32>,
    switch_ms: Option<u32>,
    recovery_ms: Option<u32>,
    freezes: Option<u32>,
    freeze_ms: Option<u64>,
    video_kbps: Option<u32>,
    retransmit_per_mille: Option<u32>,
    muted: Option<bool>,
}

impl Progress {
    fn valid(&self, generation: u64) -> bool {
        self.negotiation == generation
            && self.retransmit_per_mille.is_none_or(|v| v <= 1000)
            && matches!(
                self.audio_codec.as_deref(),
                None | Some("PCMA" | "PCMU" | "OPUS")
            )
            && matches!(
                self.phase.as_str(),
                "connected"
                    | "path.changed"
                    | "degraded"
                    | "recovering"
                    | "recovered"
                    | "failed"
                    | "closed"
            )
            && matches!(self.path.as_deref(), None | Some("DIRECT" | "TURN_RELAY"))
            && matches!(
                self.ice.as_deref(),
                None | Some(
                    "new"
                        | "checking"
                        | "connected"
                        | "completed"
                        | "disconnected"
                        | "failed"
                        | "closed"
                )
            )
    }
}

struct MqttLive {
    owner: String,
    lease: String,
    route: String,
    until: i64,
    limit: i64,
}

mod transport;
use transport::{Timeline, read_snapshot};

struct Sample {
    peer: String,
    subscription: String,
    input: u64,
    generation: u64,
    player_at: Option<i64>,
    transport: Timeline,
    stream: String,
    route: String,
    truncated: bool,
    instance: String,
    seq: u64,
    until: i64,
    history: Vec<Value>,
}

pub(super) async fn observations(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Path(stream): Path<String>,
    rtc: Option<Extension<Dispatch>>,
) -> Result<Json<Vec<Value>>, HttpError> {
    require_role(&state.auth, &headers, Role::Viewer)?;
    let Some(Extension(dispatch)) = rtc else {
        return Ok(Json(vec![]));
    };
    let Some((lease, route)) = state.api.store().resolve_active_allocation(&stream)? else {
        return Ok(Json(vec![]));
    };
    let Some(cfg) = dispatch.streams.get(&route.node_id) else {
        return Ok(Json(vec![]));
    };
    let snapshot = read_snapshot(cfg, &route.instance_id, &stream).await;
    let now = http_now_ms()?;
    let Some((current, active)) = state.api.store().resolve_active_allocation(&stream)? else {
        return Ok(Json(vec![]));
    };
    if current.lease_id != lease.lease_id
        || active.instance_id != route.instance_id
        || active.route_id != route.route_id
        || active.node_id != route.node_id
    {
        return Ok(Json(vec![]));
    }
    let samples = dispatch.samples.lock();
    let mut items = BTreeMap::new();
    for (id, s) in samples.iter().filter(|(_, s)| {
        s.stream == stream
            && s.instance == route.instance_id
            && s.route == route.route_id
            && s.until > now
    }) {
        items.insert(
            id.clone(),
            json!({"history":s.history,"history_gap":s.truncated || s.transport.gap,"current":null,
                "transport":s.transport.events, "player_at":s.player_at,
                "reconciled_at":s.transport.reconciled_at}),
        );
    }
    if let Some(snapshot) = snapshot {
        for output in snapshot.outputs {
            if output.expires_at_ms <= now || now.abs_diff(output.observed_at_ms) > 3000 {
                continue;
            }
            let item = items
                .entry(output.output_id.clone())
                .or_insert_with(|| json!({"history":[],"history_gap":true,"transport":[]}));
            if let Some(sample) = samples.get(&output.output_id) {
                if sample.transport.closed
                    || output.negotiation < sample.generation
                    || output.input_generation != sample.input
                {
                    continue;
                }
                if output.event_sequence > sample.transport.seq {
                    item["history_gap"] = json!(true);
                }
            }
            item["current"] = json!({"at":output.observed_at_ms,"connected":output.connected,
                "generation":output.negotiation,"input_generation":output.input_generation,
                "video":output.video_packets,"audio":output.audio_packets,
                "event_sequence":output.event_sequence});
        }
    } else if items.is_empty() {
        return Err(HttpError::from(GuardError::Conflict(
            "RTC snapshot unavailable".into(),
        )));
    }
    Ok(Json(items.into_values().collect()))
}

impl std::fmt::Debug for Dispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RtcDispatch")
    }
}

impl Config {
    pub(crate) fn dispatch(&self) -> GuardResult<Dispatch> {
        let invalid = || GuardError::InvalidConfig("invalid RTC Stream mTLS configuration".into());
        let tls = base_rpc::load_client_tls_from_files(&TlsFileConfig {
            ca_certificate_path: Some(self.ca.clone()),
            client_certificate_path: Some(self.certificate.clone()),
            client_private_key_path: Some(self.private_key.clone()),
            ..Default::default()
        })
        .map_err(|_| invalid())?;
        let mut streams = BTreeMap::new();
        for (id, origin) in &self.streams {
            let url = url::Url::parse(origin).map_err(|_| invalid())?;
            if id.is_empty()
                || url.scheme() != "https"
                || url.host().is_none()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(invalid());
            }
            let mut cfg = RpcChannelConfig::new(origin);
            cfg.tls = Some(tls.clone());
            cfg.connect_timeout = Duration::from_secs(2);
            cfg.request_timeout = Duration::from_secs(4);
            streams.insert(id.clone(), cfg);
        }
        if streams.is_empty()
            || self
                .publish_targets
                .iter()
                .any(|(id, target)| !target.valid(id, &streams))
        {
            return Err(invalid());
        }
        let turn = if let Some(config) = &self.turn {
            use hmac::Mac;
            let secret = std::fs::read_to_string(&config.secret_file).map_err(|_| invalid())?;
            let key = secret.trim_end_matches(['\r', '\n']);
            let address = config.address;
            if address.ip().is_unspecified()
                || address.ip().is_multicast()
                || address.port() == 0
                || !(32..=256).contains(&key.len())
                || !key.bytes().all(|c| c.is_ascii_graphic())
            {
                return Err(invalid());
            }
            Some(Turn {
                address,
                mac: hmac::Hmac::new_from_slice(key.as_bytes()).map_err(|_| invalid())?,
            })
        } else {
            None
        };
        Ok(Dispatch {
            publish_targets: std::sync::Arc::new(self.publish_targets.clone()),
            turn,
            streams,
            samples: Default::default(),
            reconciling: Default::default(),
            mqtt_live: Default::default(),
        })
    }
}

pub(super) fn router() -> Router<HttpState> {
    Router::new()
        .route("/rtc", post(signal))
        .route("/rtc/answer", get(answer))
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(crate) struct Signal {
    pub stream_id: String,
    pub subscription_id: String,
    pub peer_id: String,
    pub policy: String,
    pub negotiation: u64,
    #[serde(default)]
    pub output_id: String,
    #[serde(default)]
    pub session_node_id: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub offer: String,
    #[serde(default)]
    progress: Vec<Progress>,
}

fn forbidden() -> HttpError {
    HttpError::forbidden("RTC preview binding rejected")
}

impl Dispatch {
    pub(crate) fn bind_mqtt(&self, stream: &StreamSummary, owner: String, now: i64) {
        if stream.lease_id.is_empty()
            || stream.route_id.is_empty()
            || stream.subscription_id.is_empty()
        {
            return;
        }
        let mut bindings = self.mqtt_live.lock();
        bindings.retain(|_, live| live.until > now);
        if bindings.len() < 2048 {
            bindings
                .entry((stream.stream_id.clone(), stream.subscription_id.clone()))
                .or_insert(MqttLive {
                    owner,
                    lease: stream.lease_id.clone(),
                    route: stream.route_id.clone(),
                    until: now + INTEGRATION_PLAYBACK_TOKEN_TTL_MS,
                    limit: now + INTEGRATION_PLAYBACK_MAX_LIFETIME_MS,
                });
        }
    }

    pub(crate) fn unbind_mqtt(&self, stream: &str, subscription: &str) {
        self.mqtt_live
            .lock()
            .remove(&(stream.into(), subscription.into()));
    }

    pub(crate) async fn mqtt(
        &self,
        store: InMemoryGuardStore,
        catalog: Option<CatalogConnection>,
        integration: &str,
        signal: Signal,
    ) -> Result<Value, ()> {
        self.exchange(
            store,
            catalog,
            &format!("integration:{integration}"),
            "",
            signal,
        )
        .await
        .map_err(|_| ())
    }

    async fn exchange(
        &self,
        store: InMemoryGuardStore,
        catalog: Option<CatalogConnection>,
        username: &str,
        session: &str,
        r: Signal,
    ) -> Result<Value, HttpError> {
        let action = match r.action.as_str() {
            "offer" => RtcAction::Offer,
            "answer" => RtcAction::Answer,
            "renew" => RtcAction::Renew,
            "close" => RtcAction::Close,
            _ => return Err(HttpError::bad_request("unknown RTC action")),
        };
        if !matches!(r.policy.as_str(), "AUTO" | "DIRECT_ONLY")
            || r.stream_id.is_empty()
            || r.subscription_id.is_empty()
            || Uuid::parse_str(&r.peer_id).is_err()
            || r.negotiation == 0
            || (action == RtcAction::Answer) != (r.sequence == 0)
            || (action != RtcAction::Offer && action != RtcAction::Close && r.output_id.is_empty())
            || (!r.output_id.is_empty() && Uuid::parse_str(&r.output_id).is_err())
            || r.stream_id.len() > 256
            || r.subscription_id.len() > 256
            || r.session_node_id.len() > 128
            || (action == RtcAction::Offer) == r.offer.is_empty()
            || r.progress.len() > 16
            || (!r.progress.is_empty() && !matches!(action, RtcAction::Renew | RtcAction::Close))
            || r.progress.iter().any(|p| !p.valid(r.negotiation))
            || r.offer.len() > 65536
        {
            return Err(HttpError::bad_request("invalid RTC request"));
        }
        let now = http_now_ms()?;
        let mut ticket = None;
        let binding = (r.stream_id.clone(), r.subscription_id.clone());
        let publication = r.stream_id.strip_prefix("publish:");
        let (node_id, instance_id, route_id, lease_id, expires) = if let Some(name) = publication {
            let (target_id, id) = name.split_once(':').ok_or_else(forbidden)?;
            let target = self
                .publish_targets
                .get(target_id)
                .filter(|t| username.strip_prefix("integration:") == Some(&t.integration_id))
                .ok_or_else(forbidden)?;
            if !r.session_node_id.is_empty()
                || r.subscription_id != r.peer_id
                || Uuid::parse_str(id).is_err()
            {
                return Err(forbidden());
            }
            let node = store.get_node(&target.receiver).ok_or_else(forbidden)?;
            let control = BusinessControl::new(store.clone());
            let receiver =
                control.publish_receiver(&target.receiver, &node.identity.instance_id, false)?;
            let key = gmv_protocol::stream::v1::PublishKey {
                receiver: Some(receiver),
                publish_id: id.into(),
                target_id: target_id.into(),
                owner_digest: body_sha256(target.integration_id.as_bytes()),
            };
            let channel = base_rpc::connect_channel(
                self.streams.get(&target.receiver).ok_or_else(forbidden)?,
            )
            .await
            .map_err(|_| forbidden())?;
            let result =
                gmv_protocol::stream::v1::publish_control_client::PublishControlClient::new(
                    channel,
                )
                .query_publish(key.clone())
                .await
                .map_err(|_| forbidden())?
                .into_inner();
            let active = result.state() == gmv_protocol::stream::v1::PublishState::Reserved;
            let actual = result
                .binding
                .filter(|v| v.key.as_ref() == Some(&key) && target.matches(v))
                .ok_or_else(forbidden)?;
            if !active || result.observed_at_ms.abs_diff(http_now_ms()?) > 3000 {
                return Err(forbidden());
            }
            let deadline = result
                .media
                .as_ref()
                .map_or(actual.expires_at_ms, |m| m.authorized_until_ms);
            (
                target.receiver.clone(),
                node.identity.instance_id,
                id.to_owned(),
                String::new(),
                deadline,
            )
        } else {
            let owner = if r.session_node_id.is_empty() {
                None
            } else {
                let control = LiveControl {
                    connection: catalog.ok_or_else(forbidden)?,
                    store: store.clone(),
                };
                Some(
                    control
                        .query(
                            &r.session_node_id,
                            SubscriptionRequest {
                                subscription_id: r.subscription_id.clone(),
                                consumer_id: username.into(),
                            },
                        )
                        .await?,
                )
            };
            let (lease, route) = BusinessControl::new(store.clone())
                .output_allocation(&r.stream_id, owner.as_ref())?;
            let expires = if let Some(owner) = owner {
                owner.expires_at_epoch_ms
            } else if let Some(live) = self.mqtt_live.lock().get(&binding) {
                if live.owner != username
                    || live.route != route.route_id
                    || live.lease != lease.lease_id
                {
                    return Err(forbidden());
                }
                live.until
            } else {
                let proof = store
                    .playback_tickets_for_subscription(&r.stream_id, &r.subscription_id)
                    .into_iter()
                    .filter(|t| {
                        t.playback_id.is_empty()
                            && t.playback_start_time_sec == 0
                            && t.playback_end_time_sec == 0
                            && t.output_id.is_empty()
                            && t.route_id == route.route_id
                            && t.lease_id == lease.lease_id
                            && playback_control_owner_matches(t, username, session)
                    })
                    .max_by_key(|t| t.expires_at_ms)
                    .ok_or_else(forbidden)?;
                let expires = proof.expires_at_ms;
                ticket = Some(proof);
                expires
            };
            (
                route.node_id,
                route.instance_id,
                route.route_id,
                lease.lease_id,
                expires,
            )
        };
        if expires <= now {
            return Err(forbidden());
        }
        let node = store
            .get_node(&node_id)
            .filter(|n| {
                n.identity.instance_id == instance_id
                    && n.connection == ConnectionState::Connected
                    && n.capabilities.iter().any(|v| v == "rtc.preview")
            })
            .ok_or_else(forbidden)?;
        let config = self
            .streams
            .get(&node.identity.node_id)
            .ok_or_else(forbidden)?;
        let channel = base_rpc::connect_channel(config).await.map_err(|_| {
            HttpError::from(GuardError::Conflict("RTC transport unavailable".into()))
        })?;
        let reply = RtcPreviewClient::new(channel)
            .exchange(RtcRequest {
                stream_instance_id: instance_id.clone(),
                stream_id: r.stream_id.clone(),
                subscription_id: r.subscription_id.clone(),
                peer_id: r.peer_id.clone(),
                owner_digest: body_sha256(
                    format!("{username}\0{session}\0{}", r.policy).as_bytes(),
                ),
                negotiation: r.negotiation,
                action: action as i32,
                offer: r.offer,
                expires_at_ms: expires.min(now + 20_000),
                output_id: r.output_id,
                sequence: r.sequence,
            })
            .await
            .map_err(|status| match status.code() {
                tonic::Code::PermissionDenied => forbidden(),
                tonic::Code::FailedPrecondition if status.message() == "rtc_codec_unavailable" => {
                    HttpError::from(GuardError::Conflict("浏览器与视频源没有共同编码".into()))
                }
                _ => HttpError::from(GuardError::Conflict("RTC 连接未就绪或已结束".into())),
            })?
            .into_inner();
        if action == RtcAction::Renew
            && !reply.closed
            && r.session_node_id.is_empty()
            && publication.is_none()
        {
            let at = http_now_ms()?;
            if let Some(ticket) = ticket {
                if !store.update_playback_expiry(
                    &ticket.token,
                    at,
                    at + playback_ticket_ttl_ms(username),
                    username.starts_with("integration:"),
                ) {
                    return Err(forbidden());
                }
            } else {
                let mut bindings = self.mqtt_live.lock();
                let live = bindings
                    .get_mut(&binding)
                    .filter(|live| {
                        live.until > at
                            && live.owner == username
                            && live.lease == lease_id
                            && live.route == route_id
                    })
                    .ok_or_else(forbidden)?;
                live.until = (at + INTEGRATION_PLAYBACK_TOKEN_TTL_MS).min(live.limit);
            }
        }
        if action != RtcAction::Answer && !reply.output_id.is_empty() {
            let mut samples = self.samples.lock();
            samples.retain(|_, s| s.until > now);
            if samples.len() < 2048 || samples.contains_key(&reply.output_id) {
                let sample = samples
                    .entry(reply.output_id.clone())
                    .or_insert_with(|| Sample {
                        peer: r.peer_id,
                        subscription: r.subscription_id,
                        input: reply.input_generation,
                        generation: reply.negotiation,
                        player_at: None,
                        transport: Default::default(),
                        stream: r.stream_id,
                        instance: instance_id,
                        route: route_id,
                        truncated: r.negotiation > 1 || r.sequence > 1,
                        seq: 0,
                        until: 0,
                        history: Vec::new(),
                    });
                if r.sequence > sample.seq {
                    sample.truncated |= r.sequence > sample.seq + 1 || sample.history.len() >= 16;
                    sample.seq = r.sequence;
                    if reply.negotiation > sample.generation {
                        sample.generation = reply.negotiation;
                        sample.player_at = None;
                    }
                    if !r.progress.is_empty() {
                        sample.player_at = Some(now);
                    }
                    sample.until = if reply.closed {
                        now + 30000
                    } else {
                        reply.expires_at_ms
                    };
                    sample.history.push(json!({"at":now,"policy":r.policy,"generation":reply.negotiation,
                        "connected":reply.connected,"closed":reply.closed,"video":reply.video_packets,
                        "audio":reply.audio_packets,"audio_codec":reply.audio_codec,"audio_clock":reply.audio_clock,"player":r.progress}));
                    if sample.history.len() > 16 {
                        sample.history.remove(0);
                    }
                }
            }
        }
        let mut value = json!({"output_id":reply.output_id,"negotiation":reply.negotiation,"input_generation":reply.input_generation,
            "expires_at_ms":reply.expires_at_ms,"connected":reply.connected,"closed":reply.closed,
            "video_packets":reply.video_packets,"audio_packets":reply.audio_packets,"audio_codec":reply.audio_codec,"audio_clock":reply.audio_clock});
        if action == RtcAction::Answer {
            value["answer"] = json!(reply.answer);
            if r.policy == "AUTO"
                && let Some(turn) = &self.turn
            {
                value["turn"] = turn.credentials(
                    &reply.output_id,
                    reply.negotiation,
                    reply.expires_at_ms.min(expires),
                );
            }
        }
        Ok(value)
    }
}

async fn signal(
    State(state): State<HttpState>,
    headers: HeaderMap,
    rtc: Option<Extension<Dispatch>>,
    catalog: Option<Extension<CatalogConnection>>,
    Json(r): Json<Signal>,
) -> Result<Json<Value>, HttpError> {
    let (token, user) = require_write_with_token(&state.auth, &headers, Role::Viewer)?;
    if r.action == "answer" {
        return Err(HttpError::bad_request("read answer separately"));
    }
    let dispatch = rtc.ok_or_else(forbidden)?.0;
    Ok(Json(
        dispatch
            .exchange(
                state.api.store(),
                catalog.map(|e| e.0),
                &user.username,
                &token,
                r,
            )
            .await?,
    ))
}

async fn answer(
    State(state): State<HttpState>,
    headers: HeaderMap,
    rtc: Option<Extension<Dispatch>>,
    catalog: Option<Extension<CatalogConnection>>,
    Query(mut r): Query<Signal>,
) -> Result<Response, HttpError> {
    let (token, name) = if let Some(principal) = integration_principal::current() {
        (String::new(), principal.identity())
    } else {
        let (token, user) = authenticated_with_token(&state.auth, &headers)?;
        state
            .auth
            .require_role(&user, Role::Viewer)
            .map_err(|_| forbidden())?;
        (token, user.username)
    };
    if !r.action.is_empty() || !r.offer.is_empty() {
        return Err(forbidden());
    }
    r.action = "answer".into();
    let value = rtc
        .ok_or_else(forbidden)?
        .0
        .exchange(state.api.store(), catalog.map(|e| e.0), &name, &token, r)
        .await?;
    Ok(([(CACHE_CONTROL, "no-store")], Json(value)).into_response())
}

fn schema(action: bool, answer: bool) -> Value {
    let mut required = vec![
        "stream_id",
        "subscription_id",
        "peer_id",
        "negotiation",
        "policy",
    ];
    let mut properties = json!({
        "stream_id":{"type":"string","maxLength":256,"minLength":1},
        "subscription_id":{"type":"string","maxLength":256,"minLength":1},
        "session_node_id":{"type":"string","maxLength":128,"description":"ONVIF 必填，国标省略"},
        "peer_id":{"type":"string","format":"uuid"},"policy":{"enum":["AUTO","DIRECT_ONLY"]},
        "output_id":{"type":"string","description":"首次协商留空，后续使用首次响应值"},
        "negotiation":{"type":"integer","minimum":1,"description":"从 1 开始，每次 ICE 重启加 1"}
    });
    if answer {
        required.push("output_id");
    }
    if action {
        required.push("action");
        properties["action"] = if answer {
            json!({"const":"answer"})
        } else {
            json!({"enum":["offer","renew","close"]})
        };
    }
    if !answer {
        properties["progress"] = json!({"type":"array","maxItems":16,"description":"续期与关闭可携带当代播放端观测",
            "items":{"type":"object","additionalProperties":false,"required":["phase","negotiation","frames","audioPackets","switches"],
            "properties":{"phase":{"enum":["connected","path.changed","degraded","recovering","recovered","failed","closed"]},
            "path":{"enum":["DIRECT","TURN_RELAY"]},"ice":{"enum":["new","checking","connected","completed","disconnected","failed","closed"]},
            "negotiation":{"type":"integer"},"frames":{"type":"integer"},"switches":{"type":"integer"},
            "audioPackets":{"type":"integer"},"audioCodec":{"enum":["OPUS","PCMA","PCMU"]},"rttMs":{"type":"integer"},"jitterMs":{"type":"integer"},
            "firstFrameMs":{"type":"integer","minimum":0},"maxFrameGapMs":{"type":"integer","minimum":0},"switchMs":{"type":"integer","minimum":0},
            "recoveryMs":{"type":"integer","minimum":0},"freezes":{"type":"integer","minimum":0},
            "freezeMs":{"type":"integer","minimum":0},"videoKbps":{"type":"integer","minimum":0},
            "retransmitPerMille":{"type":"integer","minimum":0,"maximum":1000},"muted":{"type":"boolean"}}}});
        required.push("sequence");
        properties["sequence"] =
            json!({"type":"integer","minimum":1,"description":"从 1 开始，跨代递增"});
        properties["offer"] = json!({"type":"string","writeOnly":true,"maxLength":65536,
            "description":"仅 offer 提供，不含浏览器候选，UTF-8 最多 64 KiB"});
    }
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}

fn reply_schema(answer: bool) -> Value {
    let mut properties = json!({"output_id":{"type":"string"},"negotiation":{"type":"integer"},
        "input_generation":{"type":"integer"},"connected":{"type":"boolean"},"closed":{"type":"boolean"},
        "expires_at_ms":{"type":"integer"},"video_packets":{"type":"integer","description":"已向发送器提交的视频访问单元数"},
        "audio_codec":{"enum":["","OPUS","PCMA","PCMU"]},"audio_clock":{"enum":["","SOURCE_PTS","RTCP_SR","ARRIVAL"],"description":"最近发送的音频时基，不代表实测同步偏差"},
        "audio_packets":{"type":"integer","description":"已向发送器提交的音频包数"}});
    if answer {
        properties["answer"] =
            json!({"type":"string","readOnly":true,"description":"仅交付当前对端，禁止记录和缓存"});
    }
    let required = properties
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    if answer {
        properties["turn"] = json!({"type":"object","readOnly":true,"description":"可选的短期浏览器侧中继授权，仅限本次预览，禁止持久化",
            "required":["username","credential","urls","expires_at_ms"],
            "properties":{"username":{"type":"string"},"credential":{"type":"string"},"urls":{"type":"array","items":{"type":"string"}},"expires_at_ms":{"type":"integer"}}});
    }
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}

pub(super) fn openapi(contract: &mut Value) {
    for (method, path, summary) in [
        ("post", "/rtc", "提交只读预览协商、续期或关闭"),
        ("get", "/rtc/answer", "获取当前协商应答"),
    ] {
        let answer = method == "get";
        let request = schema(!answer, answer);
        let mut operation = json!({"summary":summary,"tags":["预览与回放"],
            "description":"需同时具备预览与写权限。订阅有效时每 7 秒续期，连接最多保留 20 秒。相同请求仅允许原文重放，关闭和撤销优先。",
            "x-gmv-required-scopes":["streams:preview","streams:write"],
            "x-gmv-business-action":"stream.output.signal",
            "security":[{"GmvAccessKey":[],"GmvTimestamp":[],"GmvNonce":[],"GmvContentSha256":[],"GmvSignature":[]}],
            "responses":{"200":{"description":summary,"content":{"application/json":{"schema":reply_schema(answer)}}},
                "403":{"description":"归属或权限校验失败"},"409":{"description":"协商冲突或无共同编码"}}});
        if answer {
            operation["parameters"]=json!(request["properties"].as_object().unwrap().iter().map(|(k,s)|
                json!({"in":"query","name":k,"schema":s,"required":k!="session_node_id"})).collect::<Vec<_>>());
        } else {
            operation["parameters"] = json!([{"in":"header","name":REQUEST_ID_HEADER,"required":true,"schema":{"type":"string"}}]);
            operation["requestBody"] =
                json!({"required":true,"content":{"application/json":{"schema":request}}});
        }
        contract["paths"][format!("/openapi/v1{path}")][method] = operation;
    }
}

pub(super) fn asyncapi(contract: &mut Value) {
    let req = json!({"type":"object","additionalProperties":false,
        "required":["integration_id","command_id","issued_at_ms","expires_at_ms","action","target","payload"],
        "properties":{"integration_id":{"type":"string"},"command_id":{"type":"string","format":"uuid"},
            "issued_at_ms":{"type":"integer"},"expires_at_ms":{"type":"integer"},
            "action":{"const":"stream.output.signal"},"target":{"type":"string","format":"uuid","description":"必须等于 peer_id"},
            "payload":{"oneOf":[schema(true,false),schema(true,true)]}}});
    let res = json!({"type":"object","required":["command_id","expires_at_ms","status","result"],
        "properties":{"command_id":{"type":"string"},"expires_at_ms":{"type":"integer"},
            "status":{"enum":[200,403]},"result":{"oneOf":[reply_schema(true),reply_schema(false),{"type":"null"}]}}});
    for (key, action, address, payload) in [
        ("rtcUp", "receive", "{command_topic}/rtc", req),
        ("rtcDown", "send", "{result_topic}/rtc/{peer_id}", res),
    ] {
        contract["channels"][key] = json!({"address":address,"messages":{"signal":{"name":key,"payload":payload}},
            "description":"仅启用 RTC 的受信部署。TLS 或本机回环，精确主题 ACL，QoS 1，禁止保留。命令最长 30 秒，丢回执可重发相同原文，不写普通结果队列。"});
        contract["operations"][key] = json!({"action":action,"channel":{"$ref":format!("#/channels/{key}")},
            "x-gmv-required-scopes":["streams:preview","streams:write"]});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_stay_out_of_ordinary_results() {
        let http = openapi_contract();
        let post = &http["paths"]["/openapi/v1/rtc"]["post"];
        assert_eq!(post["x-gmv-required-scopes"].as_array().unwrap().len(), 2);
        assert!(
            post["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
                .get("answer")
                .is_none()
        );
        let mqtt = asyncapi_contract();
        assert_eq!(
            mqtt["channels"]["rtcDown"]["address"],
            "{result_topic}/rtc/{peer_id}"
        );
        assert!(crate::mqttc::CommandAction::parse("stream.output.signal").is_none());
    }
}
