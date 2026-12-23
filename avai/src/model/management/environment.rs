use std::{path::Path, sync::Arc};

use gmv_protocol::{
    avai::model_management::v1::{
        EnvironmentDecoder, EnvironmentProbeState as State, EnvironmentResultSchema,
        EnvironmentRuntime, ExecutionEnvironmentSnapshot,
    },
    stream::v1::VideoCodec,
};
use sysinfo::{CpuRefreshKind, Disks, System};

use crate::{model::ModelManager, task::TaskManager};

use super::now_epoch_ms;

#[derive(Clone, Default)]
pub(super) struct EnvironmentProbe {
    latest: Arc<std::sync::RwLock<Option<ExecutionEnvironmentSnapshot>>>,
}

impl EnvironmentProbe {
    pub(super) fn current(&self) -> Result<ExecutionEnvironmentSnapshot, tonic::Status> {
        self.latest
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|snapshot| snapshot.expires_at_epoch_ms > now_epoch_ms())
            .cloned()
            .ok_or_else(|| tonic::Status::unavailable("execution_environment_sample_unavailable"))
    }

    pub(super) async fn sample(
        &self,
        tasks: &TaskManager,
        models: &ModelManager,
        model_root: &Path,
        policy: &crate::model::PackagePolicy,
        started_at_epoch_ms: i64,
        sequence: u64,
    ) {
        let sampled_at_epoch_ms = now_epoch_ms();
        let (model_budget_remaining_bytes, model_slots_available) = models.execution_budget().await;
        let mut schemas = policy.allowed_result_schemas.iter().collect::<Vec<_>>();
        schemas.sort_unstable();
        let mut sample = ExecutionEnvironmentSnapshot {
            contract_version: 1,
            avai: Some(tasks.identity.clone()),
            avai_version: env!("CARGO_PKG_VERSION").into(),
            started_at_epoch_ms,
            sequence,
            sampled_at_epoch_ms,
            expires_at_epoch_ms: sampled_at_epoch_ms + 45_000,
            os: std::env::consts::OS.into(),
            architecture: std::env::consts::ARCH.into(),
            model_budget_remaining_bytes,
            model_slots_available,
            task_slots_available: tasks
                .worker_count
                .saturating_sub(tasks.running_task_count())
                as u32,
            video_slots_available: if tasks.video_enabled {
                tasks.video_slots.available_permits() as u32
            } else {
                0
            },
            decoded_rgb24_enabled: tasks.video_enabled,
            gpu_state: State::Unsupported as i32,
            npu_state: State::Unsupported as i32,
            package_limits: Some(
                gmv_protocol::avai::model_management::v1::EnvironmentPackageLimits {
                    max_manifest_bytes: policy.max_manifest_bytes,
                    max_file_count: policy.max_file_count as u64,
                    max_package_bytes: policy.max_package_bytes,
                },
            ),
            result_schemas: schemas
                .into_iter()
                .take(64)
                .map(|(name, version)| EnvironmentResultSchema {
                    name: name.clone(),
                    version: *version,
                })
                .collect(),
            ..Default::default()
        };
        let model_root = model_root.to_owned();
        let reserved_video_memory = models.reserved_video_memory();
        let models = models.clone();
        let hevc_enabled = tasks.encoded_hevc_enabled;
        let cpu_allowed = policy
            .available_runtimes
            .contains(crate::model::ONNX_CPU_RUNTIME);
        let result = base::tokio::task::spawn_blocking(move || {
            let mut system = System::new();
            system.refresh_cpu_list(CpuRefreshKind::nothing());
            sample.cpu_model = system
                .cpus()
                .first()
                .map_or_else(String::new, |cpu| bounded_label(cpu.brand()));
            sample.cpu_features = cpu_features();
            #[cfg(target_os = "linux")]
            let cpu = super::cpu_capacity::millicores();
            #[cfg(not(target_os = "linux"))]
            let cpu = std::thread::available_parallelism()
                .ok()
                .map(|n| (n.get().min(u32::MAX as usize / 1000) * 1000) as u32);
            if let Some(cpu) = cpu {
                sample.available_cpu_millicores = cpu;
            } else {
                sample.incomplete_sections.push("cpu".into());
            }
            if let Some((total, available)) = crate::model::host_memory() {
                sample.memory_limit_bytes = Some(total);
                sample.memory_available_bytes =
                    Some(available.saturating_sub(reserved_video_memory));
            } else {
                sample.incomplete_sections.push("memory".into());
            }
            sample.model_disk_available_bytes = model_root.canonicalize().ok().and_then(|root| {
                Disks::new_with_refreshed_list()
                    .iter()
                    .filter(|disk| root.starts_with(disk.mount_point()))
                    .max_by_key(|disk| disk.mount_point().components().count())
                    .map(|disk| disk.available_space())
            });
            if sample.model_disk_available_bytes.is_none() {
                sample.incomplete_sections.push("disk".into());
            }
            sample.decoders = [(VideoCodec::H264, true), (VideoCodec::H265, hevc_enabled)]
                .into_iter()
                .map(|(codec, enabled)| {
                    let state = if enabled && sample.decoded_rgb24_enabled {
                        decoder_state(codec)
                    } else {
                        State::Disabled
                    };
                    EnvironmentDecoder {
                        codec: codec as i32,
                        state: state as i32,
                    }
                })
                .collect();
            sample.runtimes = models
                .providers()
                .filter_map(|provider| provider.probe_environment())
                .collect();
            if sample
                .runtimes
                .iter()
                .all(|runtime| runtime.runtime != crate::model::ONNX_CPU_RUNTIME)
            {
                let state = if cpu_allowed {
                    State::InitializationFailed
                } else {
                    State::Disabled
                };
                sample.runtimes.push(EnvironmentRuntime {
                    runtime: crate::model::ONNX_CPU_RUNTIME.into(),
                    runtime_contract_version: 1,
                    accelerator: "cpu".into(),
                    state: state as i32,
                    ..Default::default()
                });
            }
            sample
        })
        .await;
        let mut latest = self
            .latest
            .write()
            .unwrap_or_else(|error| error.into_inner());
        *latest = result
            .ok()
            .filter(|sample| sample.expires_at_epoch_ms > now_epoch_ms());
    }
}

