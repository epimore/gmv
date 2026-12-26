import { expect, test } from '@playwright/test';

for (const width of [1280, 390]) {
  test(`实时视频分析在 ${width}px 下创建、查询和取消`, async ({ page }) => {
    await page.setViewportSize({ width, height: 860 });
    await page.addInitScript(() => localStorage.setItem('gmv.preview.experimental_features.admin', 'true'));
    await page.route('**/api/v2/auth/session', route => route.fulfill({
      json: { username: 'admin', role: 'admin', nickname: 'Operator', csrf_token: 'video-test', expires_at_ms: Date.now() + 60_000 },
    }));
    await page.route('**/api/v2/nodes', route => route.fulfill({
      json: [{ node_id: 'session-1', service: 'session-onvif', display_name: 'ONVIF Session' }],
    }));
    await page.route('**/api/v2/onvif/session-nodes/session-1/devices', route => route.fulfill({
      json: [{ device_id: 'device-1', model: 'Video source', revision: 4, stale: false,
        channels: [{ channel_id: 'channel-1', profiles: [{ profile_id: 'main', name: 'Main profile' }] }] }],
    }));
    await page.route('**/api/v2/ai/video-models', route => route.fulfill({
      json: [{ node_id: 'avai-1', capability: 'video.motion.test', model_id: 'temporal', version: '1', revision: 'r1', modes: ['decoded_frames'] }],
    }));
    await page.route('**/api/v2/avai/installations', route => route.fulfill({ json: [] }));
    await page.route('**/api/v2/streams', route => route.fulfill({ json: [] }));
    let state: 'running' | 'releasing' | 'cancelled' | undefined;
    const summary = () => ({
      task_id: 'ai-video', capability: 'video.motion.test', model: 'temporal',
      stream_id: 'stream-1', node_id: 'avai-1', source_type: 'live_video', state,
    });
    const source = { protocol: 'onvif', session_node_id: 'session-1', device_id: 'device-1',
      channel_id: 'channel-1', profile_id: 'main', catalog_revision: 4 };
    await page.route('**/api/v2/ai/tasks', route => {
      if (route.request().method() === 'GET') return route.fulfill({ json: state ? [summary()] : [] });
      expect(route.request().postDataJSON()).toMatchObject({
        capability: 'video.motion.test',
        live_video: { source, mode: 'decoded_frames', model_id: 'temporal', model_version: '1', model_revision: 'r1', duration_ms: 60_000 },
      });
      state = 'running';
      return route.fulfill({ status: 202, json: summary() });
    });
    await page.route('**/api/v2/ai/tasks/ai-video', route => route.fulfill({
      json: { ...summary(), actual_model_id: 'temporal', actual_model_revision: 'r1',
        video_window: { mode: 'decoded_frames', source_id: 'device-1', start_pts_us: 0, end_pts_us: 120_000,
          frame_width: 192, frame_height: 128, windows_completed: 2, gaps: 0, lost_samples: 0 },
        resource_release: state === 'cancelled' ? 'released' : 'held', result: { score: 42 } },
    }));
    await page.route('**/api/v2/ai/tasks/ai-video/cancel', route => {
      state = 'releasing';
      return route.fulfill({ json: summary() });
    });

    await page.goto('/ai');
    await page.getByRole('button', { name: '创建实时分析' }).click();
    const dialog = page.getByRole('dialog', { name: '创建实时视频分析' });
    await expect(dialog).toBeVisible();
    for (const [label, value] of [
      ['Session 节点', 'ONVIF Session'], ['设备', 'Video source'], ['通道', 'channel-1'],
      ['码流档位', 'Main profile'], ['活动时序模型', 'temporal 1/r1'], ['视频输入模式', 'RGB24 像素帧'],
    ]) {
      await dialog.getByRole('combobox', { name: label, exact: true }).press('Enter');
      await page.getByRole('option', { name: value }).click();
    }
    await dialog.getByRole('button', { name: '创建任务' }).click();
    await expect(page.getByRole('cell', { name: 'ai-video' })).toBeVisible();
    await page.getByRole('button', { name: '结果', exact: true }).click();
    const result = page.getByRole('dialog', { name: '实时视频分析结果' });
    await expect(result).toContainText('"score": 42');
    await result.getByRole('button', { name: 'Close' }).click();
    await page.getByRole('button', { name: '取消', exact: true }).click();
    await expect(page.getByText('释放资源中', { exact: true })).toBeVisible();
    await expect(page.getByText('CANCELLED', { exact: true })).toHaveCount(0);
    state = 'cancelled';
    await page.getByRole('button', { name: '刷新', exact: true }).click();
    await expect(page.getByText('CANCELLED', { exact: true })).toBeVisible();
  });
}

