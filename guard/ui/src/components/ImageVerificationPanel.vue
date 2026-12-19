<template>
  <GlassPanel
    ref="panel"
    title="模型交付验证"
    subtitle="由 Guard 调度，图片直传 AVAI"
  >
    <template #action>
      <el-button :disabled="busy" :loading="checking" @click="checkNodes">刷新能力</el-button>
    </template>
    <div class="verification-grid">
      <div class="controls">
        <el-select v-model="capability" aria-label="验证能力" :disabled="busy || checking" @change="changeCapability">
          <el-option label="通用张量 · tensor.test" value="tensor.test" />
          <el-option label="车辆检测 · vehicle.detect" value="vehicle.detect" />
          <el-option label="车牌识别 · license_plate.ocr" value="license_plate.ocr" />
        </el-select>
        <el-alert
          v-if="!canOperate || availability"
          :title="!canOperate ? '当前账号没有推理权限' : availability"
          type="warning"
          :closable="false"
        />
        <div v-else class="nodes">可调度节点 · {{ readyNodes.join("、") }}</div>
        <el-upload
          :auto-upload="false"
          :show-file-list="false"
          :disabled="busy || !canOperate"
          accept="image/png,image/jpeg,image/webp"
          :on-change="selectImage"
          drag
        >
          <div class="image-choice">{{ image ? image.name : "拖入或点击选择测试图片" }}</div>
          <small>{{ image ? `${image.size.toLocaleString()} 字节` : "PNG / JPEG / WebP" }}</small>
        </el-upload>
        <div class="note">
          测试图片可能以原图回流 GMVC，仅使用非敏感素材。选择文件不会自动上传。
        </div>
        <el-button
          type="primary"
          :loading="busy"
          :disabled="!image || !canOperate || !!availability || checking || busy"
          @click="run()"
        >
          {{ busy ? progress : "上传并推理" }}
        </el-button>
      </div>
      <div class="result">
        <el-alert v-if="failure" :title="failure" type="error" :closable="false" show-icon />
        <div v-if="!detail && !failure" class="placeholder">
          {{ busy ? progress : "提交图片或在任务队列中点击「结果」，查看实际模型和输出。" }}
        </div>
        <template v-if="detail">
          <div class="summary">
            <StatusPill
              :label="detail.state.toUpperCase()"
              :tone="detail.state === 'succeeded' ? 'completed' : detail.state"
            />
            <strong
              >{{ detail.actual_model_id || "尚未返回模型"
              }}<template v-if="detail.actual_model_id">
                / {{ detail.actual_model_version }} / {{ detail.actual_model_revision }}</template
              ></strong
            >
            <el-button link type="primary" :disabled="busy" @click="run(detail.task_id)"
              >刷新结果</el-button
            >
          </div>
          <dl>
            <dt>任务 ID</dt>
            <dd>{{ detail.task_id }}</dd>
            <dt>节点 / 运行时</dt>
            <dd>{{ detail.node_id }} / {{ detail.actual_model_runtime || "—" }}</dd>
            <dt>结果契约</dt>
            <dd>
              {{
                detail.result_schema
                  ? `${detail.result_schema} · v${detail.result_schema_version}`
                  : "—"
              }}
            </dd>
          </dl>
          <el-alert
            v-if="detail.state === 'failed'"
            type="error"
            :closable="false"
            :title="`推理失败：${detail.error_code || '请检查模型和输入图片'}`"
          />
          <template v-if="detail.state === 'succeeded'">
            <div v-if="vehicles" class="semantic-result">
              <strong>车辆检测 · {{ vehicles.length }} 辆</strong>
              <div v-if="preview" class="vehicle-preview">
                <img :src="preview" alt="车辆检测输入" />
                <div v-for="item in vehicles" :key="item.object_id" class="vehicle-box"
                  :style="{ left: item.bbox[0]*100+'%', top: item.bbox[1]*100+'%',
                    width: (item.bbox[2]-item.bbox[0])*100+'%', height: (item.bbox[3]-item.bbox[1])*100+'%' }">
                  <span>{{ item.object_id }}</span>
                </div>
              </div>
              <div v-if="parkingSlots.length" class="semantic-item">
                <span>车位占用</span>
                <span>{{ parkingSlots.filter((slot) => slot.occupied).length }} / {{ parkingSlots.length }}</span>
                <small>{{ parkingSlots.map((slot) => `${slot.slot_id}:${slot.occupied ? "占用" : "空闲"}`).join("、") }}</small>
              </div>
              <div v-for="item in vehicles" :key="item.object_id" class="semantic-item">
                <span>{{ item.object_id }} · {{ item.display_name }}</span>
                <span>置信度 {{ (item.confidence * 100).toFixed(2) }}%</span>
                <small>边界框 {{ item.bbox.map(n => n.toFixed(3)).join(' / ') }}</small>
              </div>
            </div>
            <div v-if="plates.length" class="semantic-result">
              <strong>车牌识别</strong>
              <div v-for="plate in plates" :key="plate.text" class="semantic-item">
                <span>{{ plate.text || "未识别" }}</span>
                <span>置信度 {{ (plate.confidence * 100).toFixed(2) }}%</span>
              </div>
            </div>
            <div v-if="semanticItems.length" class="semantic-result">
              <strong>图片分类</strong>
              <div v-for="item in semanticItems" :key="item.class_id" class="semantic-item">
                <span>{{ item.display_name }}</span>
                <span>置信度 {{ (item.confidence * 100).toFixed(2) }}%</span>
              </div>
            </div>
            <div v-if="outputs" class="tensors">
              <div v-for="output in outputs" :key="output.name">
                {{ output.name }} · {{ output.dtype }} [{{ output.shape.join(" × ") }}] ·
                {{ output.data.length }} 项
              </div>
              <el-upload
                accept=".json"
                :auto-upload="false"
                :show-file-list="false"
                :on-change="compare"
                :disabled="busy || comparing"
              >
                <el-button :loading="comparing" :disabled="busy">本地比对基准 JSON</el-button>
              </el-upload>
              <el-alert
                v-if="comparison"
                :type="comparison.ok ? 'success' : 'warning'"
                :title="comparison.message"
                :closable="false"
              />
            </div>
            <el-alert
              v-else
              title="任务已完成，未返回可比对的张量。"
              type="warning"
              :closable="false"
            />
            <el-collapse v-if="detail.result"
              ><el-collapse-item title="查看完整推理输出">
                <pre>{{ JSON.stringify(detail.result, null, 2) }}</pre>
              </el-collapse-item></el-collapse
            >
            <div class="note">请用任务 ID 在 GMVC 核对反馈入库。推理成功不代表样本已回流。</div>
          </template>
        </template>
      </div>
    </div>
  </GlassPanel>
