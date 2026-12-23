use std::collections::BTreeMap;
use std::path::PathBuf;

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use base::serde::{Deserialize, Serialize};
use base::serde_json::{Value, json};
use base_rpc::{RpcChannelConfig, RpcClientTlsConfig, TlsFileConfig};
use gmv_protocol::session::onvif::v1::{
    Device, DeviceRequest, DiscoverRequest, EnrollRequest, ListCredentialRefsRequest,
    ListDevicesRequest, MediaVersion, ProfileRebind, ProfileRebindSet, RefreshRequest,
    onvif_catalog_client::OnvifCatalogClient,
};
use prost::Message as _;
use tonic::Request;
use tonic::transport::Channel;

pub(crate) mod live;

use super::{
    HeaderMap, HttpError, HttpState, Json, Role, Router, StatusCode, require_role, require_write,
};
use crate::core::{ConnectionState, GuardError, GuardResult, NodeKind};

#[derive(Clone, Debug, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct OnvifCatalogConfig {
    ca_certificate: PathBuf,
    client_certificate: PathBuf,
    client_private_key: PathBuf,
    endpoints: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) media_origins: Vec<String>,
}

impl OnvifCatalogConfig {
    pub fn validate(&self) -> GuardResult<()> {
        if self.media_origins.iter().any(|value| {
            !url::Url::parse(value).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.origin().ascii_serialization() == *value
            })
        }) || self.endpoints.is_empty()
            || self.endpoints.values().any(|endpoint| {
                !url::Url::parse(endpoint).is_ok_and(|url| {
                    url.scheme() == "https"
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.path() == "/"
                        && url.query().is_none()
                        && url.fragment().is_none()
                })
            })
            || [
                &self.ca_certificate,
                &self.client_certificate,
                &self.client_private_key,
            ]
            .iter()
            .any(|path| path.as_os_str().is_empty())
        {
            return Err(GuardError::InvalidConfig(
                "invalid guard.http.onvif_catalog mTLS configuration".to_string(),
            ));
        }
        Ok(())
    }

    pub fn layer_state(&self) -> GuardResult<CatalogConnection> {
        let tls = base_rpc::load_client_tls_from_files(&TlsFileConfig {
            ca_certificate_path: Some(self.ca_certificate.clone()),
            client_certificate_path: Some(self.client_certificate.clone()),
            client_private_key_path: Some(self.client_private_key.clone()),
            ..TlsFileConfig::default()
        })
        .map_err(|_| {
            GuardError::InvalidConfig(
                "cannot load ONVIF catalog client TLS configuration".to_string(),
            )
        })?;
        Ok(CatalogConnection {
            tls,
            endpoints: self.endpoints.clone(),
        })
    }
}

#[derive(Clone)]
pub struct CatalogConnection {
    tls: RpcClientTlsConfig,
    endpoints: BTreeMap<String, String>,
}

impl std::fmt::Debug for CatalogConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CatalogConnection")
            .finish_non_exhaustive()
    }
}

impl CatalogConnection {
    pub(in crate::api::v2) async fn connect_live_analysis(
        &self,
        store: &crate::store::InMemoryGuardStore,
        node_id: &str,
    ) -> GuardResult<(Channel, String)> {
        self.connect(store, node_id).await.map_err(|error| {
            GuardError::user_visible(
                error.code,
                error.message.clone(),
                error.user_message.unwrap_or(error.message),
                error.retryable.unwrap_or(false),
                error.details,
            )
        })
    }

