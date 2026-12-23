use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use base::{
    serde::Serialize,
    tokio::sync::{Mutex as AsyncMutex, Notify, oneshot},
    tokio_util::sync::CancellationToken,
};
use image::imageops::FilterType;
use ort::{
    session::{RunOptions, Session},
    value::{Tensor, TensorElementType, ValueType},
};

use super::{
    ExecutionContract, ExecutionLimits, InferenceResult, InstalledModel, ModelError, ModelIdentity,
    ModelInstance, ModelResult, RuntimeCallContext, RuntimeDescriptor, RuntimeInput,
    RuntimeProvider, SelfTestCase, TensorContract,
    package::{
        actual_model, checked_element_count, load_installed_execution_contract,
        validate_execution_contract,
    },
    runtime::{RuntimeFuture, RuntimeVideoFrame, compare_json_numeric},
};

pub const ONNX_CPU_RUNTIME: &str = "onnx-cpu";
pub const ONNX_RUNTIME_VERSION: &str = "1.28.0";
const ONNX_CONTRACT_VERSION: u32 = 1;
const ONNX_RUNTIME_GIT_COMMIT: &str = "da9b5e364c";
const MAX_NATIVE_WORKERS: usize = 64;

#[derive(Debug, Clone, Copy)]
pub struct OnnxCpuConfig {
    pub worker_count: usize,
    pub queue_capacity: usize,
    pub intra_threads: usize,
    pub inter_threads: usize,
    pub max_result_bytes: usize,
    pub shutdown_timeout: Duration,
    pub execution_limits: ExecutionLimits,
}

impl Default for OnnxCpuConfig {
    fn default() -> Self {
        Self {
            worker_count: 1,
            queue_capacity: 8,
            intra_threads: 1,
            inter_threads: 1,
            max_result_bytes: 1024 * 1024,
            shutdown_timeout: Duration::from_secs(5),
            execution_limits: ExecutionLimits::default(),
        }
    }
}

#[derive(Clone)]
pub struct OnnxCpuProvider {
    executor: NativeExecutor,
    config: OnnxCpuConfig,
    instances_created: Arc<AtomicUsize>,
    instances_dropped: Arc<AtomicUsize>,
}

impl OnnxCpuProvider {
    pub fn initialize_from_release(config: OnnxCpuConfig) -> ModelResult<Self> {
        let executable = std::env::current_exe()
            .map_err(|error| ModelError::io("resolve AVAI executable", error))?;
        let bin = executable.parent().ok_or_else(|| {
            ModelError::new(
                "model_runtime_unavailable",
                "AVAI executable has no release bin directory",
            )
        })?;
        let release = bin.parent().ok_or_else(|| {
            ModelError::new(
                "model_runtime_unavailable",
                "AVAI executable is not inside a trusted release layout",
            )
        })?;
        Self::initialize(
            release.join(format!(
                "lib/onnxruntime/{ONNX_RUNTIME_VERSION}/libonnxruntime.so.{ONNX_RUNTIME_VERSION}"
            )),
            config,
        )
    }

    #[cfg(any(test, feature = "native-onnx-tests"))]
    pub fn initialize_for_test(
        trusted_library: impl AsRef<Path>,
        config: OnnxCpuConfig,
    ) -> ModelResult<Self> {
        Self::initialize(trusted_library.as_ref().to_path_buf(), config)
    }

