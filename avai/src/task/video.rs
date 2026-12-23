use std::collections::VecDeque;

use base::{
    net::{local_stream::ManagedLocalStream, transport::MessageTransport},
    tokio::{self, time::timeout},
};
use gmv_model_package::{ExecutionInput, TemporalInputContract, TemporalInputMode};
use gmv_protocol::{
    avai::v1::VideoWindowObservation,
    stream::v1::{
        CaptureTimeConfidence, FrameDemand, FrameSubscriptionKey, LiveStreamRef, LocalFrameMessage,
        OpenLocalFrames, VideoBitstreamFormat, VideoCodec, VideoGapReason, VideoInputMode,
        VideoPixelFormat, VideoSample, VideoTimeBase, frame_consumer_client::FrameConsumerClient,
        local_frame_message, video_sample,
    },
};
use gmv_video_decode::{RgbFrame, VideoDecoder};
use tonic::{Code, Status, transport::Channel};

use super::{execution::WorkerContext, provider::CapturedExecution, *};
use crate::model::RuntimeVideoFrame;

const VIDEO_TIMEOUT: Duration = Duration::from_secs(7);

enum VideoReceiver {
    Rpc(Box<tonic::Streaming<VideoSample>>),
    Local(Box<ManagedLocalStream>),
}

impl VideoReceiver {
    async fn receive(&mut self) -> Result<Option<VideoSample>, TaskError> {
        match self {
            Self::Rpc(stream) => stream.message().await.map_err(transport_error),
            Self::Local(stream) => {
                let message = stream.receive().await.map_err(|_| {
                    TaskError::new(
                        "video_transport_unavailable",
                        "local video connection closed",
                    )
                })?;
                let packet =
                    LocalFrameMessage::decode(message.payload).map_err(|_| invalid_sample())?;
                match packet.content {
                    Some(local_frame_message::Content::Sample(sample)) => Ok(Some(sample)),
                    Some(local_frame_message::Content::End(end)) => {
                        end.error.map_or(Ok(None), |error| {
                            Err(transport_error(Status::unknown(error.code)))
                        })
                    }
                    None => Err(invalid_sample()),
                }
            }
        }
    }
}

struct Input {
    mode: VideoInputMode,
    demand: FrameDemand,
    input_generation: u64,
    subscription_generation: u64,
    last_sequence: Option<u64>,
    decoder: Option<VideoDecoder>,
    encoded_format: Option<(VideoCodec, u64, u32, u32)>,
    last_dts: Option<i64>,
    gaps: u64,
    lost_samples: u64,
}

struct Window {
    frames: Vec<RuntimeVideoFrame>,
    start_pts_us: i64,
    end_pts_us: i64,
}

struct Windows {
    samples: VecDeque<(i64, RuntimeVideoFrame)>,
    last: Option<(i64, u32, u32)>,
    size: usize,
    stride: usize,
    min_interval: i64,
    max_interval: i64,
}

