<template>
  <div class="page-grid">
    <GlassPanel class="span-12" title="ONVIF 设备">
      <el-form label-position="top" class="onvif-form" @submit.prevent>
        <el-form-item label="Session 节点">
          <el-select v-model="nodeId" aria-label="Session 节点" :disabled="busy" placeholder="选择节点" @change="selectNode">
            <el-option v-for="node in nodes" :key="node.node_id" :label="node.display_name || node.node_id" :value="node.node_id" />
          </el-select>
        </el-form-item>
        <el-form-item label="目录">
          <el-button :disabled="!nodeId || busy" @click="reload">重新加载</el-button>
        </el-form-item>
      </el-form>

      <el-alert v-if="message" :title="message" type="error" :closable="false" show-icon />
      <el-empty v-if="!nodes.length && !busy" description="暂无可用的 ONVIF Session 节点" />
      <el-table v-else v-loading="busy" :data="devices" row-key="device_id" empty-text="当前节点没有已登记设备">
        <el-table-column prop="manufacturer" label="厂商" min-width="100" />
        <el-table-column prop="model" label="型号" min-width="100" />
        <el-table-column label="目录状态" width="120">
          <template #default="{ row }">
            <el-tag :type="row.stale ? 'warning' : 'success'">{{ row.stale ? '待重新验证' : '已验证' }}</el-tag>
          </template>
        </el-table-column>
        <el-table-column label="操作" width="150">
          <template #default="{ row }">
            <el-button link :disabled="busy" @click="showDetails(row.device_id)">详情</el-button>
            <el-button v-if="auth.isAdmin" link :disabled="busy" @click="refresh(row)">刷新目录</el-button>
          </template>
        </el-table-column>
      </el-table>
    </GlassPanel>

    <GlassPanel v-if="auth.isAdmin && nodeId" class="span-12" title="发现与登记">
      <el-form label-position="top" class="onvif-form" @submit.prevent>
        <el-form-item label="发现网卡">
          <el-select v-model="selectedInterface" aria-label="发现网卡" :disabled="busy || !interfaces.length" placeholder="选择 IPv4 网卡">
            <el-option v-for="address in interfaces" :key="address" :value="address" />
          </el-select>
        </el-form-item>
        <el-form-item label="局域网发现">
          <el-button :disabled="!selectedInterface || busy" @click="scan">发现设备</el-button>
        </el-form-item>
      </el-form>
      <el-table v-if="candidates.length" :data="candidates" row-key="address" aria-label="发现的设备">
        <el-table-column prop="address" label="Device Service 地址" min-width="200" />
        <el-table-column label="操作" width="100">
          <template #default="{ row }">
            <el-button link :disabled="busy" @click="deviceAddress = row.address">选用地址</el-button>
          </template>
        </el-table-column>
      </el-table>
      <el-form label-position="top" class="onvif-form" @submit.prevent="enroll">
        <el-form-item label="Device Service 地址">
          <el-input v-model.trim="deviceAddress" aria-label="Device Service 地址" :maxlength="2048" :disabled="busy" />
        </el-form-item>
        <el-form-item label="凭据引用">
          <el-select v-model="credentialRef" aria-label="凭据引用" :disabled="busy || !credentialRefs.length" placeholder="选择 Session 本地凭据">
            <el-option v-for="reference in credentialRefs" :key="reference" :value="reference" />
          </el-select>
        </el-form-item>
        <el-form-item label="手动登记">
          <el-button type="primary" native-type="submit" :disabled="!deviceAddress || !credentialRef || busy">验证并登记</el-button>
        </el-form-item>
      </el-form>
    </GlassPanel>

    <GlassPanel v-if="preview" class="span-12" title="ONVIF 实时预览">
      <template #action>
        <el-button @click="stopPreview()">停止预览</el-button>
      </template>
      <p role="status">{{ playMessage }}</p>
      <div ref="playerHost">
        <GmvPlayerView v-if="sources.length" :sources="sources" :title="preview.title"
          :stream-id="preview.streamId" media-mode="live" :output-type="preview.rtc ? 'webrtc' : 'fmp4'"
          :capabilities="{ audio: preview.rtc, streamSwitch: false, aiOverlay: false }"
          :controls="{ items: preview.rtc ? ['audio', 'fullscreen'] : ['fullscreen'] }" @playing="confirmFrame"
          @playback-error="showPlaybackError" />
      </div>
    </GlassPanel>

    <el-drawer v-model="detailsOpen" title="ONVIF 设备详情" size="min(740px, 100vw)">
      <template v-if="detail">
        <el-descriptions :column="1" border>
          <el-descriptions-item label="设备">{{ detail.manufacturer }} {{ detail.model }}</el-descriptions-item>
          <el-descriptions-item label="固件版本">{{ detail.firmware || '未知' }}</el-descriptions-item>
          <el-descriptions-item label="媒体服务">{{ detail.media_version }}</el-descriptions-item>
          <el-descriptions-item label="目录修订">{{ detail.revision }}</el-descriptions-item>
          <el-descriptions-item label="最近验证">{{ new Date(detail.verified_at_epoch_ms).toLocaleString() }}</el-descriptions-item>
        </el-descriptions>
        <el-collapse>
          <el-collapse-item v-for="channel in detail.channels" :key="channel.channel_id" :title="channel.channel_id">
            <el-table :data="channel.profiles" row-key="profile_id" empty-text="该通道没有视频档位">
              <el-table-column label="档位" min-width="120">
                <template #default="{ row }">{{ row.name || row.profile_id }}</template>
              </el-table-column>
              <el-table-column prop="encoding" label="编码" width="80" />
              <el-table-column label="分辨率" width="112">
                <template #default="{ row }">{{ row.width }} × {{ row.height }}</template>
              </el-table-column>
              <el-table-column prop="frame_rate" label="帧率" width="70" />
              <el-table-column v-if="liveAvailable" label="操作" :width="rtcAvailable ? 176 : 100">
                <template #default="{ row }">
                  <el-button link :disabled="detail.stale || busy" @click="beginPreview(detail, channel.channel_id, row)">实时预览</el-button>
                  <el-button v-if="rtcAvailable" link :disabled="detail.stale || busy" @click="beginPreview(detail, channel.channel_id, row, true)">WebRTC</el-button>
                </template>
              </el-table-column>
            </el-table>
          </el-collapse-item>
        </el-collapse>
        <el-empty v-if="!detail.channels.length" description="当前目录没有可映射的视频通道" />
      </template>
    </el-drawer>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount, ref } from 'vue';