    fn initialize(trusted_library: PathBuf, config: OnnxCpuConfig) -> ModelResult<Self> {
        validate_config(config)?;
        let metadata = std::fs::symlink_metadata(&trusted_library).map_err(|_| {
            ModelError::new(
                "model_runtime_unavailable",
                "trusted ONNX Runtime library is unavailable",
            )
        })?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(ModelError::new(
                "model_runtime_unavailable",
                "trusted ONNX Runtime library must be a regular non-symlink file",
            ));
        }
        ort::init_from(&trusted_library)
            .map_err(|error| runtime_error("load ONNX Runtime library", error))?
            .with_name("avai-onnx-cpu")
            .with_telemetry(false)
            .commit();
        let build_info = ort::info();
        if !build_info.contains(&format!("git-commit-id={ONNX_RUNTIME_GIT_COMMIT}")) {
            return Err(ModelError::new(
                "model_runtime_version_mismatch",
                "loaded ONNX Runtime is not the approved 1.28.0 build",
            ));
        }
        Ok(Self {
            executor: NativeExecutor::new(config.worker_count, config.queue_capacity)?,
            config,
            instances_created: Arc::new(AtomicUsize::new(0)),
            instances_dropped: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub async fn close_and_wait(&self) -> ModelResult<()> {
        self.executor
            .close_and_wait(Instant::now() + self.config.shutdown_timeout)
            .await
    }
}

#[cfg(any(test, feature = "native-onnx-tests"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeRuntimeSnapshot {
    pub accepting: bool,
    pub admitted_jobs: usize,
    pub completed_jobs: usize,
    pub active_jobs: usize,
    pub workers_remaining: usize,
    pub instances_created: usize,
    pub instances_dropped: usize,
}

fn validate_config(config: OnnxCpuConfig) -> ModelResult<()> {
    if config.worker_count == 0
        || config.worker_count > MAX_NATIVE_WORKERS
        || config.queue_capacity == 0
        || config.intra_threads == 0
        || config.inter_threads == 0
        || config.max_result_bytes == 0
        || config.shutdown_timeout.is_zero()
        || config.execution_limits.max_input_elements == 0
        || config.execution_limits.max_input_bytes == 0
        || config.execution_limits.max_output_tensors == 0
        || config.execution_limits.max_output_elements == 0
        || config.execution_limits.max_output_bytes == 0
    {
        return Err(ModelError::new(
            "invalid_model_runtime_config",
            "ONNX CPU executor and result bounds must be positive and capped",
        ));
    }
    Ok(())
}

fn validate_onnx_cpu_selector(selector: &super::RuntimeVariant) -> ModelResult<()> {
    if selector.runtime_contract_version != ONNX_CONTRACT_VERSION {
        return Err(ModelError::new(
            "model_runtime_contract_unsupported",
            "onnx-cpu supports only runtime contract version 1",
        ));
    }
    if selector.accelerator != "cpu" {
        return Err(ModelError::new(
            "model_accelerator_unavailable",
            "onnx-cpu requires the exact cpu accelerator selector",
        ));
    }
    Ok(())
}

impl RuntimeProvider for OnnxCpuProvider {
    fn descriptor(&self) -> RuntimeDescriptor {
        RuntimeDescriptor {
            runtime: ONNX_CPU_RUNTIME.to_string(),
            version: ONNX_RUNTIME_VERSION.to_string(),
        }
    }

    fn probe_environment(
        &self,
    ) -> Option<gmv_protocol::avai::model_management::v1::EnvironmentRuntime> {
        use gmv_protocol::avai::model_management::v1::{EnvironmentProbeState, EnvironmentRuntime};

        let result = (|| {
            let mut session = Session::builder()?
                .with_intra_threads(1)?
                .with_inter_threads(1)?
                .commit_from_memory(include_bytes!(
                    "../../../tests/fixtures/onnx_cpu/model.onnx"
                ))?;
            let input = Tensor::from_array(([1usize, 3, 1, 1], vec![10f32, 20., 30.]))?;
            let output = session.run(ort::inputs![input])?;
            Ok::<_, ort::Error>(output[0].try_extract_tensor::<f32>()?.1 == [11., 22., 33.])
        })();
        let verified = matches!(result, Ok(true));
        let limits = self
            .config
            .execution_limits
            .tensor_execution_limits(self.config.max_result_bytes);
        Some(EnvironmentRuntime {
            runtime: ONNX_CPU_RUNTIME.into(),
            runtime_contract_version: ONNX_CONTRACT_VERSION,
            accelerator: "cpu".into(),
            version: ONNX_RUNTIME_VERSION.into(),
            state: if verified {
                EnvironmentProbeState::Verified
            } else {
                EnvironmentProbeState::InitializationFailed
            } as i32,
            precisions: if verified {
                vec!["fp32".into()]
            } else {
                Vec::new()
            },
            max_batch: u32::from(verified),
            tensor_limits: verified.then_some(
                gmv_protocol::avai::model_management::v1::EnvironmentTensorLimits {
                    max_input_elements: limits.input_elements,
                    max_input_bytes: limits.input_bytes,
                    max_output_tensors: limits.output_tensors,
                    max_output_elements: limits.output_elements,
                    max_output_bytes: limits.output_bytes,
                    max_result_pre_serialization_bytes: limits.result_pre_serialization_bytes,
                },
            ),
        })
    }

    fn validate_selector(&self, selector: &super::RuntimeVariant) -> ModelResult<()> {
        validate_onnx_cpu_selector(selector)
    }

