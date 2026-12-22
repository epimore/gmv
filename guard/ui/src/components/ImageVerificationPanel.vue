<template>
  <GlassPanel ref="panel" title="模型交付验证" subtitle="由 Guard 调度，图片直传 AVAI">
    <template #action>
      <el-button :disabled="busy || planning" :loading="checking" @click="checkNodes"
        >刷新能力</el-button
      >
    </template>
    <div class="verification-grid">
      <div class="controls">
        <el-select
          v-model="capability"
          aria-label="验证能力"
          :disabled="busy || checking || planning"
          @change="changeCapability"
        >
          <el-option label="交付测试 · tensor.test（无车辆检测）" value="tensor.test" />
          <el-option label="车辆检测 · vehicle.detect" value="vehicle.detect" />
          <el-option label="车牌识别 · license_plate.ocr" value="license_plate.ocr" />
        </el-select>
        <el-select
          v-if="targets.length"
          v-model="target"
          aria-label="目标 AVAI 节点"
          :disabled="busy || planning || checking"
          @change="changeTarget"
        >
          <el-option v-for="id in targets" :key="id" :label="id" :value="id" />
        </el-select>
        <template v-if="capability === 'vehicle.detect'">
          <div class="choices">
            <el-checkbox :model-value="true" disabled>车辆检测</el-checkbox>
            <el-checkbox v-model="countVehicles" :disabled="busy || planning" @change="resetPlan"
              >车辆计数</el-checkbox
            >
            <el-checkbox
              v-model="parking"
              :disabled="busy || planning || available"
              @change="resetPlan"
              >车位占用</el-checkbox
            >
            <el-checkbox v-model="available" :disabled="busy || planning" @change="changeAvailable"
              >空余车位</el-checkbox
            >
          </div>
          <div v-if="target && canOperate" class="plan">
            <el-button :disabled="busy || checking" :loading="planning" @click="planVehicle(false)"
              >预览云端方案</el-button
            >
            <div v-if="offer">
              <b>{{ offer.model_id }} · {{ offer.version }} / {{ offer.revision }}</b>
              <div>{{ offer.runtime }} · {{ offer.architecture }} · {{ offer.accelerator }}</div>
              <div>内存 {{ offer.memory_mb }} MB · 显存 {{ offer.vram_mb }} MB</div>
              <div>
                模型包 {{ (offer.content_size / 1048576).toFixed(2) }} MiB（缓存命中后免下载） ·
                {{ offer.component_id }}
              </div>
              <div>{{ limits(offer) }}</div>
              <div>只需一个检测模型{{ parkingEnabled ? "，需在本机标定车位" : "" }}</div>
              <div v-if="installed">同一版本已在本机就绪，无需下载</div>
              <el-button
                v-else-if="!assignment"
                type="primary"
                :loading="planning"
                :disabled="!isAdmin || busy || checking"
                @click="planVehicle(true)"
              >
                {{ isAdmin ? "确认下载并启用" : "需管理员确认部署" }}
              </el-button>
            </div>
            <el-button
              v-if="offer && !assignment && !installed"
              :disabled="planning"
              @click="resetPlan"
              >放弃预览</el-button
            >
            <span v-if="planMessage && !installed" role="status">{{ planMessage }}</span>
          </div>
        </template>
        <div v-if="capability === 'tensor.test'" class="note">
          此能力只验证模型交付。分析停车场照片请切换到车辆检测。
        </div>
        <div v-if="contract" class="note">
          {{ contract.model_id }} · {{ contract.version }} / {{ contract.revision }} ·
          {{ limits(contract) }}
        </div>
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
        <div v-if="inputError" class="note" role="alert">{{ inputError }}</div>
        <div v-if="parkingEnabled" class="note">
          请在预览图上按顺序点选每个车位的顶点，再点击“完成车位”。车位内部不能重叠，共边上的车辆归入先绘制的车位。标定仅随本次图片提交。
        </div>
        <div class="note">
          测试图片可能以原图回流 GMVC，仅使用非敏感素材。选择文件不会自动上传。
        </div>
        <el-button
          type="primary"
          :loading="busy"
          :disabled="
            !image ||
            !size ||
            !canOperate ||
            !!availability ||
            checking ||
            busy ||
            planning ||
            !!inputError ||
            !!calibrationError ||
            (!!assignment && !installed)
          "
          @click="run()"
        >
          {{ busy ? progress : "上传并推理" }}
        </el-button>
      </div>
      <div class="result">
        <el-alert v-if="failure" :title="failure" type="error" :closable="false" show-icon />
        <div v-if="parkingEnabled && preview && !detail" class="plan">
          <div class="vehicle-preview">
            <img :src="preview" alt="待标定停车场照片" />
            <svg
              class="overlay editor"
              viewBox="0 0 1000 1000"
              preserveAspectRatio="none"
              aria-label="绘制车位区域"
              @click="markPoint"
            >
              <polygon v-for="slot in slots" :key="slot.slot_id" :points="points(slot.polygon)" />
              <polyline :points="points(draft)" fill="none" />
              <circle v-for="([x, y], i) in draft" :key="i" :cx="1000 * x" :cy="1000 * y" r="6" />
            </svg>
          </div>
          <div class="choices">
            <el-button :disabled="busy || !draft.length" @click="draft.pop()">撤销顶点</el-button>
            <el-button
              :disabled="busy || draft.length < 3 || slots.length >= 1024"
              @click="finishSlot"
              >完成车位</el-button
            >
          </div>
          <div v-for="(slot, index) in slots" :key="index" class="choices">
            <el-input
              v-model="slot.slot_id"
              :disabled="busy"
              maxlength="20"
              aria-label="车位编号"
            />
            <el-button :disabled="busy" @click="slots.splice(index, 1)">移除车位</el-button>
          </div>
          <span v-if="calibrationError" role="alert">{{ calibrationError }}</span>
        </div>
        <div v-else-if="!detail && !failure" class="placeholder">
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
            <template v-if="detail.elapsed_ms != null"
              ><dt>任务耗时</dt>
              <dd>{{ detail.elapsed_ms }} 毫秒</dd></template
            >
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
            :title="`推理失败：${failureReason(detail.error_code, detail.error_message)}`"
          />
          <el-button
            v-if="parkingEnabled && image && preview"
            :disabled="busy"
            @click="detail = undefined"
            >重新标定</el-button
          >
          <template v-if="detail.state === 'succeeded'">
            <div v-if="vehicles" class="semantic-result">
              <strong
                >车辆检测<template v-if="showCount"> · {{ vehicles.length }} 辆</template></strong
              >
              <div v-if="preview" class="vehicle-preview">
                <img :src="preview" alt="车辆检测输入" />
                <svg
                  v-if="submittedSlots.length"
                  class="overlay"
                  viewBox="0 0 1000 1000"
                  preserveAspectRatio="none"
                >
                  <g v-for="slot in submittedSlots" :key="slot.slot_id">
                    <polygon
                      :class="{
                        occupied: parkingSlots.some(
                          (s) => s.slot_id === slot.slot_id && s.occupied,
                        ),
                      }"
                      :points="points(slot.polygon)"
                    />
                    <text :x="slot.polygon[0][0] * 1000" :y="slot.polygon[0][1] * 1000 + 35">
                      {{ slot.slot_id }}
                    </text>
                  </g>
                </svg>
                <div
                  v-for="item in vehicles"
                  :key="item.object_id"
                  class="vehicle-box"
                  :style="{
                    left: item.bbox[0] * 100 + '%',
                    top: item.bbox[1] * 100 + '%',
                    width: (item.bbox[2] - item.bbox[0]) * 100 + '%',
                    height: (item.bbox[3] - item.bbox[1]) * 100 + '%',
                  }"
                >
                  <span>{{ item.object_id }}</span>
                </div>
              </div>
              <div v-if="parkingSlots.length" class="semantic-item">
                <span>车位占用</span>
                <strong v-if="summary && showAvailable"
                  >空余 {{ summary.available }} 位 · 占用率
                  {{ (summary.occupancy_rate * 100).toFixed(1) }}%</strong
                >
                <small v-if="summary"
                  >标定版本 {{ summary.calibration_revision.slice(0, 12) }}</small
                >
                <span
                  >{{ parkingSlots.filter((slot) => slot.occupied).length }} /
                  {{ parkingSlots.length }}</span
                >
                <small>{{
                  parkingSlots
                    .map(
                      (slot) =>
                        `${slot.slot_id}:${slot.occupied ? "占用 #" + slot.object_ids.join(", #") : "空闲"}`,
                    )
                    .join("、")
                }}</small>
              </div>
              <div v-for="item in vehicles" :key="item.object_id" class="semantic-item">
                <span>{{ item.object_id }} · {{ item.display_name }}</span>
                <span>置信度 {{ (item.confidence * 100).toFixed(2) }}%</span>
                <small>边界框 {{ item.bbox.map((n) => n.toFixed(3)).join(" / ") }}</small>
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
              v-else-if="!vehicles && !plates.length && !semanticItems.length"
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
  imageInputs,
  requestVehiclePlan,
  type VehiclePlan,
  type VehicleDecision,
  type ImageContract,
  type SlotRegion,
} from "@/api/client";
import GlassPanel from "@/components/GlassPanel.vue";
import StatusPill from "@/components/StatusPill.vue";