import { GmvPlayerView, type GmvSource } from 'gmv-player';
import { ElMessage, ElMessageBox } from 'element-plus';
import {
  ApiError, discoverOnvif, enrollOnvif, errorMessage, getOnvifDevice, listNodes,
  listOnvifCredentialRefs, listOnvifDevices, refreshOnvifDevice,
  startOnvifPreview, renewOnvifPreview, stopOnvifPreview, createRtcSession,
  type NodeInfo, type OnvifDevice, type OnvifProfile,
} from '@/api/client';
import GlassPanel from '@/components/GlassPanel.vue';
import { useAuthStore } from '@/stores/auth';

const auth = useAuthStore();
const nodes = ref<NodeInfo[]>([]);
const nodeId = ref('');
const devices = ref<OnvifDevice[]>([]);
const interfaces = ref<string[]>([]);
const selectedInterface = ref('');
const credentialRefs = ref<string[]>([]);
const credentialRef = ref('');
const deviceAddress = ref('');
const foundAddresses = ref<string[]>([]);
const candidates = computed(() => foundAddresses.value.map((address) => ({ address })));
const detail = ref<OnvifDevice>();
const detailsOpen = ref(false);
const busy = ref(false);
const message = ref('');
const liveAvailable = computed(() => nodes.value.find((node) => node.node_id === nodeId.value)?.capabilities.includes('onvif.live'));
const rtcAvailable = ref(false);
const preview = ref<{ rtc: boolean; node: string; id: string; title: string; streamId: string }>();
const sources = ref<GmvSource[]>([]);
const playMessage = ref('');
const playerHost = ref<HTMLElement>();
let renewTimer: ReturnType<typeof setTimeout> | undefined;
let requestSerial = 0;
let firstFrame = false;
let startRequest: Promise<unknown> | undefined;

