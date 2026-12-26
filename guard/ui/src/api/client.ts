import type { GmvRtcSession, RtcProgress, RtcReply } from 'gmv-player';
export type Role = 'viewer' | 'operator' | 'admin';
export interface SessionInfo { username: string; role: Role; nickname: string; csrf_token: string; expires_at_ms: number }
export interface ApiErrorPayload { code?: string; message?: string; user_message?: string; operation_id?: string; trace_id?: string; retryable?: boolean; details?: Record<string, string> }
export class ApiError extends Error {
  public readonly code: string;
  public readonly userMessage: string;
  public readonly diagnosticMessage: string;
  public readonly operationId?: string;
  public readonly traceId?: string;
  public readonly retryable?: boolean;
  public readonly details: Record<string, string>;

  constructor(public readonly status: number, payload: ApiErrorPayload | string) {
    const data = typeof payload === 'string' ? { message: payload } : payload;
    const diagnosticMessage = data.message || 'HTTP ' + status;
    const userMessage = data.user_message || friendlyMessage(data.code, status) || diagnosticMessage;
    super(userMessage);
    this.name = 'ApiError';
    this.code = data.code || 'http_error';
    this.userMessage = userMessage;
    this.diagnosticMessage = diagnosticMessage;
    this.operationId = data.operation_id;
    this.traceId = data.trace_id;
    this.retryable = data.retryable;
    this.details = data.details || {};
  }
}
export interface UserInfo { username: string; role: Role; nickname: string; enabled: boolean; expires_at_ms: number | null; created_at_ms: number; updated_at_ms: number }
export interface HostMetricsInfo { cpu_usage_percent: number; load_average_1m: number; load_average_5m: number; load_average_15m: number; memory_total_bytes: number; memory_used_bytes: number; swap_total_bytes: number; swap_used_bytes: number; disk_read_bytes_per_sec: number; disk_write_bytes_per_sec: number; network_receive_bytes_per_sec: number; network_transmit_bytes_per_sec: number; process_resident_memory_bytes: number; process_threads: number }
export interface NodeInfo { node_id: string; instance_id: string; kind: string; service: string; protocol: string | null; display_name: string; connection: string; connection_label: string; health: string; health_label: string; scheduling: string; scheduling_label: string; capabilities: string[]; pending_leases: number; host_metrics: HostMetricsInfo; business_metrics: Record<string, string>; config: Record<string, string>; zone: string | null; last_seen_at_ms: number; generation: number; sequence: number }
export interface EventItem { event_id: string; topic: string; priority: number; payload: string }
export interface EventPage { items: EventItem[]; next_after_id: string | null }
export interface LeaseInfo { lease_id: string; route_id: string; resource_id: string; node_id: string; instance_id: string; state: 'allocated' | 'confirmed' | 'failed' | 'released' | 'expired'; expires_at_ms: number }
export interface OutboxInfo { outbox_id: string; event_id: string; integration_id: string; mapping_id: string; destination_kind: 'mqtt' | 'webhook'; destination: string; state: 'pending' | 'sending' | 'delivered' | 'retry_wait' | 'dead'; attempts: number; next_attempt_at_ms: number; last_error: string | null; created_at_ms: number; updated_at_ms: number; expires_at_ms: number | null }
export type IntegrationTransport = 'http' | 'mqtt';
export interface IntegrationInfo { integration_id: string; name: string; transport: IntegrationTransport; inbound_enabled: boolean; outbound_enabled: boolean; enabled: boolean; scopes: string[]; expires_at_ms: number | null; config_version: number; created_by: string; created_at_ms: number; updated_at_ms: number }
export interface IntegrationCredentialInfo { credential_id: string; access_key: string; integration_id: string; purpose: 'http_inbound_verify' | 'http_callback_sign'; key_version: number; status: 'active' | 'revoked'; not_before_ms: number; expires_at_ms: number | null; revoked_at_ms: number | null; created_by: string; created_at_ms: number; updated_at_ms: number }
export interface CreatedIntegrationCredential { credential: IntegrationCredentialInfo; secret: string }
export interface RevealedIntegrationCredential { secret: string }
export interface IntegrationMqttConfig { integration_id: string; command_topic: string; result_topic: string; event_topic_prefix: string; updated_at_ms: number }
export type MqttRuntimeApplyState = 'DISABLED' | 'PENDING' | 'APPLYING' | 'CONNECTED' | 'DEGRADED' | 'ROLLING_BACK';
export interface MqttRuntimeConfig { protocol_version: 'v3' | 'v5'; broker: string; port: number; client_id: string; username: string | null; password_configured: boolean; tls: boolean; publish_event_ttl_sec: number; desired_revision: number; active_revision: number | null; config_version: number; apply_state: MqttRuntimeApplyState; last_error_code: string | null; last_error_summary: string | null; last_transition_at_ms: number; updated_by: string; updated_at_ms: number }
export interface IntegrationMqttRuntime { configured: boolean; broker_connected: boolean; config: MqttRuntimeConfig | null; connection_scope: 'deployment'; qos: number; retain: boolean }
export interface BusinessIntegrationState { state: 'unconfigured' | 'ready'; integration: IntegrationInfo | null }
export interface IntegrationMasterKeyState { configured: boolean; key_version: number; created_at_ms: number; updated_by: string; updated_at_ms: number }
export interface SaveBusinessIntegrationPayload { request_id: string; name: string; transport: IntegrationTransport; inbound_enabled: boolean; outbound_enabled: boolean; enabled: boolean; scopes: string[]; expires_at_ms: number | null; expected_config_version: number }
export interface SaveMqttRuntimePayload { request_id: string; protocol_version: 'v3' | 'v5'; broker: string; port: number; client_id: string; username: string | null; password?: string; tls: boolean; publish_event_ttl_sec: number; expected_config_version: number }
export interface IntegrationHttpConfig { integration_id: string; callback_url: string | null; callback_timeout_ms: number; private_network_policy: 'deny' | 'allowlist'; private_network_allowlist: string[]; max_attempts: number; event_ttl_ms: number; max_response_bytes: number; updated_at_ms: number }
export interface IntegrationMappingInfo { mapping_id: string; integration_id: string; direction: 'INBOUND' | 'OUTBOUND'; source_type: string; schema_version: string; destination_kind: 'HTTP' | 'MQTT'; destination: string; payload_profile: string; enabled: boolean; created_at_ms: number; updated_at_ms: number }
export type StreamProfile = 'main' | 'sub';
export type StreamProfileVerification = 'confirmed' | 'unverified' | 'unspecified';
export interface StreamSummary { stream_id: string; device_id: string; channel_id: string; node_id: string; instance_id: string; lease_id: string; route_id: string; endpoint: string; video_codec?: string; audio_codec?: string; mime_codec?: string; source_audio_state?: SourceAudioState; output_audio_mode?: OutputAudioMode; audio_recovery_eligible?: boolean; late_track_watch?: boolean; audio_sample_rate?: number; audio_channels?: number; output_generation?: number; requested_stream_profile?: StreamProfile; effective_stream_profile?: StreamProfile; stream_profile_verification?: StreamProfileVerification; subscription_id?: string; session_node_id?: string; session_instance_id?: string; playback_id?: string; playback_generation?: number; playback_start_time_sec?: number; playback_end_time_sec?: number; state: 'running' | 'stopping' | 'stopped' | 'failed' }
export interface ActiveStreamViewerFormat { media_format: string; viewer_count: number }
export interface ActiveStreamMonitorItem { stream_id: string; session_node_id: string; session_instance_id: string; stream_node_id: string; device_id: string; channel_id: string; ssrc: string; state: 'starting' | 'running' | 'stopping' | 'failed' | 'unknown' | 'conflict'; dialog_state: string; media_state: string; media_ready: boolean; created_at_ms: number; established_at_ms: number; started_at_ms: number; diagnostic_reason: string; session_type: string; viewer_count: number; viewer_formats: ActiveStreamViewerFormat[]; supported_formats: string[]; output_format: string }
export interface ActiveStreamDialogItem { stream_id: string; session_node_id: string; session_instance_id: string; stream_node_id: string; device_id: string; channel_id: string; ssrc: string; dialog_state: 'INVITING' | 'ESTABLISHED' | 'TERMINATING'; created_at_ms: number; established_at_ms: number; started_at_ms: number; session_type: string }
export interface ActiveStreamDialogPage { items: ActiveStreamDialogItem[]; total: number; page: number; page_size: number; server_time_ms: number }
export interface StreamHistoryMonitorItem { stream_id: string; session_node_id: string; stream_node_id: string; device_id: string; channel_id: string; ssrc: string; session_type: string; state: 'TERMINATED' | 'ORPHAN'; created_at_ms: number; established_at_ms: number; terminated_at_ms: number; duration_ms: number; terminal_reason: string; terminal_reason_label: string; error_code: string; legacy_terminal_time: boolean; stop_reason: string }
export interface StreamHistoryMonitorPage { items: StreamHistoryMonitorItem[]; total: number; page: number; page_size: number; server_time_ms: number }
export interface ActiveStreamManagementInfo { state: 'active' | 'ended'; active: ActiveStreamMonitorItem | null; ended: StreamHistoryMonitorItem | null }
export interface StreamMonitorQuery { stream_id?: string; stream_node_id?: string; device_id?: string; channel_id?: string; ssrc?: string; state?: string }
export type SourceAudioState = 'not_expected' | 'declared_unobserved' | 'detected_unready' | 'ready' | 'unavailable' | 'failed' | 'unspecified';
export type OutputAudioMode = 'none' | 'silent_placeholder' | 'real' | 'unspecified';
export interface StreamOutputSummary { output_id: string; stream_id: string; output_type: 'flv' | 'hls' | 'll_hls' | 'fmp4'; endpoint: string; state: 'preparing' | 'ready' | 'closed' | 'failed'; video_codec?: string; audio_codec?: string; mime_codec?: string; source_audio_state?: SourceAudioState; output_audio_mode?: OutputAudioMode; audio_recovery_eligible?: boolean; late_track_watch?: boolean; audio_sample_rate?: number; audio_channels?: number; generation?: number }
export type MediaOperationState = 'preparing' | 'ready' | 'failed' | 'cancelled';
export interface MediaOperationError { code: string; message: string; user_message: string; retryable: boolean }
export interface MediaOperationSummary<T = unknown> {
  operation_id: string;
  state: MediaOperationState;
  stage: string;
  elapsed_ms: number;
  last_progress_at_ms: number;
  checkpoint_ms: number;
  hard_timeout_ms: number;
  can_continue: boolean;
  result: T | null;
  error: MediaOperationError | null;
}
export interface MediaTransportCapability { scheme: 'http' | 'https'; http_version: 'http/1.1' | 'h2'; multi_view_limit: number }
export interface AiTaskSummary { source_type?: string; task_id: string; capability: string; model: string; stream_id: string; node_id: string; state: 'unknown' | 'pending' | 'running' | 'succeeded' | 'cancelling' | 'releasing' | 'cancelled' | 'failed' }
export interface AiTaskDetail extends AiTaskSummary {
  result_schema: string;
  result_schema_version: number;
  actual_model_id: string;
  actual_model_version: string;
  actual_model_revision: string;
  actual_model_runtime: string;
  result: unknown;
  semantic_result?: unknown;
  live_video?: LiveVideoInput & { stream_node_id?: string };
  resource_release?: string;
  video_window?: VideoWindow;
  error_code: string;
  error_message: string;
  elapsed_ms?: number;
}
export type LiveVideoMode = 'encoded_access_units' | 'decoded_frames';
export type LiveVideoSource = {
  protocol: 'onvif'; session_node_id: string; device_id: string; channel_id: string;
  profile_id: string; catalog_revision: number;
} | {
  protocol: 'gb28181'; session_node_id: string; device_id: string; channel_id: string; profile: string;
};
export interface LiveVideoInput {
  source: LiveVideoSource; mode: LiveVideoMode; model_id: string; model_version: string;
  model_revision: string; avai_node_id: string; duration_ms: number; max_windows: number;
}
export interface VideoWindow {
  mode: LiveVideoMode; source_id: string; input_generation: number; subscription_generation: number;
  task_generation: number; windows_completed: number; start_pts_us: number; end_pts_us: number;
  frame_count: number; gaps: number; lost_samples: number; inference_ms: number;
  frame_width: number; frame_height: number; frame_rate: number; codec: string; pixel_format: string;
}
export interface VideoModel {
  node_id: string; capability: string; model_id: string; version: string; revision: string;
  modes: LiveVideoMode[];
}
export const listVideoModels = () => request<VideoModel[]>('/ai/video-models');
export const startLiveAiTask = (request_id: string, capability: string, live_video: LiveVideoInput) =>
  request<AiTaskSummary>('/ai/tasks', {
    method: 'POST', body: JSON.stringify({ request_id, capability, live_video }),
  }, true, 45_000);