for (const width of [1280, 390]) {
  test(`国标实时分析在 ${width}px 可选择第二页设备，重开后重新选模`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.addInitScript(() => localStorage.setItem('gmv.preview.experimental_features.admin', 'true'));
    let models = 0;
    const requests: string[] = [];
    await page.route('**/api/v2/**', route => {
      const url = new URL(route.request().url());
      const reply = (json: unknown) => route.fulfill({ json });
      if (url.pathname.endsWith('/auth/session')) return reply({
        username: 'admin', role: 'admin', nickname: 'Operator', csrf_token: 'video-test', expires_at_ms: Date.now() + 60_000,
      });
      if (url.pathname.endsWith('/nodes')) return reply([{ node_id: 'gb', service: 'session-gb28181' }]);
      if (url.pathname.endsWith('/video-models')) return reply([{
        node_id: 'avai-1', capability: 'video.test', model_id: 'temporal', version: '1', revision: 'r' + (++models), modes: ['encoded_access_units'],
      }]);
      if (url.pathname.endsWith('/devices')) {
        expect(url.searchParams.get('session_node_id')).toBe('gb');
        const current = Number(url.searchParams.get('page'));
        return reply({ page: current, page_size: 100, total: 101, items: [{ device_id: current === 2 ? 'dev101' : 'dev1', alias: 'NVR' }] });
      }
      if (url.pathname.endsWith('/dev101/channels')) return reply([{ channel_id: 'cam101', name: '入口' }]);
      if (url.pathname.endsWith('/ai/tasks') && route.request().method() === 'POST') {
        const body = route.request().postDataJSON();
        expect(body.live_video).toMatchObject({ model_revision: 'r1', mode: 'encoded_access_units',
          source: { protocol: 'gb28181', session_node_id: 'gb', device_id: 'dev101', channel_id: 'cam101', profile: 'sub' } });
        requests.push(body.request_id);
        if (requests.length === 1) return route.fulfill({ status: 503, json: { user_message: '本次提交待确认' } });
        return reply({ task_id: 'video-retry' });
      }
      return reply([]);
    });
    await page.goto('/ai');
    const start = page.getByRole('button', { name: '创建实时分析' });
    await start.click();
    const dialog = page.getByRole('dialog', { name: '创建实时视频分析' });
    const choose = async (label: string, value: string) => {
      await dialog.getByRole('combobox', { name: label, exact: true }).press('Enter');
      await page.getByRole('option', { name: value }).click();
    };
    await dialog.getByText('GB28181', { exact: true }).click();
    await choose('Session 节点', 'gb');
    await dialog.locator('.el-pagination .btn-next').click();
    await choose('设备', 'dev101');
    await choose('通道', 'cam101');
    await choose('码流档位', '子码流');
    await choose('活动时序模型', 'temporal 1/r1');
    await choose('视频输入模式', '编码视频');
    const submit = dialog.getByRole('button', { name: '创建任务' });
    await submit.click();
    await expect(dialog).toContainText('本次提交待确认');
    await submit.click();
    await expect(dialog).toBeHidden();
    expect(requests).toHaveLength(2);
    expect(requests[0]).toBeTruthy();
    expect(requests[1]).toBe(requests[0]);
    await start.click();
    await expect(dialog.getByRole('combobox', { name: '视频输入模式' })).toBeDisabled();
    await expect(submit).toBeDisabled();
    await choose('活动时序模型', 'temporal 1/r2');
  });
}
