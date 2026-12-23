#[cfg(unix)]
#[path = "external/mod.rs"]
mod external_provider;
mod manager;
#[path = "onnx/mod.rs"]
mod onnx_cpu;
mod package;
mod repository;
mod runtime;
mod vision;

#[cfg(unix)]
pub use external_provider::{ExternalProviderConfig, ExternalRuntimeProvider};
pub(crate) use manager::VideoMemoryReservation;
pub use manager::{
    ActiveModel, HealthReconcile, ModelManager, ModelManagerConfig, ModelObservation, ModelStatus,
    RecoveredCapability,
};
#[cfg(any(test, feature = "native-onnx-tests"))]
pub use onnx_cpu::NativeRuntimeSnapshot;
pub use onnx_cpu::{ONNX_CPU_RUNTIME, ONNX_RUNTIME_VERSION, OnnxCpuConfig, OnnxCpuProvider};
pub use package::{
    ExecutionContract, ExecutionInput, ExecutionLimits, LicenseSpec, ModelFile, ModelIdentity,
    ModelPackageManifest, PackagePolicy, PostprocessContract, PreprocessContract, ResourceHints,
    ResultSchema, RuntimeVariant, SelectedRuntimeVariant, SelfTestCase, SelfTestOracle,
    SigningSpec, TensorContract, VerifiedModelPackage, model_package_signing_payload,
    verify_package, verify_package_for_selector,
};
pub(crate) use repository::{
    ClaimOperation, OperationClaimRequest, OperationReceipt, OperationReceiptLimits,
    OperationReceiptState,
};
pub use repository::{InstalledModel, ModelRepository, ModelState};
#[cfg(test)]
pub use runtime::{FakeRuntimeBehavior, FakeRuntimeProvider};
pub use runtime::{
    InferenceResult, ModelInstance, RuntimeCallContext, RuntimeDescriptor, RuntimeInput,
    RuntimeProvider, RuntimeVideoFrame,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelError {
    pub code: &'static str,
    pub message: String,
}

impl ModelError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn io(stage: &'static str, error: impl std::fmt::Display) -> Self {
        Self::new("model_io_failed", format!("{stage}: {error}"))
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ModelError {}

pub type ModelResult<T> = Result<T, ModelError>;

pub(crate) fn host_memory() -> Option<(u64, u64)> {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    let mut limits = (system.total_memory(), system.available_memory());
    if limits.0 == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        if let Some(group) = membership.lines().find_map(|line| line.strip_prefix("0::")) {
            let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
            let (mount, mut group) = mounts.lines().find_map(|line| {
                let (fields, fs) = line.split_once(" - ")?;
                if !fs.starts_with("cgroup2 ") {
                    return None;
                }
                let mut fields = fields.split_whitespace().skip(3);
                let root = fields.next()?;
                let mount = std::path::Path::new(fields.next()?);
                let relative = std::path::Path::new(group).strip_prefix(root).ok()?;
                Some((mount, mount.join(relative)))
            })?;
            loop {
                let limit = std::fs::read_to_string(group.join("memory.max"));
                match limit {
                    Ok(limit) if limit.trim() == "max" => {}
                    Ok(limit) => {
                        let limit: u64 = limit.trim().parse().ok()?;
                        let used: u64 = std::fs::read_to_string(group.join("memory.current"))
                            .ok()?
                            .trim()
                            .parse()
                            .ok()?;
                        limits.0 = limits.0.min(limit);
                        limits.1 = limits.1.min(limit.saturating_sub(used));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                if group == mount || !group.pop() {
                    break;
                }
            }
        } else if membership.lines().any(|line| {
            line.split(':').nth(1).is_some_and(|controllers| {
                controllers
                    .split(',')
                    .any(|controller| controller == "memory")
            })
        }) {
            let cgroup = system.cgroup_limits()?;
            limits.0 = limits.0.min(cgroup.total_memory);
            limits.1 = limits.1.min(cgroup.free_memory);
        }
    }
    Some(limits)
}