    fn preload<'a>(
        &'a self,
        model: &'a InstalledModel,
        context: RuntimeCallContext,
    ) -> RuntimeFuture<'a, Arc<dyn ModelInstance>> {
        Box::pin(async move {
            context.ensure_active()?;
            let installed = load_installed_execution_contract(model)?;
            if installed.selected_variant.runtime != ONNX_CPU_RUNTIME
                || installed.selected_variant.runtime_contract_version != ONNX_CONTRACT_VERSION
                || installed.selected_variant.accelerator != "cpu"
            {
                return Err(ModelError::new(
                    "model_runtime_contract_mismatch",
                    "selected variant is not onnx-cpu contract v1 on CPU",
                ));
            }
            let execution = installed.execution.ok_or_else(|| {
                ModelError::new(
                    "model_execution_contract_missing",
                    "onnx-cpu requires an execution contract",
                )
            })?;
            validate_execution_contract(
                &execution,
                &self.config.execution_limits,
                model.resources.memory_mb,
            )?;
            if installed.self_tests.is_empty()
                || installed.self_tests.iter().any(|case| {
                    case.oracle
                        .as_ref()
                        .is_none_or(|oracle| oracle.kind != "json_numeric_v1")
                })
            {
                return Err(ModelError::new(
                    "model_self_test_contract_missing",
                    "onnx-cpu requires at least one json_numeric_v1 self-test",
                ));
            }
            let artifact = model
                .installed_path
                .join(&installed.selected_variant.artifact);
            let session = self
                .executor
                .load_session(
                    context,
                    artifact,
                    self.config.intra_threads,
                    self.config.inter_threads,
                )
                .await?;
            validate_session(&session, &execution)?;
            self.instances_created.fetch_add(1, Ordering::AcqRel);
            Ok(Arc::new(OnnxCpuInstance {
                identity: model.identity.clone(),
                capabilities: model.capabilities.clone(),
                installed_path: model.installed_path.clone(),
                execution,
                self_tests: installed.self_tests,
                session: Arc::new(Mutex::new(session)),
                executor: self.executor.clone(),
                max_result_bytes: self.config.max_result_bytes,
                instances_dropped: self.instances_dropped.clone(),
            }) as Arc<dyn ModelInstance>)
        })
    }
}

struct OnnxCpuInstance {
    identity: ModelIdentity,
    capabilities: Vec<String>,
    installed_path: PathBuf,
    execution: ExecutionContract,
    self_tests: Vec<SelfTestCase>,
    session: Arc<Mutex<Session>>,
    executor: NativeExecutor,
    max_result_bytes: usize,
    instances_dropped: Arc<AtomicUsize>,
}

impl Drop for OnnxCpuInstance {
    fn drop(&mut self) {
        self.instances_dropped.fetch_add(1, Ordering::AcqRel);
    }
}

impl ModelInstance for OnnxCpuInstance {
    fn identity(&self) -> &ModelIdentity {
        &self.identity
    }

    fn runtime(&self) -> &str {
        ONNX_CPU_RUNTIME
    }

    fn capabilities(&self) -> &[String] {
        &self.capabilities
    }

