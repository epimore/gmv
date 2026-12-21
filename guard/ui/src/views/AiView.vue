<template>
  <div class="page-grid" v-loading="loading">
    <MetricCard class="span-3" label="任务记录" :value="rows.length" trend="Guard API" hint="avai" />
    <MetricCard class="span-3" label="执行中" :value="runningCount" trend="RUNNING" hint="Guard" />
    <MetricCard class="span-3" label="失败任务" :value="failedCount" trend="FAILED" hint="需处理" />
    <MetricCard class="span-3" label="可用流" :value="streamCount" trend="输入" hint="stream" />
    <ImageVerificationPanel ref="verification" class="span-12" :can-operate="canOperate" :is-admin="auth.session?.role === 'admin'" @refresh="load" />
    <GlassPanel class="span-12" title="节点与模型交付" subtitle="每个组件展示最近一次模型交付。当前版本来自 AVAI 观测，期望版本和交付状态来自 Agent。">
      <template #action><el-button :loading="loading" @click="load">刷新节点</el-button></template>
      <el-table :data="deliveryRows" empty-text="暂无 AVAI 或 gmv-center-agent 节点">
        <el-table-column label="安装实例" min-width="170">
          <template #default="{ row }">{{ row.installation_id || '未配置' }}</template>
        </el-table-column>
        <el-table-column prop="host_id" label="主机" min-width="150" />
        <el-table-column label="AVAI" min-width="125">
          <template #default="{ row }">{{ row.avai_nodes.map((node: AvaiInstallationNode) => node.node_id).join(', ') || '未部署' }}</template>
        </el-table-column>
        <el-table-column label="中心代理" min-width="145">
          <template #default="{ row }">{{ row.gmv_center_agent_nodes.map((node: AvaiInstallationNode) => node.node_id).join(', ') || '未向 Guard 注册' }}</template>
        </el-table-column>
        <el-table-column label="中心连接" width="135">
          <template #default="{ row }"><StatusPill :label="row.center_connection || 'UNAVAILABLE'" :tone="row.status_available && !row.stale ? 'running' : 'failed'" /></template>
        </el-table-column>
        <el-table-column label="模型 / 组件" min-width="160">
          <template #default="{ row }">
            <template v-if="row.delivery">{{ row.delivery.model_id }} / {{ row.delivery.component_id }}</template>
            <template v-else>{{ row.status_available ? '暂无交付记录' : '未获取' }}</template>
          </template>
        </el-table-column>
        <el-table-column label="当前版本" min-width="105">
          <template #default="{ row }">{{ !row.stale && row.delivery?.current_version ? formatVersion(row.delivery.current_version, row.delivery.current_revision) : '未确认' }}</template>
        </el-table-column>
        <el-table-column label="期望版本" min-width="105">
          <template #default="{ row }">{{ row.delivery ? formatVersion(row.delivery.desired_version, row.delivery.desired_revision) : '未上报' }}</template>
        </el-table-column>
        <el-table-column label="最近交付状态" min-width="125">
          <template #default="{ row }">{{ row.delivery ? phaseLabels[row.delivery.phase] || '未知阶段' : row.status_available ? '未上报' : '查询不可用' }}</template>
        </el-table-column>
      </el-table>
    </GlassPanel>
    <GlassPanel class="span-5" title="任务状态" subtitle="AVAI 最近上报的任务状态"><OrbitChart :option="taskChart" /></GlassPanel>
    <GlassPanel class="span-7" title="任务队列" subtitle="点击「结果」查看模型输出或失败原因">
      <div class="toolbar"><el-button :loading="loading" @click="load">刷新</el-button><el-button type="primary" :disabled="!canOperate || !streamCount" @click="create">创建车辆分析</el-button></div>
      <el-alert v-if="unavailable" title="任务列表暂时无法更新" type="warning" :closable="false" show-icon />
      <el-table :data="rows" height="250" empty-text="暂无 AI 任务">
        <el-table-column prop="task_id" label="任务 ID" min-width="170" show-overflow-tooltip />
        <el-table-column label="能力 / 模型" width="140" show-overflow-tooltip><template #default="{ row }">{{ row.capability || row.model || '—' }}</template></el-table-column>
        <el-table-column label="任务状态" width="120"><template #default="{ row }"><StatusPill :label="row.state === 'unknown' ? '待核实' : row.state.toUpperCase()" :tone="row.state" /></template></el-table-column>
        <el-table-column prop="node_id" label="avai 节点" min-width="120" />
        <el-table-column label="操作" width="126" fixed="right">
          <template #default="{ row }">
            <el-button link type="primary" :disabled="verification?.busy" @click="verification?.inspect(row.task_id)">结果</el-button>
            <el-button link type="danger" :disabled="!['pending', 'running'].includes(row.state) || !canOperate" @click="cancel(row.task_id)">取消</el-button>
          </template>
        </el-table-column>
      </el-table>
    </GlassPanel>
  </div>
