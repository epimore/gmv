use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use base_rpc::RpcChannelConfig;
use gmv_protocol::avai::v1::{
    CancelTaskRequest, CancelTaskResponse, CreateTaskRequest, CreateTaskResponse,
    FinalizeImageUploadRequest, FinalizeImageUploadResponse, PrepareImageUploadRequest,
    PrepareImageUploadResponse, QueryCapabilitiesRequest, QueryCapabilitiesResponse,
    QueryTaskRequest, QueryTaskResponse, VideoTaskCoordinationRequest,
    avai_control_server::AvaiControl,
};
use gmv_protocol::common::v1::{Endpoint, EndpointMode, NodeIdentity, NodeKind, PageResponse};
use gmv_protocol::guard::v1::{NodeResourceSnapshot, RegisterNodeRequest};

use crate::{task::TaskManager, upload::UploadManager};

#[derive(Debug, Clone)]
pub struct AvaiGuardNode {
    pub guard_channel: RpcChannelConfig,
    pub identity: NodeIdentity,
    pub software_version: String,
    pub started_at_epoch_ms: i64,
    pub endpoints: Vec<Endpoint>,
    pub installation_id: String,
    pub host_id: String,
    pub takeover: bool,
}

impl AvaiGuardNode {
    pub fn new(
        node_id: impl Into<String>,
        instance_id: impl Into<String>,
        host: impl Into<String>,
        guard_endpoint: impl Into<String>,
        grpc_port: u32,
    ) -> Self {
        let host = host.into();
        Self {
            guard_channel: RpcChannelConfig::new(guard_endpoint.into()),
            identity: NodeIdentity {
                node_id: node_id.into(),
                instance_id: instance_id.into(),
                kind: NodeKind::Avai as i32,
            },
            software_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at_epoch_ms: 0,
            endpoints: vec![Endpoint {
                name: "grpc".to_string(),
                scheme: "grpc".to_string(),
                host,
                port: grpc_port,
                mode: EndpointMode::Single as i32,
                labels: HashMap::new(),
            }],
            installation_id: String::new(),
            host_id: String::new(),
            takeover: false,
        }
    }

    pub fn register_request(&self, snapshot: NodeResourceSnapshot) -> RegisterNodeRequest {
        RegisterNodeRequest {
            identity: Some(self.identity.clone()),
            software_version: self.software_version.clone(),
            started_at_epoch_ms: self.started_at_epoch_ms,
            endpoints: self.endpoints.clone(),
            capabilities: Vec::new(),
            startup_snapshot: Some(snapshot),
            host_metrics: None,
            zone: String::new(),
            takeover: self.takeover,
            config: self.config_summary(),
            installation_id: self.installation_id.clone(),
            host_id: self.host_id.clone(),
        }
    }

    fn config_summary(&self) -> HashMap<String, String> {
        HashMap::from([
            ("node_id".to_string(), self.identity.node_id.clone()),
            (
                "software_version".to_string(),
                self.software_version.clone(),
            ),
            (
                "endpoint_count".to_string(),
                self.endpoints.len().to_string(),
            ),
            ("installation_id".to_string(), self.installation_id.clone()),
            ("host_id".to_string(), self.host_id.clone()),
        ])
    }
}

#[derive(Clone)]
pub struct AvaiControlRpc {
    tasks: TaskManager,
    uploads: UploadManager,
}

impl AvaiControlRpc {
    pub fn new(tasks: TaskManager, uploads: UploadManager) -> Self {
        Self { tasks, uploads }
    }

    pub fn running_task_count(&self) -> usize {
        self.tasks.running_task_count()
    }

    pub async fn resource_snapshot(&self) -> NodeResourceSnapshot {
        self.tasks.resource_snapshot().await
    }
}

