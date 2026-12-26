use std::process::Command;

use base::{bytes::Bytes, serde_json::Value};
use gmv_protocol::stream::v1::{DecodedVideoSample, EncodedVideoSample, VideoPlane};

use super::*;

const FRAME_WIDTH: u32 = 64;
const FRAME_HEIGHT: u32 = 48;

fn temporal() -> TemporalInputContract {
    TemporalInputContract {
        modes: vec![
            TemporalInputMode::EncodedAccessUnits,
            TemporalInputMode::DecodedFrames,
        ],
        frames_per_second: 25,
        window_frames: 4,
        stride_frames: 2,
        max_frame_interval_ms: 60,
    }
}

fn input(mode: VideoInputMode) -> Input {
    Input {
        mode,
        demand: FrameDemand {
            mode: mode as i32,
            accepted_codecs: vec![VideoCodec::H264 as i32, VideoCodec::H265 as i32],
            max_width: FRAME_WIDTH,
            max_height: FRAME_HEIGHT,
            max_payload_bytes: 128 * 1024,
            ..Default::default()
        },
        input_generation: 3,
        subscription_generation: 4,
        last_sequence: None,
        decoder: None,
        encoded_format: None,
        last_dts: None,
        gaps: 0,
        lost_samples: 0,
    }
}

fn sample(sequence: u64, pts: i64, payload: Bytes, format: video_sample::Format) -> VideoSample {
    let now = now_epoch_ms();
    VideoSample {
        version: 1,
        input_generation: 3,
        subscription_generation: 4,
        sequence,
        pts: Some(pts),
        time_base: Some(VideoTimeBase {
            numerator: 1,
            denominator: 90_000,
        }),
        observed_at_epoch_ms: now,
        expires_at_epoch_ms: now + 5000,
        payload_length: payload.len() as u32,
        payload,
        format: Some(format),
        ..Default::default()
    }
}

fn pixels(sequence: u64, pts: i64, payload: Bytes) -> VideoSample {
    sample(
        sequence,
        pts,
        payload,
        video_sample::Format::Decoded(DecodedVideoSample {
            width: FRAME_WIDTH,
            height: FRAME_HEIGHT,
            pixel_format: VideoPixelFormat::Rgb24 as i32,
            color_space: "rgb".into(),
            color_range: "full".into(),
            planes: vec![VideoPlane {
                offset: 0,
                stride: FRAME_WIDTH * 3,
            }],
        }),
    )
}

fn windows_at(
    frames: impl IntoIterator<Item = (i64, RuntimeVideoFrame)>,
    windows: &mut Windows,
) -> Vec<i64> {
    frames
        .into_iter()
        .filter_map(|(pts, frame)| windows.push(pts, frame).1.map(|window| window.start_pts_us))
        .collect()
}

#[test]
fn decoded_windows_stop_at_a_gap_and_reject_bad_metadata() {
    for split in [false, true] {
        let mut windows = Windows::new(&temporal());
        let mut input = input(VideoInputMode::DecodedFrames);
        let mut starts = Vec::new();
        for index in 0..10 {
            let mut sample = pixels(
                index + 1,
                index as i64 * 3600,
                Bytes::from(vec![index as u8; 64 * 48 * 3]),
            );
            if split && index == 5 {
                sample.gap_reason = VideoGapReason::UpstreamLoss as i32;
            }
            let frames = input.accept(sample, &mut windows).unwrap();
            starts.extend(windows_at(frames, &mut windows));
        }
        assert_eq!(
            starts,
            if split {
                vec![0, 200_000]
            } else {
                vec![0, 80_000, 160_000, 240_000]
            }
        );
    }

    for (fault, expected) in [
        ("stride", "invalid_video_sample"),
        ("offset", "invalid_video_sample"),
        ("length", "invalid_video_sample"),
        ("generation", "stale_input_generation"),
        ("format", "unsupported_pixel_format"),
        ("gap", "invalid_video_sample"),
    ] {
        let mut malformed = pixels(1, 0, Bytes::from(vec![0; 64 * 48 * 3]));
        let Some(video_sample::Format::Decoded(layout)) = malformed.format.as_mut() else {
            unreachable!()
        };
        match fault {
            "stride" => layout.planes[0].stride -= 1,
            "offset" => layout.planes[0].offset = u32::MAX,
            "length" => malformed.payload_length -= 1,
            "generation" => malformed.subscription_generation -= 1,
            "format" => layout.pixel_format = i32::MAX,
            "gap" => malformed.gap_reason = i32::MAX,
            _ => unreachable!(),
        }
        assert_eq!(
            input(VideoInputMode::DecodedFrames)
                .accept(malformed, &mut Windows::new(&temporal()))
                .unwrap_err()
                .code,
            expected
        );
    }
}

