use crate::api::v2::control::BusinessControl;
use crate::api::v2::http::{
    HeaderMap, HttpError, HttpState, Json, RequestPrincipal, Role, issue_stream_output_ticket,
    require_role, require_write, require_write_with_token,
};
use crate::api::v2::model::StreamOutputSummary;
use axum::extract::{Path, State};
use base::serde::Deserialize;
use base::serde_json::{Value, json};
use gmv_protocol::session::onvif::v1::{
    DeviceTeardown, LiveState, LiveSubscription, SourceSelection, StartLiveRequest,
    SubscriptionRequest, onvif_live_client::OnvifLiveClient,
};

use super::{CatalogConnection, ConnectionExtension, request, rpc_error};
use crate::core::GuardError;
use crate::store::InMemoryGuardStore;

#[derive(Deserialize, base::serde::Serialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(super) struct StartPreview {
    subscription_id: String,
    device_id: String,
    channel_id: String,
    profile_id: String,
    catalog_revision: i64,
}

pub(super) async fn start(
    State(state): State<HttpState>,
    Path(node): Path<String>,
    headers: HeaderMap,
    extension: ConnectionExtension,
    Json(payload): Json<StartPreview>,
) -> Result<Json<Value>, HttpError> {
    let (_, principal) = require_write_with_token(&state.auth, &headers, Role::Viewer)?;
    if uuid::Uuid::parse_str(&payload.subscription_id).is_err() {
        return Err(HttpError::bad_request(
            "invalid ONVIF subscription identifier",
        ));
    }
    let repository = state
        .commands
        .as_ref()
        .ok_or_else(|| HttpError::internal("command repository is not configured"))?;
    let operation_scope = format!("onvif:{}", principal.username);
    let command_id =
        crate::store::command::http_command_id(&operation_scope, &payload.subscription_id);
    let request_body = base::serde_json::to_vec(&(&node, &payload))
        .map_err(|_| HttpError::internal("cannot encode ONVIF preview request"))?;
    let request_hash = crate::integration::hmac::body_sha256(&request_body);
    let now = crate::api::v2::http::http_now_ms()?;
    let claim = repository
        .claim_http(
            &command_id,
            &operation_scope,
            &payload.subscription_id,
            "onvif.ui.preview",
            &request_hash,
            now + crate::api::v2::http::HTTP_IDEMPOTENCY_TTL_MS,
            now,
        )
        .await?;
    let control = LiveControl::from_http(extension, &state)?;
    let reply = control.start(&node, payload, principal.username).await?;
    let value = view(&reply, None);
    let data = base::serde_json::to_vec(&value)
        .map_err(|_| HttpError::internal("cannot encode ONVIF preview response"))?;
    if !matches!(
        claim,
        crate::store::command::HttpCommandClaim::Completed { .. }
    ) && let Err(error) = repository
        .complete_http(
            &command_id,
            200,
            &data,
            crate::api::v2::http::http_now_ms()?,
        )
        .await
        && !matches!(error, crate::core::GuardError::Conflict(_))
    {
        return Err(error.into());
    }
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(super) struct RenewPreview {
    #[serde(default)]
    open_output: bool,
}

pub(super) async fn renew(
    State(state): State<HttpState>,
    Path((node, subscription_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
    Json(payload): Json<RenewPreview>,
) -> Result<Json<Value>, HttpError> {
    let (session_token, principal) = require_write_with_token(&state.auth, &headers, Role::Viewer)?;
    let control = LiveControl::from_http(extension, &state)?;
    let reply = control
        .renew(&node, owner(subscription_id, &principal))
        .await?;
    let output = if payload.open_output && reply.state == LiveState::Ready as i32 {
        let output = control.open_output(&reply, "fmp4", "").await?;
        Some(issue_stream_output_ticket(
            &control.store,
            &state.auth,
            output,
            &reply.subscription_id,
            &session_token,
            &principal,
            Some(&reply),
        )?)
    } else {
        None
    };
    Ok(Json(view(&reply, output)))
}

pub(super) async fn stop(
    State(state): State<HttpState>,
    Path((node, subscription_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Value>, HttpError> {
    let principal = require_write(&state.auth, &headers, Role::Viewer)?;
    let reply = LiveControl::from_http(extension, &state)?
        .stop(&node, owner(subscription_id, &principal))
        .await?;
    Ok(Json(view(&reply, None)))
}

pub(super) async fn outputs(
    State(state): State<HttpState>,
    Path((node, subscription_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Vec<crate::api::v2::model::StreamOutputSummary>>, HttpError> {
    let principal = require_role(&state.auth, &headers, Role::Viewer)?;
    let control = LiveControl::from_http(extension, &state)?;
    let reply = control
        .query(&node, owner(subscription_id, &principal))
        .await?;
    Ok(Json(control.outputs(&reply).await?))
}

pub(super) async fn close_output(
    State(state): State<HttpState>,
    Path((node, subscription_id, output_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Value>, HttpError> {
    let principal = require_write(&state.auth, &headers, Role::Viewer)?;
    let control = LiveControl::from_http(extension, &state)?;
    let reply = control
        .query(&node, owner(subscription_id, &principal))
        .await?;
    let closed = control.close_output(&reply, &output_id).await?;
    Ok(Json(json!({ "closed": closed })))
}

pub(crate) async fn execute_mqtt(
    connection: Option<CatalogConnection>,
    store: InMemoryGuardStore,
    auth: Option<&crate::auth::AuthState>,
    command: &crate::mqttc::mapping::RoutedCommand,
    consumer_id: String,
) -> crate::core::GuardResult<Value> {
    use base::serde_json::from_value;

    #[derive(Deserialize)]
    #[serde(crate = "base::serde", deny_unknown_fields)]
    struct MqttStart {
        protocol: String,
        session_node_id: String,
        subscription_id: String,
        channel_id: String,
        profile_id: String,
        catalog_revision: i64,
    }

    #[derive(Deserialize)]
    #[serde(crate = "base::serde", deny_unknown_fields)]
    struct MqttSubscription {
        protocol: String,
        session_node_id: String,
        output_type: Option<String>,
        output_id: Option<String>,
        audio_codec: Option<String>,
    }

    let connection = connection
        .ok_or_else(|| GuardError::NotFound("ONVIF catalog is not configured".to_owned()))?;
    let control = LiveControl { connection, store };
    let result: Result<Value, HttpError> = async {
        if command.target.trim().is_empty() {
            return Err(HttpError::bad_request("ONVIF command target is required"));
        }
        if command.action.as_str() == "stream.start" {
            let payload: MqttStart = from_value(command.payload.clone())
                .map_err(|_| HttpError::bad_request("invalid ONVIF MQTT start payload"))?;
            if payload.protocol != "onvif" || payload.session_node_id.trim().is_empty() {
                return Err(HttpError::bad_request("unsupported MQTT source protocol"));
            }
            let reply = control.start(&payload.session_node_id, StartPreview {
                subscription_id: payload.subscription_id,
                device_id: command.target.clone(),
                channel_id: payload.channel_id,
                profile_id: payload.profile_id,
                catalog_revision: payload.catalog_revision,
            }, consumer_id).await?;
            return Ok(view(&reply, None));
        }
        let payload: MqttSubscription = from_value(command.payload.clone())
            .map_err(|_| HttpError::bad_request("invalid ONVIF MQTT subscription payload"))?;
        if payload.protocol != "onvif" || uuid::Uuid::parse_str(&command.target).is_err() {
            return Err(HttpError::bad_request("invalid ONVIF MQTT subscription target"));
        }
        let action = command.action.as_str();
        if (action != "stream.output.create"
            && (command.payload.get("output_type").is_some() || command.payload.get("audio_codec").is_some()))
            || (action != "stream.output.close" && command.payload.get("output_id").is_some())
            || command.payload.get("audio_codec").is_some_and(Value::is_null)
            || payload.session_node_id.trim().is_empty()
        {
            return Err(HttpError::bad_request("unexpected ONVIF MQTT subscription fields"));
        }
        let owner = SubscriptionRequest {
            subscription_id: command.target.clone(),
            consumer_id: consumer_id.clone(),
        };
        let node = &payload.session_node_id;
        match command.action.as_str() {
            "stream.renew" => Ok(view(&control.renew(node, owner).await?, None)),
            "stream.release" => Ok(view(&control.stop(node, owner).await?, None)),
            "stream.output.create" => {
                let format = payload.output_type.as_deref()
                    .ok_or_else(|| HttpError::bad_request("ONVIF output_type is required"))?;
                let auth = auth.ok_or_else(|| HttpError::internal("MQTT playback authentication is unavailable"))?;
                let reply = control.query(node, owner).await?;
                let output = control.open_output(&reply, format, payload.audio_codec.as_deref().unwrap_or_default()).await?;
                let output = issue_stream_output_ticket(
                    &control.store, auth, output, &reply.subscription_id, "",
                    &RequestPrincipal { username: consumer_id, role: Role::Viewer, ui_session: None },
                    Some(&reply),
                )?;
                Ok(base::serde_json::to_value(output)
                    .map_err(|_| HttpError::internal("cannot encode ONVIF output"))?)
            }
            "stream.output.list" => {
                let reply = control.query(node, owner).await?;
                let outputs = control.outputs(&reply).await?;
                Ok(base::serde_json::to_value(outputs)
                    .map_err(|_| HttpError::internal("cannot encode ONVIF outputs"))?)
            }
            "stream.output.close" => {
                let output_id = payload.output_id.as_deref()
                    .ok_or_else(|| HttpError::bad_request("ONVIF output_id is required"))?;
                let reply = control.query(node, owner).await?;
                Ok(json!({ "closed": control.close_output(&reply, output_id).await?, "output_id": output_id }))
            }
            _ => Err(HttpError::bad_request("unsupported ONVIF MQTT operation")),
        }
    }.await;
    result.map_err(|error| match error.status {
        super::StatusCode::BAD_REQUEST => GuardError::InvalidConfig(error.message),
        super::StatusCode::FORBIDDEN => GuardError::InvalidIdentity(error.message),
        super::StatusCode::NOT_FOUND => GuardError::NotFound(error.message),
        _ => GuardError::user_visible(
            error.code,
            error.message.clone(),
            error.user_message.unwrap_or(error.message),
            error.retryable.unwrap_or(false),
            error.details,
        ),
    })
}

pub(in crate::api::v2::http) struct LiveControl {
    pub(in crate::api::v2::http) connection: CatalogConnection,
    pub(in crate::api::v2::http) store: InMemoryGuardStore,
}

impl LiveControl {
    fn from_http(extension: ConnectionExtension, state: &HttpState) -> Result<Self, HttpError> {
        let connection = extension
            .ok_or_else(|| {
                HttpError::from(GuardError::NotFound(
                    "ONVIF catalog is not configured".to_owned(),
                ))
            })?
            .0;
        Ok(Self {
            connection,
            store: state.api.store(),
        })
    }

    async fn start(
        &self,
        node: &str,
        payload: StartPreview,
        consumer_id: String,
    ) -> Result<LiveSubscription, HttpError> {
        let (channel, instance) = self.connection.connect(&self.store, node).await?;
        let expected = payload.subscription_id.clone();
        let response = OnvifLiveClient::new(channel)
            .start_live(request(
                StartLiveRequest {
                    subscription_id: payload.subscription_id,
                    consumer_id,
                    source: Some(SourceSelection {
                        device_id: payload.device_id,
                        channel_id: payload.channel_id,
                        profile_id: payload.profile_id,
                        catalog_revision: payload.catalog_revision,
                    }),
                },
                &instance,
            )?)
            .await;
        subscription_reply(response, &expected)
    }

    pub(in crate::api::v2::http) async fn query(
        &self,
        node: &str,
        owner: SubscriptionRequest,
    ) -> Result<LiveSubscription, HttpError> {
        let (channel, instance) = self.connection.connect(&self.store, node).await?;
        let expected = owner.subscription_id.clone();
        let response = OnvifLiveClient::new(channel)
            .query_live(request(owner, &instance)?)
            .await;
        subscription_reply(response, &expected)
    }

    async fn renew(
        &self,
        node: &str,
        owner: SubscriptionRequest,
    ) -> Result<LiveSubscription, HttpError> {
        let (channel, instance) = self.connection.connect(&self.store, node).await?;
        let expected = owner.subscription_id.clone();
        let response = OnvifLiveClient::new(channel)
            .renew_live(request(owner, &instance)?)
            .await;
        let reply = subscription_reply(response, &expected)?;
        self.store.update_onvif_ticket_hold(
            &reply.stream_id,
            &reply.subscription_id,
            crate::api::v2::http::http_now_ms()?,
            reply.expires_at_epoch_ms,
        );
        Ok(reply)
    }

    async fn stop(
        &self,
        node: &str,
        owner: SubscriptionRequest,
    ) -> Result<LiveSubscription, HttpError> {
        let (channel, instance) = self.connection.connect(&self.store, node).await?;
        let expected = owner.subscription_id.clone();
        let response = OnvifLiveClient::new(channel)
            .stop_live(request(owner, &instance)?)
            .await;
        subscription_reply(response, &expected)
    }

    async fn open_output(
        &self,
        reply: &LiveSubscription,
        format: &str,
        audio_codec: &str,
    ) -> Result<StreamOutputSummary, HttpError> {
        if reply.state != LiveState::Ready as i32 {
            return Err(rpc_error(tonic::Code::FailedPrecondition));
        }
        let control = BusinessControl::new(self.store.clone());
        Ok(control
            .create_stream_output_until(
                &reply.subscription_id,
                &reply.stream_id,
                format,
                audio_codec,
                &reply.subscription_id,
                Some(reply),
            )
            .await?)
    }

    async fn outputs(
        &self,
        reply: &LiveSubscription,
    ) -> Result<Vec<StreamOutputSummary>, HttpError> {
        if reply.state != LiveState::Ready as i32 {
            return Ok(Vec::new());
        }
        Ok(BusinessControl::new(self.store.clone())
            .bound_outputs(&reply.stream_id, None, Some(reply))
            .await?)
    }

    async fn close_output(
        &self,
        reply: &LiveSubscription,
        output_id: &str,
    ) -> Result<bool, HttpError> {
        BusinessControl::new(self.store.clone())
            .close_bound_output(
                &reply.subscription_id,
                &reply.stream_id,
                output_id,
                Some(reply),
            )
            .await
            .map_err(|error| match error {
                GuardError::InvalidIdentity(message) => HttpError::forbidden(message),
                other => other.into(),
            })
    }
}

fn subscription_reply(
    response: Result<tonic::Response<LiveSubscription>, tonic::Status>,
    expected: &str,
) -> Result<LiveSubscription, HttpError> {
    let reply = response
        .map_err(|error| rpc_error(error.code()))?
        .into_inner();
    if reply.subscription_id != expected {
        return Err(rpc_error(tonic::Code::FailedPrecondition));
    }
    Ok(reply)
}

fn owner(subscription_id: String, principal: &RequestPrincipal) -> SubscriptionRequest {
    SubscriptionRequest {
        subscription_id,
        consumer_id: principal.username.clone(),
    }
}

fn view(
    reply: &LiveSubscription,
    output: Option<crate::api::v2::model::StreamOutputSummary>,
) -> Value {
    let state = match LiveState::try_from(reply.state) {
        Ok(LiveState::Starting) => "starting",
        Ok(LiveState::Ready) => "ready",
        Ok(LiveState::Stopped) => "stopped",
        _ => "failed",
    };
    let device_teardown = match DeviceTeardown::try_from(reply.device_teardown) {
        Ok(DeviceTeardown::Confirmed) => Some("confirmed"),
        Ok(DeviceTeardown::Unconfirmed) => Some("unconfirmed"),
        _ => None,
    };
    json!({
        "subscription_id": reply.subscription_id,
        "device_teardown": device_teardown,
        "stream_id": reply.stream_id,
        "stream_node_id": reply.stream_node_id,
        "state": state,
        "codec": reply.codec,
        "expires_at_ms": reply.expires_at_epoch_ms,
        "output": output,
    })
}
