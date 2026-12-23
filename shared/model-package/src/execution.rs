use super::{
    ExecutionContract, ModelPackageError, ModelPackageResult, TensorContract,
    validate_temporal_execution,
};
use base::serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct TensorExecutionRequirements {
    pub input_elements: u64,
    pub input_bytes: u64,
    pub output_tensors: u64,
    pub output_elements: u64,
    pub output_bytes: u64,
    pub result_pre_serialization_bytes: u64,
}

impl TensorExecutionRequirements {
    pub fn exceeded_by(self, requirements: Self) -> Option<&'static str> {
        [
            (
                self.input_elements,
                requirements.input_elements,
                "input_tensor_elements_exceeded",
            ),
            (
                self.input_bytes,
                requirements.input_bytes,
                "input_tensor_bytes_exceeded",
            ),
            (
                self.output_tensors,
                requirements.output_tensors,
                "output_tensor_count_exceeded",
            ),
            (
                self.output_elements,
                requirements.output_elements,
                "output_tensor_elements_exceeded",
            ),
            (
                self.output_bytes,
                requirements.output_bytes,
                "output_tensor_bytes_exceeded",
            ),
            (
                self.result_pre_serialization_bytes,
                requirements.result_pre_serialization_bytes,
                "result_pre_serialization_bytes_exceeded",
            ),
        ]
        .into_iter()
        .find_map(|(limit, required, reason)| (required > limit).then_some(reason))
    }

    pub fn is_complete(self) -> bool {
        self.input_elements > 0
            && self.input_bytes > 0
            && self.output_tensors > 0
            && self.output_elements > 0
            && self.output_bytes > 0
            && self.result_pre_serialization_bytes > 0
    }
}

fn tensor_elements(shape: &[u64]) -> ModelPackageResult<u64> {
    if shape.is_empty() || shape.contains(&0) {
        return Err(ModelPackageError::new(
            "invalid_model_execution_contract",
            "tensor shape must contain fixed positive dimensions",
        ));
    }
    shape.iter().try_fold(1u64, |count, dimension| {
        count.checked_mul(*dimension).ok_or_else(|| {
            ModelPackageError::new(
                "invalid_model_execution_contract",
                "tensor element count overflows",
            )
        })
    })
}

pub fn estimate_tensor_json_bytes(contracts: &[TensorContract]) -> ModelPackageResult<u64> {
    contracts.iter().try_fold(32u64, |bytes, output| {
        let elements = tensor_elements(&output.shape)?;
        bytes
            .checked_add(output.name.len() as u64)
            .and_then(|bytes| bytes.checked_add((output.shape.len() as u64).checked_mul(24)?))
            .and_then(|bytes| bytes.checked_add(elements.checked_mul(32)?))
            .ok_or_else(resource_limit)
    })
}

fn resource_limit() -> ModelPackageError {
    ModelPackageError::new(
        "model_execution_resource_limit_exceeded",
        "tensor and video window requirements exceed the signed memory budget or overflow",
    )
}

pub fn tensor_execution_requirements(
    execution: &ExecutionContract,
    resource_memory_mb: u64,
) -> ModelPackageResult<TensorExecutionRequirements> {
    let input = &execution.input;
    validate_temporal_execution(execution)?;
    let image_contract = execution.version == 1
        && input.kind == "encoded_image_tensor_v1"
        && input.tensor.layout == "nchw"
        && matches!(input.tensor.shape.as_slice(), [1, 3, height, width] if *height > 0 && *width > 0);
    if (!image_contract && input.temporal.is_none())
        || input.accepted_media_types.is_empty()
        || input.max_bytes == 0
        || input.max_width == 0
        || input.max_height == 0
        || input.tensor.name.trim().is_empty()
        || input.tensor.dtype != "f32"
        || input.preprocess.resize != "exact"
        || input.preprocess.interpolation != "bilinear"
        || input.preprocess.color != "rgb"
        || !input.preprocess.scale.is_finite()
        || input.preprocess.mean.iter().any(|value| !value.is_finite())
        || input
            .preprocess
            .std
            .iter()
            .any(|value| !value.is_finite() || *value == 0.0)
        || execution.outputs.is_empty()
        || execution.postprocess.kind != "tensor_json_v1"
    {
        return Err(ModelPackageError::new(
            "invalid_model_execution_contract",
            "execution contract v1 contains unsupported or invalid values",
        ));
    }
    let supported_media = ["image/jpeg", "image/png", "image/webp"];
    if image_contract
        && input
            .accepted_media_types
            .iter()
            .any(|media| !supported_media.contains(&media.as_str()))
    {
        return Err(ModelPackageError::new(
            "invalid_model_execution_contract",
            "execution contract declares an unsupported encoded image media type",
        ));
    }

    let input_elements = tensor_elements(&input.tensor.shape)?;
    let input_bytes = input_elements.checked_mul(4).ok_or_else(resource_limit)?;
    let mut output_names = HashSet::new();
    let mut output_elements = 0u64;
    for output in &execution.outputs {
        if output.name.trim().is_empty()
            || !output_names.insert(&output.name)
            || output.dtype != "f32"
            || !output.layout.is_empty()
        {
            return Err(ModelPackageError::new(
                "invalid_model_execution_contract",
                "execution output contract is unsupported or duplicated",
            ));
        }
        output_elements = output_elements
            .checked_add(tensor_elements(&output.shape)?)
            .ok_or_else(resource_limit)?;
    }
    let output_bytes = output_elements.checked_mul(4).ok_or_else(resource_limit)?;
    let mut total_bytes = input_bytes
        .checked_add(output_bytes)
        .ok_or_else(resource_limit)?;
    if let Some(temporal) = &input.temporal {
        let window_bytes = u64::from(input.max_width)
            .checked_mul(u64::from(input.max_height))
            .and_then(|pixels| pixels.checked_mul(3))
            .filter(|bytes| *bytes <= input.max_bytes)
            .and_then(|bytes| bytes.checked_mul(u64::from(temporal.window_frames)))
            .ok_or_else(resource_limit)?;
        total_bytes = total_bytes
            .checked_add(window_bytes)
            .ok_or_else(resource_limit)?;
    }
    if total_bytes
        > resource_memory_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(resource_limit)?
    {
        return Err(resource_limit());
    }
    Ok(TensorExecutionRequirements {
        input_elements,
        input_bytes,
        output_tensors: execution.outputs.len() as u64,
        output_elements,
        output_bytes,
        result_pre_serialization_bytes: estimate_tensor_json_bytes(&execution.outputs)?,
    })
}