struct TestFile(std::path::PathBuf);

impl Drop for TestFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            eprintln!("failed to remove video fixture: {error}");
        }
    }
}

fn video_fixture(
    codec: VideoCodec,
    frames: usize,
    b_frames: u8,
    dimensions: (u32, u32),
) -> (Vec<VideoSample>, Vec<u8>) {
    let file = TestFile(std::env::temp_dir().join(format!(
        "gmv-video-{}-{}.ts",
        std::process::id(),
        uuid::Uuid::new_v4()
    )));
    let encoder = if codec == VideoCodec::H264 {
        "libx264"
    } else {
        "libx265"
    };
    let options = if codec == VideoCodec::H264 {
        "-x264-params"
    } else {
        "-x265-params"
    };
    let settings = if codec == VideoCodec::H264 {
        format!("keyint=5:bframes={b_frames}:b-adapt=0:scenecut=0:repeat-headers=1")
    } else {
        format!(
            "keyint=5:bframes={b_frames}:b-adapt=0:scenecut=0:repeat-headers=1:open-gop=0:pools=none:frame-threads=1:log-level=error"
        )
    };
    let ffmpeg = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size={}x{}:rate=25", dimensions.0, dimensions.1),
            "-frames:v",
            &frames.to_string(),
            "-c:v",
            encoder,
            "-threads",
            "1",
            "-g",
            "5",
            "-bf",
            &b_frames.to_string(),
            options,
            &settings,
            "-f",
            "mpegts",
        ])
        .arg(&file.0)
        .output()
        .unwrap();
    assert!(
        ffmpeg.status.success(),
        "{}",
        String::from_utf8_lossy(&ffmpeg.stderr)
    );

    let ffprobe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_data",
        ])
        .arg(&file.0)
        .output()
        .unwrap();
    assert!(ffprobe.status.success());
    let metadata: Value = base::serde_json::from_slice(&ffprobe.stdout).unwrap();
    let packets = metadata["packets"].as_array().unwrap();
    assert_eq!(packets.len(), frames);
    let samples = packets
        .iter()
        .enumerate()
        .map(|(index, packet)| {
            let data: Vec<u8> = packet["data"]
                .as_str()
                .unwrap()
                .lines()
                .filter_map(|line| {
                    let (_, hex) = line.split_once(": ")?;
                    Some(hex.split("  ").next().unwrap())
                })
                .flat_map(str::split_ascii_whitespace)
                .flat_map(|word| {
                    word.as_bytes().as_chunks::<2>().0.iter().map(|pair| {
                        u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()
                    })
                })
                .collect();
            assert_eq!(
                data.len(),
                packet["size"].as_str().unwrap().parse::<usize>().unwrap()
            );
            let random_access = packet["flags"].as_str().unwrap().contains('K');
            sample(
                index as u64 + 1,
                packet["pts"].as_i64().unwrap(),
                data.clone().into(),
                video_sample::Format::Encoded(EncodedVideoSample {
                    codec: codec as i32,
                    bitstream_format: VideoBitstreamFormat::AnnexB as i32,
                    parameter_revision: 1,
                    // Each random access packet in this fixture repeats the parameter NALs.
                    parameter_sets: if random_access {
                        extract_parameter_sets(codec, &data)
                    } else {
                        Bytes::new()
                    },
                    random_access,
                    dts: packet["dts"].as_i64().unwrap(),
                    ..Default::default()
                }),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        b_frames == 0 || samples.windows(2).any(|pair| pair[1].pts < pair[0].pts),
        "fixture must contain reordered PTS"
    );

    let reference = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
        .arg(&file.0)
        .args([
            "-map", "0:v:0", "-threads", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "-",
        ])
        .output()
        .unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    (samples, reference.stdout)
}

fn extract_parameter_sets(codec: VideoCodec, data: &[u8]) -> Bytes {
    let mut bytes = Vec::new();
    let starts = data
        .windows(3)
        .enumerate()
        .filter_map(|(i, start)| (start == [0, 0, 1]).then_some(i))
        .collect::<Vec<_>>();
    for (index, start) in starts.iter().copied().enumerate() {
        let next = starts.get(index + 1).copied().unwrap_or(data.len());
        let nal = &data[start + 3..next];
        if nal.first().is_some_and(|header| match codec {
            VideoCodec::H264 => matches!(header & 31, 7 | 8),
            VideoCodec::H265 => matches!((header >> 1) & 63, 32..=34),
            VideoCodec::Unspecified => false,
        }) {
            bytes.extend_from_slice(&[0, 0, 0, 1]);
            bytes.extend_from_slice(nal);
        }
    }
    assert!(!bytes.is_empty());
    bytes.into()
}

fn decode_fixture(codec: VideoCodec, gap: bool) -> (Vec<Window>, Vec<Window>) {
    let (samples, rgb) = video_fixture(
        codec,
        10,
        if gap { 0 } else { 2 },
        (FRAME_WIDTH, FRAME_HEIGHT),
    );
    let first_pts = pts_to_us(
        samples[0].pts.unwrap(),
        samples[0].time_base.as_ref().unwrap(),
    )
    .unwrap();
    let frame_bytes = (FRAME_WIDTH * FRAME_HEIGHT * 3) as usize;
    let mut windows = Windows::new(&temporal());
    let mut a = input(VideoInputMode::EncodedAccessUnits);
    let mut a_windows = Vec::new();
    let mut decoded = Vec::new();
    for (index, mut sample) in samples.iter().cloned().enumerate() {
        if gap && index == 5 {
            sample.gap_reason = VideoGapReason::UpstreamLoss as i32;
        }
        if gap && index >= 5 {
            sample.sequence += 1;
        }
        for (pts, frame) in a.accept(sample, &mut windows).unwrap() {
            decoded.extend_from_slice(&frame.rgb24);
            a_windows.extend(windows.push(pts, frame).1);
        }
    }
    // Drain the finite reference fixture at EOF.
    let clock = samples[0].time_base.as_ref().unwrap();
    for frame in a.decoder.as_mut().unwrap().finish().unwrap() {
        let (pts, frame) = convert(frame, clock).unwrap();
        decoded.extend_from_slice(&frame.rgb24);
        a_windows.extend(windows.push(pts, frame).1);
    }

    let expected_indices: &[usize] = if gap { &[0, 5] } else { &[0, 2, 4, 6] };
    let mut b = input(VideoInputMode::DecodedFrames);
    let mut windows = Windows::new(&temporal());
    let mut b_windows = Vec::new();
    for (index, frame) in rgb.chunks_exact(frame_bytes).enumerate() {
        let mut sample = pixels(
            index as u64 + 1,
            samples[0].pts.unwrap() + index as i64 * 3600,
            Bytes::copy_from_slice(frame),
        );
        if gap && index == 5 {
            sample.gap_reason = VideoGapReason::UpstreamLoss as i32;
        }
        for (pts, frame) in b.accept(sample, &mut windows).unwrap() {
            b_windows.extend(windows.push(pts, frame).1);
        }
    }
    assert_eq!(a_windows.len(), expected_indices.len());
    assert_eq!(b_windows.len(), expected_indices.len());
    for ((a, b), &index) in a_windows.iter().zip(&b_windows).zip(expected_indices) {
        assert_eq!(a.start_pts_us, first_pts + index as i64 * 40_000);
        assert_eq!(a.start_pts_us, b.start_pts_us);
        assert_eq!(a.end_pts_us, b.end_pts_us);
        for (a, b) in a.frames.iter().zip(&b.frames) {
            assert_eq!(a.rgb24, b.rgb24);
        }
    }
    if !gap {
        assert_eq!(decoded, rgb, "{codec:?} pixel comparison");
    }
    println!(
        "{codec:?}, gap={gap}: {} windows, maximum compared RGB24 delta 0",
        a_windows.len()
    );
    (a_windows, b_windows)
}

#[test]
#[ignore = "requires FFmpeg and ffprobe with libx264 and libx265"]
fn real_h264_h265_decode_and_window_order() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        for gap in [false, true] {
            decode_fixture(codec, gap);
        }
    }
}