interface AiUploadTicket {
  upload_id: string;
  node_id: string;
  upload_url: string;
  proof: string;
  expires_at_epoch_ms: number;
  content_type: string;
  max_bytes: number;
}
export interface AvaiInstallationNode { node_id: string; instance_id: string; connection: string; health: string; last_seen_at_ms: number }
export interface AvaiModelDelivery {
  component_id: string;
  model_id: string;
  desired_version: string;
  desired_revision: string;
  phase: string;
  current_version: string;
  current_revision: string;
  actual_observed_at_epoch_ms: number;
}
export interface AvaiInstallationInfo { model_deliveries?: AvaiModelDelivery[]; installation_id: string; host_id: string; avai_nodes: AvaiInstallationNode[]; gmv_center_agent_nodes: AvaiInstallationNode[]; status_available: boolean; status_error: string | null; center_connection: string | null; current_revision: string | null; desired_revision: string | null; staged_revision: string | null; delivery_state: string | null; observed_at_epoch_ms: number | null; stale: boolean }
export interface CreateUserPayload { username: string; role: Role; nickname: string; password: string; enabled: boolean; expires_at_ms: number | null }
export interface UpdateUserPayload { role: Role; nickname?: string; password?: string | null; enabled: boolean; expires_at_ms: number | null }
export interface UpdateProfilePayload { nickname?: string; password?: string }

let csrfToken = '';
let unauthorizedHandler: (() => void) | undefined;
export function setUnauthorizedHandler(handler: () => void): void { unauthorizedHandler = handler; }