impl Windows {
    fn new(contract: &TemporalInputContract) -> Self {
        Self {
            samples: VecDeque::with_capacity(contract.window_frames as usize),
            last: None,
            size: contract.window_frames as usize,
            stride: contract.stride_frames as usize,
            min_interval: 500_000 / i64::from(contract.frames_per_second),
            max_interval: i64::from(contract.max_frame_interval_ms) * 1000,
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.last = None;
    }

    fn push(&mut self, pts: i64, frame: RuntimeVideoFrame) -> (bool, Option<Window>) {
        let reset = self.last.is_some_and(|(last_pts, width, height)| {
            pts.saturating_sub(last_pts) < self.min_interval
                || pts.saturating_sub(last_pts) > self.max_interval
                || (width, height) != (frame.width, frame.height)
        });
        if reset {
            self.clear();
        }
        self.last = Some((pts, frame.width, frame.height));
        self.samples.push_back((pts, frame));
        if self.samples.len() < self.size {
            return (reset, None);
        }
        let start_pts_us = self.samples[0].0;
        let frames = self
            .samples
            .iter()
            .map(|(_, frame)| frame.clone())
            .collect();
        self.samples.drain(..self.stride);
        (
            reset,
            Some(Window {
                frames,
                start_pts_us,
                end_pts_us: pts,
            }),
        )
    }
}

impl Input {
    fn accept(
        &mut self,
        sample: VideoSample,
        windows: &mut Windows,
    ) -> Result<Vec<(i64, RuntimeVideoFrame)>, TaskError> {
        if sample.version != 1
            || sample.input_generation != self.input_generation
            || sample.subscription_generation != self.subscription_generation
            || sample.sequence == 0
        {
            return Err(TaskError::new(
                "stale_input_generation",
                "video sample version or generation mismatch",
            ));
        }
        if VideoGapReason::try_from(sample.gap_reason).is_err()
            || CaptureTimeConfidence::try_from(sample.capture_time_confidence).is_err()
            || sample.payload.is_empty()
            || sample.payload.len() != sample.payload_length as usize
            || sample.payload_length > self.demand.max_payload_bytes
            || sample.observed_at_epoch_ms > sample.expires_at_epoch_ms
        {
            return Err(invalid_sample());
        }
        let expected = self
            .last_sequence
            .and_then(|sequence| sequence.checked_add(1));
        if expected.is_some_and(|expected| sample.sequence < expected) {
            return Err(TaskError::new(
                "stale_video_sample",
                "video sequence did not advance",
            ));
        }
        self.last_sequence = Some(sample.sequence);
        let lost = expected.map_or(0, |expected| sample.sequence - expected);
        self.lost_samples = self.lost_samples.saturating_add(lost);
        if lost != 0 || sample.gap_reason != 0 {
            self.reset(windows);
        }
        if sample.expires_at_epoch_ms <= now_epoch_ms() {
            self.reset(windows);
            self.lost_samples = self.lost_samples.saturating_add(1);
            return Ok(Vec::new());
        }
        let pts = sample.pts.ok_or_else(invalid_sample)?;
        let clock = sample
            .time_base
            .as_ref()
            .filter(|clock| clock.numerator > 0 && clock.denominator > 0)
            .ok_or_else(invalid_sample)?;
        match (self.mode, sample.format) {
            (VideoInputMode::EncodedAccessUnits, Some(video_sample::Format::Encoded(encoded))) => {
                let codec = VideoCodec::try_from(encoded.codec)
                    .ok()
                    .filter(|codec| {
                        matches!(codec, VideoCodec::H264 | VideoCodec::H265)
                            && self.demand.accepted_codecs.contains(&(*codec as i32))
                    })
                    .ok_or_else(|| {
                        TaskError::new(
                            "unsupported_video_codec",
                            "encoded video codec was not negotiated",
                        )
                    })?;
                if encoded.bitstream_format != VideoBitstreamFormat::AnnexB as i32
                    || encoded.parameter_revision == 0
                    || encoded.parameter_sets.len() > 64 * 1024
                    || (!sample.payload.starts_with(&[0, 0, 1])
                        && !sample.payload.starts_with(&[0, 0, 0, 1]))
                {
                    return Err(invalid_sample());
                }
                let format = (
                    codec,
                    encoded.parameter_revision,
                    clock.numerator,
                    clock.denominator,
                );
                if self
                    .encoded_format
                    .replace(format)
                    .is_some_and(|previous| previous != format)
                    || self.last_dts.is_some_and(|previous| encoded.dts < previous)
                {
                    self.reset(windows);
                }
                self.last_dts = Some(encoded.dts);
                let parameters = if self.decoder.is_none() {
                    if !encoded.random_access || encoded.parameter_sets.is_empty() {
                        return Ok(Vec::new());
                    }
                    let decoder = VideoDecoder::new(
                        codec,
                        (clock.numerator, clock.denominator),
                        self.demand.max_width,
                        self.demand.max_height,
                    )
                    .map_err(|_| {
                        TaskError::new(
                            "video_decoder_unavailable",
                            "video decoder initialization failed",
                        )
                    })?;
                    self.decoder = Some(decoder);
                    encoded.parameter_sets.as_ref()
                } else {
                    &[]
                };
                let result = self.decoder.as_mut().expect("decoder initialized").decode(
                    &sample.payload,
                    parameters,
                    pts,
                    encoded.dts,
                );
                match result {
                    Ok(frames) => frames
                        .into_iter()
                        .map(|frame| convert(frame, clock))
                        .collect(),
                    Err(_) => {
                        self.reset(windows);
                        Ok(Vec::new())
                    }
                }
            }
            (VideoInputMode::DecodedFrames, Some(video_sample::Format::Decoded(layout))) => {
                if layout.pixel_format != VideoPixelFormat::Rgb24 as i32
                    || layout.color_space != "rgb"
                    || layout.color_range != "full"
                {
                    return Err(TaskError::new(
                        "unsupported_pixel_format",
                        "video pixel format was not negotiated",
                    ));
                }
                let stride = layout.width.checked_mul(3).ok_or_else(invalid_sample)?;
                let len = stride
                    .checked_mul(layout.height)
                    .ok_or_else(invalid_sample)?;
                if !(1..=self.demand.max_width).contains(&layout.width)
                    || !(1..=self.demand.max_height).contains(&layout.height)
                    || len != sample.payload_length
                    || !matches!(layout.planes.as_slice(), [plane] if plane.offset == 0 && plane.stride == stride)
                {
                    return Err(invalid_sample());
                }
                Ok(vec![(
                    pts_to_us(pts, clock)?,
                    RuntimeVideoFrame {
                        rgb24: sample.payload,
                        width: layout.width,
                        height: layout.height,
                    },
                )])
            }
            _ => Err(TaskError::new(
                "unsupported_video_mode",
                "video sample mode was not negotiated",
            )),
        }
    }