    async fn connect(
        &self,
        store: &crate::store::InMemoryGuardStore,
        node_id: &str,
    ) -> Result<(Channel, String), HttpError> {
        let endpoint = self.endpoints.get(node_id).ok_or_else(|| {
            HttpError::from(GuardError::NotFound(
                "ONVIF catalog endpoint not configured".to_string(),
            ))
        })?;
        let node = store
            .get_node(node_id)
            .filter(|node| {
                node.identity.kind == NodeKind::Session
                    && node
                        .config
                        .get("service")
                        .is_some_and(|value| value == "session-onvif")
                    && node
                        .capabilities
                        .iter()
                        .any(|value| value == "onvif.catalog")
            })
            .ok_or_else(|| {
                HttpError::from(GuardError::NotFound(
                    "ONVIF Session node is not registered".to_string(),
                ))
            })?;
        if node.connection != ConnectionState::Connected {
            return Err(rpc_error(tonic::Code::Unavailable));
        }
        let advertised = url::Url::parse(endpoint)
            .map_err(|_| HttpError::internal("invalid configured ONVIF endpoint"))?;
        let expected_port = advertised.port_or_known_default().map(u32::from);
        if !node.endpoints.iter().any(|value| {
            value.name == "onvif-catalog"
                && value.scheme == "grpcs"
                && Some(value.host.as_str()) == advertised.host_str()
                && Some(value.port) == expected_port
        }) {
            return Err(HttpError::forbidden(
                "ONVIF registered endpoint does not match the configured endpoint",
            ));
        }
        let mut config = RpcChannelConfig::new(endpoint);
        config.tls = Some(self.tls.clone());
        config.request_timeout = std::time::Duration::from_secs(28);
        let channel = base_rpc::connect_channel(&config)
            .await
            .map_err(|_| rpc_error(tonic::Code::Unavailable))?;
        Ok((channel, node.identity.instance_id))
    }
}

pub(super) const LIVE_START: &str = "/onvif/session-nodes/{node_id}/live";
pub(super) const LIVE_RENEW: &str = "/onvif/session-nodes/{node_id}/live/{subscription_id}/renew";
pub(super) const LIVE_STOP: &str = "/onvif/session-nodes/{node_id}/live/{subscription_id}/stop";
pub(super) const LIVE_OUTPUTS: &str =
    "/onvif/session-nodes/{node_id}/live/{subscription_id}/outputs";
pub(super) const LIVE_OUTPUT_CLOSE: &str =
    "/onvif/session-nodes/{node_id}/live/{subscription_id}/outputs/{output_id}/close";

pub(super) fn live_router() -> Router<HttpState> {
    Router::new()
        .route(LIVE_START, post(live::start))
        .route(LIVE_RENEW, post(live::renew))
        .route(LIVE_STOP, post(live::stop))
        .route(LIVE_OUTPUTS, get(live::outputs))
        .route(LIVE_OUTPUT_CLOSE, post(live::close_output))
}

pub(super) fn router() -> Router<HttpState> {
    live_router()
        .route("/onvif/openapi.json", get(openapi))
        .route("/onvif/session-nodes/{node_id}/discover", get(discover))
        .route(
            "/onvif/session-nodes/{node_id}/credential-refs",
            get(credential_refs),
        )
        .route(
            "/onvif/session-nodes/{node_id}/devices",
            get(list_devices).post(enroll),
        )
        .route(
            "/onvif/session-nodes/{node_id}/devices/{device_id}",
            get(get_device),
        )
        .route(
            "/onvif/session-nodes/{node_id}/devices/{device_id}/refresh",
            post(refresh),
        )
}

type ConnectionExtension = Option<axum::Extension<CatalogConnection>>;

async fn connect(
    extension: ConnectionExtension,
    state: &HttpState,
    node_id: &str,
) -> Result<(Channel, String), HttpError> {
    let connection = extension.ok_or_else(|| {
        HttpError::from(GuardError::NotFound(
            "ONVIF catalog is not configured".to_string(),
        ))
    })?;
    connection.connect(&state.api.store(), node_id).await
}

pub(in crate::api::v2) fn live_analysis_request<T>(
    message: T,
    instance: &str,
) -> GuardResult<Request<T>> {
    request(message, instance)
        .map_err(|_| GuardError::InvalidIdentity("invalid ONVIF Session instance".into()))
}

fn request<T>(message: T, instance: &str) -> Result<Request<T>, HttpError> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "x-gmv-onvif-instance",
        instance
            .parse()
            .map_err(|_| HttpError::internal("invalid ONVIF node instance"))?,
    );
    Ok(request)
}

