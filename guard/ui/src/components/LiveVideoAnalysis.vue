<template>
  <el-dialog v-model="open" title="创建实时视频分析" width="min(540px, 94vw)" destroy-on-close>
    <el-alert v-if="failure" :title="failure" type="error" :closable="false" show-icon />
    <el-form label-position="top" v-loading="loading">
      <el-form-item label="接入协议">
        <el-radio-group v-model="protocol" @change="resetSource">
          <el-radio-button value="onvif">ONVIF</el-radio-button>
          <el-radio-button value="gb28181">GB28181</el-radio-button>
        </el-radio-group>
      </el-form-item>
      <el-form-item label="Session 节点">
        <el-select v-model="session" @change="loadDevices">
          <el-option v-for="node in sessionNodes" :key="node.node_id" :label="node.display_name || node.node_id" :value="node.node_id" />
        </el-select>
      </el-form-item>
      <el-form-item label="设备">
        <el-select v-model="device" filterable :disabled="!session" @change="loadChannels">
          <el-option v-for="item in devices" :key="item.id" :label="item.label" :value="item.id" />
        </el-select>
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
      <el-button @click="open = false">关闭</el-button>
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
const ready = computed(() => session.value && device.value && channel.value && profile.value && selectedModel.value && mode.value && duration.value);
let pendingRequest: { id: string; body: string } | undefined;

function resetSource() {
  session.value = '';
  device.value = '';
  channel.value = '';
  profile.value = '';
  devices.value = [];
  channels.value = [];
  onvif.value = [];
}

async function show() {
  open.value = true;
  failure.value = '';
  loading.value = true;
  try { [nodes.value, models.value] = await Promise.all([listNodes(), listVideoModels()]); }
  catch (error) { failure.value = errorMessage(error, '无法读取节点和模型'); }
  finally { loading.value = false; }
}
defineExpose({ show });

async function loadDevices() {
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
      onvif.value = (await listOnvifDevices(session.value)).filter(item => !item.stale);
      devices.value = onvif.value.map(item => ({ id: item.device_id, label: [item.model, item.device_id].filter(Boolean).join(' · ') }));
    } else {
      const page = await listGbDevicePage(1, 100, session.value);
      devices.value = page.items.map(item => ({ id: item.device_id, label: item.alias || item.device_id }));
    }
  } catch (error) { failure.value = errorMessage(error, '无法读取设备'); }
  finally { loading.value = false; }
}

async function loadChannels() {
  channel.value = '';
  profile.value = '';
  failure.value = '';
  loading.value = true;
  try {
    channels.value = protocol.value === 'onvif'
      ? (selectedDevice.value?.channels || []).map(item => ({ id: item.channel_id, label: item.channel_id }))
      : (await listGbChannels(device.value, session.value)).map(item => ({ id: item.channel_id, label: item.name || item.channel_id }));
  } catch (error) { failure.value = errorMessage(error, '无法读取通道'); }
  finally { loading.value = false; }
}

async function submit() {
  const model = selectedModel.value;
  if (!ready.value || !model || !mode.value || submitting.value) return;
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
  const body = JSON.stringify(payload);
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