    fn unload<'a>(&'a self, context: RuntimeCallContext) -> RuntimeFuture<'a, ()> {
        Box::pin(async move { context.ensure_active() })
    }

    fn self_test<'a>(
        &'a self,
        cases: &'a [SelfTestCase],
        context: RuntimeCallContext,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(async move {
            let requested = base::serde_json::to_vec(cases)
                .map_err(|error| ModelError::io("encode requested model self-tests", error))?;
            let installed = base::serde_json::to_vec(&self.self_tests)
                .map_err(|error| ModelError::io("encode installed model self-tests", error))?;
            if requested != installed {
                return Err(ModelError::new(
                    "model_package_changed",
                    "durable self-tests do not match the immutable manifest",
                ));
            }
            for case in &self.self_tests {
                let actual = self.run_self_test(case, context.clone()).await?;
                let expected = std::fs::read(self.installed_path.join(&case.expected))
                    .map_err(|error| ModelError::io("read model self-test oracle", error))?;
                compare_json_numeric(
                    &actual,
                    &expected,
                    case.oracle.as_ref().ok_or_else(|| {
                        ModelError::new(
                            "model_self_test_contract_missing",
                            "self-test numeric oracle is missing",
                        )
                    })?,
                )?;
            }
            Ok(())
        })
    }

    fn health<'a>(&'a self, context: RuntimeCallContext) -> RuntimeFuture<'a, ()> {
        Box::pin(async move {
            let case = self.self_tests.first().ok_or_else(|| {
                ModelError::new("model_health_failed", "model has no bounded health case")
            })?;
            let actual = self.run_self_test(case, context).await?;
            let expected = std::fs::read(self.installed_path.join(&case.expected))
                .map_err(|error| ModelError::io("read model health oracle", error))?;
            compare_json_numeric(
                &actual,
                &expected,
                case.oracle.as_ref().ok_or_else(|| {
                    ModelError::new("model_health_failed", "model health oracle is missing")
                })?,
            )
            .map_err(|_| ModelError::new("model_health_failed", "model health inference failed"))
        })
    }

    fn temporal_input(&self) -> Option<&gmv_model_package::TemporalInputContract> {
        self.execution.input.temporal.as_ref()
    }

    fn infer_video<'a>(
        &'a self,
        frames: &'a [RuntimeVideoFrame],
        context: RuntimeCallContext,
    ) -> RuntimeFuture<'a, InferenceResult> {
        Box::pin(async move {
            context.ensure_active()?;
            let tensor = preprocess_video(&self.execution, frames)?;
            let output = self.run_tensor(tensor, context).await?;
            Ok(InferenceResult {
                output,
                actual_model: actual_model(&self.identity, ONNX_CPU_RUNTIME),
            })
        })
    }

    fn infer<'a>(
        &'a self,
        input: RuntimeInput,
        context: RuntimeCallContext,
    ) -> RuntimeFuture<'a, InferenceResult> {
        Box::pin(async move {
            let output = self.run(input, context).await?;
            Ok(InferenceResult {
                output,
                actual_model: actual_model(&self.identity, ONNX_CPU_RUNTIME),
            })
        })
    }
}

impl OnnxCpuInstance {
    fn read_self_test_input(&self, case: &SelfTestCase) -> ModelResult<RuntimeInput> {
        let encoded = std::fs::read(self.installed_path.join(&case.input))
            .map_err(|error| ModelError::io("read model self-test input", error))?;
        let image = image::load_from_memory(&encoded)
            .map_err(|error| runtime_error("decode model self-test input", error))?;
        let media_type = media_type_from_path(&case.input)?;
        Ok(RuntimeInput {
            encoded: encoded.into(),
            media_type: media_type.to_string(),
            width: image.width(),
            height: image.height(),
        })
    }

    async fn run_self_test(
        &self,
        case: &SelfTestCase,
        context: RuntimeCallContext,
    ) -> ModelResult<Vec<u8>> {
        let Some(temporal) = &self.execution.input.temporal else {
            return self.run(self.read_self_test_input(case)?, context).await;
        };
        context.ensure_active()?;
        // Installation validates the fixed tensor shape and its memory budget.
        let shape = &self.execution.input.tensor.shape;
        let height = shape[3] as u32;
        let width = shape[4] as u32;
        let frame_len = checked_element_count(&[3, u64::from(height), u64::from(width)])?;
        let clip_len = frame_len * temporal.window_frames as usize;
        let mut packed = Vec::with_capacity(clip_len);
        std::fs::File::open(self.installed_path.join(&case.input))
            .and_then(|file| file.take(clip_len as u64 + 1).read_to_end(&mut packed))
            .map_err(|error| ModelError::io("read packed RGB24 self-test window", error))?;
        if packed.len() != clip_len {
            return Err(ModelError::new(
                "model_self_test_failed",
                "packed RGB24 self-test window has an unexpected length",
            ));
        }
        let packed = base::bytes::Bytes::from(packed);
        let frames = (0..temporal.window_frames as usize)
            .map(|index| RuntimeVideoFrame {
                rgb24: packed.slice(index * frame_len..(index + 1) * frame_len),
                width,
                height,
            })
            .collect::<Vec<_>>();
        Ok(self.infer_video(&frames, context).await?.output)
    }

    async fn run(&self, input: RuntimeInput, context: RuntimeCallContext) -> ModelResult<Vec<u8>> {
        context.ensure_active()?;
        self.run_tensor(preprocess(&self.execution, &input)?, context)
            .await
    }

