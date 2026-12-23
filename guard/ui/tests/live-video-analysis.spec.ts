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