function confirmFrame() {
  const video = Array.from(playerHost.value?.querySelectorAll('video') ?? []).find((candidate) => !candidate.paused && candidate.readyState >= 2);
  const serial = requestSerial;
  const source = sources.value[0];
  if (!video || !source) return;
  const received = () => {
    if (serial === requestSerial && sources.value[0] === source) {
      firstFrame = true;
      playMessage.value = '正在播放 · 已显示首帧';
    }
  };
  if (typeof video.requestVideoFrameCallback === 'function') {
    video.requestVideoFrameCallback(received);
  } else if (video.getVideoPlaybackQuality?.().totalVideoFrames > 0) {
    received();
  }
}

function showPlaybackError(error: { message: string; source?: GmvSource }) {
  const source = sources.value[0];
  if (!source || (error.source && (error.source.rtc?.peerId !== source.rtc?.peerId || error.source.url !== source.url))) return;
  message.value = error.message;
  void stopPreview();
}

async function stopPreview() {
  const active = preview.value;
  const rtc = sources.value[0]?.rtc;
  const closing = rtc?.close?.().catch(() => false);
  const serial = ++requestSerial;
  clearTimeout(renewTimer);
  preview.value = undefined;
  sources.value = [];
  if (!active) return;
  const pending = startRequest;
  startRequest = undefined;
  if (pending) await pending.catch(() => undefined);
  const closed = await closing;
  try {
    const result = await stopOnvifPreview(active.node, active.id);
    if (serial !== requestSerial) return;
    if (closed === false) ElMessage.warning('WebRTC 输出关闭待确认，已释放预览订阅');
    if (result.device_teardown === 'unconfirmed') {
      ElMessage.warning('本地预览已停止，设备尚未确认关闭会话');
    }
  } catch (error) {
    if (serial !== requestSerial) return;
    message.value = errorMessage(error, '预览停止待确认，订阅到期后自动释放');
  }
}
const onPageHide = () => { void stopPreview(); };
onMounted(() => window.addEventListener('pagehide', onPageHide));
onBeforeUnmount(() => {
  window.removeEventListener('pagehide', onPageHide);
  void stopPreview();
});