</template>

<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, shallowRef } from "vue";
import type { UploadFile } from "element-plus";
import {
  ApiError,
  errorMessage,
  getAiTask,
  listNodes,
  startImageTask,
  type AiTaskDetail,
} from "@/api/client";
import GlassPanel from "@/components/GlassPanel.vue";
import StatusPill from "@/components/StatusPill.vue";

const props = defineProps<{ canOperate: boolean }>();
const emit = defineEmits<{ refresh: [] }>();
const panel = ref<InstanceType<typeof GlassPanel>>();
const image = shallowRef<File>();
const detail = shallowRef<AiTaskDetail>();
const readyNodes = ref<string[]>([]);
const checking = ref(false);
const availability = ref("正在读取节点能力");
const busy = ref(false);
const progress = ref("");
const failure = ref("");
const comparing = ref(false);
const comparison = ref<{ ok: boolean; message: string }>();
const capability = ref("tensor.test");
const preview = ref("");
function clearPreview() {
  preview.value = "";
}
function changeCapability() {
  detail.value = undefined;
  comparison.value = undefined;
  failure.value = "";
  clearPreview();
  void checkNodes();
}
let submittedTask = "";
let active: AbortController | undefined;

async function checkNodes() {
  checking.value = true;
  try {
    const nodes = (await listNodes()).filter(
      (node) => node.service === "avai" && node.capabilities.includes(capability.value),
    );
    readyNodes.value = nodes
      .filter(
        (node) =>
          node.connection === "CONNECTED" &&
          node.health === "READY" &&
          node.scheduling === "ENABLED",
      )
      .map((node) => node.node_id);
    availability.value = readyNodes.value.length
      ? ""
      : nodes.length
        ? "支持该能力的 AVAI 节点当前不可调度"
        : "尚无 AVAI 节点声明 " + capability.value + " 能力";
  } catch (error) {
    availability.value = errorMessage(error, "读取节点能力失败");
  } finally {
    checking.value = false;
  }
}

function selectImage(file: UploadFile) {
  if (busy.value) return;
  detail.value = undefined;
  comparison.value = undefined;
  clearPreview();
  image.value = file.raw;
  failure.value = "";
  if (!file.raw?.size || !["image/jpeg", "image/png", "image/webp"].includes(file.raw.type)) {
    image.value = undefined;
    failure.value = "请选择非空的 PNG、JPEG 或 WebP 图片";
  }
}