async function requestAt<T>(url: string, init: RequestInit = {}, redirectOnUnauthorized = true, timeoutMs = 0): Promise<T> {
  const method = (init.method ?? 'GET').toUpperCase();
  if (method !== 'GET' && method !== 'POST') throw new Error('HTTP method is not allowed: ' + method);
  const headers = new Headers(init.headers);
  if (init.body) headers.set('content-type', 'application/json');
  if (csrfToken && method === 'POST') headers.set('x-csrf-token', csrfToken);
  const timeoutController = timeoutMs > 0 && !init.signal ? new AbortController() : undefined;
  const timeoutId = timeoutController ? window.setTimeout(() => timeoutController.abort(), timeoutMs) : undefined;
  let response: Response;
  try {
    response = await fetch(url, { ...init, signal: init.signal ?? timeoutController?.signal, headers, credentials: 'include' });
  } catch {
    if (timeoutController?.signal.aborted) {
      throw new ApiError(0, { code: 'request_timeout', message: 'request timed out', user_message: '控制请求响应超时，请稍后重试', retryable: true });
    }
    throw new ApiError(0, { code: 'network_error', message: 'fetch failed', user_message: '无法连接 Guard 服务，请检查网络或刷新页面', retryable: true });
  } finally {
    if (timeoutId !== undefined) window.clearTimeout(timeoutId);
  }
  if (!response.ok) {
    const error = await response.json().catch(() => ({ message: 'HTTP ' + response.status }));
    if (response.status === 401 && redirectOnUnauthorized) { csrfToken = ''; unauthorizedHandler?.(); }
    throw new ApiError(response.status, error);
  }
  if (response.status === 204) return undefined as T;
  return response.json() as Promise<T>;
}
const request = <T>(path: string, init: RequestInit = {}, redirectOnUnauthorized = true, timeoutMs = 0) => requestAt<T>('/api/v2' + path, init, redirectOnUnauthorized, timeoutMs);
export const getOpenApiDocument = () => requestAt<Record<string, unknown>>('/api-docs/openapi.json');
export const getAsyncApiDocument = () => requestAt<Record<string, unknown>>('/api-docs/asyncapi.json');

export function errorMessage(error: unknown, fallback: string): string {
  if (error instanceof ApiError) return error.userMessage || fallback;
  return fallback;
}

function friendlyMessage(code: string | undefined, status: number): string {
  if (code === 'network_error') return '无法连接 Guard 服务，请检查网络或刷新页面';
  if (code === 'unauthorized' || status === 401) return '登录已过期，请重新登录';
  if (code === 'forbidden' || status === 403) return '当前账号无权执行此操作';
  if (code === 'csrf_invalid') return '页面会话已失效，请刷新后重试';
  if (code === 'node_rpc_timeout' || status === 504) return '节点响应超时，请稍后重试或检查节点负载/网络';
  if (code === 'node_rpc_connect_failed' || code === 'node_rpc_unavailable' || status === 503) return '无法连接目标节点，请检查节点进程、地址和网络';
  if (code === 'node_unavailable') return '节点离线或不可调度，请等待恢复或切换节点';
  if (code === 'node_endpoint_missing') return '节点未上报 RPC 地址，请检查节点配置';
  if (code === 'stream_input_timeout') return '设备未在限定时间内推流，请检查设备网络和编码配置';
  if (code === 'capacity_exceeded' || status === 429) return '当前系统繁忙，请稍后重试';
  return '';
}

export async function login(username: string, password: string): Promise<SessionInfo> { const session = await request<SessionInfo>('/auth/login', { method: 'POST', body: JSON.stringify({ username, password }) }, false); csrfToken = session.csrf_token; return session; }
export async function currentSession(redirectOnUnauthorized = true): Promise<SessionInfo> { const session = await request<SessionInfo>('/auth/session', {}, redirectOnUnauthorized); csrfToken = session.csrf_token; return session; }
export async function logout(): Promise<void> { await request<void>('/auth/logout', { method: 'POST' }); csrfToken = ''; }
export const currentProfile = () => request<UserInfo>('/me');
export const updateProfile = (payload: UpdateProfilePayload) => request<UserInfo>('/me', { method: 'POST', body: JSON.stringify(payload) });
export const listUsers = () => request<UserInfo[]>('/users');
export const createUser = (payload: CreateUserPayload) => request<UserInfo>('/users', { method: 'POST', body: JSON.stringify(payload) });
export const updateUser = (username: string, payload: UpdateUserPayload) => request<UserInfo>('/users/' + encodeURIComponent(username), { method: 'POST', body: JSON.stringify(payload) });
export const listNodes = () => request<NodeInfo[]>('/nodes');

export interface OnvifProfile {
  profile_id: string; name: string; encoding: string; width: number; height: number;
  frame_rate: number | null; bitrate_kbps: number | null;
  video_source_config_id: string; video_encoder_config_id: string;
}
export interface OnvifDevice {
  device_id: string; manufacturer: string; model: string; firmware: string;
  revision: number; verified_at_epoch_ms: number; stale: boolean; media_version: 'media1' | 'media2' | 'unknown';
  channels: { channel_id: string; profiles: OnvifProfile[] }[];
}
interface OnvifDiscovery {
  interface_addresses: string[];
  candidates: { endpoint_reference: string; device_service_addresses: string[] }[];
}
const onvifPath = (node: string) => '/onvif/session-nodes/' + encodeURIComponent(node);
export const discoverOnvif = (node: string, address = '') => request<OnvifDiscovery>(
  onvifPath(node) + '/discover' + (address ? '?' + new URLSearchParams({ interface_address: address }) : ''),
);
export const listOnvifCredentialRefs = (node: string) => request<{ credential_refs: string[] }>(onvifPath(node) + '/credential-refs');
export const listOnvifDevices = (node: string) => request<OnvifDevice[]>(onvifPath(node) + '/devices');
export const getOnvifDevice = (node: string, device: string) => request<OnvifDevice>(onvifPath(node) + '/devices/' + encodeURIComponent(device));
export const enrollOnvif = (node: string, address: string, reference: string) => request<OnvifDevice>(onvifPath(node) + '/devices', {
  method: 'POST', body: JSON.stringify({ device_service_address: address, credential_ref: reference }),
});
export interface OnvifRebind { profile_id: string; previous_channel_id: string; new_channel_id: string }
export const refreshOnvifDevice = (node: string, device: string, revision: number, confirmRebinds?: OnvifRebind[]) => request<OnvifDevice>(
  onvifPath(node) + '/devices/' + encodeURIComponent(device) + '/refresh',
  { method: 'POST', body: JSON.stringify({ expected_revision: revision, confirm_rebinds: confirmRebinds }) },
);
interface OnvifLiveReply {
  subscription_id: string; stream_id: string; stream_node_id: string;
  state: 'starting' | 'ready' | 'stopped' | 'failed'; codec: string;
  expires_at_ms: number; output: StreamOutputSummary | null;
  device_teardown: 'confirmed' | 'unconfirmed' | null;
}
export const startOnvifPreview = (
  node: string, id: string, device: string, channel: string, profile: string, revision: number,
) => request<OnvifLiveReply>(onvifPath(node) + '/live', {
  method: 'POST', body: JSON.stringify({
    subscription_id: id, device_id: device, channel_id: channel, profile_id: profile, catalog_revision: revision,
  }),
});
export const renewOnvifPreview = (node: string, id: string, openOutput: boolean) => request<OnvifLiveReply>(
  onvifPath(node) + '/live/' + encodeURIComponent(id) + '/renew',
  { method: 'POST', body: JSON.stringify({ open_output: openOutput }) },
);
export const stopOnvifPreview = (node: string, id: string) => request<OnvifLiveReply>(
  onvifPath(node) + '/live/' + encodeURIComponent(id) + '/stop', { method: 'POST', keepalive: true },
);
export interface PublicationView {
  publish_id: string; target_id: string; state: 'reserved' | 'closed' | 'expired';
  publisher_instance_id: string; receiver_instance_id: string; source_generation: number;
  observed_at_ms: number; expires_at_ms: number;
  media: null | {
    negotiation: number; connected: boolean; receiving: boolean; video_codec: string; video_frames: number;
    video_bytes: number; first_decoded_at_ms: number; last_media_at_ms: number; authorized_until_ms: number;
    path: 'direct' | null; reason: string;
    viewers: { output_id: string; connected: boolean; video_frames: number; negotiation: number;
      player_at: number | null; player: RtcProgress | null }[];
  };
}
export const getPublication = (target: string, id: string) =>
  request<PublicationView>('/rtc/publications/' + encodeURIComponent(target) + '/' + encodeURIComponent(id), { cache: 'no-store' }, true, 5000);

