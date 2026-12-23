#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct DeviceSummary {
    pub device_id: String,
    pub name: String,
    pub session_node_id: String,
    pub channels: Vec<String>,
    pub online: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, base::serde::Serialize, base::serde::Deserialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
pub enum StreamSummaryState {
    Running,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize, base::serde::Deserialize)]
#[serde(crate = "base::serde")]
pub struct StreamSummary {
    pub stream_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub node_id: String,
    pub instance_id: String,
    pub lease_id: String,
    pub route_id: String,
    pub endpoint: String,
    pub video_codec: String,
    pub audio_codec: String,
    #[serde(default)]
    pub mime_codec: String,
    #[serde(default)]
    pub broadcast_profile: String,
    #[serde(default)]
    pub requested_stream_profile: String,
    #[serde(default)]
    pub effective_stream_profile: String,
    #[serde(default)]
    pub stream_profile_verification: String,
    pub subscription_id: String,
    pub session_node_id: String,
    pub session_instance_id: String,
    pub playback_id: String,
    pub playback_generation: u64,
    pub playback_start_time_sec: u32,
    pub playback_end_time_sec: u32,
    pub state: StreamSummaryState,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize, base::serde::Deserialize)]
#[serde(crate = "base::serde")]
pub struct BroadcastTargetSummary {
    pub target_key: String,
    pub device_id: String,
    pub channel_id: String,
    pub session_node_id: String,
    pub leg_id: String,
    pub transport: String,
    pub profile: String,
    pub state: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize, base::serde::Deserialize)]
