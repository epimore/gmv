use super::*;
use crate::api::v2::control::now_ms;
use crate::mqttc::RoutedCommand;
use gmv_protocol::{
    common::v1::{NodeIdentity, NodeKind},
    stream::v1::{
        PublishBinding, PublishKey, PublishState, publish_control_client::PublishControlClient,
    },
};
use prost::Message;

#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(super) struct Target {
    receiver: String,
    publisher: String,
    source_id: String,
    media_profile: String,
    integration_id: String,
}

impl Target {
    pub(super) fn valid(&self, id: &str, streams: &BTreeMap<String, RpcChannelConfig>) -> bool {
        streams.contains_key(&self.receiver)
            && self.publisher != self.receiver
            && [
                id,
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
                    || c.expires_at_ms <= now && reserve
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
        let state = match PublishState::try_from(reply.state) {
            Ok(PublishState::Reserved)
                if actual.expires_at_ms > now.max(observed)
                    && !matches!(action, Action::Close(_)) =>
            {
                "reserved"
            }
            Ok(PublishState::Expired) if actual.expires_at_ms <= observed => "expired",
            Ok(PublishState::Closed) => "closed",
            _ => return Err(unavailable()),
        };
        Ok(
            json!({"publish_id":id,"target_id":target_id,"receiver_instance_id":instance,
            "publisher_instance_id":publisher.instance_id,"source_generation":actual.source_generation,
            "expires_at_ms":actual.expires_at_ms,"observed_at_ms":observed,"state":state}),
        )
    }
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

pub(in crate::api::v2::http) fn result_schema() -> Value {
    let mut fields = openapi_request_fields("post", "/publications/reserve")
        .iter()
        .map(|(k, _)| *k)
        .collect::<Vec<_>>();
    fields.extend(["observed_at_ms", "state"]);
    let properties = fields
        .iter()
        .map(|k| (k.to_string(), field_schema(k)))
        .collect::<base::serde_json::Map<_, _>>();
    json!({"type":"object","properties":properties,"required":fields,"additionalProperties":false})
}