</template>

<script setup lang="ts">
import ImageVerificationPanel from '@/components/ImageVerificationPanel.vue';
const verification = ref<InstanceType<typeof ImageVerificationPanel>>();
import { computed, onMounted, onUnmounted, ref } from 'vue'; import { ElMessage } from 'element-plus'; import { ApiError, cancelAiTask, errorMessage, listAiTasks, listAvaiInstallations, listStreams, startAiTask, type AiTaskSummary, type AvaiInstallationInfo, type AvaiInstallationNode, type StreamSummary } from '@/api/client'; import GlassPanel from '@/components/GlassPanel.vue'; import MetricCard from '@/components/MetricCard.vue'; import OrbitChart from '@/components/OrbitChart.vue'; import StatusPill from '@/components/StatusPill.vue'; import { lineOption } from '@/data/charts'; import { useAuthStore } from '@/stores/auth';
const auth = useAuthStore(); const rows = ref<AiTaskSummary[]>([]); const streams = ref<StreamSummary[]>([]); const installations = ref<AvaiInstallationInfo[]>([]); const loading = ref(false); const unavailable = ref(false); const canOperate = computed(() => auth.session?.role === 'operator' || auth.session?.role === 'admin');
const deliveryRows = computed(() => installations.value.flatMap(installation =>
  (installation.model_deliveries?.length ? installation.model_deliveries : [undefined])
    .map(delivery => ({ ...installation, delivery }))
));
const phaseLabels: Record<string, string> = {
  NOTICED: '已接收', DOWNLOADING: '下载中', OUTER_VERIFIED: '已校验', MATERIALIZED_FOR_AVAI: '已准备导入',
  IMPORTING: '导入中', IMPORTED: '已导入', PRELOADING: '预加载中', PRELOADED: '已预加载',
  HEALTH_CHECKING: '健康检查中', HEALTHY: '健康检查通过', ACTIVATING: '激活中', ACTIVATED: '已激活',
  FAILED_RETRYABLE: '失败，可重试', FAILED_TERMINAL: '交付失败',
};
function formatVersion(version: string, revision: string) { return revision ? [version, revision].join(' / ') : version; }
const runningCount = computed(() => rows.value.filter((item) => item.state === 'running').length); const failedCount = computed(() => rows.value.filter((item) => item.state === 'failed').length); const streamCount = computed(() => streams.value.filter((item) => item.state === 'running').length); const taskChart = computed(() => lineOption('任务状态', [runningCount.value, rows.value.filter(i=>i.state==='pending').length, rows.value.filter(i=>i.state==='succeeded').length, rows.value.filter((item) => item.state === 'cancelled').length, failedCount.value], ['执行', '排队', '成功', '取消', '失败'], '#a875ff'));
async function load() { loading.value = true; unavailable.value = false; try { [rows.value, streams.value, installations.value] = await Promise.all([listAiTasks(), listStreams(), listAvaiInstallations()]); } catch (error) { if (error instanceof ApiError && error.status === 501) { unavailable.value = true; rows.value = []; streams.value = []; } else ElMessage.error(errorMessage(error, 'AI 数据加载失败')); } finally { loading.value = false; } }
async function create() { const stream = streams.value.find((item) => item.state === 'running'); if (!stream) return; try { await startAiTask(stream.stream_id, 'vehicle', 'ui-ai-' + Date.now()); ElMessage.success('AI 任务已创建'); await load(); } catch (error) { ElMessage.error(errorMessage(error, '创建失败')); } }
async function cancel(id: string) { try { const result = await cancelAiTask(id); if (result.state === 'cancelled') ElMessage.success('AI 任务已取消'); else ElMessage.info('任务当前状态为 ' + result.state.toUpperCase()); await load(); } catch (error) { ElMessage.error(errorMessage(error, '取消失败')); } }
let timer: number;
onMounted(() => {
  void load();
  timer = window.setInterval(async () => {
    if (loading.value || !rows.value.some(i => ['running','pending','unknown'].includes(i.state))) return;
    try { rows.value = await listAiTasks(); unavailable.value = false; }
    catch { unavailable.value = true; }
  }, 3000);
});
onUnmounted(() => window.clearInterval(timer));
</script>