#[serde(crate = "base::serde")]
pub struct BroadcastOperationSummary {
    pub broadcast_id: String,
    pub stream_node_id: String,
    pub input_url: String,
    pub state: String,
    pub target_summaries: Vec<BroadcastTargetSummary>,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct ActiveStreamMonitorItem {
    pub stream_id: String,
    pub session_node_id: String,
    pub session_instance_id: String,
    pub stream_node_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub ssrc: String,
    pub state: String,
    pub dialog_state: String,
    pub media_state: String,
    pub media_ready: bool,
    pub created_at_ms: i64,
    pub established_at_ms: i64,
    pub started_at_ms: i64,
    pub diagnostic_reason: String,
    pub session_type: String,
    pub viewer_count: u32,
    pub viewer_formats: Vec<ActiveStreamViewerFormat>,
    pub supported_formats: Vec<String>,
    pub output_format: String,
    pub requested_stream_profile: String,
    pub effective_stream_profile: String,
    pub stream_profile_verification: String,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct ActiveStreamViewerFormat {
    pub media_format: String,
    pub viewer_count: u32,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct ActiveStreamMonitorPage {
    pub items: Vec<ActiveStreamMonitorItem>,
    pub next_after_id: String,
    pub server_time_ms: i64,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct ActiveStreamDialogItem {
    pub stream_id: String,
    pub session_node_id: String,
    pub session_instance_id: String,
    pub stream_node_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub ssrc: String,
    pub dialog_state: String,
    pub created_at_ms: i64,
    pub established_at_ms: i64,
    pub started_at_ms: i64,
    pub session_type: String,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct ActiveStreamDialogPage {
    pub items: Vec<ActiveStreamDialogItem>,
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub server_time_ms: i64,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct ActiveStreamManagementInfo {
    pub state: String,
    pub active: Option<ActiveStreamMonitorItem>,
    pub ended: Option<StreamHistoryMonitorItem>,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct StreamHistoryMonitorItem {
    pub stream_id: String,
    pub session_node_id: String,
    pub stream_node_id: String,
    pub device_id: String,
    pub channel_id: String,
    pub ssrc: String,
    pub session_type: String,
    pub state: String,
    pub created_at_ms: i64,
    pub established_at_ms: i64,
    pub terminated_at_ms: i64,
    pub duration_ms: i64,
    pub terminal_reason: String,
    pub terminal_reason_label: String,
    pub error_code: String,
    pub legacy_terminal_time: bool,
    pub stop_reason: String,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct StreamHistoryMonitorPage {
    pub items: Vec<StreamHistoryMonitorItem>,
    pub total: u64,
    pub page: u32,
    pub page_size: u32,
    pub server_time_ms: i64,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct MonitoredStreamStopResponse {
    pub stream_id: String,
    pub state: String,
    pub session_node_id: String,
    pub session_instance_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
pub enum StreamOutputState {
    Preparing,
    Ready,
    Closed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct StreamOutputSummary {
    pub output_id: String,
    pub stream_id: String,
    pub output_type: String,
    pub endpoint: String,
    pub state: StreamOutputState,
    pub video_codec: String,
    pub audio_codec: String,
    pub mime_codec: String,
    pub source_audio_state: String,
    pub output_audio_mode: String,
    pub audio_recovery_eligible: bool,
    pub late_track_watch: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u32,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
pub enum MediaOperationState {
    Preparing,
    Ready,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct MediaOperationError {
    pub code: String,
    pub message: String,
    pub user_message: String,
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct MediaOperationSummary {
    pub operation_id: String,
    pub state: MediaOperationState,
    pub stage: String,
    pub elapsed_ms: u64,
    pub last_progress_at_ms: i64,
    pub checkpoint_ms: u64,
    pub hard_timeout_ms: u64,
    pub can_continue: bool,
    pub result: Option<base::serde_json::Value>,
    pub error: Option<MediaOperationError>,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct MediaTransportCapability {
    pub scheme: String,
    pub http_version: String,
    pub multi_view_limit: u8,
}

impl MediaTransportCapability {
    pub fn from_https_http2_verified(https_http2_verified: bool) -> Self {
        if https_http2_verified {
            Self {
                scheme: "https".to_string(),
                http_version: "h2".to_string(),
                multi_view_limit: 16,
            }
        } else {
            Self {
                scheme: "http".to_string(),
                http_version: "http/1.1".to_string(),
                multi_view_limit: 6,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MediaTransportCapability;

    #[test]
    fn media_transport_requires_verified_https_http2_for_sixteen_views() {
        let http = MediaTransportCapability::from_https_http2_verified(false);
        assert_eq!(http.scheme, "http");
        assert_eq!(http.http_version, "http/1.1");
        assert_eq!(http.multi_view_limit, 6);

        let https = MediaTransportCapability::from_https_http2_verified(true);
        assert_eq!(https.scheme, "https");
        assert_eq!(https.http_version, "h2");
        assert_eq!(https.multi_view_limit, 16);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
pub enum AiTaskSummaryState {
    Unknown,
    Pending,
    Running,
    Succeeded,
    Cancelling,
    Releasing,
    Cancelled,
    Failed,
}
impl From<gmv_protocol::avai::v1::AiTaskState> for AiTaskSummaryState {
    fn from(value: gmv_protocol::avai::v1::AiTaskState) -> Self {
        use gmv_protocol::avai::v1::AiTaskState::*;
        match value {
            Pending => Self::Pending,
            Running => Self::Running,
            Cancelling => Self::Cancelling,
            Releasing => Self::Releasing,
            Succeeded => Self::Succeeded,
            Cancelled => Self::Cancelled,
            Failed => Self::Failed,
            Unspecified => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct AiTaskSummary {
    pub task_id: String,
    pub capability: String,
    pub model: String,
    pub source_type: String,
    pub stream_id: String,
    pub node_id: String,
    pub instance_id: String,
    pub lease_id: String,
    pub route_id: String,
    pub state: AiTaskSummaryState,
}

#[derive(Debug, Clone, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct AiTaskDetail {
    pub elapsed_ms: Option<u64>,
    #[serde(flatten)]
    pub summary: AiTaskSummary,
    pub result_schema: String,
    pub result_schema_version: u32,
    pub actual_model_id: String,
    pub actual_model_version: String,
    pub actual_model_revision: String,
    pub actual_model_runtime: String,
    pub result: Option<base::serde_json::Value>,
    pub semantic_result: Option<base::serde_json::Value>,
    pub video_window: Option<base::serde_json::Value>,
    pub live_video: Option<base::serde_json::Value>,
    pub resource_release: Option<&'static str>,
    pub error_code: String,
    pub error_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct AiUploadTicketSummary {
    pub upload_id: String,
    pub node_id: String,
    pub instance_id: String,
    pub upload_url: String,
    pub proof: String,
    pub expires_at_epoch_ms: i64,
    pub max_bytes: u64,
    pub content_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub struct RuntimeStatus {
    pub guard_available: bool,
    pub streams: usize,
    pub running_streams: usize,
    pub ai_tasks: usize,
    pub running_ai_tasks: usize,
    pub ptz_commands: u64,
}
