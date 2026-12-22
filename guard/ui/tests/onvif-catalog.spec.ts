import { expect, test } from '@playwright/test';

for (const width of [1280, 390]) {
  test(`ONVIF 管理员在 ${width}px 下发现、登记、查看并刷新目录`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.addInitScript(() => localStorage.setItem('gmv.preview.experimental_features.admin', 'true'));
    await page.route('**/api/v2/auth/session', async (route) => route.fulfill({
      json: { username: 'admin', role: 'admin', nickname: '管理员', csrf_token: 'csrf-onvif', expires_at_ms: Date.now() + 60_000 },
    }));
    await page.route('**/api/v2/nodes', async (route) => route.fulfill({
      json: [{ node_id: 'onvif-lab', service: 'session-onvif', capabilities: ['onvif.catalog'], display_name: 'ONVIF 验收节点' }],
    }));
    const deviceAddress = 'http://192.0.2.10/onvif/device';
    let registered = false;
    let revision = 1;
    const apiCalls: string[] = [];
    const device = () => ({
      device_id: 'device-1', manufacturer: 'Fixture', model: 'NVR-1', firmware: '1.0',
      revision, verified_at_epoch_ms: Date.now(), stale: false, media_version: 'media2',
      channels: [{
        channel_id: revision >= 3 ? 'source-2' : 'source-1',
        profiles: [{ profile_id: 'main', name: '主码流', encoding: 'H264', width: 1280, height: 720, frame_rate: 25 }],
      }],
    });
    await page.route('**/api/v2/onvif/session-nodes/onvif-lab/**', async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      const path = url.pathname.substring(url.pathname.indexOf('/onvif-lab/') + '/onvif-lab'.length);
      apiCalls.push(request.method() + ' ' + path);
      if (path === '/discover') {
        const interfaceAddress = url.searchParams.get('interface_address');
        if (interfaceAddress) expect(interfaceAddress).toBe('192.0.2.5');
        return route.fulfill({ json: {
          interface_addresses: ['192.0.2.5'],
          candidates: interfaceAddress ? [{ endpoint_reference: 'urn:uuid:fixture', device_service_addresses: [deviceAddress] }] : [],
        } });
      }
      if (path === '/credential-refs') return route.fulfill({ json: { credential_refs: ['lab-camera'] } });
      if (path === '/devices' && request.method() === 'POST') {
        expect(request.headers()['x-csrf-token']).toBe('csrf-onvif');
        expect(request.postDataJSON()).toEqual({ device_service_address: deviceAddress, credential_ref: 'lab-camera' });
        registered = true;
        return route.fulfill({ json: device() });
      }
      if (path === '/devices') return route.fulfill({ json: registered ? [device()] : [] });
      if (path === '/devices/device-1/refresh') {
        const body = request.postDataJSON();
        expect(body.expected_revision).toBe(revision);
        const changes = ['main', 'sub'].map(profile_id => ({ profile_id, previous_channel_id: 'source-1', new_channel_id: 'source-2' }));
        if (revision === 2 && !body.confirm_rebinds) {
          return route.fulfill({ status: 409, json: {
            code: 'onvif_profile_rebind_required', user_message: '档位的视频源已变更，需要管理员确认',
            details: { changes: JSON.stringify(changes) },
          } });
        }
        if (revision === 2) expect(body.confirm_rebinds).toEqual(changes);
        revision += 1;
      }
      return route.fulfill({ json: device() });
    });
    await page.goto('/onvif');
    await page.getByRole('button', { name: '发现设备' }).click();
    await page.getByRole('button', { name: '选用地址' }).click();
    await expect(page.getByRole('textbox', { name: 'Device Service 地址' })).toHaveValue(deviceAddress);
    await page.getByRole('combobox', { name: '凭据引用' }).press('Enter');
    await page.getByRole('option', { name: 'lab-camera' }).click();
    await page.getByRole('button', { name: '验证并登记' }).click();
    await expect(page.getByRole('cell', { name: 'NVR-1' })).toBeVisible();
    await page.getByRole('button', { name: '刷新目录' }).click();
    await page.getByRole('button', { name: '详情' }).click();
    await expect(page.getByRole('dialog', { name: 'ONVIF 设备详情' })).toBeVisible();
    await page.getByRole('button', { name: 'source-1' }).click();
    await expect(page.getByRole('cell', { name: '主码流' })).toBeVisible();
    await page.getByRole('dialog', { name: 'ONVIF 设备详情' }).getByRole('button', { name: 'Close' }).click();
    await page.getByRole('button', { name: '刷新目录' }).click();
    await expect(page.getByRole('dialog', { name: '确认档位映射' })).toContainText('source-1 变更为 source-2');
    await page.getByRole('button', { name: '确认变更' }).click();
    await page.getByRole('button', { name: '详情' }).click();
    await expect(page.getByRole('button', { name: 'source-2' })).toBeVisible();
    expect(apiCalls.filter((call) => call === 'POST /devices/device-1/refresh')).toHaveLength(3);
  });
}
