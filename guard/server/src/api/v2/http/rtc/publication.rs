use super::*;
use crate::api::v2::control::now_ms;
use crate::mqttc::RoutedCommand;
use gmv_protocol::{
    common::v1::{NodeIdentity, NodeKind},
    stream::v1::{
        PublishBinding, PublishKey, PublishMedia, PublishOutputAction, PublishOutputRequest,
        PublishState, publish_control_client::PublishControlClient,
    },
};
use prost::Message;

#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(super) struct Target {
    pub(super) receiver: String,
    publisher: String,
    source_id: String,
    media_profile: String,
    pub(super) integration_id: String,
    device_id: Option<String>,
    session_node_id: Option<String>,
}

impl Target {
    pub(super) fn matches(&self, b: &PublishBinding) -> bool {
        b.source_id == self.source_id
            && b.media_profile == self.media_profile
            && b.publisher
                .as_ref()
                .is_some_and(|p| p.node_id == self.publisher && p.kind == NodeKind::Stream as i32)
    }
    pub(super) fn valid(&self, id: &str, streams: &BTreeMap<String, RpcChannelConfig>) -> bool {
        (streams.contains_key(&self.receiver) || streams.contains_key(&self.publisher))
            && self.device_id.as_ref().is_none_or(|id| !id.is_empty())
            && self
                .session_node_id
                .as_ref()
                .is_none_or(|id| !id.is_empty())
            && self.publisher != self.receiver
            && [
                id,
                &self.receiver,
                &self.publisher,
                &self.source_id,
                &self.media_profile,
                &self.integration_id,
            ]
            .iter()
            .all(|v| {
                (1..=128).contains(&v.len())
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            })
    }
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(in crate::api::v2::http) struct Lookup {
    publish_id: String,
    target_id: String,
    receiver_instance_id: String,
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(in crate::api::v2::http) struct Change {
    publish_id: String,
    target_id: String,
    receiver_instance_id: String,
    publisher_instance_id: String,
    source_generation: u64,
    expires_at_ms: i64,
    #[serde(default)]
    negotiation: u64,
    #[serde(default)]
    renew_until_ms: i64,
}

enum Action {
    Reserve(Change),
    Close(Change),
    Query(Lookup),
}

fn rejected() -> GuardError {
    GuardError::InvalidIdentity("publication binding rejected".into())
}

fn unavailable() -> GuardError {
    GuardError::Conflict("publication state unconfirmed".into())
}

impl Dispatch {
    pub(crate) async fn publication_mqtt(
        &self,
        control: &BusinessControl,
        repo: &CommandRepository,
        command: &RoutedCommand,
        store: InMemoryGuardStore,
        catalog: Option<CatalogConnection>,
    ) -> GuardResult<Value> {
        let mut payload = command.payload.clone();
        let fields = payload.as_object_mut().ok_or_else(rejected)?;
        if command.target.is_empty()
            || fields
                .get("publish_id")
                .is_some_and(|id| id != &command.target)
        {
            return Err(rejected());
        }
        fields.insert("publish_id".into(), json!(command.target));
        if matches!(
            command.action.as_str(),
            "stream.publish.output" | "stream.publish.source"
        ) {
            let input = base::serde_json::from_value(payload).map_err(|_| rejected())?;
            return self
                .edge(
                    EdgeContext {
                        store,
                        catalog,
                        owner: &command.integration_id,
                        repo,
                        deadline: command.expires_at_ms,
                    },
                    input,
                    command.action.as_str() == "stream.publish.source",
                )
                .await;
        }
        let action = match command.action.as_str() {
            "stream.publish.query" => {
                Action::Query(base::serde_json::from_value(payload).map_err(|_| rejected())?)
            }
            "stream.publish.reserve" => {
                Action::Reserve(base::serde_json::from_value(payload).map_err(|_| rejected())?)
            }
            "stream.publish.close" => {
                Action::Close(base::serde_json::from_value(payload).map_err(|_| rejected())?)
            }
            _ => return Err(rejected()),
        };
        self.publication(
            control,
            repo,
            &command.integration_id,
            action,
            command.expires_at_ms,
        )
        .await
    }

    async fn publication(
        &self,
        control: &BusinessControl,
        repo: &CommandRepository,
        owner: &str,
        action: Action,
        deadline: i64,
    ) -> GuardResult<Value> {
        let (id, target_id, instance) = match &action {
            Action::Reserve(c) | Action::Close(c) => {
                (&c.publish_id, &c.target_id, &c.receiver_instance_id)
            }
            Action::Query(q) => (&q.publish_id, &q.target_id, &q.receiver_instance_id),
        };
        let target = self
            .publish_targets
            .get(target_id)
            .filter(|t| t.integration_id == owner)
            .ok_or_else(rejected)?;
        let reserve = matches!(action, Action::Reserve(_));
        let renewal = match &action {
            Action::Reserve(c)
                if c.renew_until_ms > now_ms()
                    && c.renew_until_ms <= now_ms() + 30000
                    && c.negotiation > 0 =>
            {
                Some((c.negotiation, c.renew_until_ms))
            }
            Action::Reserve(c) | Action::Close(c)
                if c.negotiation != 0 || c.renew_until_ms != 0 =>
            {
                return Err(rejected());
            }
            _ => None,
        };
        let receiver = control.publish_receiver(&target.receiver, instance, reserve)?;
        let key = PublishKey {
            publish_id: id.clone(),
            target_id: target_id.clone(),
            receiver: Some(receiver.clone()),
            owner_digest: body_sha256(owner.as_bytes()),
        };
        let now = now_ms();
        if !Uuid::parse_str(id).is_ok_and(|v| !v.is_nil() && v.to_string() == *id)
            || deadline <= now
        {
            return Err(rejected());
        }
        let binding = match &action {
            Action::Query(_) => None,
            Action::Reserve(c) | Action::Close(c) => {
                if c.source_generation == 0
                    || c.expires_at_ms > now + 30_000
                    || c.expires_at_ms <= now && reserve && renewal.is_none()
                    || !(1..=128).contains(&c.publisher_instance_id.len())
                    || !c
                        .publisher_instance_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                {
                    return Err(rejected());
                }
                let binding = PublishBinding {
                    key: Some(key.clone()),
                    publisher: Some(NodeIdentity {
                        node_id: target.publisher.clone(),
                        instance_id: c.publisher_instance_id.clone(),
                        kind: NodeKind::Stream as i32,
                    }),
                    source_id: target.source_id.clone(),
                    media_profile: target.media_profile.clone(),
                    source_generation: c.source_generation,
                    expires_at_ms: c.expires_at_ms,
                };
                // Keep a single immutable binding across transports, request IDs and Guard restarts.
                let claim_id = format!("publish:{id}");
                let hash = body_sha256(&binding.encode_to_vec());
                let claim = repo
                    .claim_http(
                        &claim_id,
                        owner,
                        id,
                        "stream.publish.binding",
                        &hash,
                        now + HTTP_IDEMPOTENCY_TTL_MS,
                        now,
                    )
                    .await?;
                if !matches!(claim, HttpCommandClaim::Completed { .. }) {
                    let intent = base::serde_json::to_vec(&json!({
                        "target_id": target_id,
                        "receiver_instance_id": instance,
                        "expires_at_ms": c.expires_at_ms
                    }))
                    .map_err(|_| unavailable())?;
                    if let Err(error) = repo.complete_http(&claim_id, 200, &intent, now).await
                        && !matches!(error, GuardError::Conflict(_))
                    {
                        return Err(error);
                    }
                }
                Some(binding)
            }
        };
        let channel =
            base_rpc::connect_channel(self.streams.get(&target.receiver).ok_or_else(rejected)?)
                .await
                .map_err(|_| unavailable())?;
        let mut client = PublishControlClient::new(channel);
        if deadline <= now_ms() {
            return Err(rejected());
        }
        let reply = match &binding {
            Some(b) if renewal.is_some() => {
                let (negotiation, renew_until_ms) = renewal.ok_or_else(rejected)?;
                client
                    .renew_publish(gmv_protocol::stream::v1::PublishRenewal {
                        binding: Some(b.clone()),
                        negotiation,
                        renew_until_ms,
                    })
                    .await
            }
            Some(b) if reserve => client.reserve_publish(b.clone()).await,
            Some(b) => client.close_publish(b.clone()).await,
            None => client.query_publish(key.clone()).await,
        }
        .map_err(|status| match status.code() {
            tonic::Code::NotFound => GuardError::NotFound("publication unknown".into()),
            tonic::Code::AlreadyExists => {
                GuardError::Conflict("publication binding or target conflict".into())
            }
            tonic::Code::ResourceExhausted => GuardError::Capacity("publication capacity".into()),
            tonic::Code::InvalidArgument | tonic::Code::PermissionDenied => rejected(),
            _ => unavailable(),
        })?
        .into_inner();
        let actual = reply.binding.ok_or_else(unavailable)?;
        let publisher = actual.publisher.as_ref().ok_or_else(unavailable)?;
        let observed = reply.observed_at_ms;
        let now = now_ms();
        if actual.key.as_ref() != Some(&key)
            || binding.as_ref().is_some_and(|b| b != &actual)
            || actual.source_id != target.source_id
            || actual.media_profile != target.media_profile
            || publisher.node_id != target.publisher
            || publisher.kind != NodeKind::Stream as i32
            || actual.source_generation == 0
            || publisher.instance_id.is_empty()
            || now.abs_diff(observed) > 3000
            || control.publish_receiver(&target.receiver, instance, false)? != receiver
        {
            return Err(unavailable());
        }
        let authorized = reply
            .media
            .as_ref()
            .map_or(actual.expires_at_ms, |m| m.authorized_until_ms);
        if renewal.is_some_and(|(n, until)| {
            reply
                .media
                .as_ref()
                .is_none_or(|m| m.negotiation != n || authorized != until)
        }) {
            return Err(unavailable());
        }
        let state = match PublishState::try_from(reply.state) {
            Ok(PublishState::Reserved)
                if authorized > now.max(observed) && !matches!(action, Action::Close(_)) =>
            {
                "reserved"
            }
            Ok(PublishState::Expired) if authorized <= observed => "expired",
            Ok(PublishState::Closed) => "closed",
            _ => return Err(unavailable()),
        };
        Ok(
            json!({"publish_id":id,"target_id":target_id,"receiver_instance_id":instance,
            "publisher_instance_id":publisher.instance_id,"source_generation":actual.source_generation,
            "expires_at_ms":actual.expires_at_ms,"observed_at_ms":observed,"state":state,
            "media":self.media(reply.media,observed,state == "reserved")}),
        )
    }
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(in crate::api::v2::http) struct Output {
    publish_id: String,
    target_id: String,
    stream_id: String,
    subscription_id: String,
    #[serde(default)]
    receiver_instance_id: String,
    #[serde(default)]
    publisher_instance_id: String,
    #[serde(default)]
    source_generation: u64,
    #[serde(default)]
    expires_at_ms: i64,
    #[serde(default)]
    negotiation: u64,
    #[serde(default)]
    operation: String,
    #[serde(default)]
    renew_until_ms: i64,
}
struct EdgeContext<'a> {
    store: InMemoryGuardStore,
    catalog: Option<CatalogConnection>,
    owner: &'a str,
    repo: &'a CommandRepository,
    deadline: i64,
}
impl Dispatch {
    fn media(&self, media: Option<PublishMedia>, at: i64, reserved: bool) -> Value {
        let Some(m) = media else { return Value::Null };
        let samples = self.samples.lock();
        let viewers=m.viewers.iter().map(|v|{
            let sample=samples.get(&v.output_id).filter(|s|s.input==v.input_generation && s.generation==v.negotiation && s.until>at);
            let progress = sample
                .filter(|s| s.player_at.is_some_and(|reported| at.abs_diff(reported) < 15_000))
                .and_then(|s| s.history.iter().rev()
                    .filter(|h| h["generation"] == v.negotiation)
                    .find_map(|h| h["player"].as_array()?.last()));
            json!({"output_id":v.output_id,"negotiation":v.negotiation,"connected":v.connected,
                "video_frames":v.video_packets,"player_at":sample.and_then(|s|s.player_at),"player":progress})
        }).collect::<Vec<_>>();
        json!({"authorized_until_ms":m.authorized_until_ms,"negotiation":m.negotiation,"connected":m.connected,"video_codec":m.video_codec,
            "video_frames":m.video_frames,"video_bytes":m.video_bytes,"last_media_at_ms":m.last_media_at_ms,
            "first_decoded_at_ms":m.first_decoded_at_ms,"reason":m.reason,
            "path":if m.connected{Some("direct")}else{None},
            "receiving":reserved && m.connected && m.authorized_until_ms > at && m.first_decoded_at_ms > 0
                && m.first_decoded_at_ms <= m.last_media_at_ms && at.abs_diff(m.last_media_at_ms) < 3000 && m.reason.is_empty(),
            "viewers":viewers})
    }

    async fn edge(&self, ctx: EdgeContext<'_>, r: Output, probe: bool) -> GuardResult<Value> {
        let EdgeContext {
            store,
            catalog,
            owner,
            repo,
            deadline,
        } = ctx;
        let control = BusinessControl::new(store.clone());
        let target = self
            .publish_targets
            .get(&r.target_id)
            .filter(|t| t.integration_id == owner)
            .ok_or_else(rejected)?;
        let id = &r.publish_id;
        let now = now_ms();
        if !Uuid::parse_str(id).is_ok_and(|u| !u.is_nil() && u.to_string() == *id)
            || deadline <= now
            || r.stream_id.is_empty()
            || r.subscription_id.is_empty()
        {
            return Err(rejected());
        }
        let action = match (probe, r.operation.as_str()) {
            (true, "") => PublishOutputAction::Unspecified,
            (false, "renew") if r.renew_until_ms > now && r.renew_until_ms <= now + 30000 => {
                PublishOutputAction::Renew
            }
            (false, "start") => PublishOutputAction::Start,
            (false, "stop") => PublishOutputAction::Stop,
            (false, "inspect") => PublishOutputAction::Inspect,
            _ => return Err(rejected()),
        };
        let renew = action == PublishOutputAction::Renew;
        if !renew && r.renew_until_ms != 0 {
            return Err(rejected());
        }
        let mut until = 0;
        let identity = if probe || renew || action == PublishOutputAction::Start {
            let user = format!("integration:{owner}");
            let device = target.device_id.as_ref().ok_or_else(rejected)?;
            let held = if let Some(node) = &target.session_node_id {
                let live = LiveControl {
                    connection: catalog.ok_or_else(rejected)?,
                    store: store.clone(),
                };
                let held = live
                    .query(
                        node,
                        SubscriptionRequest {
                            subscription_id: r.subscription_id.clone(),
                            consumer_id: user.clone(),
                        },
                    )
                    .await
                    .map_err(|_| rejected())?;
                let src = held.source.as_ref().ok_or_else(rejected)?;
                if &src.device_id != device
                    || src.channel_id != target.source_id
                    || src.profile_id != target.media_profile
                {
                    return Err(rejected());
                }
                until = held.expires_at_epoch_ms;
                Some(held)
            } else {
                None
            };
            let (lease, route) = control.output_allocation(&r.stream_id, held.as_ref())?;
            if held.is_none() {
                let live = store
                    .get_stream_session_owner(&r.stream_id)
                    .ok_or_else(rejected)?;
                let key = format!(
                    "live:{device}:{}:{}",
                    target.source_id, target.media_profile
                );
                if lease.constraints.get("device_id") != Some(device)
                    || lease.constraints.get("channel_id") != Some(&target.source_id)
                    || (live.input_key != key
                        && live.input_key != format!("session:{}:{key}", live.node_id))
                {
                    return Err(rejected());
                }
                until = self
                    .mqtt_live
                    .lock()
                    .get(&(r.stream_id.clone(), r.subscription_id.clone()))
                    .filter(|m| {
                        m.owner == user && m.lease == lease.lease_id && m.route == route.route_id
                    })
                    .map(|m| m.until)
                    .or_else(|| {
                        store
                            .playback_tickets_for_subscription(&r.stream_id, &r.subscription_id)
                            .into_iter()
                            .filter(|t| {
                                t.route_id == route.route_id
                                    && t.lease_id == lease.lease_id
                                    && t.playback_id.is_empty()
                                    && t.output_id.is_empty()
                                    && playback_control_owner_matches(t, &user, "")
                            })
                            .map(|t| t.expires_at_ms)
                            .max()
                    })
                    .ok_or_else(rejected)?;
            }
            if route.node_id != target.publisher || until <= now {
                return Err(rejected());
            }
            let node = control.publish_receiver(&target.publisher, &route.instance_id, true)?;
            let generation = control
                .publish_generation(&r.stream_id, &target.publisher, &route.instance_id)
                .await?;
            if probe {
                return Ok(
                    json!({"publish_id":id,"target_id":r.target_id,"publisher_instance_id":route.instance_id,"source_generation":generation,"expires_at_ms":until}),
                );
            }
            if r.publisher_instance_id != route.instance_id
                || r.source_generation != generation
                || r.expires_at_ms > until
                || if renew {
                    r.renew_until_ms > until
                } else {
                    r.expires_at_ms <= now
                }
            {
                return Err(rejected());
            }
            node
        } else {
            control.publish_receiver(&target.publisher, &r.publisher_instance_id, false)?
        };
        if r.receiver_instance_id.is_empty()
            || r.negotiation == 0
            || r.source_generation == 0
            || r.expires_at_ms > now + 30000
        {
            return Err(rejected());
        }
        let binding = PublishBinding {
            key: Some(PublishKey {
                publish_id: id.clone(),
                target_id: r.target_id.clone(),
                owner_digest: body_sha256(owner.as_bytes()),
                receiver: Some(NodeIdentity {
                    node_id: target.receiver.clone(),
                    instance_id: r.receiver_instance_id.clone(),
                    kind: NodeKind::Stream as i32,
                }),
            }),
            publisher: Some(identity.clone()),
            source_id: target.source_id.clone(),
            media_profile: target.media_profile.clone(),
            source_generation: r.source_generation,
            expires_at_ms: r.expires_at_ms,
        };
        let mut request = PublishOutputRequest {
            binding: Some(binding.clone()),
            stream_id: r.stream_id,
            subscription_id: r.subscription_id,
            ..Default::default()
        };
        if action != PublishOutputAction::Inspect {
            let claim_id = format!("publish-output:{id}");
            let hash = body_sha256(&request.encode_to_vec());
            let claim = repo
                .claim_http(
                    &claim_id,
                    owner,
                    id,
                    "stream.publish.output.binding",
                    &hash,
                    now + HTTP_IDEMPOTENCY_TTL_MS,
                    now,
                )
                .await?;
            if !matches!(claim, HttpCommandClaim::Completed { .. }) {
                let intent=base::serde_json::to_vec(&json!({"target_id":r.target_id,"publisher_instance_id":r.publisher_instance_id,"receiver_instance_id":r.receiver_instance_id,"expires_at_ms":r.expires_at_ms})).map_err(|_|unavailable())?;
                if let Err(e) = repo.complete_http(&claim_id, 200, &intent, now).await
                    && !matches!(e, GuardError::Conflict(_))
                {
                    return Err(e);
                }
            }
        }
        request.renew_until_ms = r.renew_until_ms;
        request.action = action as i32;
        request.negotiation = r.negotiation;
        request.subscription_expires_at_ms = until;
        let channel =
            base_rpc::connect_channel(self.streams.get(&target.publisher).ok_or_else(rejected)?)
                .await
                .map_err(|_| unavailable())?;
        if now_ms() >= deadline {
            return Err(unavailable());
        }
        let reply = PublishControlClient::new(channel)
            .publish_output(request)
            .await
            .map_err(|_| unavailable())?
            .into_inner();
        if reply.binding.as_ref() != Some(&binding)
            || reply
                .media
                .as_ref()
                .is_none_or(|m| m.negotiation != r.negotiation)
            || reply.observed_at_ms.abs_diff(now_ms()) > 3000
            || control.publish_receiver(&target.publisher, &r.publisher_instance_id, false)?
                != identity
        {
            return Err(unavailable());
        }
        let state = match reply.state() {
            PublishState::Reserved
                if action != PublishOutputAction::Stop
                    && reply
                        .media
                        .as_ref()
                        .is_some_and(|m| m.authorized_until_ms > now_ms()) =>
            {
                "reserved"
            }
            PublishState::Closed => "closed",
            PublishState::Expired => "expired",
            _ => return Err(unavailable()),
        };
        Ok(
            json!({"publish_id":id,"target_id":r.target_id,"publisher_instance_id":r.publisher_instance_id,"receiver_instance_id":r.receiver_instance_id,
            "source_generation":r.source_generation,"expires_at_ms":r.expires_at_ms,"observed_at_ms":reply.observed_at_ms,"state":state,"media":self.media(reply.media,reply.observed_at_ms,false)}),
        )
    }
}

pub(in crate::api::v2::http) async fn output(
    State(state): State<HttpState>,
    rtc: Option<Extension<Dispatch>>,
    catalog: Option<Extension<CatalogConnection>>,
    Json(input): Json<Output>,
) -> Result<Json<Value>, HttpError> {
    edge_request(state, rtc, catalog, input, false).await
}
pub(in crate::api::v2::http) async fn source(
    State(state): State<HttpState>,
    rtc: Option<Extension<Dispatch>>,
    catalog: Option<Extension<CatalogConnection>>,
    Query(input): Query<Output>,
) -> Result<Json<Value>, HttpError> {
    edge_request(state, rtc, catalog, input, true).await
}
async fn edge_request(
    state: HttpState,
    rtc: Option<Extension<Dispatch>>,
    catalog: Option<Extension<CatalogConnection>>,
    input: Output,
    probe: bool,
) -> Result<Json<Value>, HttpError> {
    let p = integration_principal::current()
        .filter(|p| p.scope == "streams:publish")
        .ok_or_else(rejected)?;
    let ctx = EdgeContext {
        store: state.api.store(),
        repo: state.commands.as_ref().ok_or_else(unavailable)?,
        owner: &p.integration_id,
        catalog: catalog.map(|c| c.0),
        deadline: now_ms() + 5000,
    };
    Ok(Json(
        rtc.ok_or_else(unavailable)?
            .0
            .edge(ctx, input, probe)
            .await?,
    ))
}

async fn execute(
    state: HttpState,
    rtc: Option<Extension<Dispatch>>,
    action: Action,
) -> Result<Json<Value>, HttpError> {
    let principal = integration_principal::current()
        .filter(|p| p.scope == "streams:publish")
        .ok_or_else(rejected)?;
    let repo = state.commands.as_ref().ok_or_else(unavailable)?;
    let dispatch = rtc.ok_or_else(unavailable)?.0;
    Ok(Json(
        dispatch
            .publication(
                &BusinessControl::new(state.api.store()),
                repo,
                &principal.integration_id,
                action,
                http_now_ms()? + 5000,
            )
            .await?,
    ))
}

pub(in crate::api::v2::http) async fn monitor(
    State(state): State<HttpState>,
    headers: HeaderMap,
    rtc: Option<Extension<Dispatch>>,
    Path((target_id, publish_id)): Path<(String, String)>,
) -> Result<Json<Value>, HttpError> {
    require_role(&state.auth, &headers, Role::Viewer)?;
    let dispatch = rtc.ok_or_else(unavailable)?.0;
    let target = dispatch
        .publish_targets
        .get(&target_id)
        .ok_or_else(rejected)?;
    let store = state.api.store();
    let receiver_instance_id = store
        .get_node(&target.receiver)
        .ok_or_else(unavailable)?
        .identity
        .instance_id;
    let result = dispatch
        .publication(
            &BusinessControl::new(store),
            state.commands.as_ref().ok_or_else(unavailable)?,
            &target.integration_id,
            Action::Query(Lookup {
                target_id,
                publish_id,
                receiver_instance_id,
            }),
            now_ms() + 5000,
        )
        .await?;
    Ok(Json(result))
}

pub(in crate::api::v2::http) async fn reserve(
    State(state): State<HttpState>,
    rtc: Option<Extension<Dispatch>>,
    Json(c): Json<Change>,
) -> Result<Json<Value>, HttpError> {
    execute(state, rtc, Action::Reserve(c)).await
}
pub(in crate::api::v2::http) async fn close(
    State(state): State<HttpState>,
    rtc: Option<Extension<Dispatch>>,
    Json(c): Json<Change>,
) -> Result<Json<Value>, HttpError> {
    execute(state, rtc, Action::Close(c)).await
}
pub(in crate::api::v2::http) async fn query(
    State(state): State<HttpState>,
    rtc: Option<Extension<Dispatch>>,
    Query(q): Query<Lookup>,
) -> Result<Json<Value>, HttpError> {
    execute(state, rtc, Action::Query(q)).await
}

pub(in crate::api::v2::http) fn field_schema(name: &str) -> Value {
    match name {
        "operation" => {
            json!({"type":"string","enum":["start","inspect","renew","stop"],"description":"边缘视频发布输出操作。","example":"start"})
        }
        "renew_until_ms" => {
            json!({"type":"integer","format":"int64","description":"当前协商续租截止时间，Unix 毫秒，最多延长到当前时间后 30 秒。","example":1700000030000_i64})
        }
        "negotiation" => {
            json!({"type":"integer","minimum":1,"description":"发布协商代次。","example":1})
        }
        "media" => {
            json!({"type":["object","null"],"description":"当前协商的媒体证据。无观测时为空。","properties":{
                "authorized_until_ms":{"type":"integer"},"negotiation":{"type":"integer"},"video_frames":{"type":"integer"},"video_bytes":{"type":"integer"},
                "connected":{"type":"boolean"},"receiving":{"type":"boolean"},"video_codec":{"type":"string"},
                "last_media_at_ms":{"type":"integer"},"first_decoded_at_ms":{"type":"integer"},"reason":{"type":"string"},
                "path":{"type":["string","null"]},"viewers":{"type":"array","items":{"type":"object","properties":{
                    "output_id":{"type":"string"},"connected":{"type":"boolean"},"negotiation":{"type":"integer"},"video_frames":{"type":"integer"},
                    "player_at":{"type":["integer","null"]},"player":{"type":["object","null"]}
                }}}
            }})
        }
        "state" => {
            json!({"type":"string","enum":["reserved","expired","closed"],"description":"仅表示预留状态，不代表已经收到媒体。"})
        }
        "source_generation" => {
            json!({"type":"integer","minimum":1,"description":"源媒体生命周期代次。","example":1})
        }
        "expires_at_ms" => {
            json!({"type":"integer","format":"int64","description":"预留截止时间，Unix 毫秒，预留时最多 30 秒。撤销沿用原值。","example":1700000020000_i64})
        }
        "observed_at_ms" => {
            json!({"type":"integer","format":"int64","description":"接收端观测到该状态的 Unix 毫秒时间。","example":1700000000000_i64})
        }
        "publish_id" => {
            json!({"type":"string","format":"uuid","description":"发布预留的稳定幂等标识。","example":mqtt_target_example("stream.publish.reserve")})
        }
        "target_id" => {
            json!({"type":"string","minLength":1,"maxLength":128,"description":"Guard 配置中的逻辑发布目标标识。","example":"public-edge"})
        }
        "receiver_instance_id" => {
            json!({"type":"string","minLength":1,"maxLength":128,"description":"目标 Stream 当前注册实例标识，用于拒绝旧实例。","example":"01993cfd-85d6-76cf-9922-d05238ecaa01"})
        }
        "publisher_instance_id" => {
            json!({"type":"string","minLength":1,"maxLength":128,"description":"边缘发布 Stream 当前注册实例标识。","example":"01993cfd-85d6-76cf-9922-d05238ecaa02"})
        }
        _ => {
            json!({"type":"string","minLength":1,"maxLength":128,"description":"发布绑定的逻辑标识。","example":format!("{name}-001")})
        }
    }
}

pub(in crate::api::v2::http) fn result_schema(path: &str) -> Value {
    let mut fields = openapi_request_fields("post", "/publications/reserve")
        .iter()
        .filter_map(|(k, required)| required.then_some(*k))
        .collect::<Vec<_>>();
    if path == "/publications/source" {
        fields.retain(|k| *k != "receiver_instance_id")
    } else {
        fields.extend(["observed_at_ms", "state", "media"]);
    }
    let properties = fields
        .iter()
        .map(|k| (k.to_string(), field_schema(k)))
        .collect::<base::serde_json::Map<_, _>>();
    json!({"type":"object","properties":properties,"required":fields,"additionalProperties":false})
}