#[path = "../../fixtures/onnx_cpu/temporal_package.rs"]
mod temporal_package;

#[tokio::test]
#[ignore = "requires FFmpeg, ffprobe and ONNX Runtime 1.28.0"]
async fn real_video_windows_match_onnx_reference_in_both_modes() {
    use crate::model::{
        ModelRepository, OnnxCpuProvider, PackagePolicy, RuntimeProvider, verify_package,
    };

    let library = std::env::var_os("AVAI_TEST_ORT_LIBRARY").expect("set AVAI_TEST_ORT_LIBRARY");
    let provider = OnnxCpuProvider::initialize_for_test(library, Default::default()).unwrap();
    let root = std::env::temp_dir().join(format!("avai-video-oracle-{}", uuid::Uuid::new_v4()));
    let stage = root.join("stage");
    temporal_package::write_temporal_package(&stage, 25, FRAME_WIDTH, FRAME_HEIGHT);
    let policy = PackagePolicy {
        available_runtimes: ["onnx-cpu".into()].into(),
        allowed_result_schemas: [("gmv.tensor.outputs".into(), 1)].into(),
        approved_spdx: ["Apache-2.0".into()].into(),
        trusted_signing_keys: [("test-key".into(), temporal_package::public_key())].into(),
        max_memory_mb: 1024,
        ..Default::default()
    };
    let model = verify_package(&stage, &policy).unwrap();
    let repository = ModelRepository::open(&root.join("model.db"), &root.join("models"))
        .await
        .unwrap();
    let installed = repository.install(&model, 1).await.unwrap();
    let context = || RuntimeCallContext {
        deadline: Instant::now() + Duration::from_secs(10),
        cancellation: CancellationToken::new(),
    };
    let runtime = provider.preload(&installed, context()).await.unwrap();
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        for gap in [false, true] {
            let (a, b) = decode_fixture(codec, gap);
            let mut outputs = Vec::new();
            let start = Instant::now();
            for (a, b) in a.iter().zip(&b) {
                let reference = b
                    .frames
                    .iter()
                    .zip([-3, -1, 1, 3])
                    .map(|(frame, weight)| {
                        let pixels = image::RgbImage::from_raw(
                            frame.width,
                            frame.height,
                            frame.rgb24.to_vec(),
                        )
                        .unwrap();
                        let rgb = image::imageops::resize(
                            &pixels,
                            1,
                            1,
                            image::imageops::FilterType::Triangle,
                        );
                        i32::from(rgb.get_pixel(0, 0)[0]) * weight
                    })
                    .sum::<i32>();
                for window in [a, b] {
                    let output = runtime
                        .infer_video(&window.frames, context())
                        .await
                        .unwrap();
                    let value: Value = base::serde_json::from_slice(&output.output).unwrap();
                    let actual = value["outputs"][0]["data"][0].as_f64().unwrap();
                    assert!((actual - f64::from(reference)).abs() <= 0.00001);
                }
                outputs.push(reference);
            }
            println!(
                "{codec:?}, gap={gap}: A/B outputs {outputs:?}, abs tolerance 0.00001, elapsed {:?}",
                start.elapsed()
            );
        }
    }
    drop(runtime);
    repository.close().await;
    provider.close_and_wait().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires FFmpeg and ffprobe with libx264 and libx265"]