async function run(existingTask?: string) {
  if (
    busy.value ||
    (!existingTask && (!image.value || !props.canOperate || availability.value || checking.value))
  )
    return;
  const controller = new AbortController();
  active = controller;
  const timeout = window.setTimeout(() => controller.abort(), 60000);
  busy.value = true;
  failure.value = "";
  comparison.value = undefined;
  detail.value = undefined;
  progress.value = "申请授权并直传图片";
  if (existingTask && existingTask !== submittedTask) clearPreview();
  let taskId = existingTask;
  try {
    if (!taskId && image.value) {
      const requestId = "ui-ai-" + crypto.randomUUID();
      clearPreview();
      if (capability.value === "vehicle.detect") {
        const reader = new FileReader();
        const selected = image.value;
        reader.onload = () => {
          if (image.value === selected && capability.value === "vehicle.detect" && typeof reader.result === "string")
            preview.value = reader.result;
        };
        reader.readAsDataURL(selected);
      }
      const task = await startImageTask(image.value, capability.value, requestId, controller.signal);
      taskId = task.task_id;
      submittedTask = taskId;
    }
    if (!taskId) throw new Error();
    progress.value = "读取推理结果";
    for (let attempt = 0; attempt < 30; attempt++) {
      if (controller.signal.aborted) throw new Error();
      const current = await getAiTask(taskId, controller.signal);
      detail.value = current;
      if (current.state !== "pending" && current.state !== "running") return;
      await new Promise((resolve) => window.setTimeout(resolve, 1000));
    }
    failure.value = "任务尚未完成，请稍后刷新结果，无需再次提交。";
  } catch (error) {
    if (active !== controller) return;
    const fallback = taskId ? "读取推理结果失败" : "提交图片推理失败";
    const message = controller.signal.aborted
      ? "请求超时"
      : error instanceof ApiError && error.userMessage !== error.diagnosticMessage
        ? errorMessage(error, fallback)
        : fallback;
    failure.value = taskId
      ? `${message}。请在任务队列核对 ${taskId}`
      : `${message}。重试前请先核对任务队列。`;
  } finally {
    window.clearTimeout(timeout);
    if (active === controller) {
      active = undefined;
      busy.value = false;
      if (!existingTask) emit("refresh");
    }
  }
}

interface Tensor {
  name: string;
  dtype: string;
  shape: number[];
  data: number[];
}

function tensors(result: unknown): Tensor[] | undefined {
  const values = (result as { outputs?: Tensor[] } | null)?.outputs;
  if (!Array.isArray(values) || !values.length) return;
  if (
    values.every(
      (output) =>
        typeof output?.name === "string" &&
        typeof output.dtype === "string" &&
        Array.isArray(output.shape) &&
        output.shape.every((size) => Number.isSafeInteger(size) && size > 0) &&
        Array.isArray(output.data) &&
        output.data.length === output.shape.reduce((total, size) => total * size, 1) &&
        output.data.every(Number.isFinite),
    )
  )
    return values;
}

const outputs = computed(() =>
  detail.value?.result_schema === "gmv.tensor.outputs" && detail.value.result_schema_version === 1
    ? tensors(detail.value.result)
    : undefined,
);

interface VehicleItem { object_id: number; display_name: string; confidence: number; bbox: number[] }
const vehicles = computed(() => {
  const v = detail.value?.semantic_result as { schema: string; version: number; task_kind: string; vehicle_count: number; items: VehicleItem[] } | undefined;
  if (v?.schema !== "vehicle_detection_v1" || v.version !== 1 || v.task_kind !== "vehicle_detection" ||
      !Array.isArray(v.items) || v.items.length !== v.vehicle_count || v.items.length > 1024) return;
  if (v.items.every((item, index) => item?.object_id === index + 1 && typeof item.display_name === "string" &&
    Number.isFinite(item.confidence) && item.confidence >= 0 && item.confidence <= 1 &&
    Array.isArray(item.bbox) && item.bbox.length === 4 &&
    item.bbox.every(n => Number.isFinite(n) && n >= 0 && n <= 1) &&
    item.bbox[2] > item.bbox[0] && item.bbox[3] > item.bbox[1])) return v.items;
});

interface ParkingSlot { slot_id: string; occupied: boolean; object_ids: number[] }
const parkingSlots = computed<ParkingSlot[]>(() => {
  const value = detail.value?.semantic_result as { schema?: string; parking_slots?: ParkingSlot[] } | undefined;
  if (value?.schema !== "vehicle_detection_v1" || !Array.isArray(value.parking_slots)) return [];
  return value.parking_slots.every((slot) => typeof slot?.slot_id === "string" && typeof slot.occupied === "boolean" && Array.isArray(slot.object_ids))
    ? value.parking_slots
    : [];
});

interface PlateResult { text: string; confidence: number }
const plates = computed<PlateResult[]>(() => {
  const value = detail.value?.semantic_result as { schema?: string; plates?: PlateResult[] } | undefined;
  if (value?.schema !== "license_plate_ocr_v1" || !Array.isArray(value.plates)) return [];
  return value.plates.every((plate) => typeof plate?.text === "string" && Number.isFinite(plate.confidence) && plate.confidence >= 0 && plate.confidence <= 1)
    ? value.plates
    : [];
});