    async fn run_tensor(
        &self,
        tensor_data: Vec<f32>,
        context: RuntimeCallContext,
    ) -> ModelResult<Vec<u8>> {
        context.ensure_active()?;
        let tensor_shape = self
            .execution
            .input
            .tensor
            .shape
            .iter()
            .map(|value| usize::try_from(*value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| {
                ModelError::new(
                    "model_input_contract_mismatch",
                    "input tensor shape does not fit this platform",
                )
            })?;
        let tensor = Tensor::from_array((tensor_shape, tensor_data.into_boxed_slice()))
            .map_err(|error| runtime_error("create ONNX input tensor", error))?;
        let input_name = self.execution.input.tensor.name.clone();
        let output_contract = self.execution.outputs.clone();
        let session = self.session.clone();
        let run_options = Arc::new(
            RunOptions::new().map_err(|error| runtime_error("create ONNX run options", error))?,
        );
        let terminate = run_options.clone();
        let max_result_bytes = self.max_result_bytes;
        self.executor
            .execute(
                context,
                move || terminate.terminate(),
                move || {
                    let mut session = session.lock().map_err(|_| {
                        ModelError::new("model_runtime_failed", "ONNX session lock is poisoned")
                    })?;
                    let outputs = session
                        .run_with_options(vec![(input_name.as_str(), tensor)], &run_options)
                        .map_err(|error| runtime_error("run ONNX inference", error))?;
                    encode_outputs(&outputs, &output_contract, max_result_bytes)
                },
            )
            .await
    }
}

fn preprocess(contract: &ExecutionContract, input: &RuntimeInput) -> ModelResult<Vec<f32>> {
    let declared = &contract.input;
    if declared.temporal.is_some()
        || input.encoded.len() as u64 > declared.max_bytes
        || input.width > declared.max_width
        || input.height > declared.max_height
        || !declared.accepted_media_types.contains(&input.media_type)
    {
        return Err(ModelError::new(
            "model_input_contract_mismatch",
            "encoded input exceeds the signed execution contract",
        ));
    }
    let decoded = image::load_from_memory(&input.encoded)
        .map_err(|error| runtime_error("decode runtime image input", error))?;
    if decoded.width() != input.width || decoded.height() != input.height {
        return Err(ModelError::new(
            "model_input_contract_mismatch",
            "runtime input metadata does not match decoded image",
        ));
    }
    let height = u32::try_from(declared.tensor.shape[2]).map_err(|_| {
        ModelError::new("model_input_contract_mismatch", "tensor height is invalid")
    })?;
    let width = u32::try_from(declared.tensor.shape[3])
        .map_err(|_| ModelError::new("model_input_contract_mismatch", "tensor width is invalid"))?;
    let pixels = decoded
        .resize_exact(width, height, FilterType::Triangle)
        .to_rgb8();
    let mut values = vec![0.0; pixels.as_raw().len()];
    normalize_rgb(&pixels, &declared.preprocess, &mut values);
    Ok(values)
}

fn preprocess_video(
    contract: &ExecutionContract,
    frames: &[RuntimeVideoFrame],
) -> ModelResult<Vec<f32>> {
    let declared = &contract.input;
    let mismatch = || {
        ModelError::new(
            "model_input_contract_mismatch",
            "RGB24 window does not satisfy the signed temporal input contract",
        )
    };
    let temporal = declared.temporal.as_ref().ok_or_else(mismatch)?;
    if frames.len() != temporal.window_frames as usize {
        return Err(mismatch());
    }
    let height = declared.tensor.shape[3] as u32;
    let width = declared.tensor.shape[4] as u32;
    let frame_elements = checked_element_count(&[3, u64::from(height), u64::from(width)])?;
    let mut values = vec![0.0; checked_element_count(&declared.tensor.shape)?];
    for (frame, output) in frames.iter().zip(values.chunks_exact_mut(frame_elements)) {
        let len = checked_element_count(&[3, u64::from(frame.height), u64::from(frame.width)])?;
        if frame.width > declared.max_width
            || frame.height > declared.max_height
            || frame.rgb24.len() != len
            || len as u64 > declared.max_bytes
        {
            return Err(mismatch());
        }
        if (frame.width, frame.height) == (width, height) {
            normalize_rgb(&frame.rgb24, &declared.preprocess, output);
        } else {
            let pixels = image::ImageBuffer::<image::Rgb<u8>, _>::from_raw(
                frame.width,
                frame.height,
                frame.rgb24.as_ref(),
            )
            .ok_or_else(mismatch)?;
            let resized = image::imageops::resize(&pixels, width, height, FilterType::Triangle);
            normalize_rgb(&resized, &declared.preprocess, output);
        }
    }
    Ok(values)
}

fn normalize_rgb(
    pixels: &[u8],
    contract: &gmv_model_package::PreprocessContract,
    values: &mut [f32],
) {
    let plane = pixels.len() / 3;
    for (index, rgb) in pixels.as_chunks::<3>().0.iter().enumerate() {
        for (channel, value) in rgb.iter().enumerate() {
            values[channel * plane + index] = (f32::from(*value) * contract.scale
                - contract.mean[channel])
                / contract.std[channel];
        }
    }
}

fn validate_session(session: &Session, execution: &ExecutionContract) -> ModelResult<()> {
    if session.inputs().len() != 1
        || !outlet_matches(&session.inputs()[0], &execution.input.tensor)
        || session.outputs().len() != execution.outputs.len()
        || session
            .outputs()
            .iter()
            .zip(&execution.outputs)
            .any(|(outlet, contract)| !outlet_matches(outlet, contract))
    {
        return Err(ModelError::new(
            "model_runtime_contract_mismatch",
            "ONNX session metadata does not match the signed execution contract",
        ));
    }
    Ok(())
}

fn outlet_matches(outlet: &ort::value::Outlet, contract: &TensorContract) -> bool {
    if outlet.name() != contract.name {
        return false;
    }
    match outlet.dtype() {
        ValueType::Tensor { ty, shape, .. } => {
            *ty == TensorElementType::Float32
                && shape.as_ref().iter().all(|dimension| *dimension > 0)
                && shape
                    .as_ref()
                    .iter()
                    .map(|value| *value as u64)
                    .eq(contract.shape.iter().copied())
        }
        _ => false,
    }
}

#[derive(Serialize)]
#[serde(crate = "base::serde")]
struct JsonTensorOutput<'a> {
    name: &'a str,
    dtype: &'static str,
    shape: &'a [u64],
    data: &'a [f32],
}