const props = defineProps<{ canOperate: boolean; isAdmin: boolean }>();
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
const capability = ref("vehicle.detect");
const targets = ref<string[]>([]);
const target = ref("");
const contract = ref<ImageContract>();
const countVehicles = ref(true);
const showCount = ref(true);
const showAvailable = ref(true);
const parking = ref(false);
const available = ref(false);
function changeAvailable() {
  if (available.value) parking.value = true;
  resetPlan();
}
const parkingEnabled = computed(() => parking.value && capability.value === "vehicle.detect");
const slots = ref<SlotRegion[]>([]);
const submittedSlots = ref<SlotRegion[]>([]);
const draft = ref<[number, number][]>([]);
const calibrationError = computed(() => {
  if (!parkingEnabled.value) return "";
  if (!slots.value.length || draft.value.length) return "请完成至少一个车位，并结束当前绘制。";
  const ids = new Set<string>();
  for (const { slot_id: id, polygon } of slots.value) {
    if (!id || id.trim() !== id || ids.has(id)) return "车位编号不能为空、重复或包含首尾空格。";
    ids.add(id);
    const area = polygon.reduce((sum, [x, y], i) => {
      const [nextX, nextY] = polygon[(i + 1) % polygon.length];
      return sum + x * nextY - y * nextX;
    }, 0);
    if (Math.abs(area) < 1e-10 || new Set(polygon.map((p) => p.join(","))).size !== polygon.length)
      return "车位 " + id + " 的顶点重复或围成的面积为零，请移除后重新绘制。";
  }
  const payload = JSON.stringify({ schema: "parking_roi_v1", version: 1, slots: slots.value });
  return new TextEncoder().encode(payload).length > 65536
    ? "标定数据超过 64 KiB，请简化车位轮廓。"
    : "";
});
const summary = computed(() => {
  const result = (
    detail.value?.semantic_result as
      | {
          parking_summary?: {
            total: number;
            occupied: number;
            available: number;
            occupancy_rate: number;
            calibration_revision: string;
          };
        }
      | undefined
  )?.parking_summary;
  if (
    result &&
    result.total === parkingSlots.value.length &&
    result.total > 0 &&
    result.occupied === parkingSlots.value.filter((s) => s.occupied).length &&
    result.available === result.total - result.occupied &&
    Number.isFinite(result.occupancy_rate) &&
    result.occupancy_rate >= 0 &&
    result.occupancy_rate <= 1 &&
    typeof result.calibration_revision === "string"
  )
    return result;
});
const size = ref<[number, number]>();
const inputError = computed(() => {
  const c = contract.value,
    file = image.value;
  if (!file || !c) return "";
  if (
    !c.media_types.includes(file.type) ||
    file.size > c.max_bytes ||
    (size.value && (size.value[0] > c.max_width || size.value[1] > c.max_height))
  )
    return (
      "图片超出模型限制，请更换图片或能力" +
      (size.value ? "（当前 " + size.value.join("×") + "）" : "")
    );
  return "";
});
function limits(c: ImageContract) {
  return (
    c.media_types.map((t) => t.replace("image/", "").toUpperCase()).join(" / ") +
    " · 最大 " +
    c.max_width +
    "×" +
    c.max_height +
    " · " +
    c.max_bytes.toLocaleString() +
    " 字节"
  );
}
function points(pairs: [number, number][]) {
  return pairs.map(([x, y]) => [x * 1000, y * 1000].join(",")).join(" ");
}
function markPoint(event: MouseEvent) {
  if (busy.value || draft.value.length >= 64) return;
  const rect = (event.currentTarget as SVGElement).getBoundingClientRect();
  draft.value.push([
    +((event.clientX - rect.left) / rect.width).toFixed(6),
    +((event.clientY - rect.top) / rect.height).toFixed(6),
  ]);
}
function finishSlot() {
  let number = slots.value.length + 1;
  while (slots.value.some((s) => s.slot_id === "P" + number)) number++;
  slots.value.push({ slot_id: "P" + number, polygon: draft.value });
  draft.value = [];
}
const planning = ref(false);
const planMessage = ref("");
const offer = ref<VehicleDecision["offer"]>();
const installed = computed(
  () =>
    !!offer.value &&
    contract.value?.model_id === offer.value.model_id &&
    contract.value.version === offer.value.version &&
    contract.value.revision === offer.value.revision,
);
const assignment = ref("");
let activationTimer: number | undefined;
let proposal: VehiclePlan | undefined;
function waitForActivation() {
  let remaining = 40;
  activationTimer = window.setInterval(async () => {
    if (checking.value || busy.value || planning.value) return;
    await checkNodes();
    if (!assignment.value || installed.value || --remaining === 0) {
      window.clearInterval(activationTimer);
      if (assignment.value && !installed.value)
        planMessage.value = "未观察到目标版本，请查看下方交付状态并刷新能力。";
      emit("refresh");
    }
  }, 3000);
}
let planController: AbortController | undefined;
function resetPlan() {
  window.clearInterval(activationTimer);
  planController?.abort();
  proposal = undefined;
  offer.value = undefined;
  assignment.value = "";
  planMessage.value = "";
}
async function planVehicle(confirm: boolean) {
  if (planning.value || !target.value) return;
  if (!confirm) {
    resetPlan();
    proposal = {
      node_id: target.value,
      request_id: crypto.randomUUID(),
      expires_at_epoch_ms: Date.now() + 240000,
      outputs: [
        "vehicle.detect",
        ...(countVehicles.value ? ["vehicle.count"] : []),
        ...(parking.value ? ["parking.occupancy"] : []),
        ...(available.value ? ["parking.available"] : []),
      ],
    };
  }
  if (
    !proposal ||
    proposal.expires_at_epoch_ms <= Date.now() ||
    (confirm && !offer.value?.digest)
  ) {
    resetPlan();
    planMessage.value = "预览已过期，请重新申请";
    return;
  }
  const request = { ...proposal, confirm_digest: confirm ? offer.value?.digest : "" };
  const controller = new AbortController();
  planController = controller;
  planning.value = true;
  planMessage.value = confirm ? "正在确认部署" : "正在向 GMVC 查询可用模型";
  const timer = window.setTimeout(() => controller.abort(), 20000);
  try {
    while (!controller.signal.aborted) {
      const reply = await requestVehiclePlan(request, controller.signal);
      if (controller.signal.aborted) return;
      if (reply.error_code) {
        const reasons: Record<string, string> = {
          no_authorized_deployment:
            "云端未为该主机授权车辆检测模型。请在 GMVC 的“模型部署”中打开对应主机的 AVAI 目标详情，在“Guard 授权”勾选“允许 Guard 按需申请”，保存授权后重新预览。",
          ambiguous_deployment: "存在多个发布目标，请由中心管理员指定唯一版本",
          preview_changed: "发布版本已改变，请刷新方案",
          model_mutation_disabled: "中心未开放模型交付",
          model_target_inventory_stale: "节点清单已过期，请稍后重新预览。若仍过期，请检查 Agent 是否持续上报清单。",
          model_target_inventory_missing: "节点尚未上报清单，请检查 Agent 连接后重新预览",
          model_target_inventory_incoherent: "主机和组件的清单不一致，请等待 Agent 重新上报",
          model_target_host_missing: "目标主机不存在，请在 GMVC 核对主机",
          model_target_component_missing: "清单中缺少目标组件，请核对 Agent 的 AVAI 组件配置",
          model_target_not_avai: "目标组件不是可用的 AVAI，请核对部署目标",
          model_target_architecture_mismatch: "主机架构与模型运行规格不匹配，请重新选择部署目标",
          model_target_drift: "目标或发布状态已变化，请重新预览",
          model_delivery_contract_unsupported: "节点不支持当前模型交付或导入协议，请核对 Agent 和 AVAI 版本",
          model_rollout_owned: "该部署已由部署编排管理，请在 GMVC 核对编排和授权",
          model_release_not_published: "授权的模型已不处于发布状态，请在 GMVC 核对发布与授权",
          preview_expired: "预览已过期，请重新预览",
          invalid_model_package: "云端模型包校验失败，请在 GMVC 核对模型包",
          package_verification_unavailable: "云端暂时无法验证模型包，请检查 GMVC 验签配置",
          model_object_unavailable: "云端模型文件不可用，请检查 GMVC 制品存储",
          model_delivery_failed: "交付失败，请核对节点状态",
          model_assignment_replay_conflict: "该目标已有交付记录，请先核对节点状态",
          vehicle_package_incompatible: "车辆模型包或许可不符合要求，请在 GMVC 核对模型版本、输入输出和许可",
        };
        offer.value = undefined;
        planMessage.value = reasons[reply.error_code] || "方案被拒绝，请检查许可、目标和模型状态";
        return;
      }
      if (reply.offer) {
        offer.value = reply.offer;
        assignment.value = reply.assignment_id;
        if (assignment.value) waitForActivation();
        planMessage.value = assignment.value
          ? "已受理，正在等待 AVAI 上报就绪版本。"
          : "预览有效期 4 分钟，确认后才会下发";
        emit("refresh");
        return;
      }
      await new Promise((resolve) => setTimeout(resolve, 1000));
    }
    throw new Error();
  } catch {
    planMessage.value = confirm
      ? "尚未确认交付结果，请先刷新节点，再用同一方案查询"
      : "未取得云端方案，请核对 Agent 和中心连接";
  } finally {
    window.clearTimeout(timer);
    planning.value = false;
  }
}
function changeTarget() {
  resetPlan();
  detail.value = undefined;
  void checkNodes();
}
const preview = ref("");
function failureReason(code: string, message?: string) {
  if (code === "model_input_contract_mismatch" && message) return message;
  const messages: Record<string, string> = {
    model_input_contract_mismatch:
      "图片超过当前模型的尺寸、大小或格式限制，请选择匹配的模型或更换图片",
    model_execution_failed: "模型执行失败，请核对输入限制与模型状态",
    invalid_parking_roi: "车位标定无效，请检查多边形与车位编号",
    task_expired: "任务超时，请检查节点负载后重试",
    model_not_ready: "模型尚未就绪，请刷新节点能力",
  };
  return messages[code] || "请检查模型与输入图片，或联系管理员";
}
function clearPreview() {
  if (preview.value) URL.revokeObjectURL(preview.value);
  preview.value = "";
  slots.value = [];
  draft.value = [];
  submittedSlots.value = [];
  size.value = undefined;
}
function changeCapability() {
  resetPlan();
  image.value = undefined;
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
    contract.value = undefined;
    const all = (await listNodes()).filter((n) => n.service === "avai");
    targets.value = all.map((n) => n.node_id);
    if (
      !target.value &&
      !all.some((n) => n.capabilities.includes(capability.value)) &&
      all.some((n) => n.capabilities.includes("tensor.test"))
    )
      capability.value = "tensor.test";
    if (!targets.value.includes(target.value)) {
      if (target.value) resetPlan();
      target.value =
        all.find((n) => n.capabilities.includes(capability.value))?.node_id ??
        targets.value[0] ??
        "";
    }
    const nodes = all.filter(
      (n) => n.node_id === target.value && n.capabilities.includes(capability.value),
    );
    readyNodes.value = nodes
      .filter(
        (node) =>
          node.connection === "CONNECTED" &&
          node.health === "READY" &&
          node.scheduling === "ENABLED",
      )
      .map((node) => node.node_id);
    if (readyNodes.value.length) {
      try {
        const inputs = await imageInputs(target.value);
        contract.value = inputs.find((c) => c.capability === capability.value);
      } catch {
        contract.value = undefined;
      }
    }
    availability.value = readyNodes.value.length
      ? contract.value
        ? ""
        : "未取得该节点的活动模型输入要求，请刷新能力"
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
    return;
  }
  const url = URL.createObjectURL(file.raw);
  preview.value = url;
  const probe = new Image();
  probe.onload = () => {
    if (preview.value === url) size.value = [probe.naturalWidth, probe.naturalHeight];
  };
  probe.onerror = () => {
    if (preview.value === url) {
      clearPreview();
      image.value = undefined;
      failure.value = "无法读取图片尺寸，请检查文件是否有效";
    }
  };
  probe.src = url;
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
  if (existingTask && existingTask !== submittedTask) {
    clearPreview();
    showCount.value = true;
    showAvailable.value = true;
  }
  let taskId = existingTask;
  try {
    if (!taskId && image.value) {
      const requestId = "ui-ai-" + crypto.randomUUID();
      showCount.value = countVehicles.value;
      showAvailable.value = available.value;
      submittedSlots.value = parkingEnabled.value ? slots.value.map((s) => ({ ...s })) : [];
      const task = await startImageTask(
        image.value,
        capability.value,
        requestId,
        controller.signal,
        target.value,
        parkingEnabled.value ? submittedSlots.value : undefined,
      );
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
      emit("refresh");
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

interface VehicleItem {
  object_id: number;
  display_name: string;
  confidence: number;
  bbox: number[];
}
const vehicles = computed(() => {
  const v = detail.value?.semantic_result as
    | {
        schema: string;
        version: number;
        task_kind: string;
        vehicle_count: number;
        items: VehicleItem[];
      }
    | undefined;
  if (
    v?.schema !== "vehicle_detection_v1" ||
    v.version !== 1 ||
    v.task_kind !== "vehicle_detection" ||
    !Array.isArray(v.items) ||
    v.items.length !== v.vehicle_count ||
    v.items.length > 1024
  )
    return;
  if (
    v.items.every(
      (item, index) =>
        item?.object_id === index + 1 &&
        typeof item.display_name === "string" &&
        Number.isFinite(item.confidence) &&
        item.confidence >= 0 &&
        item.confidence <= 1 &&
        Array.isArray(item.bbox) &&
        item.bbox.length === 4 &&
        item.bbox.every((n) => Number.isFinite(n) && n >= 0 && n <= 1) &&
        item.bbox[2] > item.bbox[0] &&
        item.bbox[3] > item.bbox[1],
    )
  )
    return v.items;
});

interface ParkingSlot {
  slot_id: string;
  occupied: boolean;
  object_ids: number[];
}
const parkingSlots = computed<ParkingSlot[]>(() => {
  const value = detail.value?.semantic_result as
    { schema?: string; parking_slots?: ParkingSlot[] } | undefined;
  if (value?.schema !== "vehicle_detection_v1" || !Array.isArray(value.parking_slots)) return [];
  return value.parking_slots.every(
    (slot) =>
      typeof slot?.slot_id === "string" &&
      typeof slot.occupied === "boolean" &&
      Array.isArray(slot.object_ids),
  )
    ? value.parking_slots
    : [];
});

interface PlateResult {
  text: string;
  confidence: number;
}
const plates = computed<PlateResult[]>(() => {
  const value = detail.value?.semantic_result as
    { schema?: string; plates?: PlateResult[] } | undefined;
  if (value?.schema !== "license_plate_ocr_v1" || !Array.isArray(value.plates)) return [];
  return value.plates.every(
    (plate) =>
      typeof plate?.text === "string" &&
      Number.isFinite(plate.confidence) &&
      plate.confidence >= 0 &&
      plate.confidence <= 1,
  )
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
  if (taskId !== submittedTask) image.value = undefined;
  panel.value?.$el.scrollIntoView({ block: "start" });
  void run(taskId);
}

defineExpose({ inspect, busy });
onMounted(checkNodes);
onBeforeUnmount(() => {
  clearPreview();
  resetPlan();
  active?.abort();
  active = undefined;
});
</script>

<style scoped>
.choices {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}
.choices .el-input {
  flex: 1;
  min-width: 120px;
}
.plan {
  display: grid;
  gap: 10px;
  padding: 12px;
  border: 1px solid var(--line);
  border-radius: var(--radius);
  line-height: 1.6;
}
.overlay {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  pointer-events: none;
}
.editor {
  cursor: crosshair;
  pointer-events: auto;
}
.overlay polygon,
.overlay polyline,
.overlay circle {
  stroke: var(--cyan);
  stroke-width: 2;
  vector-effect: non-scaling-stroke;
}
.overlay polygon {
  fill: var(--cyan);
  fill-opacity: 0.18;
}
.overlay polygon.occupied {
  fill: var(--yellow);
  stroke: var(--yellow);
}
.overlay text,
.overlay circle {
  fill: var(--cyan);
  font-size: 32px;
}
.vehicle-preview {
  position: relative;
}
.vehicle-preview img {
  display: block;
  width: 100%;
}
.vehicle-box {
  position: absolute;
  border: 2px solid var(--cyan);
  box-sizing: border-box;
}
.vehicle-box span {
  background: var(--component-bg-soft);
  color: var(--cyan);
  padding: 2px 6px;
}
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
