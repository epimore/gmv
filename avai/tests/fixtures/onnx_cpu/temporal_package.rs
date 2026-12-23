use std::{fmt::Write as _, path::Path};

use base::{
    base64::Engine,
    sha2::{Digest, Sha256},
};
use ed25519_dalek::{Signer, SigningKey};
use gmv_model_package::{ModelPackageManifest, model_package_signing_payload};

pub fn public_key() -> Vec<u8> {
    SigningKey::from_bytes(&[7; 32])
        .verifying_key()
        .to_bytes()
        .to_vec()
}

pub fn write_temporal_package(
    root: &Path,
    fps: u32,
    width: u32,
    height: u32,
) -> ModelPackageManifest {
    let files = [
        (
            "model/model.onnx",
            include_bytes!("temporal-difference.onnx").as_slice(),
        ),
        (
            "tests/input.rgb24",
            &[10_u8, 1, 2, 20, 1, 2, 30, 1, 2, 40, 1, 2],
        ),
        (
            "tests/expected.json",
            br#"{"outputs":[{"name":"output","dtype":"f32","shape":[1,1],"data":[100.0]}]}"#,
        ),
        (
            "schema/result.schema.json",
            include_bytes!("result.schema.json").as_slice(),
        ),
    ];
    let mut entries = String::new();
    for (name, bytes) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        write!(
            entries,
            "  - path: {name}\n    sha256: {:x}\n    size: {}\n",
            Sha256::digest(bytes),
            bytes.len()
        )
        .unwrap();
    }
    let manifest = format!(
        r#"
api_version: gmv.ai/v1
kind: ModelPlugin
metadata:
  model_id: temporal-difference
  version: '1'
  revision: r1
capabilities: [video.motion.test]
result_schema:
  name: gmv.tensor.outputs
  version: 1
  path: schema/result.schema.json
variants:
  - runtime: onnx-cpu
    runtime_contract_version: 1
    architecture: {}
    accelerator: cpu
    artifact: model/model.onnx
execution:
  version: 2
  input:
    kind: rgb24_video_tensor_v2
    accepted_media_types: [video/x-rgb24]
    max_bytes: {}
    max_width: {width}
    max_height: {height}
    temporal:
      modes: [encoded_access_units, decoded_frames]
      frames_per_second: {fps}
      window_frames: 4
      stride_frames: 2
      max_frame_interval_ms: {}
    tensor: {{ name: input, dtype: f32, layout: ntchw, shape: [1,4,3,1,1] }}
    preprocess: {{ resize: exact, interpolation: bilinear, color: rgb, scale: 1.0, mean: [0,0,0], std: [1,1,1] }}
  outputs:
    - {{ name: output, dtype: f32, shape: [1,1] }}
  postprocess: {{ kind: tensor_json_v1 }}
resources: {{ memory_mb: 256, max_batch: 1 }}
license: {{ spdx: Apache-2.0, commercial_use: true, redistribution: allowed }}
self_test:
  - input: tests/input.rgb24
    expected: tests/expected.json
    oracle: {{ kind: json_numeric_v1, abs_tolerance: 0.00001, rel_tolerance: 0.0 }}
files:
{entries}
signing: {{ key_id: test-key, signature: "" }}
"#,
        std::env::consts::ARCH,
        width * height * 3,
        1500_u32.div_ceil(fps)
    );
    let mut parsed: ModelPackageManifest = base::serde_yaml::from_str(&manifest).unwrap();
    let signed =
        SigningKey::from_bytes(&[7; 32]).sign(&model_package_signing_payload(&parsed).unwrap());
    parsed.signing.signature =
        base::base64::engine::general_purpose::STANDARD.encode(signed.to_bytes());
    std::fs::write(
        root.join("manifest.yaml"),
        base::serde_yaml::to_string(&parsed).unwrap(),
    )
    .unwrap();
    parsed
}
