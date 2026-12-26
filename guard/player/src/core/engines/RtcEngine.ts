import type { GmvEngine, GmvRtcSession, GmvSource, RtcProgress, RtcSignal } from '../types';

const RENEW_INTERVAL_MS = 7_000;
const SIGNAL_TIMEOUT_MS = 4_000;

function withoutRemoteCandidates(sdp: string): string {
  return sdp
    .split(/\r?\n/)
    .filter((line) => !line.startsWith('a=candidate:') && line !== 'a=end-of-candidates')
    .join('\r\n')
    .replace(/\r?\n?$/, '\r\n');
}

export class RtcEngine implements GmvEngine {
  readonly protocol = 'webrtc' as const;
  private video?: HTMLVideoElement;
  private peer?: RTCPeerConnection;
  private source?: GmvSource;
  private session?: GmvRtcSession;
  private media?: MediaStream;
  private outputId = '';
  private negotiation = 0;
  private sequence = 0;
  private renewTimer?: number;
  private statsTimer?: number;
  private restartInFlight?: Promise<void>;
  private destroyed = false;
  private switches = 0;
  private frames = 0;
  private audioPackets = 0;
  private audioCodec?: RtcProgress['audioCodec'];
  private phase: RtcProgress['phase'] = 'recovering';
  private recovering = false;
  private relayRequired = false;
  private policy: RtcSignal['policy'] = 'AUTO';
  private recoveringSince = 0;
  private freshFrame = false;
  private lastFrame = 0;
  private frameWatch?: number;
  private jitter?: number;
  private rtt?: number;
  private startedAt = 0;
  private firstFrameMs?: number;
  private maxFrameGapMs?: number;
  private recoveryTimer?: number;
  private switchMs?: number;
  private recoveryMs?: number;
  private recoveryFrameAt?: number;
  private freezes?: number;
  private freezeMs?: number;
  private videoKbps?: number;
  private retransmitPerMille?: number;
  private previousVideo?: { timestamp: number; bytes: number; packets: number; retransmitted?: number };
  private lastPath?: RtcProgress['path'];

  constructor(private readonly report: (message: string) => void) {}

  async attach(video: HTMLVideoElement, source: GmvSource): Promise<void> {
    if (source.protocol !== 'webrtc' || !source.rtc) throw new Error('WebRTC 会话配置缺失');
    const policy = source.rtc.policy ?? 'AUTO';
    if (policy !== 'AUTO' && policy !== 'DIRECT_ONLY') throw new Error('当前服务不支持该 WebRTC 路径策略');
    this.startedAt = performance.now();
    this.policy = policy;
    this.destroyed = false;
    this.video = video;
    this.source = source;
    this.session = source.rtc;
    this.negotiation = 1;
    this.sequence = 0;
    this.switches = 0;
    this.frames = 0;
    this.audioPackets = 0;
    this.audioCodec = undefined;

    const servers = source.rtc.iceServers ?? [];
    const iceServers = servers.filter((s) => [s.urls].flat().every((url) => /^stuns?:/i.test(url)));
    const peer = new RTCPeerConnection({ iceServers });
    this.peer = peer;
    const media = new MediaStream();
    this.media = media;
    video.srcObject = media;
    video.playsInline = true;
    peer.ontrack = (event) => {
      if (this.peer !== peer || this.destroyed) return;
      if (!media.getTracks().some((track) => track.id === event.track.id)) media.addTrack(event.track);
      event.track.onended = () => {
        if (this.peer !== peer || this.destroyed || event.track.kind === 'audio') return;
        this.fail();
      };
    };
    peer.oniceconnectionstatechange = () => {
      if (this.peer !== peer || this.destroyed) return;
      const state = peer.iceConnectionState;
      if (state === 'failed' || state === 'disconnected') {
        this.progress('degraded');
        if (state === 'failed' && !this.recovering) void this.restart();
      }
    };

    const videoTransceiver = peer.addTransceiver('video', { direction: 'recvonly' });
    this.setCodecPreferences(videoTransceiver, 'video', source.codec);
    if (source.hasAudio !== false) {
      this.setCodecPreferences(peer.addTransceiver('audio', { direction: 'recvonly' }), 'audio');
    }

    await this.exchangeOffer(peer, false);
    if (this.destroyed || this.peer !== peer) return;
    this.lastFrame = performance.now();
    const onFrame = () => {
      if (this.peer !== peer) return;
      const now = performance.now();
      if (this.firstFrameMs !== undefined && this.lastFrame > 0 && !video.paused) {
        this.maxFrameGapMs = Math.max(this.maxFrameGapMs ?? 0, Math.round(now - this.lastFrame));
      }
      this.lastFrame = now;
      this.firstFrameMs ??= Math.round(this.lastFrame - this.startedAt);
      if (this.recovering && !this.restartInFlight) {
        this.freshFrame = true;
        this.recoveryFrameAt ??= this.lastFrame;
      }
      this.frameWatch = video.requestVideoFrameCallback(onFrame);
    };
    this.frameWatch = video.requestVideoFrameCallback?.(onFrame);
    let sampling: number | undefined;
    this.statsTimer = window.setInterval(() => {
      if (this.peer !== peer) return;
      if (!this.recovering && this.frameWatch !== undefined && !video.paused && performance.now() - this.lastFrame > 5000) {
        void this.restart();
      }
      const generation = this.negotiation;
      if (this.restartInFlight || sampling === generation) return;
      sampling = generation;
      void this.sampleStats(peer).catch(() => undefined).finally(() => {
        if (sampling === generation) sampling = undefined;
      });
    }, 1_000);
    this.renewTimer = window.setInterval(() => {
      const generation = this.negotiation;
      void this.renew().catch(() => { if (this.peer === peer && this.negotiation === generation) this.fail(); });
    }, RENEW_INTERVAL_MS);
  }