    fn reset(&mut self, windows: &mut Windows) {
        self.decoder = None;
        self.last_dts = None;
        windows.clear();
        self.gaps = self.gaps.saturating_add(1);
    }
}

fn pts_to_us(pts: i64, clock: &VideoTimeBase) -> Result<i64, TaskError> {
    i64::try_from(
        i128::from(pts) * i128::from(clock.numerator) * 1_000_000 / i128::from(clock.denominator),
    )
    .map_err(|_| invalid_sample())
}

fn convert(frame: RgbFrame, clock: &VideoTimeBase) -> Result<(i64, RuntimeVideoFrame), TaskError> {
    Ok((
        pts_to_us(frame.pts, clock)?,
        RuntimeVideoFrame {
            rgb24: frame.pixels,
            width: frame.width,
            height: frame.height,
        },
    ))
}

fn invalid_sample() -> TaskError {
    TaskError::new(
        "invalid_video_sample",
        "video payload, timestamps, or frame layout are invalid",
    )
}

fn checked_mode(
    demand: &FrameDemand,
    contract: &ExecutionInput,
) -> Result<VideoInputMode, TaskError> {
    let mode = VideoInputMode::try_from(demand.mode).ok();
    let signed = match mode {
        Some(VideoInputMode::EncodedAccessUnits) => TemporalInputMode::EncodedAccessUnits,
        Some(VideoInputMode::DecodedFrames) => TemporalInputMode::DecodedFrames,
        _ => {
            return Err(TaskError::new(
                "unsupported_video_mode",
                "unknown video mode",
            ));
        }
    };
    if !(1..=contract.max_width).contains(&demand.max_width)
        || !(1..=contract.max_height).contains(&demand.max_height)
        || contract.temporal.as_ref().is_none_or(|temporal| {
            !temporal.modes.contains(&signed)
                || temporal.frames_per_second != demand.max_frames_per_second
        })
        || signed == TemporalInputMode::DecodedFrames
            && u64::from(demand.max_payload_bytes) > contract.max_bytes
    {
        return Err(TaskError::new(
            "model_input_contract_mismatch",
            "video mode, size, or cadence differs from the model contract",
        ));
    }
    mode.ok_or_else(invalid_sample)
}

pub(super) async fn execute(
    worker: &WorkerContext,
    record: &TaskRecord,
    request: &CreateTaskRequest,
    live: &LiveStreamRef,
    execution: CapturedExecution,
) -> Result<Option<TaskRecord>, TaskError> {
    let task_id = record.task_id.as_str();
    let task_cancel = worker.cancel.child_token();
    worker
        .task_cancellations
        .lock()
        .await
        .insert(task_id.into(), task_cancel.clone());
    let result = run(
        worker,
        record,
        request,
        live,
        &execution,
        task_cancel.clone(),
    )
    .await;
    {
        let mut workers = worker.task_cancellations.lock().await;
        workers.remove(task_id);
        worker.repository.video_execution_stopped(task_id).await?;
    }
    match result {
        Ok(result) => Ok(result),
        Err(error) => {
            let now = now_epoch_ms();
            if let Some(failed) = worker
                .repository
                .fail_pending(task_id, error.code, &error.message, now)
                .await?
            {
                return Ok(Some(failed));
            }
            worker
                .repository
                .fail_running(task_id, error.code, &error.message, now)
                .await
        }
    }
}

async fn run(
    worker: &WorkerContext,
    record: &TaskRecord,
    request: &CreateTaskRequest,
    live: &LiveStreamRef,
    execution: &CapturedExecution,
    task_cancel: CancellationToken,
) -> Result<Option<TaskRecord>, TaskError> {
    if request.expected_avai.as_ref() != Some(&worker.identity) {
        return Err(TaskError::new(
            "stale_avai_instance",
            "video task must be reconciled after the AVAI instance changed",
        ));
    }
    let CapturedExecution::Managed {
        model,
        binding,
        max_result_bytes,
    } = execution
    else {
        return Err(TaskError::new(
            "model_input_contract_mismatch",
            "video requires a managed temporal model",
        ));
    };
    let contract = model.temporal_input().ok_or_else(|| {
        TaskError::new(
            "model_input_contract_mismatch",
            "selected model has no signed temporal input contract",
        )
    })?;
    let temporal = contract.temporal.as_ref().expect("temporal input checked");
    let demand = live.demand.as_ref().ok_or_else(invalid_sample)?;
    let mode = checked_mode(demand, contract)?;
    if mode == VideoInputMode::EncodedAccessUnits
        && (demand.accepted_codecs.is_empty()
            || demand
                .accepted_codecs
                .iter()
                .any(|codec| !worker.encoded_codecs.contains(codec)))
    {
        return Err(TaskError::new(
            "video_decoder_unavailable",
            "requested AVAI codec is unavailable",
        ));
    }
    let _memory = worker
        .provider
        .model_manager
        .as_ref()
        .expect("managed video has a model manager")
        .reserve_video_memory(contract.temporal_window_bytes(demand.max_width, demand.max_height))
        .await
        .map_err(|error| TaskError::new(error.code, error.message))?;
    let stream = live
        .stream
        .as_ref()
        .filter(|_| live.version == 1 && live.task_generation != 0)
        .ok_or_else(|| {
            TaskError::new(
                "invalid_video_source",
                "invalid Stream identity or contract version",
            )
        })?;
    let transport = worker.resolver.video.as_ref().ok_or_else(|| {
        TaskError::new(
            "video_transport_unavailable",
            "frame transport is not configured",
        )
    })?;
    let task_id = record.task_id.as_str();
    if worker
        .repository
        .get(task_id)
        .await?
        .is_none_or(|record| record.state != AiTaskState::Pending)
    {
        return Ok(None);
    }
    let subscription = FrameSubscriptionKey {
        task_id: task_id.into(),
        task_generation: live.task_generation,
        avai: Some(worker.identity.clone()),
        subscription_generation: 0,
        prefer_local: transport.local(&stream.node_id).is_some(),
    };
    let deadline = request.deadline_epoch_ms;
    let established = tokio::select! {
        biased;
        _ = task_cancel.cancelled() => return Ok(None),
        _ = super::execution::task_deadline(deadline) => return Err(timed_out()),
        result = timeout(VIDEO_TIMEOUT, open_video(worker, live, &stream.node_id, &subscription)) =>
            result.map_err(|_| timed_out())??,
    };
    let (mut client, key, mut receiver) = established;
    let active_key = &key;
    let work = async move {
        let mut input = Input {
            mode,
            demand: demand.clone(),
            input_generation: live.input_generation,
            subscription_generation: active_key.subscription_generation,
            last_sequence: None,
            decoder: None,
            encoded_format: None,
            last_dts: None,
            gaps: 0,
            lost_samples: 0,
        };
        let mut windows = Windows::new(temporal);
        let mut claimed = false;
        let mut done = 0;
        loop {
            let next = tokio::select! {
                biased;
                _ = task_cancel.cancelled() => return Ok(None),
                _ = super::execution::task_deadline(deadline) => return Err(timed_out()),
                result = timeout(VIDEO_TIMEOUT, receiver.receive()) => result.map_err(|_| timed_out())?,
            };
            let sample = match next {
                Ok(Some(sample)) => sample,
                Err(error)
                    if error.code == "video_transport_unavailable"
                        && input.last_sequence.is_some() =>
                {
                    drop(receiver);
                    input.reset(&mut windows);
                    let mut reconnect = active_key.clone();
                    reconnect.prefer_local = subscription.prefer_local;
                    let restored = tokio::select! {
                        biased;
                        _ = task_cancel.cancelled() => return Ok(None),
                        _ = super::execution::task_deadline(deadline) => return Err(timed_out()),
                        result = timeout(VIDEO_TIMEOUT, reconnect_video(worker, live, &stream.node_id, &reconnect)) =>
                            result.map_err(|_| timed_out())??,
                    };
                    (_, _, receiver) = restored;
                    continue;
                }
                Ok(None) => {
                    return Err(TaskError::new(
                        "video_input_ended",
                        "video input ended before the requested task completed",
                    ));
                }
                Err(error) => return Err(error),
            };
            for (pts, frame) in input.accept(sample, &mut windows)? {
                if !claimed {
                    let Some(_) = worker
                        .repository
                        .claim(task_id, &binding.encode()?, now_epoch_ms())
                        .await?
                    else {
                        return Ok(None);
                    };
                    claimed = true;
                }
                let (gap, window) = windows.push(pts, frame);
                if gap {
                    input.gaps = input.gaps.saturating_add(1);
                }
                let Some(window) = window else { continue };
                let started = Instant::now();
                let call = RuntimeCallContext {
                    deadline: super::execution::runtime_deadline(deadline),
                    cancellation: task_cancel.clone(),
                };
                let output = model
                    .infer_video(&window.frames, call)
                    .await
                    .map_err(|error| {
                        TaskError::new(error.code, "temporal model execution failed")
                    })?;
                let actual = &output.actual_model;
                if actual.model_id != binding.model_id
                    || actual.version != binding.model_version
                    || actual.revision != binding.revision
                    || actual.runtime != binding.runtime
                {
                    return Err(TaskError::new(
                        "model_runtime_contract_mismatch",
                        "runtime reported a different model revision",
                    ));
                }
                if output.output.len() > *max_result_bytes {
                    return Err(TaskError::new(
                        "result_too_large",
                        "temporal result exceeds its configured limit",
                    ));
                }
                if task_cancel.is_cancelled() {
                    return Ok(None);
                }
                done += 1;
                let observation = VideoWindowObservation {
                    mode: mode as i32,
                    source_id: live.source_id.clone(),
                    input_generation: live.input_generation,
                    subscription_generation: active_key.subscription_generation,
                    task_generation: live.task_generation,
                    windows_completed: done,
                    start_pts_us: window.start_pts_us,
                    end_pts_us: window.end_pts_us,
                    frame_count: temporal.window_frames,
                    gaps: input.gaps,
                    lost_samples: input.lost_samples,
                    inference_ms: started.elapsed().as_millis() as u64,
                    frame_width: window.frames[0].width,
                    frame_height: window.frames[0].height,
                    frame_rate: f64::from(temporal.window_frames - 1) * 1_000_000.0
                        / (window.end_pts_us - window.start_pts_us) as f64,
                    codec: input.encoded_format.map_or(0, |(codec, ..)| codec as i32),
                    pixel_format: if mode == VideoInputMode::DecodedFrames {
                        VideoPixelFormat::Rgb24 as i32
                    } else {
                        0
                    },
                };
                let now = now_epoch_ms();
                let result = AiTaskResult {
                    output: Some(VersionedPayload {
                        schema: binding.result_schema_name.clone(),
                        version: binding.result_schema_version,
                        json: output.output,
                    }),
                    actual_model: Some(output.actual_model),
                    evidence: Vec::new(),
                    completed_at_epoch_ms: now,
                    semantic_output: None,
                    video_window: Some(observation),
                };
                if !worker
                    .repository
                    .record_video_window(task_id, &result, now)
                    .await?
                {
                    return Ok(None);
                }
                if live.max_windows != 0 && done >= u64::from(live.max_windows) {
                    return Ok(Some(result));
                }
            }
        }
    };
    let outcome = work.await;
    let cleanup = timeout(Duration::from_secs(3), client.close_frames(key)).await;
    if !matches!(cleanup, Ok(Ok(_))) {
        base::log::warn!(
            "action=video_task, stage=close_frame_subscription, outcome=unconfirmed, task_id={task_id}"
        );
        if outcome.as_ref().is_ok_and(Option::is_some) {
            return Err(TaskError::new(
                "video_release_unconfirmed",
                "Stream did not confirm consumption closure",
            ));
        }
    }
    match outcome? {
        Some(result) => {
            worker
                .repository
                .succeed(task_id, InferenceOutput { result }, now_epoch_ms())
                .await
        }
        None => Ok(None),
    }
}

async fn open_video(
    worker: &WorkerContext,
    live: &LiveStreamRef,
    stream_node: &str,
    expected: &FrameSubscriptionKey,
) -> Result<
    (
        FrameConsumerClient<Channel>,
        FrameSubscriptionKey,
        VideoReceiver,
    ),
    TaskError,
> {
    let transport = worker
        .resolver
        .video
        .as_ref()
        .expect("frame transport configured");
    let mut client = transport
        .connect(stream_node)
        .await
        .map_err(transport_error)?;
    let subscription = client
        .subscribe_frames(expected.clone())
        .await
        .map_err(transport_error)?
        .into_inner();
    let key = subscription.key.ok_or_else(invalid_sample)?;
    if subscription.closed
        || subscription.input.as_ref() != Some(live)
        || key.task_id != expected.task_id
        || key.task_generation != expected.task_generation
        || key.avai != expected.avai
        || key.subscription_generation == 0
        || (expected.subscription_generation != 0
            && key.subscription_generation != expected.subscription_generation)
    {
        return Err(TaskError::new(
            "stale_frame_subscription",
            "Stream returned an unexpected subscription",
        ));
    }
    let receiver = if let Some(endpoint) = transport.local(stream_node) {
        if subscription.local_ticket.len() != 16 {
            return Err(TaskError::new(
                "video_authorization_failed",
                "local video handoff was not granted",
            ));
        }
        let peer = worker
            .resolver
            .connect_video_local(endpoint)
            .await
            .map_err(|_| {
                TaskError::new(
                    "video_transport_unavailable",
                    "cannot connect to local video endpoint",
                )
            })?;
        let message = OpenLocalFrames {
            key: Some(key.clone()),
            ticket: subscription.local_ticket,
        };
        peer.send(message.encode_to_vec().into())
            .await
            .map_err(|_| {
                TaskError::new(
                    "video_transport_unavailable",
                    "cannot authenticate local video endpoint",
                )
            })?;
        VideoReceiver::Local(Box::new(peer))
    } else {
        let stream = client
            .watch_frames(key.clone())
            .await
            .map_err(transport_error)?
            .into_inner();
        VideoReceiver::Rpc(Box::new(stream))
    };
    Ok((client, key, receiver))
}

async fn reconnect_video(
    worker: &WorkerContext,
    live: &LiveStreamRef,
    stream_node: &str,
    key: &FrameSubscriptionKey,
) -> Result<
    (
        FrameConsumerClient<Channel>,
        FrameSubscriptionKey,
        VideoReceiver,
    ),
    TaskError,
> {
    loop {
        match open_video(worker, live, stream_node, key).await {
            Err(error) if error.code == "video_transport_unavailable" => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            result => return result,
        }
    }
}

fn timed_out() -> TaskError {
    TaskError::new(
        "video_input_timeout",
        "video input or task deadline expired",
    )
}

fn transport_error(error: Status) -> TaskError {
    let code = match error.message() {
        "unsupported_video_codec" => "unsupported_video_codec",
        "unsupported_pixel_format" => "unsupported_pixel_format",
        "model_input_contract_mismatch" => "model_input_contract_mismatch",
        "video_decoder_capacity" => "video_decoder_capacity",
        "video_lease_expired_or_closed" => "video_authorization_failed",
        "video_input_timeout" => "video_input_timeout",
        "video_transport_budget" => "video_transport_budget",
        "stale_frame_subscription" => "stale_frame_subscription",
        "stale_input_generation" => "stale_input_generation",
        _ => match error.code() {
            Code::PermissionDenied | Code::Unauthenticated => "video_authorization_failed",
            Code::ResourceExhausted => "video_transport_budget",
            Code::DeadlineExceeded => "video_input_timeout",
            _ => "video_transport_unavailable",
        },
    };
    TaskError::new(code, "Stream did not complete the video operation")
}

#[cfg(test)]
#[path = "../../tests/unit/task/video.rs"]
mod tests;