#[derive(Deserialize, Default)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct DiscoveryQuery {
    #[serde(default)]
    interface_address: String,
}

async fn discover(
    State(state): State<HttpState>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    extension: ConnectionExtension,
    Query(query): Query<DiscoveryQuery>,
) -> Result<Json<Value>, HttpError> {
    require_role(&state.auth, &headers, Role::Admin)?;
    let (channel, instance) = connect(extension, &state, &node_id).await?;
    let mut client = OnvifCatalogClient::new(channel);
    let result = client
        .discover(request(
            DiscoverRequest {
                interface_address: query.interface_address,
            },
            &instance,
        )?)
        .await
        .map_err(|status| rpc_error(status.code()))?
        .into_inner();
    let candidates: Vec<_> = result
        .candidates
        .into_iter()
        .map(|candidate| {
            json!({
                "endpoint_reference": candidate.endpoint_reference,
                "device_service_addresses": candidate.device_service_addresses,
            })
        })
        .collect();
    Ok(Json(
        json!({ "candidates": candidates, "interface_addresses": result.interface_addresses }),
    ))
}

async fn credential_refs(
    State(state): State<HttpState>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Value>, HttpError> {
    require_role(&state.auth, &headers, Role::Admin)?;
    let (channel, instance) = connect(extension, &state, &node_id).await?;
    let mut client = OnvifCatalogClient::new(channel);
    let response = client
        .list_credential_refs(request(ListCredentialRefsRequest {}, &instance)?)
        .await
        .map_err(|status| rpc_error(status.code()))?
        .into_inner();
    Ok(Json(json!({ "credential_refs": response.credential_refs })))
}

#[derive(Serialize)]
#[serde(crate = "base::serde")]
struct DeviceView {
    device_id: String,
    manufacturer: String,
    model: String,
    firmware: String,
    revision: i64,
    verified_at_epoch_ms: i64,
    stale: bool,
    media_version: &'static str,
    channels: Vec<Value>,
}

impl From<Device> for DeviceView {
    fn from(device: Device) -> Self {
        Self {
            device_id: device.device_id,
            manufacturer: device.manufacturer,
            model: device.model,
            firmware: device.firmware,
            revision: device.revision,
            verified_at_epoch_ms: device.verified_at_epoch_ms,
            stale: device.stale,
            media_version: match MediaVersion::try_from(device.media_version) {
                Ok(MediaVersion::Media1) => "media1",
                Ok(MediaVersion::Media2) => "media2",
                _ => "unknown",
            },
            channels: device.channels.into_iter().map(|channel| {
                let profiles: Vec<_> = channel.profiles.into_iter().map(|profile| json!({
                    "profile_id": profile.profile_id, "name": profile.name, "encoding": profile.encoding,
                    "width": profile.width, "height": profile.height, "frame_rate": profile.frame_rate,
                    "bitrate_kbps": profile.bitrate_kbps, "video_source_config_id": profile.video_source_config_id,
                    "video_encoder_config_id": profile.video_encoder_config_id,
                })).collect();
                json!({"channel_id": channel.channel_id, "profiles": profiles})
            }).collect(),
        }
    }
}

async fn list_devices(
    State(state): State<HttpState>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<Vec<DeviceView>>, HttpError> {
    require_role(&state.auth, &headers, Role::Viewer)?;
    let (channel, instance) = connect(extension, &state, &node_id).await?;
    let mut client = OnvifCatalogClient::new(channel);
    let result = client
        .list_devices(request(ListDevicesRequest {}, &instance)?)
        .await
        .map_err(|status| rpc_error(status.code()))?
        .into_inner();
    Ok(Json(
        result.devices.into_iter().map(DeviceView::from).collect(),
    ))
}

async fn get_device(
    State(state): State<HttpState>,
    Path((node_id, device_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
) -> Result<Json<DeviceView>, HttpError> {
    require_role(&state.auth, &headers, Role::Viewer)?;
    let (channel, instance) = connect(extension, &state, &node_id).await?;
    let mut client = OnvifCatalogClient::new(channel);
    let response = client
        .get_device(request(DeviceRequest { device_id }, &instance)?)
        .await
        .map_err(|status| rpc_error(status.code()))?
        .into_inner();
    Ok(Json(response.into()))
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct Enrollment {
    device_service_address: String,
    credential_ref: String,
}

async fn enroll(
    State(state): State<HttpState>,
    Path(node_id): Path<String>,
    headers: HeaderMap,
    extension: ConnectionExtension,
    Json(payload): Json<Enrollment>,
) -> Result<Json<DeviceView>, HttpError> {
    require_write(&state.auth, &headers, Role::Admin)?;
    let (channel, instance) = connect(extension, &state, &node_id).await?;
    let mut client = OnvifCatalogClient::new(channel);
    let response = client
        .enroll(request(
            EnrollRequest {
                device_service_address: payload.device_service_address,
                credential_ref: payload.credential_ref,
            },
            &instance,
        )?)
        .await
        .map_err(|status| rpc_error(status.code()))?
        .into_inner();
    Ok(Json(response.into()))
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct RebindConfirmation {
    profile_id: String,
    previous_channel_id: String,
    new_channel_id: String,
}

impl From<RebindConfirmation> for ProfileRebind {
    fn from(value: RebindConfirmation) -> Self {
        Self {
            profile_id: value.profile_id,
            previous_channel_id: value.previous_channel_id,
            new_channel_id: value.new_channel_id,
        }
    }
}

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct RefreshPayload {
    expected_revision: i64,
    confirm_rebind: Option<RebindConfirmation>,
    #[serde(default)]
    confirm_rebinds: Vec<RebindConfirmation>,
    #[serde(default)]
    device_service_address: String,
}

async fn refresh(
    State(state): State<HttpState>,
    Path((node_id, device_id)): Path<(String, String)>,
    headers: HeaderMap,
    extension: ConnectionExtension,
    Json(payload): Json<RefreshPayload>,
) -> Result<Json<DeviceView>, HttpError> {
    require_write(&state.auth, &headers, Role::Admin)?;
    let (channel, instance) = connect(extension, &state, &node_id).await?;
    let mut client = OnvifCatalogClient::new(channel);
    let response = client
        .refresh(request(
            RefreshRequest {
                device_id,
                expected_revision: payload.expected_revision,
                device_service_address: payload.device_service_address,
                confirm_rebind: payload.confirm_rebind.map(Into::into),
                confirm_rebinds: payload
                    .confirm_rebinds
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            },
            &instance,
        )?)
        .await
        .map_err(|status| {
            if status.code() == tonic::Code::FailedPrecondition
                && !status.details().is_empty()
                && let Ok(changes) = ProfileRebindSet::decode(status.details())
            {
                return HttpError {
                    status: StatusCode::CONFLICT,
                    code: "onvif_profile_rebind_required".to_string(),
                    message: "ONVIF profile source changed".to_string(),
                    user_message: Some("档位的视频源已变更，需要管理员确认".to_string()),
                    retryable: Some(false),
                    details: [(
                        "changes".to_owned(),
                        base::serde_json::Value::Array(
                            changes
                                .changes
                                .iter()
                                .map(|change| {
                                    base::serde_json::json!({
                                        "profile_id": change.profile_id,
                                        "previous_channel_id": change.previous_channel_id,
                                        "new_channel_id": change.new_channel_id,
                                    })
                                })
                                .collect(),
                        )
                        .to_string(),
                    )]
                    .into(),
                };
            }
            rpc_error(status.code())
        })?
        .into_inner();
    Ok(Json(response.into()))
}

pub(super) fn rpc_error(code: tonic::Code) -> HttpError {
    use tonic::Code;
    let (status, error_code, message, retryable) = match code {
        Code::InvalidArgument => (
            StatusCode::BAD_REQUEST,
            "onvif_invalid_request",
            "ONVIF 请求参数无效",
            false,
        ),
        Code::NotFound => (
            StatusCode::NOT_FOUND,
            "onvif_not_found",
            "ONVIF 设备或节点不存在",
            false,
        ),
        Code::PermissionDenied | Code::Unauthenticated => (
            StatusCode::FORBIDDEN,
            "onvif_access_denied",
            "ONVIF 节点、设备或地址未授权",
            false,
        ),
        Code::AlreadyExists | Code::Aborted => (
            StatusCode::CONFLICT,
            "onvif_catalog_conflict",
            "ONVIF 登记或目录有冲突，请检查设备及当前目录",
            false,
        ),
        Code::FailedPrecondition => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "onvif_device_rejected",
            "ONVIF 设备验证失败，请检查凭据、时间和通道档位映射",
            false,
        ),
        Code::ResourceExhausted => (
            StatusCode::TOO_MANY_REQUESTS,
            "onvif_capacity",
            "ONVIF 节点已达到请求或目录容量",
            true,
        ),
        Code::DeadlineExceeded => (
            StatusCode::GATEWAY_TIMEOUT,
            "node_rpc_timeout",
            "ONVIF 请求超时",
            true,
        ),
        Code::Unimplemented => (
            StatusCode::NOT_IMPLEMENTED,
            "onvif_unsupported",
            "设备不支持所需的 ONVIF 操作",
            false,
        ),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "node_rpc_unavailable",
            "ONVIF 节点或设备不可达，请检查进程、网络和证书",
            true,
        ),
    };
    HttpError {
        status,
        code: error_code.to_string(),
        message: error_code.to_string(),
        user_message: Some(message.to_string()),
        retryable: Some(retryable),
        details: BTreeMap::new(),
    }
}

pub(super) fn append_live_business_contract(contract: &mut Value) {
    let onvif: Value = base::serde_json::from_str(include_str!("onvif-openapi.json"))
        .expect("ONVIF OpenAPI must be valid");
    for name in [
        "LivePreview",
        "PreviewOutput",
        "StartPreview",
        "RenewPreview",
        "Error",
    ] {
        contract["components"]["schemas"][name] = onvif["components"]["schemas"][name].clone();
    }
    for (path, method, action) in [
        (LIVE_START, "post", "stream.start"),
        (LIVE_RENEW, "post", "stream.output.create"),
        (LIVE_STOP, "post", "stream.release"),
        (LIVE_OUTPUTS, "get", "stream.output.list"),
        (LIVE_OUTPUT_CLOSE, "post", "stream.output.close"),
    ] {
        let mut definition = onvif["paths"][format!("/api/v2{path}")].clone();
        let operation = &mut definition[method];
        let http_method = if method == "post" {
            axum::http::Method::POST
        } else {
            axum::http::Method::GET
        };
        operation["x-gmv-required-scope"] = json!(super::open_business_scope(&http_method, path));
        operation["x-gmv-business-action"] = json!(action);
        operation["tags"] = json!(["预览与回放"]);
        operation["security"] = json!([{
            "GmvAccessKey": [], "GmvTimestamp": [], "GmvNonce": [], "GmvContentSha256": [], "GmvSignature": []
        }]);
        if method == "post" {
            operation["parameters"] = json!([{
                "name": super::REQUEST_ID_HEADER, "in": "header", "required": true,
                "schema": { "type": "string" }
            }]);
        }
        operation
            .as_object_mut()
            .expect("ONVIF path operation must be valid")
            .remove("x-required-role");
        contract["paths"][format!("/openapi/v1{path}")] = definition;
    }
}

async fn openapi(
    State(state): State<HttpState>,
    headers: HeaderMap,
) -> Result<Json<Value>, HttpError> {
    require_role(&state.auth, &headers, Role::Admin)?;
    let contract = base::serde_json::from_str(include_str!("onvif-openapi.json"))
        .map_err(|_| HttpError::internal("invalid embedded ONVIF management OpenAPI document"))?;
    Ok(Json(contract))
}
