import { expect, test } from '@playwright/test';

test('流监控识别 GB28181 Session 并使用中文状态', async ({ page }) => {
  const session = {
    username: 'admin', nickname: '管理员', role: 'admin', csrf_token: 'csrf-stream-test',
    expires_at_ms: Date.now() + 60_000,
  };
  const node = {
    node_id: '34020000002000000001', instance_id: 'session-instance-1',
    kind: 'session-gb28181', service: 'session-gb28181', protocol: 'gb28181',
    display_name: '国标 Session', connection: 'CONNECTED', health: 'READY', scheduling: 'ENABLED',
    capabilities: ['protocol.gb28181'], pending_leases: 0, host_metrics: {}, business_metrics: {},
    config: { service: 'session-gb28181', protocol: 'gb28181' }, zone: null,
    last_seen_at_ms: Date.now(), generation: 1, sequence: 1,
  };
  const streamNode = {
    ...node,
    node_id: 'stream-node-1', instance_id: 'stream-instance-1', kind: 'stream', service: 'stream',
    protocol: null, display_name: '流媒体节点一', capabilities: [], config: {},
  };
  const offlineSessionNode = {
    ...node,
    node_id: '34020000002000000002', instance_id: 'old-session-instance', connection: 'DISCONNECTED',
    display_name: '离线国标 Session',
  };
  const monitorServerTimeMs = Date.now();
  const active = {
    stream_id: 'stream-1', session_node_id: node.node_id, session_instance_id: node.instance_id,
    stream_node_id: 'stream-node-1', device_id: 'device-1', channel_id: 'channel-1', ssrc: '0100000001',
    state: 'running', dialog_state: 'ESTABLISHED', media_state: 'receiving', media_ready: true,
    created_at_ms: monitorServerTimeMs - 10_000, established_at_ms: monitorServerTimeMs - 9_000,
    started_at_ms: monitorServerTimeMs - 9_000, diagnostic_reason: '', session_type: 'LIVE',
    viewer_count: 1, viewer_formats: [{ media_format: 'hls', viewer_count: 1 }],
    supported_formats: ['flv', 'fmp4', 'hls', 'll_hls'],
    output_format: 'hls',
  };
  const download = {
    ...active,
    stream_id: 'stream-download-1', ssrc: '0100000003', session_type: 'DOWNLOAD',
    created_at_ms: monitorServerTimeMs - 6_000, established_at_ms: monitorServerTimeMs - 5_000,
    started_at_ms: monitorServerTimeMs - 5_000, viewer_count: 0, viewer_formats: [],
    supported_formats: ['flv', 'fmp4', 'hls', 'mp4'], output_format: 'mp4',
  };
  const activeDialog = {
    stream_id: active.stream_id, session_node_id: active.session_node_id, session_instance_id: active.session_instance_id,
    stream_node_id: active.stream_node_id, device_id: active.device_id, channel_id: active.channel_id,
    ssrc: active.ssrc, dialog_state: active.dialog_state, created_at_ms: active.created_at_ms,
    established_at_ms: active.established_at_ms, started_at_ms: active.started_at_ms, session_type: active.session_type,
  };
  const downloadDialog = {
    ...activeDialog,
    stream_id: download.stream_id, ssrc: download.ssrc, dialog_state: download.dialog_state,
    created_at_ms: download.created_at_ms, established_at_ms: download.established_at_ms,
    started_at_ms: download.started_at_ms, session_type: download.session_type,
  };
  const history = {
    stream_id: 'stream-history-1', session_node_id: node.node_id, stream_node_id: 'stream-node-1',
    device_id: 'device-1', channel_id: 'channel-1', ssrc: '0100000002', session_type: 'PLAYBACK',
    state: 'TERMINATED', created_at_ms: monitorServerTimeMs - 20_000, established_at_ms: monitorServerTimeMs - 19_000,
    terminated_at_ms: monitorServerTimeMs - 1_000, duration_ms: 18_000, terminal_reason: 'manual_stop',
    terminal_reason_label: '手动停止', error_code: '', legacy_terminal_time: false, stop_reason: '现场维护',
  };
  let stopRequested = false;
  let activeListRequests = 0;
  let managementRequests = 0;
  let submittedStopReason = '';

  await page.route('**/api/v2/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    let body: unknown = [];
    if (path === '/api/v2/auth/session') body = session;
    else if (path === '/api/v2/rtc/publications/lab/public-1') body = {
      publish_id: 'public-1', target_id: 'lab', state: 'reserved', observed_at_ms: Date.now(),
      publisher_instance_id: 'edge-a', receiver_instance_id: 'public-a', source_generation: 2,
      media: { authorized_until_ms: Date.now() + 10000, negotiation: 1, connected: true, receiving: true,
        video_codec: 'H264', video_frames: 92, path: 'direct', first_decoded_at_ms: Date.now(), last_media_at_ms: Date.now(),
        viewers: [{ output_id: 'viewer-1', connected: true, video_frames: 20, player: null, player_at: null },
          { output_id: 'viewer-2', connected: true, negotiation: 1, player_at: Date.now(), player: { negotiation: 1, frames: 9, path: 'DIRECT' } },
          { output_id: 'viewer-3', connected: true, negotiation: 2, player_at: Date.now(), player: { negotiation: 2, frames: 12, firstFrameMs: 0, phase: 'recovering' } },
          { output_id: 'viewer-4', connected: true, negotiation: 2, player_at: Date.now(), player: { negotiation: 1, frames: 19, firstFrameMs: 42, path: 'DIRECT' } },
          { output_id: 'viewer-5', connected: true, negotiation: 1, player_at: Date.now() - 16000, player: { negotiation: 1, frames: 23, firstFrameMs: 36, path: 'DIRECT' } }] },
    };
    else if (path === '/api/v2/nodes') body = [offlineSessionNode, node, streamNode];
    else if (path === '/api/v2/gb28181/streams') {
      activeListRequests += 1;
      const items = !stopRequested
        ? [activeDialog, downloadDialog]
        : [{ ...activeDialog, dialog_state: 'TERMINATING' }, downloadDialog];
      body = { items, total: items.length, page: 1, page_size: 20, server_time_ms: monitorServerTimeMs };
    } else if (path === '/api/v2/gb28181/streams/stream-1/management') {
      managementRequests += 1;
      body = { state: 'active', active: stopRequested ? { ...active, state: 'stopping', dialog_state: 'TERMINATING', media_ready: false } : active, ended: null };
    } else if (path === '/api/v2/gb28181/streams/stream-download-1/management') {
      managementRequests += 1;
      body = { state: 'active', active: download, ended: null };
    } else if (path === '/api/v2/gb28181/streams/stream-1/stop') {
      stopRequested = true;
      submittedStopReason = (route.request().postDataJSON() as { stop_reason: string }).stop_reason;
      body = { stream_id: active.stream_id, state: 'stopping', session_node_id: node.node_id, session_instance_id: node.instance_id };
    } else if (path === '/api/v2/gb28181/stream-history') body = { items: [history], total: 1, page: 1, page_size: 20, server_time_ms: monitorServerTimeMs };
    await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(body) });
  });

  await page.goto('/streams');
  await expect(page.getByText('当前运行资源监控', { exact: true })).toHaveCount(0);
  await expect(page.getByText('业务事实来自所选 Session，Guard 仅鉴权与转发', { exact: true })).toHaveCount(0);
  await page.getByRole('combobox').first().click();
  const onlineSession = page.getByRole('option', { name: `SESSION-GB28181 · ${node.node_id} 在线` });
  const offlineSession = page.getByRole('option', { name: `SESSION-GB28181 · ${offlineSessionNode.node_id} 离线` });
  await expect(onlineSession).toBeEnabled();
  await expect(offlineSession).toBeDisabled();
  await expect(page.getByText(node.instance_id, { exact: true })).toHaveCount(0);
  await onlineSession.click();

  const currentPanel = page.getByRole('tabpanel', { name: '当前运行' });
  await expect(currentPanel.getByText('已建立', { exact: true }).first()).toBeVisible();
  await expect(currentPanel.getByText('直播', { exact: true })).toBeVisible();
  await expect(currentPanel.getByText('下载', { exact: true })).toBeVisible();
  await expect(currentPanel.getByText('观看人数', { exact: true })).toHaveCount(0);
  await expect(currentPanel.getByText('媒体格式', { exact: true })).toHaveCount(0);
  await expect(currentPanel.locator('.el-pagination')).toBeVisible();
  await expect(currentPanel.locator('.el-pagination__total')).toBeVisible();
  await expect(currentPanel.locator('.el-pagination__sizes')).toBeVisible();
  await expect(currentPanel.locator('.el-pagination__jump')).toBeVisible();
  expect(managementRequests).toBe(0);
  const duration = currentPanel.getByText('9秒', { exact: true });
  await expect(duration).toBeVisible();
  await page.waitForTimeout(1_200);
  await expect(duration).toBeVisible();
  const liveRow = currentPanel.getByRole('row').filter({ hasText: active.stream_id });
  await expect(liveRow.getByRole('button', { name: '停止', exact: true })).toHaveCount(0);
  await liveRow.getByRole('button', { name: '管理', exact: true }).click();
  expect(managementRequests).toBe(1);
  const details = page.getByRole('dialog', { name: '流管理' });
  await expect(details.getByText('总观看人数', { exact: true })).toBeVisible();
  await expect(details.getByRole('heading', { name: '媒体格式', exact: true })).toBeVisible();
  await expect(details.getByRole('columnheader', { name: '观看人数', exact: true })).toBeVisible();
  const hlsRow = details.getByRole('row').filter({ hasText: 'HLS' });
  await expect(hlsRow.getByText('1', { exact: true })).toBeVisible();
  const flvRow = details.getByRole('row').filter({ hasText: 'HTTP-FLV' });
  await expect(flvRow.getByText('0', { exact: true })).toBeVisible();
  await page.keyboard.press('Escape');
  const downloadRow = currentPanel.getByRole('row').filter({ hasText: download.stream_id });
  await downloadRow.getByRole('button', { name: '管理', exact: true }).click();
  await expect(details.getByText('下载格式', { exact: true })).toBeVisible();
  await expect(details.getByText('MP4', { exact: true })).toBeVisible();
  await expect(details.getByText('总观看人数', { exact: true })).toHaveCount(0);
  await expect(details.getByRole('heading', { name: '媒体格式', exact: true })).toHaveCount(0);
  await expect(details.getByRole('columnheader', { name: '观看人数', exact: true })).toHaveCount(0);
  await page.keyboard.press('Escape');
  await expect(page.getByText('Session 服务', { exact: true })).toHaveCount(0);
  await expect(page.getByText('请先选择 Session 节点；页面不会从 Guard route/lease 推断当前业务流。')).toHaveCount(0);
  await expect(page.getByRole('button', { name: '刷新', exact: true })).toHaveCount(0);
  await expect(page.locator('.stream-filter-row')).toHaveCount(2);
  const filterLayout = await page.locator('.stream-toolbar').evaluate((toolbar) => {
    const style = window.getComputedStyle(toolbar);
    const widths = Array.from(toolbar.querySelector('.stream-filter-row')?.children || []).map((item) => item.getBoundingClientRect().width);
    return { paddingLeft: style.paddingLeft, paddingRight: style.paddingRight, widths };
  });
  expect(filterLayout.paddingLeft).toBe('16px');
  expect(filterLayout.paddingRight).toBe('16px');
  expect(Math.max(...filterLayout.widths) - Math.min(...filterLayout.widths)).toBeLessThan(1);

  await page.locator('.stream-filter-row').first().locator('.el-select').nth(1).click();
  await expect(page.getByRole('option', { name: '流媒体节点一', exact: true })).toBeVisible();
  await page.keyboard.press('Escape');

  await page.locator('.stream-filter-row').nth(1).locator('.el-select').click();
  await expect(page.getByRole('option', { name: '建立中', exact: true })).toBeVisible();
  await expect(page.getByRole('option', { name: '已建立', exact: true })).toBeVisible();
  await expect(page.getByRole('option', { name: '关闭中', exact: true })).toBeVisible();
  await page.keyboard.press('Escape');

  await liveRow.getByRole('button', { name: '管理', exact: true }).click();
  await details.getByRole('textbox', { name: '停止原因' }).fill('现场维护');
  await details.getByRole('button', { name: '强制停止', exact: true }).click();
  await page.getByRole('button', { name: '确认强制停止', exact: true }).click();
  await expect(currentPanel.getByText('关闭中', { exact: true })).toBeVisible();
  expect(submittedStopReason).toBe('现场维护');
  const requestsAfterStop = activeListRequests;
  await page.waitForTimeout(2_200);
  expect(activeListRequests).toBe(requestsAfterStop);

  await page.getByRole('tab', { name: '历史记录' }).click();
  const historyPanel = page.getByRole('tabpanel', { name: '历史记录' });
  await expect(historyPanel.getByText('回放', { exact: true })).toBeVisible();
  await expect(historyPanel.getByText('手动停止', { exact: true })).toBeVisible();
  await expect(historyPanel.getByText('操作原因：现场维护', { exact: true })).toBeVisible();
  await expect(historyPanel.getByText('manual_stop', { exact: true })).toHaveCount(0);
  await expect(historyPanel.locator('.el-pagination__total')).toBeVisible();
  await expect(historyPanel.locator('.el-pagination__sizes')).toBeVisible();
  await expect(historyPanel.locator('.el-pagination__jump')).toBeVisible();

  await page.getByRole('tab', { name: '公网发布' }).click();
  await page.getByPlaceholder('逻辑目标 ID').fill('lab');
  await page.getByPlaceholder('发布 ID', { exact: true }).fill('public-1');
  await page.getByRole('button', { name: '查看发布' }).click();
  await expect(page.getByText('持续接收 · 92 帧')).toBeVisible();
  await expect(page.getByText('观看连接 · 5')).toBeVisible();
  await expect(page.getByRole('row').filter({ hasText: 'viewer-1' })).toContainText('未知');
  await expect(page.getByRole('row').filter({ hasText: 'viewer-2' })).toContainText('解码 9 帧 · 首帧未确认');
  await expect(page.getByRole('row').filter({ hasText: 'viewer-3' })).toContainText('首帧 0 ms · 等待恢复');
  for (const id of ['viewer-4', 'viewer-5']) {
    const row = page.getByRole('row').filter({ hasText: id });
    await expect(row).not.toContainText('DIRECT');
    await expect(row).not.toContainText('首帧');
  }
  await page.getByPlaceholder('发布 ID', { exact: true }).fill('');
  await expect(page.getByText('持续接收 · 92 帧')).toHaveCount(0);
});

