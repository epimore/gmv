const { spawn } = require('node:child_process')
const { readFileSync, writeFileSync, mkdtempSync, rmSync } = require('node:fs')
const { randomBytes, randomInt } = require('node:crypto')
const { once } = require('node:events')
const { setTimeout: delay } = require('node:timers/promises')
const { networkInterfaces } = require('node:os')
const { join } = require('node:path')
const [
  browser = 'chromium',
  video = 'H264',
  audio = 'PCMA',
  mode = 'direct',
  source = 'synthetic',
  uplink = 'listen',
] = process.argv.slice(2)
const windows = browser !== 'chromium'
const channel = windows ? browser : undefined
const ip =
  process.env.LAB_IP || networkInterfaces().eth0?.find((i) => i.family === 'IPv4')?.address || '127.0.0.1'
const pw = windows
  ? process.env.PLAYWRIGHT_WINDOWS
  : require.resolve('../../../guard/ui/node_modules/@playwright/test')

async function run() {
  if (
    !Object.values(networkInterfaces())
      .flat()
      .some((i) => i.address === ip && i.family === 'IPv4')
  )
    throw Error()
  const talk = uplink === 'talk'
  const browserOffer = process.env.LAB_BROWSER_OFFER === '1'
  if (browserOffer && (talk || ['switch', 'warm'].includes(mode))) throw Error()
  if (
    !['listen', 'talk'].includes(uplink) ||
    !['H264', 'H265'].includes(video) ||
    !['chromium', 'chrome', 'msedge'].includes(browser) ||
    !pw ||
    (talk && !['PCMA', 'PCMU'].includes(audio))
  )
    throw Error()
  const children = []
  const directory = mkdtempSync('/tmp/gmv-rtc-')
  function start(exe, args, options) {
    const child = spawn(exe, args, options)
    children.push(child)
    return child
  }
  let timeout
  try {
    let relay
    if (mode !== 'direct') {
      if (!['udp', 'tcp', 'switch', 'warm'].includes(mode)) throw Error()
      const port = randomInt(15000, 18000)
      const min = randomInt(20000, 29000)
      const username = randomBytes(12).toString('hex')
      const credential = randomBytes(24).toString('hex')
      const config = [
        'no-cli',
        'no-tls',
        'no-dtls',
        'no-tcp-relay',
        'no-multicast-peers',
        'lt-cred-mech',
        'realm=lab.invalid',
        'total-quota=4',
        'user-quota=4',
        'relay-threads=1',
        'user=' + username + ':' + credential,
        'listening-ip=' + ip,
        'relay-ip=' + ip,
        'listening-port=' + port,
        'min-port=' + min,
        'max-port=' + (min + 15),
        'denied-peer-ip=0.0.0.0-255.255.255.255',
        'allowed-peer-ip=' + ip,
        'pidfile=' + directory + '/turn.pid',
        'userdb=' + directory + '/turn.db',
        'log-file=stdout',
      ]
      if (ip.startsWith('127.')) config.push('allow-loopback-peers')
      writeFileSync(directory + '/turn.conf', config.join('\n') + '\n', { mode: 0o600 })
      const turn = start('turnserver', ['-c', directory + '/turn.conf'], { stdio: 'ignore', cwd: directory })
      await Promise.race([
        delay(400),
        once(turn, 'exit').then(() => {
          throw Error()
        }),
      ])
      relay = {
        urls: 'turn:' + ip + ':' + port + '?transport=' + (mode === 'tcp' ? 'tcp' : 'udp'),
        username,
        credential,
      }
    }
    const receiver = start(
      windows ? 'node.exe' : 'node',
      ['-e', readFileSync(join(__dirname, 'browser.cjs'), 'utf8'), pw],
      {
        cwd: windows ? '/mnt/c' : __dirname,
        stdio: ['pipe', 'pipe', 'inherit'],
      },
    )
    const args = [ip, video, audio, uplink, mode]
    if (source !== 'synthetic') {
      if (!['onvif', 'gb28181'].includes(source) || !process.env.GMV_RTC_LAB_SAMPLES) throw Error()
      args.push(process.env.GMV_RTC_LAB_SAMPLES + '/' + source + '-' + video + '.mp4')
    }
    const sender = start(join(__dirname, 'target/debug/gmv-rtc-lab'), args, {
      stdio: ['pipe', 'pipe', 'inherit'],
    })
    timeout = setTimeout(() => {
      receiver.kill()
      sender.kill()
    }, 24000)
    const codes = Promise.all([once(receiver, 'exit'), once(sender, 'exit')])
    for (const peer of [receiver, sender])
      peer.stdin.on('error', () => {
        process.exitCode = 1
      })
    receiver.stdin.write(
      JSON.stringify({
        channel,
        video,
        audio,
        relay,
        source,
        mode,
        talk,
        browserOffer,
        initiallyMuted: process.env.LAB_MUTED === '1',
        expectReject: process.env.EXPECT_REJECT === '1',
      }) + '\n',
    )
    receiver.stdout.pipe(sender.stdin)
    sender.stdout.pipe(receiver.stdin)
    if ((await codes).some(([code]) => code !== 0)) process.exitCode = 1
  } finally {
    clearTimeout(timeout)
    await Promise.all(
      children.map(async (child) => {
        if (child.exitCode === null && !child.signalCode && child.pid) {
          const stopped = once(child, 'exit')
          child.kill()
          await stopped
        }
      }),
    )
    rmSync(directory, { recursive: true })
  }
}
run().catch(() => {
  console.error('lab failed')
  process.exitCode = 1
})
