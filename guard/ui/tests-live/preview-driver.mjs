import { createSocket } from 'node:dgram';
import { spawn } from 'node:child_process';
import { chromium } from '@playwright/test';
import { build } from 'vite';
import { createInterface } from 'node:readline';

const [bundle] = await build({
  configFile: false, logLevel: 'silent',
  build: { write: false, lib: { entry: '../player/src/core/engines/RtcEngine.ts', formats: ['iife'], name: 'Player' } },
});

// Private pipes to the test driver. Never log signaling data.
async function run(chromium, createInterface, code, peer, codec, mode, channel) {
  const input = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
  const browser = await chromium.launch({ channel });
  let proxy;
  let sink;
  try {
    const page = await browser.newPage();
    await page.addScriptTag({ content: code });
    const interrupt = process.env.GMV_RTC_CUT === '1';
    const unreachable = process.env.GMV_RTC_UNREACHABLE === '1';
    const initialOutage = process.env.GMV_RTC_INITIAL_OUTAGE === '1';
    if (initialOutage && (interrupt || process.env.GMV_RTC_TURN !== '1')) throw Error();
    if (unreachable && (!interrupt || process.env.GMV_RTC_TURN !== '1')) throw Error();
    if ((interrupt || initialOutage) && (channel || !process.env.GMV_RTC_MEDIA_IP)) throw Error();
    await page.exposeFunction('interrupt', () => { proxy.close(); proxy = undefined; });
    await page.exposeFunction('exchange', async (request) => {
      process.stdout.write(JSON.stringify(request) + '\n');
      const response = JSON.parse((await input.next()).value);
      if (unreachable && request.action === 'answer' && request.negotiation === 2) {
        sink = createSocket('udp4');
        const ip = process.env.GMV_RTC_MEDIA_IP;
        await new Promise((resolve, reject) => { sink.once('error', reject); sink.bind(0, ip, resolve); });
        response.turn.urls = 'turn:' + ip + ':' + sink.address().port + '?transport=udp';
      }
      if ((interrupt || initialOutage) && request.action === 'answer' && request.negotiation === 1) {
        const ip = process.env.GMV_RTC_MEDIA_IP;
        const match = response.answer.match(/^a=candidate:\S+ 1 udp \d+ (\S+) (\d+) typ host/im);
        if (!match || ip !== match[1]) throw Error();
        const target = Number(match[2]);
        const socket = createSocket('udp4');
        proxy = socket;
        await new Promise((resolve, reject) => { socket.once('error', reject); socket.bind(0, ip, resolve); });
        let browserPort;
        socket.on('message', (data, from) => {
          if (initialOutage || from.address !== ip) return;
          if (from.port === target) {
            if (browserPort) socket.send(data, browserPort, ip);
          } else {
            browserPort ??= from.port;
            if (browserPort === from.port) socket.send(data, target, ip);
          }
        });
        response.answer = response.answer.replaceAll(' ' + ip + ' ' + target + ' typ host', ' ' + ip + ' ' + socket.address().port + ' typ host');
      }
      return response;
    });
    await page.evaluate(async ({ peerId, codec, mode, relay, interrupt, initialOutage, unreachable, busCut }) => {
      const video = document.body.appendChild(document.createElement('video'));
      video.muted = true;
      let failed = false;
      let closed;
      let progress;
      const events = [];
      const player = new window.Player.RtcEngine(() => { failed = true; });
      await player.attach(video, {
        protocol: 'webrtc', codec, hasAudio: mode !== 'video',
        rtc: { peerId, policy: relay ? 'AUTO' : 'DIRECT_ONLY', signal(message) {
          if (message.action === 'renew' || message.action === 'close') {
            message.progress = events.splice(0).filter((event) => event.negotiation === message.negotiation);
          }
          const reply = window.exchange(message);
          if (message.action === 'close') closed = reply;
          return reply;
        }, progress(event) {
          progress = event;
          if (event.phase === events.at(-1)?.phase && event.negotiation === events.at(-1)?.negotiation) events.pop();
          events.push(event);
          if (events.length > 16) events.shift();
        } },
      });
      await video.play();
      const frame = () => new Promise((resolve) => video.requestVideoFrameCallback(resolve));
      await frame();
      await frame();
      if (failed || !video.videoWidth) throw Error();
      while (!failed && !progress?.path) await frame();
      if (failed || progress.path !== (initialOutage ? 'TURN_RELAY' : 'DIRECT') || progress.switches !== 0) throw Error();
      if (interrupt) {
        const before = progress.audioPackets;
        if (unreachable) await window.exchange({ peer_id: peerId, action: 'test_before_close', negotiation: progress.negotiation });
        await window.interrupt();
        if (unreachable) {
          const until = performance.now() + 25000;
          while (!failed && performance.now() < until) await new Promise((resolve) => setTimeout(resolve, 100));
          if (!failed || !(await closed)?.closed || video.srcObject || progress.negotiation !== 2 || progress.phase !== 'closed') throw Error();
          return;
        }
        while (!failed && (progress?.phase !== 'recovered' || (mode !== 'video' && progress.audioPackets <= before))) await frame();
      }
      else if (!initialOutage) await player.restart();
      while (!failed && progress?.phase !== 'recovered') await frame();
      if (failed || progress?.negotiation !== 2 || progress.path !== (relay ? 'TURN_RELAY' : 'DIRECT') || progress.switches !== (relay && !initialOutage ? 1 : 0)) throw Error();
      if (mode !== 'video') {
        while (!failed && !(progress?.audioPackets > 0)) await frame();
        if (failed || progress.audioCodec !== mode || video.srcObject.getAudioTracks().length !== 1) throw Error();
      }
      if (busCut) {
        await window.exchange({ peer_id: peerId, action: 'test_bus_cut', negotiation: progress.negotiation });
        await frame();
        if (failed) throw Error();
      }
      await window.exchange({ peer_id: peerId, action: 'test_before_close', negotiation: progress.negotiation });
      player.destroy();
      if (!(await closed)?.closed || video.srcObject) throw Error();
    }, { peerId: peer, codec, mode, interrupt, initialOutage, unreachable, busCut: process.env.GMV_RTC_BUS_CUT === '1', relay: process.env.GMV_RTC_TURN === '1' });
  } catch {
    process.exitCode = 1;
  } finally {
    sink?.close();
    proxy?.close();
    await browser.close();
    process.stdin.destroy();
  }
}

const mode = process.argv[4];
const channel = process.env.GMV_RTC_WINDOWS;
const peer = process.argv[2];
const codec = process.argv[3].toLowerCase();
if (!channel) {
  await run(chromium, createInterface, bundle.output[0].code, peer, codec, mode);
} else {
  if (!['chrome', 'msedge'].includes(channel) || !process.env.PLAYWRIGHT_WINDOWS) throw Error('Invalid browser');
  const driver = '(' + run.toString() + ')(require(process.argv[1]).chromium, require("node:readline").createInterface, ...process.argv.slice(2))';
  const child = spawn('node.exe', ['-e', driver, process.env.PLAYWRIGHT_WINDOWS, bundle.output[0].code, peer, codec, mode, channel],
    { cwd: '/mnt/c', stdio: 'inherit' });
  child.on('exit', (code) => { process.exitCode = code ?? 1; });
}