test('公网发布在 Guard 短暂断连后回查原目标，终态停止轮询', async ({ page }) => {
  let reads = 0;
  await page.route('**/api/v2/**', async route => {
    const path = new URL(route.request().url()).pathname;
    if (path.endsWith('/auth/session')) return route.fulfill({ json: {
      username: 'admin', role: 'admin', nickname: 'Operator', csrf_token: 'stream-test', expires_at_ms: Date.now() + 60_000,
    } });
    if (path !== '/api/v2/rtc/publications/lab/recover') return route.fulfill({ json: [] });
    reads++;
    if (reads === 2) return route.fulfill({ status: 503, json: { retryable: true } });
    return route.fulfill({ json: {
      publish_id: 'recover', target_id: 'lab', publisher_instance_id: 'edge', receiver_instance_id: 'receiver',
      state: reads === 1 ? 'reserved' : 'closed', observed_at_ms: Date.now(), expires_at_ms: Date.now() + 15000,
      source_generation: 3, media: null,
    } });
  });
  await page.goto('/streams');
  await page.getByRole('tab', { name: '公网发布' }).click();
  await page.getByPlaceholder('逻辑目标 ID').fill('lab');
  await page.getByPlaceholder('发布 ID', { exact: true }).fill('recover');
  await page.getByRole('button', { name: '查看发布' }).click();
  await expect(page.getByText(/已预留 ·/)).toBeVisible();
  await expect(page.getByText('当前发布状态未知，正在重新查询')).toBeVisible();
  await expect(page.getByText(/已预留 ·/)).toHaveCount(0);
  await expect(page.getByText(/已撤销 ·/)).toBeVisible();
  await page.waitForTimeout(2200);
  expect(reads).toBe(3);
});
