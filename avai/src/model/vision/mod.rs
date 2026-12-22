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
    LicensePlateOcr {
        output: String,
        alphabet: String,
        blank_index: usize,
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
    LicensePlateOcr {
        index: usize,
        output: String,
        slots: usize,
        classes: usize,
        alphabet: String,
        blank_index: usize,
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
        VisionConfig::LicensePlateOcr {
            output,
            alphabet,
            blank_index,
        } => {
            let (index, tensor) = execution
                .outputs
                .iter()
                .enumerate()
                .find(|(_, t)| t.name == output)
                .ok_or_else(invalid_schema)?;
            let shape = tensor.shape.as_slice();
            if manifest.result_schema.name != "gmv.tensor.outputs"
                || manifest.result_schema.version != 1
                || tensor.dtype != "f32"
                || shape.len() != 3
                || shape[0] != 1
                || !(2..=256).contains(&shape[1])
                || !(2..=32).contains(&shape[2])
                || alphabet.chars().count() != shape[1] as usize
                || blank_index >= shape[1] as usize
                || !matches!(alphabet.chars().nth(blank_index), Some('_') | Some('-'))
                || !manifest
                    .capabilities
                    .iter()
                    .any(|c| c == "license_plate.ocr")
            {
                return Err(invalid_schema());
            }
            return Ok(Some(VisionAdapter::LicensePlateOcr {
                index,
                output,
                slots: shape[2] as usize,
                classes: shape[1] as usize,
                alphabet,
                blank_index,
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
    pub(super) fn adapt(
        &self,
        raw: &Value,
        domain_config: Option<&VersionedPayload>,
    ) -> ModelResult<VersionedPayload> {
        let (index, output, rows, threshold, iou_threshold) = match self {
            Self::Classification(adapter) => return adapter.adapt(raw),
            Self::LicensePlateOcr {
                index,
                output,
                slots,
                classes,
                alphabet,
                blank_index,
            } => {
                return adapt_plate_ocr(
                    raw,
                    *index,
                    output,
                    *slots,
                    *classes,
                    alphabet,
                    *blank_index,
                );
            }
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
        for row in data.as_chunks::<6>().0 {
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
        let mut result = json!({
            "schema":schema,"version":1,"task_kind":"vehicle_detection","vehicle_count":items.len(),"items":items
        });
        if let Some(config) = domain_config {
            add_parking_slots(&mut result, config).map_err(|_| {
                ModelError::new("invalid_parking_roi", "invalid parking slot geometry")
            })?;
        }
        Ok(VersionedPayload {
            schema: schema.into(),
            version: 1,
            json: serde_json::to_vec(&result).map_err(|_| invalid())?,
        })
    }
}

type Point = (f64, f64);
const EPS: f64 = 1e-10;

fn cross(a: Point, b: Point, c: Point) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

fn on_segment(a: Point, b: Point, p: Point) -> bool {
    cross(a, b, p).abs() <= EPS
        && p.0 >= a.0.min(b.0) - EPS
        && p.0 <= a.0.max(b.0) + EPS
        && p.1 >= a.1.min(b.1) - EPS
        && p.1 <= a.1.max(b.1) + EPS
}

fn edges(points: &[Point]) -> impl Iterator<Item = (Point, Point)> + '_ {
    points
        .iter()
        .copied()
        .zip(points.iter().copied().cycle().skip(1))
}

fn crosses(a: Point, b: Point, c: Point, d: Point) -> bool {
    cross(a, b, c) * cross(a, b, d) < 0.0 && cross(c, d, a) * cross(c, d, b) < 0.0
}

fn valid_polygon(points: &[Point]) -> bool {
    let n = points.len();
    for (i, (a, b)) in edges(points).enumerate() {
        if cross(a, b, points[(i + 2) % n]).abs() <= EPS {
            return false;
        }
        for (j, (c, d)) in edges(points).enumerate().skip(i + 2) {
            if i == 0 && j == n - 1 {
                continue;
            }
            if crosses(a, b, c, d)
                || on_segment(a, b, c)
                || on_segment(a, b, d)
                || on_segment(c, d, a)
                || on_segment(c, d, b)
            {
                return false;
            }
        }
    }
    true
}

fn boundary(p: Point, poly: &[Point]) -> bool {
    edges(poly).any(|(a, b)| on_segment(a, b, p))
}

fn overlaps(left: &[Point], right: &[Point]) -> bool {
    let inside = |p, poly: &[Point]| !boundary(p, poly) && point_in_polygon(p, poly);
    for (a, b) in edges(left) {
        if inside(a, right) || inside(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0), right) {
            return true;
        }
        for (c, d) in edges(right) {
            if crosses(a, b, c, d) {
                return true;
            }
            // Both polygons have positive winding. Shared boundaries must run in opposite directions.
            if cross(a, b, c).abs() <= EPS
                && cross(a, b, d).abs() <= EPS
                && (b.0 - a.0) * (d.0 - c.0) + (b.1 - a.1) * (d.1 - c.1) > 0.0
                && (a.0.min(b.0).max(c.0.min(d.0)) < a.0.max(b.0).min(c.0.max(d.0))
                    || a.1.min(b.1).max(c.1.min(d.1)) < a.1.max(b.1).min(c.1.max(d.1)))
            {
                return true;
            }
        }
    }
    edges(right)
        .any(|(a, b)| inside(a, left) || inside(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0), left))
}

fn add_parking_slots(result: &mut Value, config: &VersionedPayload) -> Result<(), ()> {
    if config.schema != "parking_roi_v1" || config.version != 1 {
        return Err(());
    }
    use base::sha2::{Digest, Sha256};
    if config.json.len() > 64 * 1024 {
        return Err(());
    }
    let revision = format!("{:x}", Sha256::digest(&config.json));
    let slots = config.json.as_slice();
    let config: Value = serde_json::from_slice(slots).map_err(|_| ())?;
    if config["schema"] != "parking_roi_v1" || config["version"] != 1 {
        return Err(());
    }
    let slots = config["slots"].as_array().ok_or(())?;
    if slots.is_empty() || slots.len() > 1024 {
        return Err(());
    }
    let items = result["items"].as_array().ok_or(())?;
    let mut occupancy = Vec::with_capacity(slots.len());
    let mut polygons: Vec<Vec<Point>> = Vec::with_capacity(slots.len());
    let mut names = HashSet::new();
    let mut assigned = HashSet::new();
    for slot in slots {
        let id = slot["slot_id"]
            .as_str()
            .filter(|id| {
                !id.trim().is_empty() && id.trim() == *id && id.len() <= 64 && names.insert(*id)
            })
            .ok_or(())?;
        let polygon = slot["polygon"].as_array().ok_or(())?;
        if !(3..=64).contains(&polygon.len()) {
            return Err(());
        }
        let mut points = polygon
            .iter()
            .map(|point| {
                let pair = point.as_array().ok_or(())?;
                if pair.len() != 2 {
                    return Err(());
                }
                let x = pair[0].as_f64().ok_or(())?;
                let y = pair[1].as_f64().ok_or(())?;
                if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
                    return Err(());
                }
                Ok((x, y))
            })
            .collect::<Result<Vec<_>, ()>>()?;
        if !valid_polygon(&points) {
            return Err(());
        }
        if edges(&points)
            .map(|(a, b)| a.0 * b.1 - a.1 * b.0)
            .sum::<f64>()
            < 0.0
        {
            points.reverse();
        }
        if polygons.iter().any(|other| overlaps(&points, other)) {
            return Err(());
        }
        let object_ids = items
            .iter()
            .filter_map(|item| {
                let bbox = item["bbox"].as_array()?;
                if bbox.len() != 4 {
                    return None;
                }
                let center = (
                    (bbox[0].as_f64()? + bbox[2].as_f64()?) / 2.0,
                    (bbox[1].as_f64()? + bbox[3].as_f64()?) / 2.0,
                );
                // A centre on a shared edge belongs to the first slot in the calibration.
                ((point_in_polygon(center, &points) || boundary(center, &points))
                    && assigned.insert(item["object_id"].as_u64()?))
                .then(|| item["object_id"].clone())
            })
            .collect::<Vec<_>>();
        polygons.push(points);
        occupancy
            .push(json!({"slot_id":id,"occupied":!object_ids.is_empty(),"object_ids":object_ids}));
    }
    let occupied = occupancy
        .iter()
        .filter(|slot| slot["occupied"] == true)
        .count();
    result["parking_summary"] = json!({"total":slots.len(),"occupied":occupied,"available":slots.len()-occupied,"occupancy_rate":occupied as f64/slots.len() as f64,"calibration_revision":revision});
    result["parking_slots"] = Value::Array(occupancy);
    Ok(())
}

fn point_in_polygon(point: (f64, f64), polygon: &[(f64, f64)]) -> bool {
    let mut inside = false;
    for index in 0..polygon.len() {
        let (x1, y1) = polygon[index];
        let (x2, y2) = polygon[(index + 1) % polygon.len()];
        if ((y1 > point.1) != (y2 > point.1))
            && point.0 < (x2 - x1) * (point.1 - y1) / (y2 - y1) + x1
        {
            inside = !inside;
        }
    }
    inside
}

fn adapt_plate_ocr(
    raw: &Value,
    index: usize,
    output: &str,
    slots: usize,
    classes: usize,
    alphabet: &str,
    blank_index: usize,
) -> ModelResult<VersionedPayload> {
    let invalid = || {
        ModelError::new(
            "model_output_contract_mismatch",
            "invalid license plate OCR output",
        )
    };
    let tensor = &raw["outputs"][index];
    let data = tensor["data"].as_array().ok_or_else(invalid)?;
    if tensor["name"] != output
        || tensor["dtype"] != "f32"
        || tensor["shape"] != json!([1, classes, slots])
        || data.len() != slots * classes
    {
        return Err(invalid());
    }
    let alphabet: Vec<char> = alphabet.chars().collect();
    let mut text = String::new();
    let mut confidence = 1.0_f64;
    let mut previous = blank_index;
    for slot in 0..slots {
        let logits = (0..classes)
            .map(|index| {
                data[index * slots + slot]
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or_else(invalid)
            })
            .collect::<ModelResult<Vec<_>>>()?;
        let (index, max_logit) = logits
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(index, value)| (index, *value))
            .ok_or_else(invalid)?;
        let denominator = logits
            .iter()
            .map(|value| (value - max_logit).exp())
            .sum::<f64>();
        let score = (1.0_f64 / denominator).clamp(0.0, 1.0);
        if index != blank_index && index != previous {
            text.push(*alphabet.get(index).ok_or_else(invalid)?);
            confidence *= score;
        }
        previous = index;
    }
    let schema = "license_plate_ocr_v1";
    Ok(VersionedPayload {
        schema: schema.into(),
        version: 1,
        json: serde_json::to_vec(&json!({"schema":schema,"version":1,"task_kind":"license_plate_ocr","plates":[{"text":text,"confidence":confidence}]})).map_err(|_| invalid())?,
    })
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
            serde_json::from_slice::<Value>(&detector.adapt(raw, None).unwrap().json).unwrap()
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
        assert!(detector.adapt(&raw, None).is_err());
        raw["outputs"][0]["shape"] = json!([1, 3, 5]);
        assert!(detector.adapt(&raw, None).is_err());
    }

    #[test]
    fn vehicle_detection_applies_parking_slot_roi() {
        let detector = VisionAdapter::Vehicle {
            index: 0,
            output: "vehicles".into(),
            rows: 1,
            threshold: 0.3,
            iou_threshold: 0.45,
        };
        let raw = json!({"outputs":[{"name":"vehicles","dtype":"f32","shape":[1,1,6],"data":[0.2,0.2,0.6,0.8,0.9,0]}]});
        let config = VersionedPayload {
            schema: "parking_roi_v1".into(),
            version: 1,
            json: serde_json::to_vec(&json!({
                "schema":"parking_roi_v1","version":1,
                "slots":[{"slot_id":"P01","polygon":[[0.0,0.0],[0.7,0.0],[0.7,0.9],[0.0,0.9]]},
                          {"slot_id":"P02","polygon":[[0.8,0.0],[1.0,0.0],[1.0,1.0],[0.8,1.0]]}]
            }))
            .unwrap(),
        };
        let result: Value =
            serde_json::from_slice(&detector.adapt(&raw, Some(&config)).unwrap().json).unwrap();
        assert_eq!(result["parking_slots"][0]["occupied"], true);
        assert_eq!(result["parking_slots"][0]["object_ids"], json!([1]));
        assert_eq!(result["parking_slots"][1]["occupied"], false);
    }

    #[test]
    fn parking_counts_unique_slots_and_rejects_ambiguous_geometry() {
        let slot = |id: &str, x: f64, end: f64| json!({"slot_id":id,"polygon":[[x,0.0],[end,0.0],[end,1.0],[x,1.0]]});
        let config = |slots: Value| VersionedPayload {
            schema: "parking_roi_v1".into(),
            version: 1,
            json: serde_json::to_vec(&json!({"schema":"parking_roi_v1","version":1,"slots":slots}))
                .unwrap(),
        };
        let a = slot("A", 0.05, 0.35);
        let b = slot("B", 0.55, 0.95);
        let mut result = json!({"items":[{"object_id":1,"bbox":[0.1,0.2,0.2,0.4]},{"object_id":2,"bbox":[0.2,0.6,0.3,0.8]},{"object_id":3,"bbox":[0.4,0.4,0.5,0.6]}]});
        add_parking_slots(&mut result, &config(json!([a, b]))).unwrap();
        assert_eq!(result["parking_slots"][0]["object_ids"], json!([1, 2]));
        assert_eq!(result["parking_summary"]["available"], 1);
        assert_eq!(result["parking_summary"]["occupancy_rate"], 0.5);
        let mut empty = json!({"items":[]});
        add_parking_slots(&mut empty, &config(json!([a, b]))).unwrap();
        assert_eq!(empty["parking_summary"]["available"], 2);
        for invalid in [
            json!([]),
            json!([a, a]),
            json!([a, slot("B", 0.2, 0.5)]),
            json!([a, slot("B", 0.05, 0.35)]),
            json!([slot("A", 0.2, 0.2)]),
            json!([slot("A", 0.3, 1.1)]),
            json!([{"slot_id":"C","polygon":[[0,0],[1,1],[0,1],[1,0]]}]),
        ] {
            assert!(add_parking_slots(&mut result, &config(invalid)).is_err());
        }
        add_parking_slots(
            &mut result,
            &config(json!([slot("A", 0.0, 0.45), slot("B", 0.45, 1.0)])),
        )
        .unwrap();
        assert_eq!(result["parking_slots"][0]["object_ids"], json!([1, 2, 3]));
        assert_eq!(result["parking_summary"]["occupied"], 1);
    }

    #[test]
    fn license_plate_ocr_decodes_greedy_logits() {
        let adapter = VisionAdapter::LicensePlateOcr {
            index: 0,
            output: "plate".into(),
            slots: 3,
            classes: 4,
            alphabet: "AB_1".into(),
            blank_index: 2,
        };
        let raw = json!({"outputs":[{"name":"plate","dtype":"f32","shape":[1,4,3],"data":[4.0,0.0,0.0, 0.0,4.0,0.0, 0.0,0.0,4.0, 0.0,0.0,0.0]}]});
        let result: Value =
            serde_json::from_slice(&adapter.adapt(&raw, None).unwrap().json).unwrap();
        assert_eq!(result["plates"][0]["text"], "AB");
        assert!(result["plates"][0]["confidence"].as_f64().unwrap() > 0.7);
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