fn real_video_parameter_and_resolution_change_resets_windows() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        let (before, _) = video_fixture(codec, 5, 0, (FRAME_WIDTH, FRAME_HEIGHT));
        let (mut after, _) = video_fixture(codec, 5, 0, (48, 32));
        for sample in &mut after {
            sample.sequence += 5;
            *sample.pts.as_mut().unwrap() += 5 * 3600;
            let Some(video_sample::Format::Encoded(encoded)) = sample.format.as_mut() else {
                unreachable!()
            };
            encoded.parameter_revision += 1;
            encoded.dts += 5 * 3600;
        }
        let mut decoder = input(VideoInputMode::EncodedAccessUnits);
        let mut windows = Windows::new(&temporal());
        let mut observations = Vec::new();
        for sample in before.into_iter().chain(after) {
            for (pts, frame) in decoder.accept(sample, &mut windows).unwrap() {
                if let Some(window) = windows.push(pts, frame).1 {
                    observations.push((
                        window.start_pts_us,
                        window.frames[0].width,
                        window.frames[0].height,
                    ));
                    assert!(
                        window
                            .frames
                            .iter()
                            .all(|frame| frame.width == window.frames[0].width
                                && frame.height == window.frames[0].height)
                    );
                }
            }
        }
        assert_eq!(observations.len(), 2, "{codec:?}");
        assert_eq!(
            observations[0],
            (observations[0].0, FRAME_WIDTH, FRAME_HEIGHT)
        );
        assert_eq!(observations[1], (observations[0].0 + 200_000, 48, 32));
    }
}