  async restart(): Promise<void> {
    if (this.destroyed || !this.peer || !this.session) return;
    if (this.restartInFlight) return this.restartInFlight;
    const peer = this.peer;
    if (this.recovering || !this.outputId) return;
    this.freshFrame = false;
    this.recovering = true;
    this.recoveringSince = performance.now();
    this.recoveryTimer = window.setTimeout(() => {
      if (this.peer === peer && this.recovering) this.fail();
    }, 15_000);
    this.recoveryFrameAt = undefined;
    this.recoveryMs = undefined;
    this.switchMs = undefined;
    this.previousVideo = undefined;
    this.videoKbps = undefined;
    this.retransmitPerMille = undefined;
    this.restartInFlight = this.exchangeOffer(peer, true)
      .catch(() => this.fail())
      .finally(() => { this.restartInFlight = undefined; });
    this.progress('recovering');
    return this.restartInFlight;
  }

  play(): Promise<void> | void {
    if (this.video?.paused) this.lastFrame = performance.now();
    return this.video?.play();
  }

  pause(): void {
    this.video?.pause();
    this.lastFrame = 0;
  }

  recoverMediaError(): boolean {
    if (!this.peer || this.destroyed) return false;
    void this.restart().catch((error) => this.report(error instanceof Error ? error.message : 'WebRTC 恢复失败'));
    return true;
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    if (this.frameWatch !== undefined) this.video?.cancelVideoFrameCallback?.(this.frameWatch);
    window.clearTimeout(this.recoveryTimer);
    if (this.renewTimer !== undefined) window.clearInterval(this.renewTimer);
    if (this.statsTimer !== undefined) window.clearInterval(this.statsTimer);
    this.renewTimer = undefined;
    this.statsTimer = undefined;
    this.peer?.close();
    this.progress('closed');
    const session = this.session;
    if (session) {
      const closing = session.close ? session.close() : session.signal({
        policy: this.policy, action: 'close', output_id: this.outputId, peer_id: session.peerId,
        negotiation: this.negotiation, sequence: ++this.sequence,
      });
      void closing.catch(() => undefined);
    }
    this.media?.getTracks().forEach((track) => track.stop());
    if (this.video) this.video.srcObject = null;
    this.peer = undefined;
    this.video = undefined;
    this.media = undefined;
    this.session = undefined;
    this.source = undefined;
  }

