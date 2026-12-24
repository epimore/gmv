export type GmvProtocol = 'flv' | 'fmp4' | 'hls' | 'mp4' | 'webrtc';
export type GmvCodec = 'h264' | 'h265';
export type GmvMediaMode = 'live' | 'playback';
export type GmvPlaybackRateMode = 'local-file' | 'remote-stream' | 'disabled';
export type GmvDeviceStatus = 'online' | 'offline' | 'playing' | 'reconnecting' | 'error' | 'idle';
export type GmvStreamProfile = 'main' | 'sub';
export type GmvStreamProfileVerification = 'confirmed' | 'unverified' | 'unspecified';
export type GmvSourceAudioState = 'not_expected' | 'declared_unobserved' | 'detected_unready' | 'ready' | 'unavailable' | 'failed' | 'unspecified';
export type GmvOutputAudioMode = 'none' | 'silent_placeholder' | 'real' | 'unspecified';

export interface RtcSignal {
  peer_id: string;
  output_id: string;
  negotiation: number;
  sequence: number;
  policy: 'AUTO' | 'DIRECT_ONLY';
  action: 'offer' | 'renew' | 'answer' | 'close';
  offer?: string;
}
export interface RtcReply {
  output_id: string;
  negotiation: number;
  answer?: string;
  turn?: RTCIceServer & { expires_at_ms: number };
  connected: boolean;
  closed: boolean;
}
export interface RtcProgress {
  phase: 'connected' | 'path.changed' | 'degraded' | 'recovering' | 'recovered' | 'failed' | 'closed';
  path?: 'DIRECT' | 'TURN_RELAY';
  switches: number;
  frames: number;
  audioPackets: number;
  audioCodec?: 'OPUS' | 'PCMA' | 'PCMU';
  ice?: RTCIceConnectionState;
  negotiation: number;
  jitterMs?: number;
  rttMs?: number;
  firstFrameMs?: number;
  maxFrameGapMs?: number;
  switchMs?: number;
  recoveryMs?: number;
  freezes?: number;
  freezeMs?: number;
  videoKbps?: number;
  retransmitPerMille?: number;
  muted?: boolean;
}
export interface GmvRtcSession {
  peerId: string;
  signal(message: RtcSignal): Promise<RtcReply>;
  close?(): Promise<void>;
  progress?(event: RtcProgress): void;
  iceServers?: RTCIceServer[];
  policy?: 'AUTO' | 'DIRECT_ONLY' | 'RELAY_ONLY';
}
export type GmvSource = ({
  protocol: Exclude<GmvProtocol, 'webrtc'>;
  url: string;
  rtc?: never;
} | {
  protocol: 'webrtc';
  url?: never;
  rtc: GmvRtcSession;
}) & {
  codec?: GmvCodec;
  mimeCodec?: string;
  hasAudio?: boolean;
  priority?: number;
  label?: string;
  rateMode?: GmvPlaybackRateMode;
  startupTimeoutMs?: number;
  generation?: number;
}

export interface GmvPlayerCoreOptions {
  video: HTMLVideoElement;
  sources: GmvSource[];
  autoplay?: boolean;
  muted?: boolean;
  fallback?: boolean;
  reconnect?: {
    maxRetries?: number;
    baseDelayMs?: number;
  };
}

export interface GmvEngine {
  readonly protocol: GmvProtocol;
  attach(video: HTMLVideoElement, source: GmvSource): Promise<void> | void;
  play(): Promise<void> | void;
  pause(): void;
  recoverMediaError?(): boolean;
  destroy(): void;
}

export type GmvEngineFactory = () => GmvEngine;