#[tonic::async_trait]
impl AvaiControl for AvaiControlRpc {
    async fn create_task(
        &self,
        request: tonic::Request<CreateTaskRequest>,
    ) -> Result<tonic::Response<CreateTaskResponse>, tonic::Status> {
        let request = request.into_inner();
        let capability = request.capability.clone();
        base::log::debug!(
            "avai_control.create_task, req: operation={:?}, task_id={}, capability={}, route_id={}, expected_avai={:?}, typed_source={}",
            request.operation,
            request.task_id,
            capability,
            request.route_id,
            request.expected_avai,
            request.source.is_some()
        );
        let task_id = request.task_id.clone();
        let route_id = request.route_id.clone();
        let response = self.tasks.create_task(request, now_epoch_ms()).await;
        if let Some(error) = &response.error {
            base::log::warn!(
                "Avai task rejected: action=ai_task, stage=create, outcome=rejected, task_id={}, capability={}, route_id={}, error_code={}",
                task_id,
                capability,
                route_id,
                error.code
            );
        } else {
            base::log::debug!(
                "Avai task create returned: action=ai_task, stage=create, outcome=existing, task_id={}, capability={}, route_id={}, state={}",
                task_id,
                capability,
                route_id,
                response.state
            );
        }
        Ok(tonic::Response::new(response))
    }

    async fn fence_video_task_submission(
        &self,
        request: tonic::Request<VideoTaskCoordinationRequest>,
    ) -> Result<tonic::Response<QueryTaskResponse>, tonic::Status> {
        self.tasks
            .fence_video_task_submission(request.into_inner())
            .await
            .map(tonic::Response::new)
    }

    async fn confirm_video_task_release(
        &self,
        request: tonic::Request<VideoTaskCoordinationRequest>,
    ) -> Result<tonic::Response<CancelTaskResponse>, tonic::Status> {
        self.tasks
            .confirm_video_task_release(request.into_inner())
            .await
            .map(tonic::Response::new)
    }

    async fn cancel_task(
        &self,
        request: tonic::Request<CancelTaskRequest>,
    ) -> Result<tonic::Response<CancelTaskResponse>, tonic::Status> {
        let request = request.into_inner();
        base::log::debug!("avai_control.cancel_task, req:{request:?}");
        let response = self.tasks.cancel_task(request).await;
        Ok(tonic::Response::new(response))
    }

    async fn query_task(
        &self,
        request: tonic::Request<QueryTaskRequest>,
    ) -> Result<tonic::Response<QueryTaskResponse>, tonic::Status> {
        let request = request.into_inner();
        base::log::debug!("avai_control.query_task, req:{request:?}");
        let response = self.tasks.query_task(request).await;
        Ok(tonic::Response::new(response))
    }

    async fn query_capabilities(
        &self,
        request: tonic::Request<QueryCapabilitiesRequest>,
    ) -> Result<tonic::Response<QueryCapabilitiesResponse>, tonic::Status> {
        let request = request.into_inner();
        base::log::debug!("avai_control.query_capabilities, req:{request:?}");
        let capabilities = self.tasks.capabilities().await;
        let response = QueryCapabilitiesResponse {
            image_inputs: self.tasks.provider.image_inputs(&capabilities).await,
            video_inputs: if self.tasks.video_enabled {
                self.tasks
                    .provider
                    .video_inputs(&capabilities, &self.tasks.encoded_codecs)
                    .await
            } else {
                Vec::new()
            },
            capabilities,
            page: Some(PageResponse::default()),
        };
        Ok(tonic::Response::new(response))
    }

    async fn prepare_image_upload(
        &self,
        request: tonic::Request<PrepareImageUploadRequest>,
    ) -> Result<tonic::Response<PrepareImageUploadResponse>, tonic::Status> {
        let response = self
            .uploads
            .prepare(request.into_inner(), now_epoch_ms())
            .await;
        Ok(tonic::Response::new(response))
    }

    async fn finalize_image_upload(
        &self,
        request: tonic::Request<FinalizeImageUploadRequest>,
    ) -> Result<tonic::Response<FinalizeImageUploadResponse>, tonic::Status> {
        let response = self
            .uploads
            .finalize(request.into_inner(), now_epoch_ms())
            .await;
        Ok(tonic::Response::new(response))
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "../../tests/unit/guard/mod.rs"]
mod tests;