  private async exchangeOffer(peer: RTCPeerConnection, restart: boolean): Promise<void> {
    const session = this.session;
    const source = this.source;
    if (!session || !source || this.destroyed) throw new Error('WebRTC 会话已结束');
    if (restart) this.negotiation += 1;
    const offer = await peer.createOffer({ iceRestart: restart });
    if (this.destroyed || this.peer !== peer) return;
    const rawOffer = offer.sdp;
    if (!rawOffer) throw new Error('WebRTC Offer 缺失');
    const ack = await this.withTimeout(session.signal({
      policy: this.policy,
      peer_id: session.peerId,
      output_id: this.outputId,
      negotiation: this.negotiation,
      sequence: ++this.sequence,
      action: 'offer',
      offer: withoutRemoteCandidates(rawOffer),
    }));
    if (this.destroyed || this.peer !== peer) return;
    if (ack.closed || !ack.output_id || (this.outputId && this.outputId !== ack.output_id)) {
      throw new Error('WebRTC 输出不匹配');
    }
    this.outputId = ack.output_id;
    if (ack.negotiation !== this.negotiation) throw new Error('WebRTC 协商代次不匹配');
    const answer = await this.withTimeout(session.signal({
      policy: this.policy,
      peer_id: session.peerId,
      output_id: this.outputId,
      negotiation: this.negotiation,
      sequence: this.sequence,
      action: 'answer',
    }));
    if (this.destroyed || this.peer !== peer) return;
    if (answer.closed || !answer.answer || answer.output_id !== this.outputId || answer.negotiation !== this.negotiation) {
      throw new Error('WebRTC Answer 缺失或代次不匹配');
    }
    // The ICE restart uses only the credentials scoped to its own answer.
    if (this.policy === 'DIRECT_ONLY' && (answer.turn || /^a=candidate:.*\btyp relay\b/im.test(answer.answer))) throw new Error('直连策略禁止中继');
    const relay = answer.turn;
    if (this.relayRequired && !relay) throw new Error('中继授权缺失');
    this.relayRequired = restart && !!relay;
    if (relay) {
      const { urls, username, credential, expires_at_ms } = relay;
      const endpoints = [urls].flat();
      if (!username || !credential || !Number.isSafeInteger(expires_at_ms) || expires_at_ms <= Date.now() + SIGNAL_TIMEOUT_MS ||
          !endpoints.length || endpoints.some((url) => !/^turns?:/i.test(url))) throw new Error('中继授权无效或已过期');
      const config = peer.getConfiguration();
      const stun = (config.iceServers ?? []).filter((s) => [s.urls].flat().every((url) => /^stuns?:/i.test(url)));
      peer.setConfiguration({ ...config, iceTransportPolicy: restart ? 'relay' : 'all',
        iceServers: [...stun, { urls, username, credential }] });
    }
    await peer.setLocalDescription(offer);
    if (this.destroyed || this.peer !== peer) return;
    await peer.setRemoteDescription({ type: 'answer', sdp: answer.answer });
  }

  private async renew(): Promise<void> {
    const session = this.session;
    if (!session || this.destroyed || !this.outputId || this.restartInFlight) return;
    const generation = this.negotiation;
    const reply = await this.withTimeout(session.signal({
      policy: this.policy,
      peer_id: session.peerId,
      output_id: this.outputId,
      negotiation: this.negotiation,
      sequence: ++this.sequence,
      action: 'renew',
    }));
    if (generation !== this.negotiation || this.destroyed) return;
    if (reply.closed || reply.output_id !== this.outputId || reply.negotiation !== this.negotiation) throw new Error('WebRTC 租约已关闭');
  }

  private setCodecPreferences(transceiver: RTCRtpTransceiver, kind: 'video' | 'audio', codec?: string): void {
    const supported = RTCRtpReceiver.getCapabilities(kind)?.codecs ?? [];
    const allowed = kind === 'audio' ? ['audio/pcma', 'audio/pcmu', 'audio/opus']
      : codec ? ['video/' + codec] : ['video/h264', 'video/h265'];
    const preferred = supported.filter((item) => allowed.includes(item.mimeType.toLowerCase()));
    if (!preferred.length) throw new Error('浏览器与媒体源没有共同编码');
    transceiver.setCodecPreferences(preferred);
  }

