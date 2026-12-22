use crate::api::v2::control::BusinessControl;
use crate::api::v2::http::{
    HeaderMap, HttpError, HttpState, Json, RequestPrincipal, Role, issue_stream_output_ticket,
    require_role, require_write, require_write_with_token,
};
use axum::extract::{Path, State};
use base::serde::Deserialize;
use base::serde_json::{Value, json};
use gmv_protocol::session::onvif::v1::{
    DeviceTeardown, LiveState, LiveSubscription, SourceSelection, StartLiveRequest,
    SubscriptionRequest, onvif_live_client::OnvifLiveClient,
};

use super::{ConnectionExtension, connect, request, rpc_error};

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
    let (channel, instance) = connect(extension, &state, &node).await?;
    let mut client = OnvifLiveClient::new(channel);
    let reply = client
        .start_live(request(
            StartLiveRequest {
                subscription_id: payload.subscription_id,
                consumer_id: principal.username,
                source: Some(SourceSelection {
                    device_id: payload.device_id,
                    channel_id: payload.channel_id,
                    profile_id: payload.profile_id,
                    catalog_revision: payload.catalog_revision,
                }),
            },
            &instance,
        )?)
        .await
        .map_err(|error| rpc_error(error.code()))?
        .into_inner();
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
    let (channel, instance) = connect(extension, &state, &node).await?;
    let reply = OnvifLiveClient::new(channel)
        .renew_live(request(owner(subscription_id, &principal), &instance)?)
        .await
        .map_err(|error| rpc_error(error.code()))?
        .into_inner();
    let store = state.api.store();
    let output = if payload.open_output && reply.state == LiveState::Ready as i32 {
        let business = BusinessControl::new(state.api.store());
        let output = business
            .create_stream_output(
                &reply.subscription_id,
                &reply.stream_id,
                "fmp4",
                "",
                &reply.subscription_id,
            )
            .await?;
        Some(issue_stream_output_ticket(
            &state,
            output,
            &reply.subscription_id,
            &session_token,
            &principal,
        )?)
    } else {
        None
    };
    store.update_onvif_ticket_hold(
        &reply.stream_id,
        &reply.subscription_id,
        crate::api::v2::http::http_now_ms()?,
        reply.expires_at_epoch_ms,
    );
    Ok(Json(view(&reply, output)))
}

pub(super) async fn stop(
    State(state): State<HttpState>,
    Path((node, subscription_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Value>, HttpError> {
    let principal = require_write(&state.auth, &headers, Role::Viewer)?;
    let (channel, instance) = connect(extension, &state, &node).await?;
    let reply = OnvifLiveClient::new(channel)
        .stop_live(request(owner(subscription_id, &principal), &instance)?)
        .await
        .map_err(|error| rpc_error(error.code()))?
        .into_inner();
    let store = state.api.store();
    store.revoke_playback_tickets_for_subscription(&reply.stream_id, &reply.subscription_id);
    if store.get_lease(&reply.lease_id).is_some_and(|lease| {
        lease.resource_id == reply.stream_id
            && matches!(
                lease.state,
                crate::core::LeaseState::Allocated | crate::core::LeaseState::Confirmed
            )
    }) {
        let control = BusinessControl::new(store);
        control
            .release_stream_outputs(
                &reply.subscription_id,
                &reply.stream_id,
                &reply.subscription_id,
            )
            .await?;
    }
    Ok(Json(view(&reply, None)))
}

async fn query(
    extension: ConnectionExtension,
    state: &HttpState,
    node: &str,
    subscription_id: String,
    principal: &RequestPrincipal,
) -> Result<LiveSubscription, HttpError> {
    let (channel, instance) = connect(extension, state, node).await?;
    Ok(OnvifLiveClient::new(channel)
        .query_live(request(owner(subscription_id, principal), &instance)?)
        .await
        .map_err(|error| rpc_error(error.code()))?
        .into_inner())
}

pub(super) async fn outputs(
    State(state): State<HttpState>,
    Path((node, subscription_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Vec<crate::api::v2::model::StreamOutputSummary>>, HttpError> {
    let principal = require_role(&state.auth, &headers, Role::Viewer)?;
    let reply = query(extension, &state, &node, subscription_id, &principal).await?;
    if reply.state != LiveState::Ready as i32 {
        return Ok(Json(Vec::new()));
    }
    let mut outputs = BusinessControl::new(state.api.store())
        .list_stream_outputs_for_subscription(&reply.stream_id, Some(&reply.subscription_id))
        .await?;
    for output in &mut outputs {
        output.endpoint.clear();
    }
    Ok(Json(outputs))
}

pub(super) async fn close_output(
    State(state): State<HttpState>,
    Path((node, subscription_id, output_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Value>, HttpError> {
    let principal = require_write(&state.auth, &headers, Role::Viewer)?;
    let reply = query(extension, &state, &node, subscription_id, &principal).await?;
    if output_id != format!("out-fmp4-{}", reply.subscription_id) {
        return Err(HttpError::forbidden(
            "ONVIF output belongs to a different subscription",
        ));
    }
    state
        .api
        .store()
        .revoke_playback_tickets_for_subscription(&reply.stream_id, &reply.subscription_id);
    let closed = BusinessControl::new(state.api.store())
        .close_stream_output(&reply.subscription_id, &reply.stream_id, &output_id)
        .await?;
    Ok(Json(json!({ "closed": closed })))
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