export interface RtcObservation {
  at: number; policy: 'AUTO' | 'DIRECT_ONLY'; generation: number; connected: boolean; closed: boolean; video: number; audio: number; audio_codec: string; audio_clock: string; player: RtcProgress[];
}
export interface RtcOutputView {
  player_at: number | null;
  reconciled_at: number | null;
  transport: Array<{
    sequence: number; at: number; generation: number; topic: string;
    rtt_ms: number | null; loss_per_mille: number | null; media_bytes: number;
  }>;
  history: RtcObservation[];
  history_gap: boolean;
  current: { at: number; generation: number; input_generation: number; connected: boolean; video: number; audio: number; event_sequence?: number } | null;
}
export const getRtcObservations = (stream: string) =>
  request<RtcOutputView[]>('/rtc/observations/' + encodeURIComponent(stream), { cache: 'no-store' }, true, 3000);

export function createRtcSession(
  stream_id: string, subscription_id: string, session_node_id?: string, progress?: GmvRtcSession['progress'],
): GmvRtcSession {
  const peerId = crypto.randomUUID();
  const progressEvents: RtcProgress[] = [];
  const drain = () => progressEvents.splice(0).filter((event) => event.negotiation === negotiation);
  let outputId = '';
  let negotiation = 1;
  let lastSequence = 0;
  let closing: Promise<void> | undefined;
  const close = () => {
    closing ??= request<RtcReply>('/rtc', {
      method: 'POST', keepalive: true,
      body: JSON.stringify({
        stream_id, subscription_id, session_node_id: session_node_id ?? '', peer_id: peerId,
        policy: 'AUTO', output_id: outputId, negotiation, sequence: ++lastSequence, action: 'close', progress: drain(),
      }),
    }, false, 2500).then(() => undefined);
    return closing;
  };
  return {
    peerId, close, policy: 'AUTO',
    progress(event) {
      if (closing) return;
      const previous = progressEvents.at(-1);
      if (previous?.phase === event.phase && previous.path === event.path && previous.negotiation === event.negotiation) progressEvents.pop();
      progressEvents.push(event);
      if (progressEvents.length > 16) progressEvents.shift();
      progress?.(event);
    },
    signal(message) {
      if (closing) return Promise.reject(new Error('WebRTC 会话已关闭'));
      negotiation = message.negotiation;
      const binding = {
        stream_id, subscription_id, session_node_id: session_node_id ?? '', peer_id: peerId,
        policy: message.policy, output_id: message.output_id || outputId,
      };
      if (message.action === 'answer') {
        const query = new URLSearchParams({ ...binding, negotiation: String(negotiation) });
        return request<RtcReply>('/rtc/answer?' + query, { cache: 'no-store' }, true, 5000).then((reply) => {
          if (reply.output_id) outputId = reply.output_id;
          return reply;
        });
      }
      lastSequence = Math.max(lastSequence, message.sequence);
      return request<RtcReply>('/rtc', {
        method: 'POST', keepalive: message.action === 'close',
        body: JSON.stringify({ ...binding, negotiation, sequence: message.sequence, action: message.action, offer: message.offer, progress: message.action === 'renew' ? drain() : undefined }),
      }, true, 5000).then((reply) => {
        if (reply.output_id) outputId = reply.output_id;
        return reply;
      });
    },
  };
}

