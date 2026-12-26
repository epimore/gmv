import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import { RtcEngine } from '../../src/core/engines/RtcEngine';
import type { GmvSource, RtcSignal } from '../../src/core/types';

class FakePeer {
  iceConnectionState = 'new';
  connectionState = 'connected';
  ontrack?: (event: { track: MediaStreamTrack }) => void;
  oniceconnectionstatechange?: () => void;
  readonly transceivers = [{ mid: '0', setCodecPreferences: vi.fn() }, { mid: '1', setCodecPreferences: vi.fn() }];
  readonly localDescription = { type: 'offer', sdp: 'v=0\r\na=candidate:bad\r\nm=video 9\r\na=recvonly\r\n' };
  addTransceiver = vi.fn(() => this.transceivers.shift());
  createOffer = vi.fn(async () => this.localDescription);
  getConfiguration = vi.fn(() => ({}));
  setConfiguration = vi.fn();
  setLocalDescription = vi.fn(async () => undefined);
  setRemoteDescription = vi.fn(async () => undefined);
  getStats = vi.fn(async () => new Map());
  close = vi.fn();
}
class FakeMediaStream {
  addTrack = vi.fn();
  getTracks = () => [];
}
const signals: RtcSignal[] = [];
const source: GmvSource = {
  protocol: 'webrtc',
  codec: 'h264',
  rtc: {
    peerId: 'peer-1',
    signal: vi.fn(async (message: RtcSignal) => {
      signals.push(message);
      return {
        output_id: 'output-1', negotiation: message.negotiation,
        answer: message.action === 'answer' ? 'v=0\r\n' : undefined,
        connected: true, closed: false,
      };
    }),
    close: vi.fn(async () => undefined),
  },
};
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
  vi.restoreAllMocks();
  signals.length = 0;
});
describe('RtcEngine', () => {
  beforeEach(() => {
    vi.stubGlobal('RTCPeerConnection', FakePeer);
    vi.stubGlobal('RTCRtpReceiver', { getCapabilities: (kind: string) => ({
      codecs: [{ mimeType: kind === 'video' ? 'video/H264' : 'audio/PCMA' }],
    }) });
    vi.stubGlobal('MediaStream', FakeMediaStream);
  });
  it('rejects unsupported video before sending an offer', async () => {
    const engine = new RtcEngine(vi.fn());
    await expect(engine.attach(document.createElement('video'), { ...source, codec: 'h265' })).rejects.toThrow('共同编码');
    engine.destroy();
    expect(signals).toHaveLength(0);
  });

  it('does not revive a peer destroyed while waiting for its answer', async () => {
    vi.useFakeTimers();
    const engine = new RtcEngine(vi.fn());
    const video = document.createElement('video');
    let resolve!: () => void;
    const pending = new Promise<void>((done) => { resolve = done; });
    const rtc = { ...source.rtc!, signal: async (r: RtcSignal) => {
      if (r.action === 'answer') await pending;
      return source.rtc!.signal(r);
    } };
    const mounting = engine.attach(video, { protocol: 'webrtc', rtc });
    await vi.advanceTimersByTimeAsync(1);
    engine.destroy();
    resolve();
    await mounting;
    expect(video.srcObject).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });

  it.each([true, false])('checks the restart authorization before gathering, expired=%s', async (expired) => {
    vi.useFakeTimers();
    const failed = vi.fn();
    const engine = new RtcEngine(failed);
    const rtc = { ...source.rtc!, policy: 'AUTO' as const, signal: async (r: RtcSignal) => {
      const reply = await source.rtc!.signal(r);
      if (r.action !== 'answer') return reply;
      return { ...reply, turn: { urls: 'turn:relay.invalid', username: 'test', credential: 'fixture', expires_at_ms:
        Date.now() + (r.negotiation > 1 && expired ? -1 : 19000) } };
    } };
    await engine.attach(document.createElement('video'), { protocol: 'webrtc', rtc });
    const peer = (engine as unknown as { peer: FakePeer }).peer;
    expect(peer.setConfiguration).toHaveBeenCalledWith(expect.objectContaining({ iceTransportPolicy: 'all' }));
    expect(peer.setConfiguration.mock.invocationCallOrder[0]).toBeLessThan(peer.setLocalDescription.mock.invocationCallOrder[0]);
    peer.setConfiguration.mockClear();
    await engine.restart();
    if (expired) {
      expect(failed).toHaveBeenCalledOnce();
      expect(peer.close).toHaveBeenCalledOnce();
      expect(peer.setConfiguration).not.toHaveBeenCalled();
    } else {
      expect(failed).not.toHaveBeenCalled();
      expect(peer.setConfiguration).toHaveBeenCalledWith(expect.objectContaining({iceTransportPolicy:'relay'}));
      expect(peer.setConfiguration.mock.invocationCallOrder[0]).toBeLessThan(peer.setLocalDescription.mock.invocationCallOrder[1]);
    }
    engine.destroy();
  });

  it('rejects relay-only before creating any offer on an ICE Lite service', async () => {
    const engine = new RtcEngine(vi.fn());
    await expect(engine.attach(document.createElement('video'), { protocol: 'webrtc', rtc: { ...source.rtc!, policy: 'RELAY_ONLY' } })).rejects.toThrow('路径策略');
    expect(signals).toHaveLength(0);
  });

  it('refuses relay candidates on a direct-only answer', async () => {
    const engine = new RtcEngine(vi.fn());
    const rtc = { ...source.rtc!, policy: 'DIRECT_ONLY' as const, signal: async (r: RtcSignal) => {
      const reply = await source.rtc!.signal(r);
      return r.action === 'answer' ? { ...reply, answer: 'a=candidate:fixture typ relay' } : reply;
    } };
    await expect(engine.attach(document.createElement('video'), { protocol: 'webrtc', rtc })).rejects.toThrow('直连策略');
    expect(signals.every((r) => r.policy === 'DIRECT_ONLY')).toBe(true);
    engine.destroy();
  });

  it('ignores a failed renewal from before the ICE restart', async () => {
    vi.useFakeTimers();
    const failed = vi.fn();
    const engine = new RtcEngine(failed);
    let reject!: () => void;
    const rtc = { ...source.rtc!, signal: (r: RtcSignal) => r.action === 'renew'
      ? new Promise<never>((_, fail) => { reject = fail; }) : source.rtc!.signal(r) };
    const video = document.createElement('video');
    await engine.attach(video, { protocol: 'webrtc', rtc });
    await vi.advanceTimersByTimeAsync(7000);
    await engine.restart();
    reject();
    await vi.advanceTimersByTimeAsync(1);
    expect(failed).not.toHaveBeenCalled();
    expect(video.srcObject).not.toBeNull();
    engine.destroy();
  });

  it('confirms recovery only after a selected pair and a new frame', async () => {
    vi.useFakeTimers();
    const progress = vi.fn();
    const engine = new RtcEngine(vi.fn());
    const video = document.createElement('video');
    let frame!: VideoFrameRequestCallback;
    video.requestVideoFrameCallback = (fn) => { frame = fn; return 1; };
    await engine.attach(video, { protocol: 'webrtc', rtc: { ...source.rtc!, progress } });
    const peer = (engine as unknown as {peer: FakePeer}).peer;
    peer.getStats.mockResolvedValue(new Map<string,object>([
      ['t',{type:'transport', selectedCandidatePairId:'pair'}],
      ['pair',{type:'candidate-pair',state:'succeeded',localCandidateId:'opaque',remoteCandidateId:'other'}],
      ['opaque',{candidateType:'relay'}], ['other',{candidateType:'host'}],
    ]));
    await Promise.all([engine.restart(), engine.restart()]);
    expect(peer.createOffer).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1000);
    expect(progress).not.toHaveBeenCalledWith(expect.objectContaining({phase:'recovered'}));
    frame(10, {} as VideoFrameCallbackMetadata);
    await vi.advanceTimersByTimeAsync(1000);
    expect(progress).toHaveBeenCalledWith(expect.objectContaining({phase:'recovered',path:'TURN_RELAY',switches:0}));
    engine.destroy();
  });

  it('keeps freeze counters, mute state and restart timings separate from connection readiness', async () => {
    vi.useFakeTimers();
    const progress = vi.fn();
    const engine = new RtcEngine(vi.fn());
    const video = document.createElement('video');
    video.muted = true;
    let frame!: VideoFrameRequestCallback;
    video.requestVideoFrameCallback = (fn) => { frame = fn; return 1; };
    await engine.attach(video, { protocol: 'webrtc', rtc: { ...source.rtc!, progress } });
    const peer = (engine as unknown as {peer: FakePeer}).peer;
    const sample = (type: string, n: number) => new Map<string,object>([
      ['v',{type:'inbound-rtp',kind:'video',timestamp:n*1000,framesDecoded:n,bytesReceived:n*10000,
        packetsReceived:n*100,retransmittedPacketsReceived:n,freezeCount:2,totalFreezesDuration:0.75}],
      ['t',{type:'transport', selectedCandidatePairId:'pair'}],
      ['pair',{type:'candidate-pair',state:'succeeded',localCandidateId:'local',remoteCandidateId:'remote'}],
      ['local',{candidateType:type}], ['remote',{candidateType:'host'}],
    ]);
    peer.getStats.mockResolvedValueOnce(sample('host',1)).mockResolvedValueOnce(sample('host',2))
      .mockResolvedValueOnce(sample('relay',3)).mockResolvedValueOnce(sample('relay',4));
    await vi.advanceTimersByTimeAsync(100);
    frame(100, {} as VideoFrameCallbackMetadata);
    await vi.advanceTimersByTimeAsync(1900);
    expect(progress).toHaveBeenCalledWith(expect.objectContaining({ muted:true, freezes:2, freezeMs:750,
      firstFrameMs:100, videoKbps:80, retransmitPerMille:10 }));
    await engine.restart();
    frame(2000, {} as VideoFrameCallbackMetadata);
    await vi.advanceTimersByTimeAsync(1000);
    expect(progress).not.toHaveBeenCalledWith(expect.objectContaining({phase:'recovered'}));
    video.muted = false;
    await vi.advanceTimersByTimeAsync(40);
    frame(3040, {} as VideoFrameCallbackMetadata);
    await vi.advanceTimersByTimeAsync(960);
    expect(progress).toHaveBeenCalledWith(expect.objectContaining({phase:'recovered',switchMs:1000,
      recoveryMs:1040, switches:1, muted:false}));
    engine.destroy();
    expect(progress).toHaveBeenLastCalledWith(expect.objectContaining({phase:'closed'}));
  });

  it('detects frozen video independently of a stalled stats call and bounds work per generation', async () => {
    vi.useFakeTimers();
    const failed = vi.fn();
    const engine = new RtcEngine(failed);
    const video = document.createElement('video');
    Object.defineProperty(video, 'paused', { get: () => false });
    video.requestVideoFrameCallback = vi.fn(() => 1);
    await engine.attach(video, source);
    const peer = (engine as unknown as {peer: FakePeer}).peer;
    peer.getStats.mockImplementation(() => new Promise<Map<string, unknown>>(() => {}));
    await vi.advanceTimersByTimeAsync(5000);
    expect(peer.getStats).toHaveBeenCalledTimes(1);
    expect(peer.createOffer).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(2000);
    expect(peer.createOffer).toHaveBeenCalledTimes(2);
    expect(peer.getStats).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(15000);
    expect(failed).toHaveBeenCalledOnce();
    expect(source.rtc!.close).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('expires recovery even if the browser never resolves getStats', async () => {
    vi.useFakeTimers();
    const failed = vi.fn();
    const engine = new RtcEngine(failed);
    await engine.attach(document.createElement('video'), source);
    const peer = (engine as unknown as {peer: FakePeer}).peer;
    peer.getStats.mockImplementation(() => new Promise<Map<string, unknown>>(() => {}));
    await engine.restart();
    await vi.advanceTimersByTimeAsync(15000);
    expect(failed).toHaveBeenCalledOnce();
    expect(peer.close).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('uses an offer without browser candidates and closes the bound session', async () => {
    const video = document.createElement('video');
    video.requestVideoFrameCallback = vi.fn(() => 1);
    video.cancelVideoFrameCallback = vi.fn();
    const engine = new RtcEngine(() => undefined);
    await engine.attach(video, source);
    expect(signals.map((message) => message.action)).toEqual(['offer', 'answer']);
    expect(signals[0].offer).not.toContain('candidate:');
    engine.destroy();
    expect(source.rtc?.close).toHaveBeenCalledOnce();
  });
});