async function maintainPreview(serial: number, initialDeadline: number) {
  const active = preview.value;
  if (!active || serial !== requestSerial) return;
  try {
    const result = await renewOnvifPreview(active.node, active.id, !active.rtc && !sources.value.length);
    if (serial !== requestSerial || preview.value?.id !== active.id) return;
    if (result.state === 'failed' || result.state === 'stopped') {
      await stopPreview();
      message.value = 'ONVIF 预览已关闭';
      return;
    }
    if (result.stream_id && active.streamId !== result.stream_id) {
      active.streamId = result.stream_id;
      sources.value = [];
      firstFrame = false;
      initialDeadline = Date.now() + 25_000;
    }
    if (result.state === 'starting' && sources.value.length) {
      sources.value = [];
      initialDeadline = Date.now() + 25_000;
      firstFrame = false;
      playMessage.value = '媒体连接正在恢复';
    }
    const codec = result.codec.toLowerCase() === 'h265' ? 'h265' : 'h264';
    if (active.rtc && result.state === 'ready' && !sources.value.length) {
      sources.value = [{ protocol: 'webrtc', codec, rateMode: 'disabled',
        rtc: createRtcSession(active.streamId, active.id, active.node, (event) => {
          if (requestSerial !== serial || preview.value !== active) return;
          if (event.phase === 'path.changed') playMessage.value = event.path === 'TURN_RELAY' ? '播放路径已切换到中继' : '播放路径已切换到直连';
          if (event.phase === 'degraded') playMessage.value = '播放链路质量下降，正在恢复';
          if (event.phase === 'recovered') playMessage.value = '播放链路已恢复';
        }) }];
      playMessage.value = '正在等待浏览器首帧';
    } else if (!active.rtc && result.output) {
      const mimeCodec = result.output.mime_codec;
      if (!mimeCodec || typeof MediaSource === 'undefined' || !MediaSource.isTypeSupported(mimeCodec)) {
        await stopPreview();
        message.value = '当前浏览器不支持此档位的视频编码';
        return;
      }
      sources.value = [{ protocol: 'fmp4', url: result.output.endpoint, rateMode: 'disabled', mimeCodec, codec }];
      playMessage.value = '正在等待浏览器首帧';
    }
    if (!firstFrame && sources.value.length) confirmFrame();
    if (!firstFrame && Date.now() > initialDeadline) {
      await stopPreview();
      message.value = '等待 ONVIF 视频超时';
      return;
    }
    renewTimer = setTimeout(() => { void maintainPreview(serial, initialDeadline); }, sources.value.length ? 5000 : 700);
  } catch (error) {
    if (serial !== requestSerial) return;
    if (error instanceof ApiError && error.retryable) {
      if (firstFrame) initialDeadline = Date.now() + 25_000;
      if (Date.now() < initialDeadline) {
        firstFrame = false;
        sources.value = [];
        playMessage.value = '正在恢复 ONVIF 预览';
        renewTimer = setTimeout(() => { void maintainPreview(serial, initialDeadline); }, 1000);
        return;
      }
    }
    await stopPreview();
    message.value = errorMessage(error, 'ONVIF 预览失败');
  }
}

