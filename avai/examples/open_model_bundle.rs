use base::{
    base64::{Engine, engine::general_purpose::STANDARD},
    serde_json::{Value, json},
    sha2::{Digest, Sha256},
};
use ed25519_dalek::{Signer, SigningKey};
use gmv_model_package::*;
use ort::{
    session::Session,
    value::{Tensor, TensorElementType, ValueType},
};
use std::{
    collections::HashMap,
    error::Error,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

const MODEL_SHA: &str = "1eeff551a67ae8d565ca33b572fc4b66e3ef357b0eb2863bb9ff47a918cc4088";
const VEHICLE_SHA: &str = "23bd48cbef7203445ad7382cba8d0fc87ae192d448c8b40d44271bf5846964e7";
const OCR_SHA: &str = "4542e61f207543310f3a37b7271069bda97056596491ef7ed66045531c008325";
const BIAS_NAME: &[u8] = b"\x42\x17squeezenet0_conv25_bias";

fn cpu_session(model: &[u8]) -> ort::Result<Session> {
    Session::builder()?
        .with_intra_threads(1)?
        .with_inter_threads(1)?
        .commit_from_memory(model)
}

fn scores(model: &[u8], data: &[f32]) -> Result<Vec<f32>, Box<dyn Error>> {
    let mut session = cpu_session(model)?;
    let tensor = Tensor::from_array(([1_usize, 3, 224, 224], data.to_vec()))?;
    let result = session.run(ort::inputs![tensor])?;
    let (_, values) = result[0].try_extract_tensor::<f32>()?;
    if values.len() != 1000 || values.iter().any(|value| !value.is_finite()) {
        return Err("invalid SqueezeNet output".into());
    }
    Ok(values.to_vec())
}

fn tune_bias(model: &mut [u8], clean: &[f32], brighter: &[f32]) -> Result<Value, Box<dyn Error>> {
    if sha(model) != MODEL_SHA {
        return Err("unexpected pretrained model".into());
    }
    let end = model
        .windows(BIAS_NAME.len())
        .position(|field| field == BIAS_NAME)
        .ok_or("missing conv25 bias")?;
    let start = end.checked_sub(4000).ok_or("invalid bias length")?;
    if model.get(start.saturating_sub(8)..start) != Some(b"\x08\xe8\x07\x10\x01\x22\xa0\x1f") {
        return Err("expected packed float32[1000] bias".into());
    }
    let target = scores(model, clean)?;
    let initial = scores(model, brighter)?;
    let loss = |output: &[f32]| {
        target
            .iter()
            .zip(output)
            .map(|(expected, actual)| f64::from(expected - actual).powi(2))
            .sum::<f64>()
            / 1000.0
    };
    let before = loss(&initial);
    let mut probe = model.to_vec();
    let step = 0.001_f32;
    for bytes in probe[start..end].as_chunks_mut::<4>().0 {
        let bias = f32::from_le_bytes(*bytes);
        bytes.copy_from_slice(&(bias + step).to_le_bytes());
    }
    let perturbed = scores(&probe, brighter)?;
    let mut changed = 0;
    for (channel, bytes) in model[start..end]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let bias = f32::from_le_bytes(*bytes);
        let slope = (perturbed[channel] - initial[channel]) / step;
        let updated = bias - 0.5 * slope * (initial[channel] - target[channel]);
        if updated != bias {
            changed += 1;
            bytes.copy_from_slice(&updated.to_le_bytes());
        }
    }
    let after = loss(&scores(model, brighter)?);
    if changed == 0 || !after.is_finite() || after >= before || scores(model, clean)? == target {
        return Err("bias update did not improve consistency or change clean output".into());
    }
    Ok(json!({"mse_before":before,"mse_after":after,"changed_biases":changed,"brightness_delta":4}))
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn outlet(value: &ort::value::Outlet, layout: &str) -> Result<TensorContract, Box<dyn Error>> {
    match value.dtype() {
        ValueType::Tensor { ty, shape, .. }
            if *ty == TensorElementType::Float32 && shape.as_ref().iter().all(|dim| *dim > 0) =>
        {
            Ok(TensorContract {
                name: value.name().into(),
                dtype: "f32".into(),
                shape: shape.as_ref().iter().map(|dim| *dim as u64).collect(),
                layout: layout.into(),
            })
        }
        _ => Err("model must have static f32 tensors".into()),
    }
}
fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if !matches!(args.len(), 3 | 4) {
        return Err(
            "usage: open_model_bundle <model.onnx> <ORT-library> <output-dir> [feedback.png]"
                .into(),
        );
    }
    let model_path = Path::new(&args[0]);
    let library = Path::new(&args[1]);
    let root = PathBuf::from(&args[2]);
    let mut model = fs::read(model_path)?;
    let vehicle = sha(&model) == VEHICLE_SHA;
    let ocr = sha(&model) == OCR_SHA;
    if !vehicle && !ocr && sha(&model) != MODEL_SHA {
        return Err("unrecognized smoke model SHA-256".into());
    }
    if (vehicle || ocr) && args.len() != 3 {
        return Err("vehicle model does not support bias tuning".into());
    }
    let (height, width) = if vehicle {
        (416usize, 416)
    } else if ocr {
        (24, 94)
    } else {
        (224, 224)
    };
    let scale = if ocr {
        1.0 / 127.5
    } else if vehicle {
        1.0
    } else {
        1.0 / 255.0
    };
    ort::init_from(library)?
        .with_name("open-model-bundle-smoke")
        .with_telemetry(false)
        .commit();
    let build = ort::info().to_string();
    if !build.contains("git-commit-id=da9b5e364c") {
        return Err("ORT is not the approved 1.28.0 build".into());
    }
    let mut session = cpu_session(&model)?;
    if session.inputs().len() != 1 || session.outputs().is_empty() {
        return Err("expected one input and at least one output".into());
    }
    let input = outlet(&session.inputs()[0], "nchw")?;
    if input.shape != [1, 3, height as u64, width as u64] {
        return Err(format!("unexpected input shape: {:?}", input.shape).into());
    }
    let outputs = session
        .outputs()
        .iter()
        .map(|value| outlet(value, ""))
        .collect::<Result<Vec<_>, _>>()?;
    let fixture = include_bytes!("../tests/fixtures/onnx_cpu/input.png");
    let image_bytes = match args.get(3) {
        Some(path) => {
            let feedback = fs::read(path)?;
            if feedback != fixture || root.exists() {
                return Err("expected verified smoke PNG and a new output directory".into());
            }
            feedback
        }
        None => fixture.to_vec(),
    };
    let decoded = image::load_from_memory(&image_bytes)?;
    let pixels = decoded
        .resize_exact(
            width as u32,
            height as u32,
            image::imageops::FilterType::Triangle,
        )
        .to_rgb8();
    let mean = if ocr {
        [1.; 3]
    } else if vehicle {
        [0.; 3]
    } else {
        [0.485_f32, 0.456, 0.406]
    };
    let std = if vehicle || ocr {
        [1.; 3]
    } else {
        [0.229_f32, 0.224, 0.225]
    };
    let mut data = vec![0_f32; 3 * height * width];
    for (index, pixel) in pixels.pixels().enumerate() {
        for channel in 0..3 {
            data[channel * height * width + index] =
                (f32::from(pixel[channel]) * scale - mean[channel]) / std[channel];
        }
    }
    let training = if args.len() == 4 {
        let mut brighter = data.clone();
        for (plane, deviation) in brighter
            .as_chunks_mut::<{ 224 * 224 }>()
            .0
            .iter_mut()
            .zip(std)
        {
            for value in plane {
                *value += 4.0 / (255.0 * deviation);
            }
        }
        let metrics = tune_bias(&mut model, &data, &brighter)?;
        session = cpu_session(&model)?;
        Some(metrics)
    } else {
        None
    };
    let tensor = Tensor::from_array((vec![1_usize, 3, height, width], data.into_boxed_slice()))?;
    let result = session.run(vec![(input.name.as_str(), tensor)])?;
    let mut values = Vec::<Value>::new();
    for contract in &outputs {
        let (shape, data) = result
            .get(&contract.name)
            .ok_or("missing declared output")?
            .try_extract_tensor::<f32>()?;
        if shape
            .as_ref()
            .iter()
            .map(|dim| *dim as u64)
            .collect::<Vec<_>>()
            != contract.shape
            || data.iter().any(|value| !value.is_finite())
        {
            return Err("invalid inference output".into());
        }
        values.push(json!({"name":contract.name,"dtype":"f32","shape":contract.shape,"data":data}));
    }
    let expected = base::serde_json::to_vec_pretty(&json!({"outputs":values}))?;
    let schema = if vehicle {
        base::serde_json::to_vec(
            &json!({"type":"object","required":["outputs"],"x-gmv-vision":{
                "task_kind":"vehicle_detection","output":"vehicles","threshold":0.30,"iou_threshold":0.45
            }}),
        )?
    } else if ocr {
        base::serde_json::to_vec(
            &json!({"type":"object","required":["outputs"],"x-gmv-vision":{
                "task_kind":"license_plate_ocr","output":"logits","alphabet":"京沪津渝冀晋蒙辽吉黑苏浙皖闽赣鲁豫鄂湘粤桂琼川贵云藏陕甘青宁新0123456789ABCDEFGHJKLMNPQRSTUVWXYZIO-","blank_index":67
            }}),
        )?
    } else {
        br#"{"type":"object","required":["outputs"]}"#.to_vec()
    };
    let files = vec![
        ("model/model.onnx", model),
        ("tests/input.png", image_bytes.to_vec()),
        ("tests/expected.json", expected),
        ("schema/result.schema.json", schema),
    ];
    let key = SigningKey::from_bytes(&[7_u8; 32]);
    let mut manifest = ModelPackageManifest {
        api_version: MODEL_PACKAGE_API_VERSION.into(),
        kind: MODEL_PACKAGE_KIND.into(),
        metadata: ModelIdentity {
            model_id: if vehicle {
                "yolox-nano-vehicle"
            } else if ocr {
                "lprnet-china"
            } else {
                "open-squeezenet"
            }
            .into(),
            version: if training.is_some() { "2" } else { "1" }.into(),
            revision: "r1".into(),
        },
        capabilities: vec![
            if vehicle {
                "vehicle.detect"
            } else if ocr {
                "license_plate.ocr"
            } else {
                "tensor.test"
            }
            .into(),
        ],
        result_schema: ResultSchema {
            name: "gmv.tensor.outputs".into(),
            version: 1,
            path: "schema/result.schema.json".into(),
        },
        variants: vec![RuntimeVariant {
            runtime: "onnx-cpu".into(),
            runtime_contract_version: 1,
            architecture: "x86_64".into(),
            accelerator: "cpu".into(),
            artifact: "model/model.onnx".into(),
        }],
        execution: Some(ExecutionContract {
            version: 1,
            input: ExecutionInput {
                temporal: None,
                kind: "encoded_image_tensor_v1".into(),
                accepted_media_types: if vehicle || ocr {
                    vec!["image/jpeg".into(), "image/png".into(), "image/webp".into()]
                } else {
                    vec!["image/png".into()]
                },
                max_bytes: if vehicle || ocr {
                    16 * 1024 * 1024
                } else {
                    1024
                },
                max_width: if vehicle || ocr {
                    4096
                } else {
                    decoded.width()
                },
                max_height: if vehicle || ocr {
                    4096
                } else {
                    decoded.height()
                },
                tensor: input.clone(),
                preprocess: PreprocessContract {
                    resize: "exact".into(),
                    interpolation: "bilinear".into(),
                    color: "rgb".into(),
                    scale,
                    mean,
                    std,
                },
            },
            outputs: outputs.clone(),
            postprocess: PostprocessContract {
                kind: "tensor_json_v1".into(),
            },
        }),
        resources: ResourceHints {
            memory_mb: 512,
            vram_mb: 0,
            max_batch: 1,
        },
        license: LicenseSpec {
            spdx: "Apache-2.0".into(),
            commercial_use: true,
            redistribution: "allowed".into(),
            license_ref: String::new(),
        },
        self_test: vec![SelfTestCase {
            input: "tests/input.png".into(),
            expected: "tests/expected.json".into(),
            oracle: Some(SelfTestOracle {
                kind: "json_numeric_v1".into(),
                abs_tolerance: 0.0001,
                rel_tolerance: 0.0001,
            }),
        }],
        files: files
            .iter()
            .map(|(path, bytes)| ModelFile {
                path: (*path).into(),
                sha256: sha(bytes),
                size: bytes.len() as u64,
            })
            .collect(),
        signing: SigningSpec {
            key_id: "smoke-key".into(),
            signature: String::new(),
        },
    };
    manifest.signing.signature = STANDARD.encode(
        key.sign(&model_package_signing_payload(&manifest)?)
            .to_bytes(),
    );
    let manifest_bytes = base::serde_yaml::to_string(&manifest)?.into_bytes();
    let mut archive = tar::Builder::new(Vec::new());
    for (path, bytes) in std::iter::once(("manifest.yaml", &manifest_bytes))
        .chain(files.iter().map(|(path, bytes)| (*path, bytes)))
    {
        let mut header = tar::Header::new_gnu();
        header.set_path(path)?;
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header.set_cksum();
        archive.append(&header, Cursor::new(bytes))?;
    }
    let bundle = archive.into_inner()?;
    let keys = HashMap::from([("smoke-key".into(), key.verifying_key().to_bytes().to_vec())]);
    verify_model_bundle(Cursor::new(&bundle), &keys, BundleLimits::default())?;
    fs::create_dir_all(&root)?;
    for (path, bytes) in &files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().ok_or("invalid output path")?)?;
        fs::write(path, bytes)?;
    }
    fs::write(root.join("manifest.yaml"), &manifest_bytes)?;
    fs::write(root.join("model.bundle.tar"), &bundle)?;
    fs::write(
        root.join("public-key.txt"),
        format!("{}\n", STANDARD.encode(key.verifying_key().to_bytes())),
    )?;
    let mut resources = json!({"model_source":"https://huggingface.co/onnxmodelzoo/squeezenet1.1-7/resolve/61e525224ad479521059f4586bcacf50ad3627ca/squeezenet1.1-7.onnx","source_revision":"61e525224ad479521059f4586bcacf50ad3627ca","model_sha256":sha(&files[0].1),"model_size_bytes":files[0].1.len(),"bundle_sha256":sha(&bundle),"bundle_size_bytes":bundle.len(),"manifest_sha256":sha(&manifest_bytes),"runtime_sha256":sha(&fs::read(library)?),"runtime_build_info":build,"input":input,"outputs":outputs,"signing_key_id":"smoke-key","test_only_key":true,"trained_or_finetuned":training.is_some(),"training":training,"pretrained_sha256":MODEL_SHA,"input_sha256":sha(&image_bytes),"code_sha256":sha(include_bytes!("open_model_bundle.rs"))});
    if vehicle {
        resources["model_source"] = json!(
            "https://github.com/Megvii-BaseDetection/YOLOX/releases/download/0.1.1rc0/yolox_nano.onnx"
        );
        resources["source_revision"] = json!("0.1.1rc0");
        resources["pretrained_sha256"] =
            json!("c789161ed43c8269fcd4e67c67eeeb4e80c622da2eb296a20bc6007bd18a0b7d");
        resources["preparation_sha256"] = json!(sha(include_bytes!("prepare_vehicle_model.py")));
    } else if ocr {
        resources["model_source"] = json!("https://github.com/sirius-ai/LPRNet_Pytorch");
        resources["source_revision"] = json!("7c97666");
        resources["pretrained_sha256"] =
            json!("d1ca22ca7a251a90702a166c8ad8ce7f05acb39f5ef8055139a33d462716d1ad");
        resources["preparation"] = json!(
            "LPRNet PyTorch weights exported to static ONNX with a 3D-pool compatibility wrapper"
        );
    }
    fs::write(
        root.join("resources.json"),
        base::serde_json::to_vec_pretty(&resources)?,
    )?;
    println!("{}", base::serde_json::to_string_pretty(&resources)?);
    Ok(())
}
