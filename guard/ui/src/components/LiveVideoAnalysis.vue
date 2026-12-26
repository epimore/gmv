<template>
  <el-dialog v-model="open" title="创建实时视频分析" :close-on-click-modal="false" :show-close="!submitting" :close-on-press-escape="!submitting" width="min(540px, 94vw)" destroy-on-close>
    <el-alert v-if="failure" :title="failure" type="error" :closable="false" show-icon />
    <el-form label-position="top" v-loading="loading" :disabled="submitting">
      <el-form-item label="接入协议">
        <el-radio-group v-model="protocol" @change="resetSource">
          <el-radio-button value="onvif">ONVIF</el-radio-button>
          <el-radio-button value="gb28181">GB28181</el-radio-button>
        </el-radio-group>
      </el-form-item>
      <el-form-item label="Session 节点">
        <el-select v-model="session" @change="loadDevices(1)">
          <el-option v-for="node in sessionNodes" :key="node.node_id" :label="node.display_name || node.node_id" :value="node.node_id" />
        </el-select>
      </el-form-item>
      <el-form-item label="设备">
        <el-select v-model="device" filterable :disabled="!session" @change="loadChannels">
          <el-option v-for="item in devices" :key="item.id" :label="item.label" :value="item.id" />
        </el-select>
        <el-pagination v-if="protocol === 'gb28181' && deviceTotal > devicePageSize"
          size="small" layout="prev, pager, next" :pager-count="5" :disabled="loading || submitting"
          :current-page="devicePage" :page-size="devicePageSize" :total="deviceTotal"
          @current-change="loadDevices" />
      </el-form-item>
      <el-form-item label="通道">
        <el-select v-model="channel" filterable :disabled="!device" @change="profile = ''">
          <el-option v-for="item in channels" :key="item.id" :label="item.label" :value="item.id" />
        </el-select>
      </el-form-item>
      <el-form-item label="码流档位">
        <el-select v-model="profile" :disabled="!channel">
          <el-option v-for="item in profiles" :key="item.id" :label="item.label" :value="item.id" />
        </el-select>
      </el-form-item>
      <el-form-item label="活动时序模型">
        <el-select v-model="modelIndex" no-data-text="暂无就绪的时序模型" @change="mode = undefined">
          <el-option v-for="(model, index) in models" :key="index" :label="`${model.model_id} ${model.version}/${model.revision} · ${model.node_id}`" :value="index" />
        </el-select>
      </el-form-item>
      <el-form-item label="视频输入模式">
        <el-select v-model="mode" :disabled="modelIndex === undefined">
          <el-option v-for="choice in selectedModel?.modes" :key="choice" :label="modeLabels[choice]" :value="choice" />
        </el-select>
      </el-form-item>
      <el-form-item label="最长运行时间（秒）">
        <el-input-number v-model="duration" :min="1" :max="3600" />
      </el-form-item>
    </el-form>
    <template #footer>
      <el-button :disabled="submitting" @click="open = false">关闭</el-button>
      <el-button type="primary" :loading="submitting" :disabled="!ready || loading" @click="submit">创建任务</el-button>
    </template>
  </el-dialog>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue';
import { ElMessage } from 'element-plus';
import { errorMessage, listGbChannels, listGbDevicePage, listNodes, listOnvifDevices, listVideoModels, startLiveAiTask,
  type LiveVideoMode, type LiveVideoSource, type NodeInfo, type OnvifDevice, type VideoModel } from '@/api/client';

const emit = defineEmits<{ created: [] }>();
const open = ref(false);
const loading = ref(false);
const submitting = ref(false);
const failure = ref('');
const protocol = ref<'onvif' | 'gb28181'>('onvif');
const session = ref('');
const device = ref('');
const channel = ref('');
const profile = ref('');
const nodes = ref<NodeInfo[]>([]);
const models = ref<VideoModel[]>([]);
const onvif = ref<OnvifDevice[]>([]);
const devices = ref<{ id: string; label: string }[]>([]);
const devicePage = ref(1);
const deviceTotal = ref(0);
const devicePageSize = ref(100);
const channels = ref<{ id: string; label: string }[]>([]);
const modelIndex = ref<number>();
const mode = ref<LiveVideoMode>();
const duration = ref(60);
const modeLabels: Record<LiveVideoMode, string> = { encoded_access_units: '编码视频（AVAI 解码）', decoded_frames: 'RGB24 像素帧（Stream 解码）' };
const sessionNodes = computed(() => nodes.value.filter(node => node.service === `session-${protocol.value}`));
const selectedDevice = computed(() => onvif.value.find(item => item.device_id === device.value));
const selectedModel = computed(() => modelIndex.value === undefined ? undefined : models.value[modelIndex.value]);
const profiles = computed(() => protocol.value === 'onvif'
  ? selectedDevice.value?.channels.find(item => item.channel_id === channel.value)?.profiles.map(item => ({
      id: item.profile_id, label: item.name || item.profile_id,
    })) || []
  : [{ id: 'main', label: '主码流' }, { id: 'sub', label: '子码流' }]);