async function beginPreview(device: OnvifDevice, channel: string, profile: OnvifProfile, rtc = false) {
  const node = nodeId.value;
  const stopping = stopPreview();
  const stoppedAt = requestSerial;
  await stopping;
  if (node !== nodeId.value || stoppedAt !== requestSerial) return;
  message.value = '';
  const serial = ++requestSerial;
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64;
  bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
  const id = [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join('-');
  firstFrame = false;
  preview.value = { rtc, node, id, title: profile.name || profile.profile_id, streamId: '' };
  detailsOpen.value = false;
  playMessage.value = '正在建立 ONVIF 输入';
  try {
    const action = startOnvifPreview(node, id, device.device_id, channel, profile.profile_id, device.revision);
    startRequest = action;
    const response = await action;
    if (serial !== requestSerial || preview.value?.id !== id) return;
    preview.value.streamId = response.stream_id;
    await maintainPreview(serial, Date.now() + 25_000);
  } catch (error) {
    if (serial !== requestSerial) return;
    await stopPreview();
    message.value = errorMessage(error, '无法启动 ONVIF 预览');
  } finally {
    if (serial === requestSerial) startRequest = undefined;
  }
}

async function run(action: () => Promise<void>, fallback: string) {
  if (busy.value) return;
  busy.value = true;
  message.value = '';
  try {
    await action();
  } catch (error) {
    message.value = errorMessage(error, fallback);
  } finally {
    busy.value = false;
  }
}

onMounted(() => run(async () => {
  const all = await listNodes();
  rtcAvailable.value = all.some((node) => node.capabilities.includes('rtc.preview'));
  nodes.value = all.filter((node) => node.service === 'session-onvif' && node.capabilities.includes('onvif.catalog'));
  nodeId.value = nodes.value[0]?.node_id || '';
  if (nodeId.value) await loadCurrentNode();
}, '读取 ONVIF 节点失败'));

async function loadCurrentNode() {
  devices.value = await listOnvifDevices(nodeId.value);
  if (auth.isAdmin) {
    const [discovery, config] = await Promise.all([
      discoverOnvif(nodeId.value), listOnvifCredentialRefs(nodeId.value),
    ]);
    interfaces.value = discovery.interface_addresses;
    credentialRefs.value = config.credential_refs;
    if (!interfaces.value.includes(selectedInterface.value)) selectedInterface.value = interfaces.value[0] || '';
    if (!credentialRefs.value.includes(credentialRef.value)) credentialRef.value = '';
  }
}

async function selectNode() {
  await stopPreview();
  devices.value = [];
  interfaces.value = [];
  credentialRefs.value = [];
  foundAddresses.value = [];
  selectedInterface.value = '';
  credentialRef.value = '';
  deviceAddress.value = '';
  detailsOpen.value = false;
  return reload();
}

function reload() {
  return run(loadCurrentNode, '加载 ONVIF 目录失败');
}

function scan() {
  return run(async () => {
    foundAddresses.value = [];
    const result = await discoverOnvif(nodeId.value, selectedInterface.value);
    foundAddresses.value = [...new Set(result.candidates.flatMap((candidate) => candidate.device_service_addresses))];
    if (!foundAddresses.value.length) ElMessage.info('选定网卡未发现设备');
  }, '发现 ONVIF 设备失败');
}

function enroll() {
  return run(async () => {
    await enrollOnvif(nodeId.value, deviceAddress.value, credentialRef.value);
    devices.value = await listOnvifDevices(nodeId.value);
    ElMessage.success('设备登记完成');
  }, 'ONVIF 设备登记失败');
}

function showDetails(id: string) {
  return run(async () => {
    detail.value = await getOnvifDevice(nodeId.value, id);
    detailsOpen.value = true;
  }, '查询 ONVIF 设备详情失败');
}

function refresh(device: OnvifDevice) {
  const node = nodeId.value;
  return run(async () => {
    try {
      let updated: OnvifDevice;
      try {
        updated = await refreshOnvifDevice(node, device.device_id, device.revision);
      } catch (error) {
        if (!(error instanceof ApiError) || error.code !== 'onvif_profile_rebind_required') throw error;
        const changes = JSON.parse(error.details.changes ?? '[]') as import('../api/client').OnvifRebind[];
        if (!changes.length) throw error;
        const confirmed = await ElMessageBox.confirm(
          changes.map(({ profile_id, previous_channel_id, new_channel_id }) =>
            `档位 ${profile_id} 的视频源从 ${previous_channel_id} 变更为 ${new_channel_id}。`).join(' ') + '请核对设备配置后确认。',
          '确认档位映射', { type: 'warning', confirmButtonText: '确认变更', cancelButtonText: '取消' },
        ).then(() => true, () => false);
        if (node !== nodeId.value) return;
        if (!confirmed) throw error;
        updated = await refreshOnvifDevice(node, device.device_id, device.revision, changes);
      }
      if (node !== nodeId.value) return;
      devices.value = devices.value.map((row) => row.device_id === device.device_id ? updated : row);
      if (detail.value?.device_id === device.device_id) detail.value = updated;
      ElMessage.success('目录刷新完成');
    } catch (error) {
      if (node !== nodeId.value) return;
      try {
        const current = await getOnvifDevice(node, device.device_id);
        if (node !== nodeId.value) return;
        devices.value = devices.value.map((row) => row.device_id === device.device_id ? current : row);
        if (detail.value?.device_id === device.device_id) detail.value = current;
      } catch {
        ElMessage.info('设备目录状态暂时无法读取');
      }
      throw error;
    }
  }, 'ONVIF 目录刷新失败');
}
</script>

<style scoped>
.onvif-form {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 190px), 1fr));
  gap: 0 1rem;
}

.onvif-form .el-select {
  width: 100%;
}
</style>