interface VisionItem {
  label: string;
  display_name: string;
  class_id: number;
  confidence: number;
}

const semanticItems = computed<VisionItem[]>(() => {
  const value = detail.value?.semantic_result as {
    schema: string;
    version: number;
    task_kind: string;
    items: VisionItem[];
  } | null;
  if (
    value?.schema !== "vision_result_v1" ||
    value.version !== 1 ||
    value.task_kind !== "classification" ||
    !Array.isArray(value.items) ||
    value.items.length > 5
  )
    return [];
  return value.items.every(
    (item) =>
      typeof item?.label === "string" &&
      item.label.trim() &&
      typeof item.display_name === "string" &&
      item.display_name.trim() &&
      Number.isSafeInteger(item.class_id) &&
      item.class_id >= 0 &&
      Number.isFinite(item.confidence) &&
      item.confidence >= 0 &&
      item.confidence <= 1,
  )
    ? value.items
    : [];
});

async function compare(file: UploadFile) {
  const actual = outputs.value;
  if (!file.raw || !actual || comparing.value) return;
  comparing.value = true;
  try {
    if (file.raw.size > 8 * 1024 * 1024) throw new Error();
    const expected = tensors(JSON.parse(await file.raw.text()));
    if (outputs.value !== actual) return;
    if (
      !expected ||
      expected.length !== actual.length ||
      actual.some((tensor, index) => {
        const refTensor = expected[index];
        return (
          tensor.name !== refTensor.name ||
          tensor.dtype !== refTensor.dtype ||
          tensor.shape.join() !== refTensor.shape.join()
        );
      })
    )
      throw new Error();
    let matched = 0;
    let total = 0;
    let maxError = 0;
    actual.forEach((tensor, index) =>
      tensor.data.forEach((value, offset) => {
        const reference = expected[index].data[offset];
        const delta = Math.abs(value - reference);
        if (delta <= 0.0001 + 0.0001 * Math.abs(reference)) matched++;
        maxError = Math.max(maxError, delta);
        total++;
      }),
    );
    comparison.value = {
      ok: matched === total,
      message: `符合基准 ${matched}/${total} 项 · 最大绝对误差 ${maxError.toExponential(3)}`,
    };
  } catch {
    if (outputs.value === actual)
      comparison.value = {
        ok: false,
        message: "请检查基准 JSON（≤ 8 MiB）及张量名称、类型和维度。",
      };
  } finally {
    comparing.value = false;
  }
}

function inspect(taskId: string) {
  if (busy.value) return;
  image.value = undefined;
  panel.value?.$el.scrollIntoView({ block: "start" });
  void run(taskId);
}

defineExpose({ inspect, busy });
onMounted(checkNodes);
onBeforeUnmount(() => {
  clearPreview();
  active?.abort();
  active = undefined;
});
</script>

<style scoped>
.vehicle-preview { position: relative; }
.vehicle-preview img { display: block; width: 100%; }
.vehicle-box { position: absolute; border: 2px solid var(--cyan); box-sizing: border-box; }
.vehicle-box span { background: var(--component-bg-soft); color: var(--cyan); padding: 2px 6px; }
.semantic-result {
  display: grid;
  gap: 8px;
  padding: 12px;
  border: 1px solid var(--line);
  border-radius: var(--radius);
  background: var(--component-bg-soft);
}
.semantic-item {
  display: flex;
  justify-content: space-between;
  gap: 4px 16px;
  flex-wrap: wrap;
  font-variant-numeric: tabular-nums;
}
.semantic-item:first-of-type {
  color: var(--cyan);
  font-weight: 600;
}
.verification-grid {
  display: grid;
  grid-template-columns: minmax(260px, 2fr) minmax(0, 3fr);
  gap: 24px;
}
.controls,
.result,
.tensors {
  display: grid;
  gap: 12px;
  align-content: start;
  min-width: 0;
  overflow-wrap: anywhere;
}
.nodes,
.image-choice,
.summary strong {
  font-weight: 600;
}
.note,
small,
dt,
.placeholder {
  color: var(--muted);
  font-size: 13px;
  line-height: 1.6;
}
.placeholder {
  padding: 26px 16px;
  text-align: center;
  border: 1px dashed var(--line);
  border-radius: var(--radius);
}
.summary {
  display: flex;
  gap: 12px;
  flex-wrap: wrap;
  align-items: center;
}
dl {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr);
  gap: 8px 16px;
  margin: 0;
}
dd {
  margin: 0;
  user-select: text;
}
pre {
  max-height: 260px;
  overflow: auto;
  margin: 0;
  white-space: pre-wrap;
}
@media (max-width: 900px) {
  .verification-grid {
    grid-template-columns: minmax(0, 1fr);
  }
}
</style>