export function pollEvents(afterId?: string, limit = 100, minPriority?: number, topicPrefix?: string): Promise<EventPage> { const query = new URLSearchParams({ limit: String(limit) }); if (afterId) query.set('after_id', afterId); if (minPriority) query.set('min_priority', String(minPriority)); if (topicPrefix) query.set('topic_prefix', topicPrefix); return request<EventPage>('/events?' + query); }
export const listLeases = () => request<LeaseInfo[]>('/leases');
export const listOutbox = (limit = 100) => request<OutboxInfo[]>('/integrations/outbox?limit=' + limit);
export const retryOutbox = (outboxId: string) => request<OutboxInfo>('/integrations/outbox/' + encodeURIComponent(outboxId) + '/retry', { method: 'POST', body: '{}' });
export const getBusinessIntegration = () => request<BusinessIntegrationState>('/integrations/business');
export const saveBusinessIntegration = (payload: SaveBusinessIntegrationPayload) => request<IntegrationInfo>('/integrations/business', { method: 'POST', body: JSON.stringify(payload) });
export const getIntegrationMasterKey = () => request<IntegrationMasterKeyState>('/integrations/master-key');
export const rotateIntegrationMasterKey = (requestId: string, expectedKeyVersion: number) => request<IntegrationMasterKeyState>('/integrations/master-key/rotate', { method: 'POST', body: JSON.stringify({ request_id: requestId, expected_key_version: expectedKeyVersion }) });
export const listIntegrationCredentials = (integrationId: string) => request<IntegrationCredentialInfo[]>('/integrations/' + encodeURIComponent(integrationId) + '/credentials');
export const createIntegrationCredential = (integrationId: string, purpose: IntegrationCredentialInfo['purpose'], expiresAtMs: number | null) => request<CreatedIntegrationCredential>('/integrations/' + encodeURIComponent(integrationId) + '/credentials', { method: 'POST', body: JSON.stringify({ purpose, expires_at_ms: expiresAtMs }) });
export const revokeIntegrationCredential = (integrationId: string, credentialId: string) => request<void>('/integrations/' + encodeURIComponent(integrationId) + '/credentials/' + encodeURIComponent(credentialId) + '/revoke', { method: 'POST', body: '{}' });
export const revealIntegrationCredential = (integrationId: string, credentialId: string, password: string) => request<RevealedIntegrationCredential>('/integrations/' + encodeURIComponent(integrationId) + '/credentials/' + encodeURIComponent(credentialId) + '/reveal', { method: 'POST', body: JSON.stringify({ password }) });
export const getIntegrationMqttConfig = (integrationId: string) => request<IntegrationMqttConfig>('/integrations/' + encodeURIComponent(integrationId) + '/mqtt');
export const getIntegrationMqttRuntime = () => request<IntegrationMqttRuntime>('/integrations/business/mqtt/runtime');
export const saveIntegrationMqttRuntime = (payload: SaveMqttRuntimePayload) => request<MqttRuntimeConfig>('/integrations/business/mqtt/runtime', { method: 'POST', body: JSON.stringify(payload) });
export const getIntegrationHttpConfig = (integrationId: string) => request<IntegrationHttpConfig>('/integrations/' + encodeURIComponent(integrationId) + '/http');
export const saveIntegrationHttpConfig = (integrationId: string, payload: Omit<IntegrationHttpConfig, 'integration_id' | 'updated_at_ms'>) => request<IntegrationHttpConfig>('/integrations/' + encodeURIComponent(integrationId) + '/http', { method: 'POST', body: JSON.stringify(payload) });
export const listIntegrationMappings = (integrationId: string) => request<IntegrationMappingInfo[]>('/integrations/' + encodeURIComponent(integrationId) + '/mappings');
export const saveIntegrationMapping = (integrationId: string, payload: Omit<IntegrationMappingInfo, 'mapping_id' | 'integration_id' | 'created_at_ms' | 'updated_at_ms'> & { mapping_id?: string }) => request<IntegrationMappingInfo>('/integrations/' + encodeURIComponent(integrationId) + '/mappings', { method: 'POST', body: JSON.stringify(payload) });
export const listStreams = () => request<StreamSummary[]>('/streams');
function streamMonitorParams(sessionNodeId: string, query: StreamMonitorQuery): URLSearchParams { const params = new URLSearchParams({ session_node_id: sessionNodeId }); for (const [key, value] of Object.entries(query)) if (value?.trim()) params.set(key, value.trim()); return params; }
export function listActiveStreamMonitor(sessionNodeId: string, query: StreamMonitorQuery, page = 1, pageSize = 20): Promise<ActiveStreamDialogPage> { const params = streamMonitorParams(sessionNodeId, query); const state = params.get('state'); params.delete('state'); if (state) params.set('dialog_state', state); params.set('page', String(page)); params.set('page_size', String(pageSize)); return request<ActiveStreamDialogPage>('/gb28181/streams?' + params); }
export function listStreamHistoryMonitor(sessionNodeId: string, query: StreamMonitorQuery, page = 1, pageSize = 20): Promise<StreamHistoryMonitorPage> { const params = streamMonitorParams(sessionNodeId, query); params.set('page', String(page)); params.set('page_size', String(pageSize)); return request<StreamHistoryMonitorPage>('/gb28181/stream-history?' + params); }
export const getActiveStreamManagement = (sessionNodeId: string, streamId: string) => request<ActiveStreamManagementInfo>('/gb28181/streams/' + encodeURIComponent(streamId) + '/management?session_node_id=' + encodeURIComponent(sessionNodeId));
export const stopMonitoredStream = (sessionNodeId: string, streamId: string, requestId: string, stopReason: string) => request<{ stream_id: string; state: 'stopping' | 'stopped'; session_node_id: string; session_instance_id: string }>('/gb28181/streams/' + encodeURIComponent(streamId) + '/stop', { method: 'POST', body: JSON.stringify({ session_node_id: sessionNodeId, request_id: requestId, stop_reason: stopReason }) });
export const releaseStream = (streamId: string, subscriptionId: string, requestId: string) => request<StreamSummary>('/streams/' + encodeURIComponent(streamId) + '/release', { method: 'POST', body: JSON.stringify({ request_id: requestId, subscription_id: subscriptionId }) });
export interface PlaybackControlResponse { accepted: boolean; generation: number }
export interface PlaybackPresenceHeartbeatItem { playback_id: string; stream_id: string; subscription_id: string; generation: number }
export interface PlaybackPresenceHeartbeatResult { playback_id: string; stream_id: string; accepted: boolean; terminal: boolean; generation: number; presence_deadline_ms?: number }
export interface PlaybackPresenceHeartbeatResponse { server_time_ms: number; items: PlaybackPresenceHeartbeatResult[] }
export const seekGbPlayback = (playbackId: string, payload: { request_id: string; stream_id: string; position_sec: number; expected_generation: number }) => request<PlaybackControlResponse>('/playbacks/' + encodeURIComponent(playbackId) + '/seek', { method: 'POST', body: JSON.stringify(payload) });
export const setGbPlaybackSpeed = (playbackId: string, payload: { request_id: string; stream_id: string; speed_rate: number; expected_generation: number }) => request<PlaybackControlResponse>('/playbacks/' + encodeURIComponent(playbackId) + '/speed', { method: 'POST', body: JSON.stringify(payload) });
export const setGbPlaybackState = (playbackId: string, payload: { request_id: string; stream_id: string; paused: boolean; expected_generation: number }) => request<PlaybackControlResponse>('/playbacks/' + encodeURIComponent(playbackId) + '/state', { method: 'POST', body: JSON.stringify(payload) });
export const heartbeatGbPlaybackPresence = (items: PlaybackPresenceHeartbeatItem[]) => request<PlaybackPresenceHeartbeatResponse>('/playbacks/presence/heartbeat', { method: 'POST', body: JSON.stringify({ items }) });
export const createStreamOutput = async (
  streamId: string,
  outputType: StreamOutputSummary['output_type'],
  requestId: string,
  options: MediaOperationWaitOptions<StreamOutputSummary> = {},
) => {
  const operation = await request<MediaOperationSummary<StreamOutputSummary>>('/streams/' + encodeURIComponent(streamId) + '/outputs', { method: 'POST', body: JSON.stringify({ request_id: requestId, output_type: outputType, audio_codec: 'aac', subscription_id: options.subscriptionId || '' }) }, true, 3_000);
  return waitMediaOperation(operation, options);
};
export const closeStreamOutput = (streamId: string, outputId: string) => request<{ closed: boolean; output_id: string }>('/streams/' + encodeURIComponent(streamId) + '/outputs/' + encodeURIComponent(outputId) + '/close', { method: 'POST', body: '{}' });
export const listStreamOutputs = (streamId: string, subscriptionId?: string) => {
  const query = new URLSearchParams();
  if (subscriptionId) query.set('subscription_id', subscriptionId);
  const suffix = query.size ? `?${query}` : '';
  return request<StreamOutputSummary[]>('/streams/' + encodeURIComponent(streamId) + '/outputs' + suffix, {}, true, 2_000);
};
export const listAiTasks = () => request<AiTaskSummary[]>('/ai/tasks');
export const getAiTask = (taskId: string, signal: AbortSignal) =>
  request<AiTaskDetail>('/ai/tasks/' + encodeURIComponent(taskId), { signal });

export interface ImageContract {
  capability: string; model_id: string; version: string; revision: string;
  media_types: string[]; max_bytes: number; max_width: number; max_height: number;
}
export interface VehiclePlan {
  node_id: string; request_id: string; outputs: string[]; expires_at_epoch_ms: number; confirm_digest?: string;
}
export interface VehicleDecision {
  error_code: string; assignment_id: string; expires_at_epoch_ms: number;
  offer: (ImageContract & { digest: string; component_id: string; architecture: string; runtime: string; accelerator: string; content_size: number; memory_mb: number; vram_mb: number }) | null;
}
export interface SlotRegion { slot_id: string; polygon: [number, number][] }
export const imageInputs = (node: string) => request<ImageContract[]>('/avai/image-inputs/' + encodeURIComponent(node), {}, true, 4000);
export const requestVehiclePlan = (plan: VehiclePlan, signal: AbortSignal) =>
  request<VehicleDecision>('/avai/vehicle-plans', { method: 'POST', signal, body: JSON.stringify(plan) });