fn bounded_label(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(128)
        .collect()
}

pub(crate) fn decoder_state(codec: VideoCodec) -> State {
    let bytes = match codec {
        VideoCodec::H264 => include_bytes!("probes/black.h264").as_slice(),
        VideoCodec::H265 => include_bytes!("probes/black.hevc").as_slice(),
        VideoCodec::Unspecified => return State::Unsupported,
    };
    let result = (|| {
        let mut decoder = gmv_video_decode::VideoDecoder::new(codec, (1, 1), 16, 16)?;
        let mut frames = decoder.decode(bytes, &[], 0, 0)?;
        frames.extend(decoder.finish()?);
        Ok::<_, std::io::Error>(frames)
    })();
    if result.is_ok_and(|frames| {
        frames.len() == 1
            && frames[0].width == 16
            && frames[0].height == 16
            && frames[0].pixels.len() == 16 * 16 * 3
            && frames[0].pixels.iter().all(|&value| value <= 2)
    }) {
        State::Verified
    } else {
        State::InitializationFailed
    }
}

fn cpu_features() -> Vec<String> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        [
            ("sse4.2", std::is_x86_feature_detected!("sse4.2")),
            ("avx", std::is_x86_feature_detected!("avx")),
            ("avx2", std::is_x86_feature_detected!("avx2")),
            ("avx512f", std::is_x86_feature_detected!("avx512f")),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name.into())
        .collect()
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            vec!["neon".into()]
        } else {
            Vec::new()
        }
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    Vec::new()
}