#[tokio::test]
async fn video_cancellation_cas_fences_first_input_and_late_inference() {
    let path =
        TestFile(std::env::temp_dir().join(format!("avai-cancel-{}.db", uuid::Uuid::new_v4())));
    let repository = TaskRepository::open(&path.0).await.unwrap();
    let now = now_epoch_ms();
    for (task_id, started) in [("before-first-frame", false), ("during-inference", true)] {
        repository
            .insert_nonterminal_task_for_test(task_id)
            .await
            .unwrap();
        if started {
            repository
                .claim(task_id, b"binding", now)
                .await
                .unwrap()
                .unwrap();
        }
        let stopped = repository
            .stop_video_task(task_id, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped.state, AiTaskState::Cancelling);
        assert!(stopped.terminal_at_ms.is_none());
        assert!(
            repository
                .confirm_video_release(task_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            repository
                .claim(task_id, b"binding", now)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !repository
                .record_video_window(task_id, &AiTaskResult::default(), now)
                .await
                .unwrap()
        );
        assert!(
            repository
                .succeed(
                    task_id,
                    InferenceOutput {
                        result: AiTaskResult::default()
                    },
                    now
                )
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            repository
                .stop_video_task(task_id, true)
                .await
                .unwrap()
                .unwrap()
                .state,
            AiTaskState::Cancelling
        );
        if started {
            repository.video_execution_stopped(task_id).await.unwrap();
        }
    }
    repository.close().await;
    let repository = TaskRepository::open(&path.0).await.unwrap();
    repository.recover_interrupted().await.unwrap();
    for task_id in ["before-first-frame", "during-inference"] {
        let saved = repository.get(task_id).await.unwrap().unwrap();
        assert_eq!(saved.state, AiTaskState::Releasing);
        assert!(saved.terminal_at_ms.is_none());
        let done = repository
            .confirm_video_release(task_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.state, AiTaskState::Cancelled);
        assert!(done.terminal_at_ms.is_some());
        assert!(
            repository
                .confirm_video_release(task_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !repository
                .record_video_window(task_id, &AiTaskResult::default(), now)
                .await
                .unwrap()
        );
    }
    repository.close().await;
}

#[tokio::test]
async fn video_submission_fence_and_finite_window_success_have_one_winner() {
    let path =
        TestFile(std::env::temp_dir().join(format!("avai-video-cas-{}.db", uuid::Uuid::new_v4())));
    let repository = TaskRepository::open(&path.0).await.unwrap();
    let now = now_epoch_ms();
    let request = |task_id: &str| CreateTaskRequest {
        task_id: task_id.into(),
        route_id: format!("route-{task_id}"),
        operation: Some(gmv_protocol::common::v1::OperationRef {
            operation_id: task_id.into(),
            idempotency_key: task_id.into(),
        }),
        capability: "video.test".into(),
        ..Default::default()
    };
    assert!(
        repository
            .fence_video_submission("abandoned")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        repository
            .insert_or_get(&request("abandoned"), "hash", now)
            .await
            .err()
            .unwrap()
            .code,
        "task_submission_fenced"
    );
    repository.close().await;
    let repository = TaskRepository::open(&path.0).await.unwrap();
    assert!(repository.get("abandoned").await.unwrap().is_none());
    assert!(
        repository
            .snapshot_resources(&NodeIdentity::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(repository.nonterminal_task_count().await.unwrap(), 0);
    assert_eq!(
        repository
            .insert_or_get(&request("abandoned"), "hash", now)
            .await
            .err()
            .unwrap()
            .code,
        "task_submission_fenced"
    );

    repository
        .insert_or_get(&request("finite"), "hash", now)
        .await
        .unwrap();
    assert!(
        repository
            .fence_video_submission("finite")
            .await
            .unwrap()
            .is_some()
    );
    repository
        .claim("finite", b"binding", now)
        .await
        .unwrap()
        .unwrap();
    let result = AiTaskResult {
        completed_at_epoch_ms: now,
        ..Default::default()
    };
    repository
        .succeed(
            "finite",
            InferenceOutput {
                result: result.clone(),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
    let observed = repository
        .stop_video_task("finite", false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.state, AiTaskState::Succeeded);
    assert_eq!(observed.result, Some(result));
    assert!(
        repository
            .confirm_video_release("finite")
            .await
            .unwrap()
            .is_none()
    );
    repository.close().await;
}

#[test]
fn live_input_rejects_image_only_models_mode_mismatch_and_oversized_frames() {
    let dir = std::env::temp_dir().join(format!("avai-video-contract-{}", uuid::Uuid::new_v4()));
    let mut execution =
        temporal_package::write_temporal_package(&dir, 25, FRAME_WIDTH, FRAME_HEIGHT)
            .execution
            .unwrap();
    let mut demand = input(VideoInputMode::DecodedFrames).demand;
    demand.max_frames_per_second = 25;
    demand.max_payload_bytes = FRAME_WIDTH * FRAME_HEIGHT * 3;
    assert!(checked_mode(&demand, &execution.input).is_ok());

    let temporal = execution.input.temporal.as_mut().unwrap();
    temporal.modes = vec![TemporalInputMode::EncodedAccessUnits];
    assert_eq!(
        checked_mode(&demand, &execution.input).unwrap_err().code,
        "model_input_contract_mismatch"
    );

    execution.input.temporal = None;
    assert_eq!(
        checked_mode(&demand, &execution.input).unwrap_err().code,
        "model_input_contract_mismatch"
    );

    let mut decoded = input(VideoInputMode::DecodedFrames);
    decoded.demand.max_payload_bytes = demand.max_payload_bytes - 1;
    let sample = pixels(
        1,
        0,
        Bytes::from(vec![0; demand.max_payload_bytes as usize]),
    );
    assert_eq!(
        decoded
            .accept(sample, &mut Windows::new(&super::tests::temporal()))
            .unwrap_err()
            .code,
        "invalid_video_sample"
    );
    std::fs::remove_dir_all(dir).unwrap();
}