export async function startImageTask(file: File, capability: string, requestId: string, signal: AbortSignal, node?: string, slots?: SlotRegion[]) {
  const ticket = await request<AiUploadTicket>('/ai/uploads', {
    method: 'POST', signal,
    body: JSON.stringify({ request_id: requestId + '-upload', capability, avai_node_id: node, content_type: file.type, max_bytes: file.size }),
  });
  if (file.size > ticket.max_bytes || file.type !== ticket.content_type || ticket.expires_at_epoch_ms <= Date.now()) {
    throw new ApiError(0, { user_message: '图片超出授权范围或授权已过期，请检查文件后重试' });
  }
  const upload = new URL(ticket.upload_url);
  const allowed = (import.meta.env.VITE_GMV_AVAI_UPLOAD_ORIGINS ?? '').split(',').map((origin: string) => origin.trim());
  if (import.meta.env.DEV) allowed.push('http://127.0.0.1:19083');
  if ((upload.origin !== location.origin && !allowed.includes(upload.origin)) ||
      upload.username || upload.password || upload.search || upload.hash ||
      !upload.pathname.endsWith('/internal/uploads/' + encodeURIComponent(ticket.upload_id))) {
    throw new ApiError(0, { user_message: '上传地址未获许可，请检查 AVAI 上传来源配置' });
  }
  const response = await fetch(upload, {
    method: 'POST', signal, body: file, credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer',
    headers: { 'Content-Type': file.type, 'x-gmv-upload-proof': ticket.proof },
  }).catch(() => { throw new ApiError(0, { user_message: '无法直传图片，请检查 AVAI 连通性及跨域配置' }); });
  if (response.status !== 204) {
    throw new ApiError(response.status, { user_message: `AVAI 未接受图片（HTTP ${response.status}），请检查格式与上传授权` });
  }
  return request<AiTaskSummary>('/ai/tasks', {
    method: 'POST', signal,
    body: JSON.stringify({ request_id: requestId + '-infer', capability, upload_id: ticket.upload_id, avai_node_id: ticket.node_id,
      domain_config: slots ? { schema: 'parking_roi_v1', version: 1, slots } : undefined }),
  });
}
export const listAvaiInstallations = () => request<AvaiInstallationInfo[]>('/avai/installations');
export const startAiTask = (streamId: string, model: string, requestId: string) => request<AiTaskSummary>('/ai/tasks', { method: 'POST', body: JSON.stringify({ stream_id: streamId, model, request_id: requestId }) });
export const cancelAiTask = (taskId: string) => request<AiTaskSummary>('/ai/tasks/' + taskId + '/cancel', { method: 'POST', body: '{}' });
export const getMediaTransport = () => request<MediaTransportCapability>('/media/transport');

export interface MediaOperationWaitOptions<T> {
  signal?: AbortSignal;
  onUpdate?: (operation: MediaOperationSummary<T>) => void;
  subscriptionId?: string;
}

const getMediaOperations = <T = unknown>(operationIds: string[]) => {
  const query = new URLSearchParams({ ids: operationIds.join(',') });
  return request<MediaOperationSummary<T>[]>('/media/operations?' + query, {}, true, 2_000);
};
export const continueMediaOperation = <T = unknown>(operationId: string) => request<MediaOperationSummary<T>>('/media/operations/' + encodeURIComponent(operationId) + '/continue', { method: 'POST', body: '{}' }, true, 3_000);
export const cancelMediaOperation = <T = unknown>(operationId: string) => request<MediaOperationSummary<T>>('/media/operations/' + encodeURIComponent(operationId) + '/cancel', { method: 'POST', body: '{}' }, true, 3_000);

async function waitMediaOperation<T>(initial: MediaOperationSummary<T>, options: MediaOperationWaitOptions<T> = {}): Promise<T> {
  let operation = initial;
  while (true) {
    options.onUpdate?.(operation);
    if (operation.state === 'ready' && operation.result) return operation.result;
    if (operation.state === 'failed') {
      const error = operation.error;
      throw new ApiError(409, {
        code: error?.code || 'media_operation_failed',
        message: error?.message || 'media operation failed',
        user_message: error?.user_message || '媒体操作失败，请稍后重试',
        operation_id: operation.operation_id,
        retryable: error?.retryable ?? true,
      });
    }
    if (operation.state === 'cancelled') {
      throw new ApiError(409, {
        code: 'media_operation_cancelled',
        message: 'media operation cancelled',
        user_message: '媒体操作已取消',
        operation_id: operation.operation_id,
        retryable: true,
      });
    }
    const pollMs = operation.elapsed_ms < operation.checkpoint_ms ? 1_000 : 2_000;
    await abortableDelay(pollMs, options.signal);
    operation = await getMediaOperationBatched<T>(operation.operation_id);
  }
}

type PendingOperationRead = {
  resolve: (operation: MediaOperationSummary<unknown>) => void;
  reject: (error: unknown) => void;
};
const pendingOperationReads = new Map<string, PendingOperationRead[]>();
let pendingOperationReadTimer: number | undefined;

function getMediaOperationBatched<T>(operationId: string): Promise<MediaOperationSummary<T>> {
  return new Promise((resolve, reject) => {
    const readers = pendingOperationReads.get(operationId) ?? [];
    readers.push({
      resolve: (operation) => resolve(operation as MediaOperationSummary<T>),
      reject,
    });
    pendingOperationReads.set(operationId, readers);
    if (pendingOperationReadTimer === undefined) {
      pendingOperationReadTimer = window.setTimeout(flushMediaOperationReads, 25);
    }
  });
}

async function flushMediaOperationReads() {
  pendingOperationReadTimer = undefined;
  const batch = new Map(pendingOperationReads);
  pendingOperationReads.clear();
  try {
    const operations = await getMediaOperations([...batch.keys()]);
    const byId = new Map(operations.map((operation) => [operation.operation_id, operation]));
    for (const [operationId, readers] of batch) {
      const operation = byId.get(operationId);
      if (!operation) {
        const error = new ApiError(404, { code: 'media_operation_not_found', message: 'media operation not found', operation_id: operationId, retryable: false });
        readers.forEach((reader) => reader.reject(error));
      } else {
        readers.forEach((reader) => reader.resolve(operation));
      }
    }
  } catch (error) {
    for (const readers of batch.values()) readers.forEach((reader) => reader.reject(error));
  }
}

