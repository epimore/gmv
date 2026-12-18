use std::collections::HashSet;

use base::{
    serde::Deserialize,
    serde_json::{self, Value, json},
};
use gmv_protocol::avai::v1::VersionedPayload;

use super::{ModelError, ModelPackageManifest, ModelResult};

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct Label {
    label: String,
    display_name: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
enum Scores {
    Logits,
    Probabilities,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(
    crate = "base::serde",
    tag = "task_kind",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum VisionConfig {
    VehicleDetection {
        output: String,
        threshold: f64,
        iou_threshold: f64,
    },
    Classification {
        output: String,
        scores: Scores,
        labels: Vec<Label>,
    },
}

#[derive(Debug, Clone)]
pub(super) enum VisionAdapter {
    Classification(Classification),
    Vehicle {
        index: usize,
        output: String,
        rows: usize,
        threshold: f64,
        iou_threshold: f64,
    },
}

#[derive(Debug, Clone)]
pub(super) struct Classification {
    index: usize,
    output: String,
    shape: Vec<u64>,
    scores: Scores,
    labels: Vec<Label>,
}

fn invalid_schema() -> ModelError {
    ModelError::new(
        "invalid_result_schema",
        "invalid vision mapping in result schema",
    )
}

pub(super) fn adapter(
    manifest: &ModelPackageManifest,
    manifest_sha256: &str,
    schema_bytes: &[u8],
) -> ModelResult<Option<VisionAdapter>> {
    let mut schema: Value = serde_json::from_slice(schema_bytes)
        .map_err(|_| ModelError::new("invalid_result_schema", "invalid result schema JSON"))?;
    let config = if let Some(config) = schema.get_mut("x-gmv-vision") {
        serde_json::from_value(config.take()).map_err(|_| invalid_schema())?
    } else {
        // Only these two immutable smoke packages predate the signed schema extension.
        match manifest_sha256 {
            "22fd7126b5790200a9828f4a34c7590c82da80f0d43b64cc0b981c2dac1926b9"
            | "c1e8095be1690b024b6dc1a56426b8a3e3b47e9d6a708d321e59125d0f967ded" => {
                serde_json::from_str(include_str!("imagenet1k.json"))
                    .map_err(|_| invalid_schema())?
            }
            _ => return Ok(None),
        }
    };
    let execution = manifest.execution.as_ref().ok_or_else(invalid_schema)?;
    let (output, scores, labels) = match config {
        VisionConfig::Classification {
            output,
            scores,
            labels,
        } => (output, scores, labels),
        VisionConfig::VehicleDetection {
            output,
            threshold,
            iou_threshold,
        } => {
            let (index, tensor) = execution
                .outputs
                .iter()
                .enumerate()
                .find(|(_, t)| t.name == output)
                .ok_or_else(invalid_schema)?;
            if manifest.result_schema.name != "gmv.tensor.outputs"
                || manifest.result_schema.version != 1
                || !manifest.capabilities.iter().any(|c| c == "vehicle.detect")
                || tensor.dtype != "f32"
                || !matches!(tensor.shape.as_slice(), [1, 1..=1024, 6])
                || !(0.0..1.0).contains(&threshold)
                || threshold == 0.0
                || !(0.0..1.0).contains(&iou_threshold)
                || iou_threshold == 0.0
            {
                return Err(invalid_schema());
            }
            return Ok(Some(VisionAdapter::Vehicle {
                index,
                output,
                rows: tensor.shape[1] as usize,
                threshold,
                iou_threshold,
            }));
        }
    };
    let (index, tensor) = execution
        .outputs
        .iter()
        .enumerate()
        .find(|(_, tensor)| tensor.name == output)
        .ok_or_else(invalid_schema)?;
    let mut seen = HashSet::new();
    if manifest.result_schema.name != "gmv.tensor.outputs"
        || manifest.result_schema.version != 1
        || tensor.dtype != "f32"
        || !matches!(tensor.shape.as_slice(), [1, _] | [1, _, 1, 1])
        || tensor.shape[1] != labels.len() as u64
        || !(2..=4096).contains(&labels.len())
        || labels.iter().any(|item| {
            item.label.trim().is_empty()
                || item.display_name.trim().is_empty()
                || item.label.len() > 256
                || item.display_name.len() > 256
                || !seen.insert(item.label.trim())
        })
    {
        return Err(invalid_schema());
    }
    Ok(Some(VisionAdapter::Classification(Classification {
        index,
        output,
        shape: tensor.shape.clone(),
        scores,
        labels,
    })))
}

impl Classification {
    pub(super) fn adapt(&self, raw: &Value) -> ModelResult<VersionedPayload> {
        let mismatch = || {
            ModelError::new(
                "model_runtime_contract_mismatch",
                "invalid classification scores",
            )
        };
        let tensor = &raw["outputs"][self.index];
        let data = tensor["data"].as_array().ok_or_else(mismatch)?;
        if tensor["name"] != self.output
            || tensor["dtype"] != "f32"
            || tensor["shape"] != json!(self.shape)
            || data.len() != self.labels.len()
        {
            return Err(mismatch());
        }
        let mut ranked = data
            .iter()
            .enumerate()
            .map(|(id, value)| {
                let score = value
                    .as_f64()
                    .filter(|x| x.is_finite())
                    .ok_or_else(mismatch)?;
                Ok((id, score))
            })
            .collect::<ModelResult<Vec<_>>>()?;
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        match self.scores {
            Scores::Logits => {
                let max = ranked[0].1;
                let sum: f64 = ranked.iter().map(|(_, x)| (x - max).exp()).sum();
                for (_, score) in &mut ranked {
                    *score = (*score - max).exp() / sum;
                }
            }
            Scores::Probabilities => {
                if ranked.iter().any(|(_, x)| !(0.0..=1.0).contains(x))
                    || (ranked.iter().map(|(_, x)| x).sum::<f64>() - 1.0).abs() > 1e-4
                {
                    return Err(mismatch());
                }
            }
        }
        let items = ranked
            .into_iter()
            .take(5)
            .map(|(class_id, confidence)| {
                let class = &self.labels[class_id];
                json!({
                    "class_id": class_id,
                    "label": class.label,
                    "display_name": class.display_name,
                    "confidence": confidence
                })
            })
            .collect::<Vec<_>>();
        let schema = "vision_result_v1";
        let payload = json!({
            "schema": schema,
            "version": 1,
            "task_kind": "classification",
            "items": items
        });
        Ok(VersionedPayload {
            schema: schema.into(),
            version: 1,
            json: serde_json::to_vec(&payload).map_err(|_| mismatch())?,
        })
    }
}

#[derive(Clone)]
struct Vehicle {
    bbox: [f64; 4],
    score: f64,
    class: usize,
}

impl Vehicle {
    fn iou(&self, other: &Self) -> f64 {
        let [x, y, r, b] = self.bbox;
        let [u, v, s, t] = other.bbox;
        let overlap = (r.min(s) - x.max(u)).max(0.) * (b.min(t) - y.max(v)).max(0.);
        overlap / ((r - x) * (b - y) + (s - u) * (t - v) - overlap)
    }
}

impl VisionAdapter {
    pub(super) fn adapt(&self, raw: &Value) -> ModelResult<VersionedPayload> {
        let (index, output, rows, threshold, iou_threshold) = match self {
            Self::Classification(adapter) => return adapter.adapt(raw),
            Self::Vehicle {
                index,
                output,
                rows,
                threshold,
                iou_threshold,
            } => (*index, output, *rows, *threshold, *iou_threshold),
        };
        let invalid = || {
            ModelError::new(
                "model_output_contract_mismatch",
                "invalid vehicle candidates",
            )
        };
        let tensor = &raw["outputs"][index];
        let data = tensor["data"].as_array().ok_or_else(invalid)?;
        if tensor["name"] != output.as_str()
            || tensor["dtype"] != "f32"
            || tensor["shape"] != json!([1, rows, 6])
            || data.len() != rows * 6
        {
            return Err(invalid());
        }
        let mut vehicles = Vec::new();
        for row in data.chunks_exact(6) {
            let mut values = [0.; 6];
            for (dst, src) in values.iter_mut().zip(row) {
                *dst = src.as_f64().filter(|n| n.is_finite()).ok_or_else(invalid)?;
            }
            let [x, y, r, b, score, class] = values;
            if !(0.0..=1.0).contains(&score)
                || class.fract() != 0.
                || !(0.0..=3.0).contains(&class)
                || x >= r
                || y >= b
            {
                return Err(invalid());
            }
            let bbox = [x, y, r, b].map(|v| v.clamp(0., 1.));
            if score >= threshold && bbox[0] < bbox[2] && bbox[1] < bbox[3] {
                vehicles.push(Vehicle {
                    bbox,
                    score,
                    class: class as usize,
                });
            }
        }
        vehicles.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut kept: Vec<Vehicle> = Vec::new();
        for candidate in vehicles {
            if kept.iter().all(|v| v.iou(&candidate) <= iou_threshold) {
                kept.push(candidate)
            }
        }
        let items=kept.iter().enumerate().map(|(i,v)|{
            let (label,name)=[("car","汽车"),("motorcycle","摩托车"),("bus","客车"),("truck","货车")][v.class];
            json!({"object_id":i+1,"label":label,"display_name":name,"confidence":v.score,"bbox":v.bbox})
        }).collect::<Vec<_>>();
        let schema = "vehicle_detection_v1";
        Ok(VersionedPayload{schema:schema.into(),version:1,json:serde_json::to_vec(&json!({
            "schema":schema,"version":1,"task_kind":"vehicle_detection","vehicle_count":items.len(),"items":items
        })).map_err(|_|invalid())?})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vehicle_detection_suppresses_duplicates_and_rejects_invalid_rows() {
        let detector = VisionAdapter::Vehicle {
            index: 0,
            output: "vehicles".into(),
            rows: 3,
            threshold: 0.3,
            iou_threshold: 0.45,
        };
        let mut raw = json!({"outputs":[{"name":"vehicles","dtype":"f32","shape":[1,3,6],"data":[
            0,0,0.5,0.5,0.8,1, -0.1,0,0.5,0.5,0.9,0, 0.5,0.5,1.1,1,0.31,3
        ]}]});
        let result = |raw: &Value| {
            serde_json::from_slice::<Value>(&detector.adapt(raw).unwrap().json).unwrap()
        };
        let value = result(&raw);
        assert_eq!(value["vehicle_count"], 2);
        assert_eq!(value["items"][0]["label"], "car");
        assert_eq!(value["items"][1]["bbox"], json!([0.5, 0.5, 1.0, 1.0]));
        for i in [4, 10, 16] {
            raw["outputs"][0]["data"][i] = json!(0.1);
        }
        assert_eq!(result(&raw)["vehicle_count"], 0);
        raw["outputs"][0]["data"][5] = json!(4);
        assert!(detector.adapt(&raw).is_err());
        raw["outputs"][0]["shape"] = json!([1, 3, 5]);
        assert!(detector.adapt(&raw).is_err());
    }

    #[test]
    fn classification_uses_declared_output_and_score_semantics() {
        let mut adapter = Classification {
            index: 1,
            output: "scores".into(),
            shape: vec![1, 2],
            scores: Scores::Probabilities,
            labels: vec![
                Label {
                    label: "car".into(),
                    display_name: "汽车".into(),
                },
                Label {
                    label: "bus".into(),
                    display_name: "公交车".into(),
                },
            ],
        };
        let mut raw = json!({"outputs":[
            {"name":"embedding","dtype":"f32","shape":[1,2],"data":[100,0]},
            {"name":"scores","dtype":"f32","shape":[1,2],"data":[0.1,0.9]}
        ]});
        let payload = adapter.adapt(&raw).unwrap();
        let result: Value = serde_json::from_slice(&payload.json).unwrap();
        assert_eq!(result["items"][0]["display_name"], "公交车");
        assert_eq!(result["items"][0]["confidence"], 0.9);
        for invalid in [
            json!([0.2, 0.3]),
            json!([-0.1, 1.1]),
            json!([1.0]),
            json!([null, 1.0]),
        ] {
            raw["outputs"][1]["data"] = invalid;
            assert!(adapter.adapt(&raw).is_err());
        }
        adapter.scores = Scores::Logits;
        raw["outputs"][1]["data"] = json!([10000, 10000]);
        let result: Value = serde_json::from_slice(&adapter.adapt(&raw).unwrap().json).unwrap();
        assert_eq!(result["items"][0]["class_id"], 0);
        assert_eq!(result["items"][0]["confidence"], 0.5);
        raw["outputs"][1]["shape"] = json!([2, 1]);
        assert!(adapter.adapt(&raw).is_err());
    }
}