  private async sampleStats(peer: RTCPeerConnection): Promise<void> {
    const generation = this.negotiation;
    const stats = await peer.getStats();
    if (this.peer !== peer || generation !== this.negotiation) return;
    let selected = false;
    for (const r of stats.values()) {
      if (r.type === 'inbound-rtp' && r.kind === 'audio') {
        this.audioPackets = r.packetsReceived;
        const mime = stats.get(r.codecId)?.mimeType?.toLowerCase();
        this.audioCodec = mime === 'audio/opus' ? 'OPUS' : mime === 'audio/pcma' ? 'PCMA' : mime === 'audio/pcmu' ? 'PCMU' : undefined;
      }
      if (r.type === 'inbound-rtp' && r.kind === 'video') {
        this.frames = r.framesDecoded ?? this.frames;
        this.freezes = r.freezeCount;
        this.freezeMs = r.totalFreezesDuration === undefined ? undefined : Math.round(r.totalFreezesDuration * 1000);
        const prev = this.previousVideo;
        if (prev && r.timestamp <= prev.timestamp) return;
        this.videoKbps = prev && r.bytesReceived >= prev.bytes
          ? Math.round((r.bytesReceived - prev.bytes) * 8 / (r.timestamp - prev.timestamp)) : undefined;
        this.retransmitPerMille = prev && prev.retransmitted !== undefined &&
          r.retransmittedPacketsReceived >= prev.retransmitted && r.packetsReceived > prev.packets
          ? Math.round(1000 * (r.retransmittedPacketsReceived - prev.retransmitted) / (r.packetsReceived - prev.packets)) : undefined;
        this.previousVideo = { timestamp: r.timestamp, bytes: r.bytesReceived,
          packets: r.packetsReceived, retransmitted: r.retransmittedPacketsReceived };
        this.jitter = r.jitter === undefined ? undefined : Math.round(r.jitter * 1000);
      }
      if (r.type !== 'transport' || !r.selectedCandidatePairId) continue;
      const pair = stats.get(r.selectedCandidatePairId);
      if (pair?.state !== 'succeeded') continue;
      const local = stats.get(pair.localCandidateId);
      const remote = stats.get(pair.remoteCandidateId);
      if (!local?.candidateType || !remote?.candidateType) continue;
      selected = true;
      this.rtt = pair.currentRoundTripTime === undefined ? undefined : Math.round(pair.currentRoundTripTime * 1000);
      const path = [local.candidateType, remote.candidateType].includes('relay') ? 'TURN_RELAY' : 'DIRECT';
      if (this.policy === 'DIRECT_ONLY' && path === 'TURN_RELAY') {
        this.fail();
        return;
      }
      if (this.lastPath !== path) {
        const changed = !!this.lastPath;
        this.lastPath = path;
        if (changed) {
          this.switches++;
          this.switchMs = this.recovering ? Math.round(performance.now() - this.recoveringSince) : undefined;
          if (this.recovering) {
            this.freshFrame = false;
            this.recoveryFrameAt = undefined;
          }
        }
        this.progress(changed ? 'path.changed' : 'connected');
      }
    }
    if (this.recovering && !this.restartInFlight && selected && this.freshFrame &&
        (!this.relayRequired || this.lastPath === 'TURN_RELAY') &&
        peer.connectionState === 'connected') {
      this.recovering = false;
      window.clearTimeout(this.recoveryTimer);
      this.recoveryMs = Math.round((this.recoveryFrameAt ?? performance.now()) - this.recoveringSince);
      this.progress('recovered');
    } else if (selected && this.lastPath) this.progress(this.phase);
  }

  private progress(phase: RtcProgress['phase']): void {
    this.phase = phase;
    this.session?.progress?.({
      phase, path: this.lastPath, switches: this.switches, frames: this.frames, audioPackets: this.audioPackets, audioCodec: this.audioCodec,
      firstFrameMs: this.firstFrameMs, maxFrameGapMs: this.maxFrameGapMs, switchMs: this.switchMs, recoveryMs: this.recoveryMs,
      freezes: this.freezes, freezeMs: this.freezeMs, videoKbps: this.videoKbps,
      retransmitPerMille: this.retransmitPerMille, muted: this.video?.muted,
      ice: this.peer?.iceConnectionState, negotiation: this.negotiation, jitterMs: this.jitter, rttMs: this.rtt,
    });
  }

  private fail(): void {
    if (this.destroyed) return;
    this.progress('failed');
    this.destroy();
    this.report('WebRTC 连接已结束，请重新预览');
  }

  private async withTimeout<T>(promise: Promise<T>): Promise<T> {
    let timeout: number | undefined;
    try {
      return await Promise.race([
        promise,
        new Promise<T>((_, reject) => { timeout = window.setTimeout(() => reject(new Error('WebRTC 信令超时')), SIGNAL_TIMEOUT_MS); }),
      ]);
    } finally {
      if (timeout !== undefined) window.clearTimeout(timeout);
    }
  }
}

