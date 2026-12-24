const { chromium } = require(process.argv[1])
const { createInterface } = require('node:readline')
const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]()
const read = async () => JSON.parse((await lines.next()).value)

async function run() {
  const { channel, video, audio, relay, source, mode, talk, initiallyMuted, expectReject, browserOffer } =
    await read()
  const browser = await chromium.launch({ channel, args: ['--autoplay-policy=no-user-gesture-required'] })
  let stage = 'init'
  try {
    const page = await browser.newPage()
    await page.evaluate(
      ({ relay, mode, talk, markers, initiallyMuted }) => {
        const pc = new RTCPeerConnection(
          relay && mode !== 'switch'
            ? {
                iceTransportPolicy: mode === 'warm' ? 'all' : 'relay',
                iceServers: [relay],
                iceCandidatePoolSize: mode === 'warm' ? 1 : 0,
              }
            : { iceServers: [] },
        )
        const el = document.body.appendChild(document.createElement('video'))
        el.autoplay = true
        el.muted = initiallyMuted
        const stream = new MediaStream()
        el.srcObject = stream
        const state = (window.lab = {
          pc,
          el,
          stream,
          frames: 0,
          paths: [],
          payloadBytes: {},
          events: [],
          generation: 0,
          started: performance.now(),
          last: 0,
          gap: 0,
          closed: false,
        })
        pc.onicecandidate = ({ candidate }) => {
          if (candidate?.type === 'relay' && state.generation === 1) state.earlyRelay = true
        }
        pc.ontrack = ({ track }) => stream.addTrack(track)
        const event = (name) => state.events.push([name, Math.round(performance.now() - state.started)])
        const timers = []
        if (markers) {
          const canvas = document.createElement('canvas')
          canvas.width = canvas.height = 1
          const pixels = canvas.getContext('2d', { willReadFrequently: true })
          const ctx = (state.monitor = new AudioContext())
          const meter = ctx.createAnalyser()
          meter.fftSize = 512
          const pcm = new Float32Array(meter.fftSize)
          const sounds = (state.sounds = [])
          const flashes = (state.flashes = [])
          pc.ontrack = ({ track }) => {
            stream.addTrack(track)
            if (track.kind === 'audio') {
              state.node = ctx.createMediaStreamSource(stream)
              state.node.connect(meter)
            }
          }
          state.flash = () => {
            pixels.drawImage(el, 16, 16, 8, 8, 0, 0, 1, 1)
            const [red, green, blue] = pixels.getImageData(0, 0, 1, 1).data
            if (Math.min(red, green, blue) > 240) flashes.push(performance.now() - state.started)
          }
          state.sample = setInterval(() => {
            meter.getFloatTimeDomainData(pcm)
            const now = performance.now() - state.started
            if (now - (sounds.at(-1) ?? -500) > 500 && pcm.some((v) => Math.abs(v) > 0.12)) sounds.push(now)
          }, 5)
        }
        let active
        state.stop = async () => {
          if (!active) return
          const current = active
          active = undefined
          current.track.stop()
          current.tone.stop()
          el.muted = current.muted
          await current.sender.replaceTrack(null)
          event('stopped')
        }
        state.cancel = async () => {
          timers.forEach(clearTimeout)
          await state.stop()
          if (state.context && state.context.state !== 'closed') await state.context.close()
        }
        if (talk) {
          const ctx = (state.context = new AudioContext())
          const press = async () => {
            if (state.closed || state.generation !== 1 || active) return
            const tone = ctx.createOscillator()
            const source = ctx.createMediaStreamDestination()
            tone.frequency.value = 500
            tone.connect(source)
            const track = source.stream.getAudioTracks()[0]
            const sender = pc.getTransceivers().find((t) => t.receiver.track.kind === 'audio').sender
            active = { track, tone, sender, muted: el.muted }
            el.muted = true
            tone.start()
            await sender.replaceTrack(track)
            event('speaking')
          }
          state.exercise = () =>
            timers.push(setTimeout(press, 800), setTimeout(state.stop, 1450), setTimeout(press, 2200))
        }
        function frame(now) {
          if (state.closed) return
          if (!state.frames) {
            event('firstFrame')
            state.exercise?.()
          }
          state.flash?.()
          if (state.last) state.gap = Math.max(state.gap, now - state.last)
          state.last = now
          state.frames++
          if (state.recovering && state.path && (!state.switching || state.path === 'TURN_RELAY')) {
            event('recovered')
            state.recovering = false
          }
          state.callback = el.requestVideoFrameCallback(frame)
        }
        state.callback = el.requestVideoFrameCallback(frame)
        state.timer = setInterval(async () => {
          const generation = state.generation
          const stats = await pc.getStats()
          if (state.closed || state.generation !== generation) return
          for (const item of stats.values()) {
            if (item.type === 'transport' && item.selectedCandidatePairId) {
              const pair = stats.get(item.selectedCandidatePairId)
              const local = stats.get(pair?.localCandidateId)
              const remote = stats.get(pair?.remoteCandidateId)
              if (!local || !remote || pair.state !== 'succeeded') continue
              state.path = [local, remote].some((x) => x.candidateType === 'relay') ? 'TURN_RELAY' : 'DIRECT'
              if (state.paths.at(-1) !== state.path) {
                event(state.paths.length ? 'path.changed' : 'connected')
                state.paths.push(state.path)
              }
              state.transport = local.relayProtocol || local.protocol
            }
            if (item.type === 'inbound-rtp') {
              state[item.kind] = stats.get(item.codecId)?.mimeType
              state.payloadBytes[item.kind] = item.bytesReceived
              if (item.kind === 'audio') {
                state.energy = item.totalAudioEnergy
                state.received = item.packetsReceived
              }
              if (item.kind === 'video') state.decoded = item.framesDecoded
            }
          }
          if (state.last && !state.recovering && performance.now() - state.last > 400) {
            state.recovering = true
            await state.cancel()
            event('degraded')
            event('recovering')
          }
        }, 50)
      },
      { relay, mode, talk, markers: source === 'synthetic' && audio !== 'none' && !talk, initiallyMuted },
    )
    if (mode === 'warm') await page.waitForTimeout(500)
    let rejected = false
    for (const generation of [1, 2]) {
      stage = 'offer-' + generation
      if (browserOffer) {
        if (generation === 2 && (await read()) !== true) throw Error()
        const local = await page.evaluate(
          async ({ video, audio, generation }) => {
            const { pc } = window.lab
            if (generation === 1) {
              for (const [kind, codec] of [
                ['video', video],
                ['audio', audio === 'AAC' ? 'opus' : audio],
              ]) {
                if (codec === 'none') continue
                const options = RTCRtpReceiver.getCapabilities(kind).codecs.filter(
                  (c) => c.mimeType === kind + '/' + codec,
                )
                if (!options.length) throw Error()
                pc.addTransceiver(kind, { direction: 'recvonly' }).setCodecPreferences(options)
              }
            }
            const description = await pc.createOffer({ iceRestart: generation === 2 })
            await pc.setLocalDescription(description)
            if (pc.getTransceivers().some((t, i) => t.mid !== String(i))) throw Error()
            return description
          },
          { video, audio, generation },
        )
        process.stdout.write(JSON.stringify(local) + '\n')
      }
      const offer = await read()
      stage = 'answer-' + generation
      const answer = await page.evaluate(
        async ({ offer, generation, mode, relay, talk }) => {
          const s = window.lab
          if (s.closed || generation !== s.generation + 1 || offer.sdp.length > 65536) throw Error()
          const pc = s.pc
          if (generation === 2) {
            await s.cancel()
            if (['switch', 'warm'].includes(mode)) {
              s.switching = true
              pc.setConfiguration({
                ...pc.getConfiguration(),
                iceTransportPolicy: 'relay',
                iceServers: [relay],
              })
            }
          }
          const credentials = offer.sdp.match(/^a=ice-ufrag:(.+)$/m)?.[1]
          if (!credentials || credentials === s.ice) return { failure: 'credentials' }
          s.ice = credentials
          s.generation = generation
          s.path = null
          const early = []
          offer.sdp = offer.sdp
            .replace(/^a=(candidate:.*)\r\n/gm, (_, candidate) => {
              early.push({ candidate, sdpMLineIndex: 0, usernameFragment: credentials })
              return ''
            })
            .replace(/^a=end-of-candidates\r\n/gm, '')
          if (!early.length || early.length > 32) return { failure: 'candidate count' }
          await pc.setRemoteDescription(offer)
          const applied = new Set()
          const apply = async (epoch, candidate) => {
            if (
              s.closed ||
              epoch !== s.generation ||
              candidate.usernameFragment !== s.ice ||
              applied.has(candidate.candidate)
            )
              return false
            applied.add(candidate.candidate)
            await pc.addIceCandidate(candidate)
            return true
          }
          if (s.previous) {
            s.staleRejected =
              !(await apply(generation - 1, s.previous)) && !(await apply(generation, s.previous))
          }
          for (const candidate of early) await apply(generation, candidate)
          if (await apply(generation, early[0])) return { failure: 'duplicate candidate' }
          s.previous = early[0]
          if (offer.type === 'answer') return { applied: true }
          if (talk)
            pc.getTransceivers().find((t) => t.receiver.track.kind === 'audio').direction =
              generation === 1 ? 'sendrecv' : 'recvonly'
          const answer = await pc.createAnswer()
          if (/^m=video 0 /m.test(answer.sdp)) return null
          await pc.setLocalDescription(answer)
          return answer
        },
        { offer, generation, mode, relay, talk },
      )
      if (answer?.failure) {
        stage = answer.failure
        throw Error()
      }
      if (browserOffer && answer?.applied) continue
      process.stdout.write((answer ? JSON.stringify(answer) : 'reject') + '\n')
      if (!answer) {
        if (generation !== 1) throw Error()
        rejected = true
        break
      }
    }
    stage = 'media'
    const { upstream, discarded } = rejected ? {} : await read()
    const result = await page.evaluate(async () => {
      const s = window.lab
      s.closed = true
      const stillSpeaking = s.pc.getSenders().some((sender) => sender.track !== null)
      await s.cancel()
      clearInterval(s.timer)
      clearInterval(s.sample)
      await s.monitor?.close()
      const offsets = []
      const sounds = s.sounds?.slice() ?? []
      for (const flash of s.flashes ?? []) {
        const idx = sounds.findIndex((t) => Math.abs(t - flash) < 350)
        if (idx >= 0) offsets.push(Math.round(sounds.splice(idx, 1)[0] - flash))
      }
      const sync = s.monitor && { offsets, unmatched: s.flashes.length - offsets.length + sounds.length }
      s.el.cancelVideoFrameCallback(s.callback)
      s.pc.ontrack = null
      s.stream.getTracks().forEach((t) => t.stop())
      s.pc.close()
      s.el.srcObject = null
      s.events.push(['closed', Math.round(performance.now() - s.started)])
      return {
        sync,
        earlyRelay: !!s.earlyRelay,
        staleRejected: s.staleRejected,
        muted: s.el.muted,
        paths: s.paths,
        transport: s.transport,
        video: s.video,
        audio: s.audio,
        energy: s.energy > 0,
        audioPackets: s.received,
        payloadBytes: s.payloadBytes,
        frames: s.frames,
        decoded: s.decoded,
        gap: Math.round(s.gap),
        events: s.events,
        closed:
          !stillSpeaking &&
          s.pc.signalingState === 'closed' &&
          s.stream.getTracks().every((t) => t.readyState === 'ended'),
      }
    })
    console.error(
      JSON.stringify({
        channel: channel || 'chromium',
        version: browser.version(),
        source,
        browserOffer,
        video,
        audio,
        mode,
        rejected,
        upstream,
        discarded,
        result,
      }),
    )
    if (
      !result.closed ||
      rejected !== expectReject ||
      (!rejected &&
        (result.video !== 'video/' + video ||
          result.frames < 25 ||
          result.decoded < 25 ||
          (result.sync && result.sync.offsets.length < 3) ||
          (mode === 'warm' && !result.earlyRelay) ||
          (mode === 'direct' && result.earlyRelay) ||
          !result.staleRejected ||
          result.paths.join() !==
            (['switch', 'warm'].includes(mode) ? 'DIRECT,TURN_RELAY' : relay ? 'TURN_RELAY' : 'DIRECT') ||
          (talk &&
            (!upstream[0] ||
              !upstream[1] ||
              result.muted !== initiallyMuted ||
              result.events.filter(([e]) => e === 'stopped').length !== 2)) ||
          (audio !== 'none' &&
            (result.audio !== 'audio/' + (audio === 'AAC' ? 'opus' : audio) ||
              !result.audioPackets ||
              (!initiallyMuted && !result.energy))) ||
          !result.events.some(([kind, time]) => kind === 'recovered' && time >= 3900) ||
          (relay && result.transport !== (mode === 'tcp' ? 'tcp' : 'udp'))))
    )
      process.exitCode = 1
  } catch {
    console.error('browser failed during', stage)
    process.exitCode = 1
  } finally {
    await browser.close()
  }
}
run().catch(() => {
  console.error('browser launch failed')
  process.exitCode = 1
})
