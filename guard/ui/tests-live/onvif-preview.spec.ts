import { expect, test } from '@playwright/test';

const origin = process.env.GMV_ONVIF_WEB;
const username = process.env.GMV_ONVIF_USER;
const password = process.env.GMV_ONVIF_TEST_PASS;
const codec = process.env.GMV_ONVIF_TEST_CODEC;
const mimeCodec = process.env.GMV_ONVIF_TEST_MIME;

test('ONVIF 真实首帧、停播、离页释放和编码兼容提示', async ({ page }) => {
  test.skip(!origin, '由 ONVIF Rust 进程联调启动');
  if (!origin || !username || !password || !codec || !mimeCodec) {
    throw new Error('ONVIF 浏览器联调配置不完整');
  }

  const login = await page.request.post(origin + '/api/v2/auth/login', {
    headers: { Origin: origin },
    data: { username, password },
  });
  expect(login.status()).toBe(200);
  await page.addInitScript((user) => {
    localStorage.setItem('gmv.preview.experimental_features.' + user, 'true');
  }, username);

  const network: Array<[string, number | string | undefined]> = [];
  page.on('response', (response) => {
    const { pathname } = new URL(response.url());
    if (pathname.endsWith('.fmp4') || pathname.includes('/live')) {
      network.push([pathname, response.status()]);
    }
  });
  page.on('requestfailed', (request) => {
    network.push([new URL(request.url()).pathname, request.failure()?.errorText]);
  });

  await page.goto(origin + '/onvif');
  const preview = page.getByRole('row').filter({ hasText: 'Video-1' })
    .getByRole('button', { name: '实时预览' });
  await page.getByRole('button', { name: '详情' }).click();
  await page.getByRole('button', { name: 'sensor-1' }).click();

  if (!await page.evaluate((mime) => MediaSource.isTypeSupported(mime), mimeCodec)) {
    expect(codec).toBe('H265');
    const [stop] = await Promise.all([
      page.waitForResponse((response) => response.url().endsWith('/stop')),
      preview.click(),
      expect(page.getByText('当前浏览器不支持此档位的视频编码')).toBeVisible({ timeout: 8_000 }),
    ]);
    expect(stop.ok()).toBe(true);
    await expect(page.locator('video')).toHaveCount(0);
    process.stdout.write('Chromium: unsupported H.265 indicated and subscription released\n');
    return;
  }

  if (process.env.GMV_ONVIF_RTC === '1' && codec === 'H264') {
    const actions: string[] = [];
    page.on('response', (response) => {
      const path = new URL(response.url()).pathname;
      if (path === '/api/v2/rtc' || path === '/api/v2/rtc/answer') {
        const action = path.endsWith('/answer') ? 'answer' : response.request().postDataJSON().action;
        actions.push(action + '-' + response.status());
      }
    });
    const rtcPreview = page.getByRole('row').filter({ hasText: 'Video-1' }).getByRole('button', { name: 'WebRTC' });
    for (const ending of ['stop', 'track-ended']) {
      actions.length = 0;
      await rtcPreview.click();
      await expect(page.getByText('正在播放 · 已显示首帧')).toBeVisible({ timeout: 8000 });
      await expect.poll(() => page.locator('video').evaluateAll((videos) => videos.some((v) =>
        v.srcObject instanceof MediaStream && v.videoWidth > 0 && v.getVideoPlaybackQuality().totalVideoFrames > 2))).toBe(true);
      const released = page.waitForResponse(response => response.url().endsWith('/stop'));
      if (ending === 'stop') {
        await expect.poll(() => actions.includes('renew-200'), { timeout: 9000 }).toBe(true);
        await page.getByRole('button', { name: '停止预览' }).click();
      } else {
        await page.locator('video').evaluateAll(videos => {
          const stream = videos.find(v => v.srcObject instanceof MediaStream)?.srcObject as MediaStream;
          stream.getVideoTracks()[0].dispatchEvent(new Event('ended'));
        });
        await expect(page.getByText('WebRTC 连接已结束，请重新预览')).toBeVisible();
      }
      expect((await released).ok()).toBe(true);
      await expect(page.locator('video')).toHaveCount(0);
      expect(actions).toEqual(ending === 'stop'
        ? ['offer-200', 'answer-200', 'renew-200', 'close-200']
        : ['offer-200', 'answer-200', 'close-200']);
      process.stdout.write('RTC lab ' + ending + ' ' + actions.join(',') + '\n');
      await page.getByRole('button', { name: '详情' }).click();
      const sensor = page.getByRole('button', { name: 'sensor-1' });
      if (await sensor.getAttribute('aria-expanded') !== 'true') await sensor.click();
    }
  }
  await preview.click();
  try {
    await expect(page.getByText('正在播放 · 已显示首帧')).toBeVisible({ timeout: 8_000 });
  } catch (error) {
    const video = await page.locator('video').evaluateAll((items) => items.map((element) => ({
      error: element.error?.code, ready: element.readyState, time: element.currentTime,
      duration: element.duration, buffered: Array.from({ length: element.buffered.length }, (_, i) =>
        [element.buffered.start(i), element.buffered.end(i)]), dimensions: [element.videoWidth, element.videoHeight],
    })));
    process.stderr.write(JSON.stringify({ network, video }) + '\n');
    throw error;
  }
  await expect.poll(() => page.locator('video').evaluateAll((videos) => Math.max(...videos.map((video) =>
    video.getVideoPlaybackQuality().totalVideoFrames)))).toBeGreaterThan(0);
  const [stop] = await Promise.all([
    page.waitForResponse((response) => response.url().endsWith('/stop')),
    page.getByRole('button', { name: '停止预览' }).click(),
  ]);
  expect(stop.ok()).toBe(true);
  await expect(page.locator('video')).toHaveCount(0);

  await page.getByRole('button', { name: '详情' }).click();
  const channel = page.getByRole('button', { name: 'sensor-1' });
  await expect(channel).toBeVisible();
  if (await channel.getAttribute('aria-expanded') !== 'true') await channel.click();
  await preview.click();
  await expect(page.getByText('正在播放 · 已显示首帧')).toBeVisible({ timeout: 8_000 });
  const [leave] = await Promise.all([
    page.waitForResponse((response) => response.url().endsWith('/stop')),
    page.locator('a[href="/dashboard"]').first().click(),
  ]);
  expect(leave.ok()).toBe(true);
  await expect(page.locator('video')).toHaveCount(0);
  process.stdout.write('Chromium: real ' + codec + ' first frame, stop and navigation release passed\n');
});