#[derive(Serialize)]
#[serde(crate = "base::serde")]
struct JsonOutputs<'a> {
    outputs: Vec<JsonTensorOutput<'a>>,
}

fn encode_outputs(
    outputs: &ort::session::SessionOutputs<'_>,
    contracts: &[TensorContract],
    max_result_bytes: usize,
) -> ModelResult<Vec<u8>> {
    let mut extracted = Vec::with_capacity(contracts.len());
    for contract in contracts {
        let value = outputs.get(&contract.name).ok_or_else(|| {
            ModelError::new(
                "model_output_contract_mismatch",
                "required ONNX output is missing",
            )
        })?;
        let (shape, data) = value
            .try_extract_tensor::<f32>()
            .map_err(|error| runtime_error("extract ONNX output tensor", error))?;
        if shape.as_ref().iter().any(|dimension| *dimension <= 0)
            || !shape
                .as_ref()
                .iter()
                .map(|value| *value as u64)
                .eq(contract.shape.iter().copied())
            || data.len() != checked_element_count(&contract.shape)?
        {
            return Err(ModelError::new(
                "model_output_contract_mismatch",
                "ONNX output shape or element count does not match the signed contract",
            ));
        }
        extracted.push(data);
    }
    let estimated = gmv_model_package::estimate_tensor_json_bytes(contracts)
        .map_err(|error| ModelError::new("result_too_large", error.message))?;
    if estimated > max_result_bytes as u64 {
        return Err(ModelError::new(
            "result_too_large",
            "model result exceeds the configured pre-serialization limit",
        ));
    }
    let json = JsonOutputs {
        outputs: contracts
            .iter()
            .zip(extracted)
            .map(|(contract, data)| JsonTensorOutput {
                name: &contract.name,
                dtype: "f32",
                shape: &contract.shape,
                data,
            })
            .collect(),
    };
    let encoded = base::serde_json::to_vec(&json)
        .map_err(|error| ModelError::io("serialize ONNX outputs", error))?;
    if encoded.len() > max_result_bytes {
        return Err(ModelError::new(
            "result_too_large",
            "model result exceeds the configured limit",
        ));
    }
    Ok(encoded)
}

fn media_type_from_path(path: &str) -> ModelResult<&'static str> {
    match Path::new(path).extension().and_then(|value| value.to_str()) {
        Some("png") => Ok("image/png"),
        Some("jpg" | "jpeg") => Ok("image/jpeg"),
        Some("webp") => Ok("image/webp"),
        _ => Err(ModelError::new(
            "model_input_contract_mismatch",
            "self-test input extension is unsupported",
        )),
    }
}

fn runtime_error(stage: &'static str, error: impl std::fmt::Display) -> ModelError {
    ModelError::new("model_runtime_failed", format!("{stage}: {error}"))
}

mod executor;
use executor::NativeExecutor;

#[cfg(test)]
#[path = "../../../tests/unit/model/onnx.rs"]
mod tests;