export interface GmvPlayerEvents {
  loading: undefined;
  playing: undefined;
  paused: undefined;
  ended: undefined;
  stalled: undefined;
  reconnecting: { retry: number; reason: string };
  startupProgress: { stage: 'buffering_player'; elapsedMs: number; checkpointMs: number; hardTimeoutMs: number };
  reconnected: undefined;
  error: { code: string; message: string; source?: GmvSource };
  sourceChanged: { source: GmvSource };
  stats: {
    protocol: GmvProtocol;
    codec?: GmvCodec;
    bitrate?: number;
    fps?: number;
    bufferSeconds?: number;
    viewers?: number;
  };
  destroyed: undefined;
}

export type GmvPlayerEvent = keyof GmvPlayerEvents;

export interface GmvOsdItem {
  id: string;
  text: string;
  x: number;
  y: number;
}

export interface GmvAiBox {
  id: string;
  label: string;
  confidence?: number;
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface GmvViewCapabilities {
  ptz?: boolean;
  presets?: boolean;
  snapshot?: boolean;
  record?: boolean;
  playback?: boolean;
  audio?: boolean;
  broadcast?: boolean;
  streamSwitch?: boolean;
  streamProfile?: boolean;
  aiOverlay?: boolean;
}

export type GmvPlayerControl =
  | 'play'
  | 'audio'
  | 'broadcast'
  | 'snapshot'
  | 'outputType'
  | 'info'
  | 'fullscreen'
  | 'ptz'
  | 'record'
  | 'cloudRecord'
  | 'streamSwitch'
  | 'streamProfile'
  | 'playbackRate'
  | 'playbackClip'
  | 'timeline'
  | 'presets';

export type GmvControlsVisibility = 'auto' | 'always' | 'hidden';

export interface GmvPlayerControlsConfig {
  items: GmvPlayerControl[];
  overflowItems?: GmvPlayerControl[];
  visibility?: GmvControlsVisibility;
  autoHideDelayMs?: number;
  playbackRates?: number[];
}

export interface GmvCloudRecordRange {
  startTimeMs: number;
  endTimeMs: number;
}

export interface GmvPlayerControlsState {
  playbackState: GmvDeviceStatus | 'paused';
  audioEnabled: boolean;
  broadcasting?: boolean;
  broadcastBusy?: boolean;
  fullscreen: boolean;
  infoOpen: boolean;
  ptzOpen: boolean;
  recording: boolean;
  playbackRate: number;
  seekMs: number;
  durationMs: number;
  timelineStartTimeMs?: number;
  timelineEndTimeMs?: number;
  cloudRecordLockedRange?: GmvCloudRecordRange;
  selectedSourceUrl: string;
  selectedOutputType: string;
  selectedStreamProfile: GmvStreamProfile;
}

export interface GmvPlayerOutputOption {
  value: string;
  label: string;
}

export interface GmvStreamProfileOption {
  value: GmvStreamProfile;
  label: string;
}

export type GmvPlayerControlAction =
  | { type: 'play-toggle' }
  | { type: 'audio-toggle' }
  | { type: 'broadcast-toggle' }
  | { type: 'snapshot' }
  | { type: 'output-type-change'; outputType: string }
  | { type: 'info-toggle' }
  | { type: 'fullscreen-toggle' }
  | { type: 'ptz-toggle' }
  | { type: 'record-toggle' }
  | { type: 'cloud-record-request' }
  | { type: 'stream-switch'; sourceUrl: string }
  | { type: 'stream-profile-change'; profile: GmvStreamProfile }
  | { type: 'rate-change'; rate: number }
  | { type: 'cloud-record-create'; startTimeMs: number; endTimeMs: number }
  | { type: 'seek'; timeMs: number }
  | { type: 'preset-call'; presetId: string }
  | { type: 'preset-set'; presetId: string };

export interface GmvPtzCommand {
  action:
    | 'up'
    | 'down'
    | 'left'
    | 'right'
    | 'leftUp'
    | 'rightUp'
    | 'leftDown'
    | 'rightDown'
    | 'zoomIn'
    | 'zoomOut'
    | 'focusNear'
    | 'focusFar'
    | 'irisOpen'
    | 'irisClose'
    | 'stop';
  speed: number;
}