function abortableDelay(delayMs: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.reject(new DOMException('Aborted', 'AbortError'));
  return new Promise((resolve, reject) => {
    const timer = window.setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, delayMs);
    const onAbort = () => {
      window.clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      reject(new DOMException('Aborted', 'AbortError'));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}


export interface GbSessionConfigInfo { domain: string; domain_id: string; wan_ip: string; wan_port: number }
export interface GbDeviceInfo { device_id: string; session_node_id: string; domain_id: string; domain: string; longitude: string | null; latitude: string | null; address: string | null; pwd: string | null; pwd_check: number; alias: string | null; status: number; heartbeat_sec: number; snapshot_to_mode: number; del: number; create_time: string | null; tenant_id: string | null; sys_org_code: string | null; create_by: string | null; update_by: string | null; update_time: string | null; monitor_status: number; device_type: string | null; manufacturer: string | null; model: string | null; firmware: string | null; gb_version: string | null; max_camera: number; camera_in_count: number; camera_off_count: number; register_time: string | null }
export interface GbDevicePage { items: GbDeviceInfo[]; total: number; page: number; page_size: number }
export interface GbDevicePayload { device_id?: string; session_node_id?: string; domain_id?: string; domain?: string; longitude?: string; latitude?: string; address?: string; pwd?: string; pwd_check?: number; alias?: string; status?: number; heartbeat_sec?: number; snapshot_to_mode?: number; tenant_id?: string; sys_org_code?: string; create_by?: string; update_by?: string }
export interface GbChannelInfo { device_id: string; channel_id: string; name: string; manufacturer: string; model: string; owner: string; status: string; civil_code: string; address: string; parent_id: string; ip_address: string; port: number; longitude: string; latitude: string; ptz_type: string; alias_name: string; pic_url: string; snapshot: number; over_pic_id: string; ptz_enable: number; broadcast_enable: number; audio_enable: number; record_enable: number; playback_enable: number; alarm_enable: number; biz_enable: number; sort_no: number; created_at_ms: number; updated_at_ms: number; cover_image_id: string }
export interface GbChannelPayload { channel_id: string; name?: string; manufacturer?: string; model?: string; owner?: string; status?: string; civil_code?: string; address?: string; parent_id?: string; ip_address?: string; port?: number; longitude?: string; latitude?: string; ptz_type?: string; alias_name?: string; pic_url?: string; snapshot?: number; over_pic_id?: string; ptz_enable?: number; broadcast_enable?: number; audio_enable?: number; record_enable?: number; playback_enable?: number; alarm_enable?: number; biz_enable?: number; sort_no?: number }
export interface GbChannelImageInfo { image_id: string; device_id: string; channel_id: string; image_url: string; created_at_ms: number; file_name: string; content_type: string; file_size: number; can_preview: boolean; session_node_id: string }
export interface GbChannelImageAccess { url: string; expires_at_ms: number; content_type: string; file_name: string; file_size: number }
export interface GbChannelImagePage { items: GbChannelImageInfo[]; total: number; page: number; page_size: number }
export interface GbChannelImageListParams { session_node_id: string; start_time_ms?: number; end_time_ms?: number; page?: number; page_size?: number }
export interface GbResourceConfirmationInfo { status: number; resource_kind: string; owner_scope: string; owner_id: string; suggested_enum_id: string; source_parent_id: string; confirmed_by: string; confirmed_at_ms: number; remark: string }
export interface GbResourceInfo { device_id: string; resource_id: string; name: string; status: string; parent_id: string; type_code: string; enum_id: string; enum_name: string; suggested_kind: string; classification_mode: 'default' | 'manual' | 'manual_stale' | 'unknown' | 'conflict' | 'orphan'; effective_kind: string; effective_owner_scope: string; effective_owner_id: string; warning: string; biz_enable: number; owner_biz_enable: number; supported: boolean; available: boolean; unavailable_reason: string; confirmation: GbResourceConfirmationInfo | null }
export interface GbResourceConfirmationPayload { request_id: string; resource_kind: 'video' | 'audio_input' | 'audio_output' | 'other'; owner_scope: 'device' | 'resource'; owner_id: string; remark?: string }
export interface GbSnapshotInfo { operation_id: string; device_id: string; channel_id: string; session_id: string; session_node_id: string; image_ids: string[] }
export type GbRecordQueryStatus = 'QUERYING' | 'READY' | 'EMPTY' | 'FAILED';
export interface GbRecordQueryBatchInfo { batch_id: string; status: GbRecordQueryStatus; start_time_sec: number; end_time_sec: number; created_at_ms: number }
export interface GbRecordSegmentInfo { segment_id: number; batch_id: string; device_id: string; channel_id: string; remote_device_id: string; name: string; file_path: string; address: string; start_time_sec: number; end_time_sec: number; secrecy: number; record_type: string; recorder_id: string; file_size: number }
export interface GbChannelRecordsInfo { current_batch: GbRecordQueryBatchInfo | null; attempt_batch: GbRecordQueryBatchInfo | null; segments: GbRecordSegmentInfo[]; next_query_at_ms: number; server_time_ms: number; total: number; page: number; page_size: number }
export interface GbRecordQueryPayload { request_id: string; session_node_id: string; start_time_sec: number; end_time_sec: number }
export interface GbRecordListParams { session_node_id: string; start_time_sec?: number; end_time_sec?: number; page?: number; page_size?: number }
export type CloudRecordingStatus = 'STARTING' | 'RUNNING' | 'STOPPING' | 'COMPLETED' | 'STOPPED' | 'PARTIAL' | 'FAILED' | 'DELETING' | 'DELETED';
export type CloudRecordingFileState = 'NONE' | 'WRITING' | 'READY' | 'MISSING' | 'DELETED';
export interface CloudRecordingSummary {
  task_id: string; request_id: string; session_node_id: string; device_id: string; channel_id: string;
  start_time_sec: number; end_time_sec: number; requested_duration_sec: number; status: CloudRecordingStatus;
  file_state: CloudRecordingFileState; progress_percent: number; recorded_duration_ms: number; progress_stale: boolean;
  current_size_bytes: number; final_size_bytes: number; file_format: string; requested_by: string;
  created_at_ms: number; started_at_ms: number; finished_at_ms: number; updated_at_ms: number;
  error_code: string; error_message: string; can_stop: boolean; can_play: boolean; can_download: boolean; can_delete: boolean;
}
export interface CloudRecordingList { items: CloudRecordingSummary[]; total: number; page: number; page_size: number }
export interface CloudRecordingAccess { url: string; expires_at_ms: number; content_type: string; file_name: string; file_size: number }
export type MediaTransport = 'udp' | 'tcp_active' | 'tcp_passive';
export interface GbStreamPayload { request_id: string; session_node_id?: string; token?: string; start_time_sec?: number; end_time_sec?: number; playback_id?: string; trans_mode?: MediaTransport; output_type?: string; audio_codec?: 'aac'; stream_profile?: StreamProfile }
export interface GbBroadcastTargetPayload { device_id: string; channel_id: string; session_node_id?: string; trans_mode?: MediaTransport }
export interface GbBroadcastOperationPayload {
  request_id: string; token?: string; default_trans_mode?: MediaTransport; codec: 'PCMA'; sample_rate: 8000;
  channel_count: 1; frame_duration_ms: 20; targets: GbBroadcastTargetPayload[];
}
export interface GbBroadcastTargetSummary extends GbBroadcastTargetPayload {
  target_key: string; session_node_id: string; leg_id: string; transport: MediaTransport;
  profile: string; state: 'starting' | 'running' | 'stopping' | 'stopped' | 'failed'; reason: string;
}
export interface GbBroadcastOperationSummary {
  broadcast_id: string; stream_node_id: string; input_url: string;
  state: 'starting' | 'running' | 'partial' | 'stopping' | 'stopped' | 'failed';
  target_summaries: GbBroadcastTargetSummary[];
}

const gbPath = (value: string) => encodeURIComponent(value);
export const getGbSessionNodeConfig = (nodeId: string) => request<GbSessionConfigInfo>('/gb28181/session-nodes/' + gbPath(nodeId) + '/config');
export const listGbDevicePage = (page = 1, pageSize = 20, sessionNodeId = '', domainId = '', deviceId = '', deviceName = '', registeredOnly = false, monitorStatus?: number) => {
  const query = new URLSearchParams({ page: String(page), page_size: String(pageSize), session_node_id: sessionNodeId, domain_id: domainId, device_id: deviceId, device_name: deviceName, registered_only: String(registeredOnly) });
  if (monitorStatus !== undefined) query.set('monitor_status', String(monitorStatus));
  return request<GbDevicePage>('/gb28181/devices?' + query);
};
export const createGbDevice = (payload: GbDevicePayload) => request<GbDeviceInfo>('/gb28181/devices', { method: 'POST', body: JSON.stringify(payload) });
export const updateGbDevice = (deviceId: string, payload: GbDevicePayload) => request<GbDeviceInfo>('/gb28181/devices/' + gbPath(deviceId), { method: 'POST', body: JSON.stringify(payload) });
export const deleteGbDevice = (deviceId: string, sessionNodeId: string, domainId: string) => request<void>('/gb28181/devices/' + gbPath(deviceId) + '/delete', { method: 'POST', body: JSON.stringify({ session_node_id: sessionNodeId, domain_id: domainId }) });
export const listGbChannels = (deviceId: string, sessionNodeId = '') => request<GbChannelInfo[]>('/gb28181/devices/' + gbPath(deviceId) + '/channels?session_node_id=' + gbPath(sessionNodeId));
export const listGbResources = (deviceId: string, sessionNodeId = '') => request<GbResourceInfo[]>('/gb28181/devices/' + gbPath(deviceId) + '/resources?session_node_id=' + gbPath(sessionNodeId));
export const saveGbResourceConfirmation = (deviceId: string, resourceId: string, payload: GbResourceConfirmationPayload) => request<GbResourceInfo>('/gb28181/devices/' + gbPath(deviceId) + '/resources/' + gbPath(resourceId) + '/confirmation', { method: 'POST', body: JSON.stringify(payload) });
export const resetGbResourceConfirmation = (deviceId: string, resourceId: string, requestId: string) => request<GbResourceInfo>('/gb28181/devices/' + gbPath(deviceId) + '/resources/' + gbPath(resourceId) + '/confirmation/reset', { method: 'POST', body: JSON.stringify({ request_id: requestId }) });
export const updateGbChannel = (deviceId: string, channelId: string, payload: GbChannelPayload) => request<GbChannelInfo>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId), { method: 'POST', body: JSON.stringify(payload) });
export const listGbChannelImages = (deviceId: string, channelId: string, params: GbChannelImageListParams) => {
  const query = new URLSearchParams({
    session_node_id: params.session_node_id,
    page: String(params.page || 1),
    page_size: String(params.page_size || 12),
  });
  if (params.start_time_ms) query.set('start_time_ms', String(params.start_time_ms));
  if (params.end_time_ms) query.set('end_time_ms', String(params.end_time_ms));
  return request<GbChannelImagePage>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/images?' + query);
};
export const issueGbChannelImageAccess = (deviceId: string, channelId: string, imageId: string, sessionNodeId: string, mode: 'inline' | 'attachment' = 'inline') => request<GbChannelImageAccess>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/images/' + gbPath(imageId) + '/access', { method: 'POST', body: JSON.stringify({ session_node_id: sessionNodeId, mode }) });
export const setGbChannelCover = (deviceId: string, channelId: string, imageId: string, sessionNodeId: string) => request<GbChannelInfo>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/images/' + gbPath(imageId) + '/cover', { method: 'POST', body: JSON.stringify({ session_node_id: sessionNodeId }) });
export const getGbChannelRecords = (deviceId: string, channelId: string, params: GbRecordListParams) => {
  const query = new URLSearchParams({
    session_node_id: params.session_node_id,
    page: String(params.page || 1),
    page_size: String(params.page_size || 10),
  });
  if (params.start_time_sec) query.set('start_time_sec', String(params.start_time_sec));
  if (params.end_time_sec) query.set('end_time_sec', String(params.end_time_sec));
  return request<GbChannelRecordsInfo>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/records?' + query);
};
export const queryGbChannelRecords = (deviceId: string, channelId: string, payload: GbRecordQueryPayload) => request<GbChannelRecordsInfo>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/records/query', { method: 'POST', body: JSON.stringify(payload) });
export const createCloudRecording = (deviceId: string, channelId: string, payload: { request_id: string; session_node_id: string; start_time_sec: number; end_time_sec: number }) => request<CloudRecordingSummary>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/cloud-recordings', { method: 'POST', body: JSON.stringify(payload) });
export const listCloudRecordings = (deviceId: string, channelId: string, sessionNodeId: string, page = 1, pageSize = 50) => request<CloudRecordingList>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/cloud-recordings?session_node_id=' + gbPath(sessionNodeId) + '&page=' + page + '&page_size=' + pageSize);
export const stopCloudRecording = (taskId: string, requestId: string) => request<CloudRecordingSummary>('/gb28181/cloud-recordings/' + gbPath(taskId) + '/stop', { method: 'POST', body: JSON.stringify({ request_id: requestId }) });
export const deleteCloudRecording = (taskId: string, requestId: string) => request<CloudRecordingSummary>('/gb28181/cloud-recordings/' + gbPath(taskId) + '/delete', { method: 'POST', body: JSON.stringify({ request_id: requestId }) });
export const issueCloudRecordingAccess = (taskId: string, mode: 'inline' | 'attachment') => request<CloudRecordingAccess>('/gb28181/cloud-recordings/' + gbPath(taskId) + '/access', { method: 'POST', body: JSON.stringify({ mode }) });
export async function startGbPreview(
  deviceId: string,
  channelId: string,
  payload: GbStreamPayload,
  options: MediaOperationWaitOptions<StreamSummary> = {},
): Promise<StreamSummary> {
  const operation = await request<MediaOperationSummary<StreamSummary>>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/preview', { method: 'POST', body: JSON.stringify(payload) }, true, 3_000);
  return waitMediaOperation(operation, options);
}
export async function startGbPlayback(
  deviceId: string,
  channelId: string,
  payload: GbStreamPayload,
  options: MediaOperationWaitOptions<StreamSummary> = {},
): Promise<StreamSummary> {
  const operation = await request<MediaOperationSummary<StreamSummary>>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/playback', { method: 'POST', body: JSON.stringify(payload) }, true, 3_000);
  return waitMediaOperation(operation, options);
}
export const startGbBroadcast = (payload: GbBroadcastOperationPayload) => request<GbBroadcastOperationSummary>('/gb28181/broadcasts/start', { method: 'POST', body: JSON.stringify(payload) });
export const stopGbBroadcast = (broadcastId: string, requestId = `ui-broadcast-stop-${Date.now()}`) => request<GbBroadcastOperationSummary>('/gb28181/broadcasts/' + gbPath(broadcastId) + '/stop-all', { method: 'POST', body: JSON.stringify({ request_id: requestId }) });
export const stopGbBroadcastTarget = (broadcastId: string, legId: string, requestId = `ui-broadcast-leg-stop-${Date.now()}`) => request<GbBroadcastOperationSummary>('/gb28181/broadcasts/' + gbPath(broadcastId) + '/targets/' + gbPath(legId) + '/stop', { method: 'POST', body: JSON.stringify({ request_id: requestId }) });
export interface GbPtzPayload { leftRight: number; upDown: number; inOut: number; horizonSpeed: number; verticalSpeed: number; zoomSpeed: number }
export const sendGbPtz = (deviceId: string, channelId: string, payload: GbPtzPayload) => request<{ accepted: boolean; count: number }>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/ptz', { method: 'POST', body: JSON.stringify({ deviceId, channelId, ...payload }) });
export interface CaptureSchedule {
  device_id: string; channel_id: string; revision: number; enabled: boolean;
  interval_sec: number; next_ms: number; last_ms: number; last_state: string;
}
const schedulePath = (device: string, channel: string) =>
  '/gb28181/devices/' + gbPath(device) + '/channels/' + gbPath(channel) + '/capture-schedule';
export const getCaptureSchedule = (device: string, channel: string) =>
  request<CaptureSchedule>(schedulePath(device, channel));
export const saveCaptureSchedule = (schedule: CaptureSchedule) =>
  request<CaptureSchedule>(schedulePath(schedule.device_id, schedule.channel_id), {
    method: 'POST',
    body: JSON.stringify({ request_id: 'schedule-' + crypto.randomUUID(), revision: schedule.revision,
      enabled: schedule.enabled, interval_sec: schedule.interval_sec }),
  });
export const takeGbSnapshot = (deviceId: string, channelId: string) => request<GbSnapshotInfo>('/gb28181/devices/' + gbPath(deviceId) + '/channels/' + gbPath(channelId) + '/images', { method: 'POST', body: JSON.stringify({ request_id: 'ui-snapshot-' + Date.now() }) });