const ready = computed(() => session.value && device.value && channel.value && profiles.value.some(p => p.id === profile.value)
  && mode.value && selectedModel.value?.modes.includes(mode.value) && duration.value);
let revision = 0;
let pendingRequest: { id: string; body: string } | undefined;

function resetSource() {
  revision++;
  loading.value = false;
  failure.value = '';
  deviceTotal.value = 0;
  session.value = '';
  device.value = '';
  channel.value = '';
  profile.value = '';
  devices.value = [];
  channels.value = [];
  onvif.value = [];
}

async function show() {
  if (submitting.value) return;
  resetSource();
  const request = revision;
  nodes.value = [];
  models.value = [];
  modelIndex.value = undefined;
  mode.value = undefined;
  open.value = true;
  loading.value = true;
  try {
    const result = await Promise.all([listNodes(), listVideoModels()]);
    if (request === revision) [nodes.value, models.value] = result;
  } catch (error) {
    if (request === revision) failure.value = errorMessage(error, '无法读取节点和模型');
  } finally { if (request === revision) loading.value = false; }
}
defineExpose({ show });

async function loadDevices(pageNumber: number) {
  const request = ++revision;
  if (pageNumber === 1) deviceTotal.value = 0;
  device.value = '';
  channel.value = '';
  profile.value = '';
  onvif.value = [];
  devices.value = [];
  channels.value = [];
  failure.value = '';
  loading.value = true;
  try {
    if (protocol.value === 'onvif') {
      const list = await listOnvifDevices(session.value);
      if (request !== revision) return;
      onvif.value = list.filter(item => !item.stale);
      devices.value = onvif.value.map(item => ({ id: item.device_id, label: [item.model, item.device_id].filter(Boolean).join(' · ') }));
    } else {
      const page = await listGbDevicePage(pageNumber, devicePageSize.value, session.value);
      if (request !== revision) return;
      devicePage.value = page.page;
      devicePageSize.value = page.page_size;
      deviceTotal.value = page.total;
      devices.value = page.items.map(item => ({ id: item.device_id, label: [item.alias, item.device_id].filter(Boolean).join(' · ') }));
    }
  } catch (error) { if (request === revision) failure.value = errorMessage(error, '无法读取设备'); }
  finally { if (request === revision) loading.value = false; }
}

async function loadChannels() {
  const request = ++revision;
  channels.value = [];
  channel.value = '';
  profile.value = '';
  failure.value = '';
  loading.value = true;
  try {
    const result = protocol.value === 'onvif'
      ? (selectedDevice.value?.channels || []).map(item => ({ id: item.channel_id, label: item.channel_id }))
      : (await listGbChannels(device.value, session.value)).map(item => ({ id: item.channel_id, label: [item.name, item.channel_id].filter(Boolean).join(' · ') }));
    if (request === revision) channels.value = result;
  } catch (error) { if (request === revision) failure.value = errorMessage(error, '无法读取通道'); }
  finally { if (request === revision) loading.value = false; }
}

async function submit() {
  const model = selectedModel.value;
  if (!ready.value || loading.value || !model || !mode.value || submitting.value) return;
  const identity = { session_node_id: session.value, device_id: device.value, channel_id: channel.value };
  const source: LiveVideoSource = protocol.value === 'onvif'
    ? { protocol: 'onvif', ...identity, profile_id: profile.value, catalog_revision: selectedDevice.value?.revision || 0 }
    : { protocol: 'gb28181', ...identity, profile: profile.value };
  submitting.value = true;
  failure.value = '';
  const payload = {
    source, mode: mode.value, model_id: model.model_id, model_version: model.version, model_revision: model.revision,
    avai_node_id: model.node_id, duration_ms: duration.value * 1000, max_windows: 0,
  };
  const body = JSON.stringify({ capability: model.capability, live_video: payload });
  if (pendingRequest?.body !== body) {
    pendingRequest = { body, id: 'ui-video-' + Date.now() + '-' + Math.random().toString(36).slice(2) };
  }
  try {
    await startLiveAiTask(pendingRequest.id, model.capability, payload);
    pendingRequest = undefined;
    open.value = false;
    ElMessage.success('实时分析任务已受理');
    emit('created');
  } catch (error) { failure.value = errorMessage(error, '创建实时分析任务失败'); }
  finally { submitting.value = false; }
}
</script>
