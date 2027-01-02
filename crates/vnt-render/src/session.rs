use crate::{
    decoder::{Decoder, Frame},
    gpu::{Devices, Gpu, Viewport},
};
use anyhow::Result;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StreamConfig {
    pub video_format: i32,
    pub epoch: u64,
    pub stream_id: u32,
    pub generation: u32,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    #[serde(default)]
    pub video_capabilities: u32,
}
#[derive(Clone)]
struct Packet {
    trace: vnt_proto::timing::FrameTrace,
    data: Bytes,
    pts: u32,
    keyframe: bool,
    received: Instant,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DecoderReset {
    References,
    Reopen,
}
#[derive(Default)]
struct Queue {
    packets: VecDeque<Packet>,
    closed: bool,
    paused: bool,
    reset: Option<DecoderReset>,
    needs_keyframe: bool,
    request_on_ready: bool,
    epoch: u64,
}
impl Queue {
    const MAX_AGE: Duration = Duration::from_millis(100);

    fn waiting_for_keyframe(&self) -> bool {
        self.needs_keyframe && !self.closed && !self.paused && self.reset.is_none()
    }

    /// Decoder and presenter may fail concurrently; only the first failure
    /// owns the reliable downgrade request. Closing also invalidates queued work.
    fn close(&mut self) -> bool {
        let was_open = !self.closed;
        self.closed = true;
        self.packets.clear();
        was_open
    }

    fn reset_decoder(&mut self, reset: DecoderReset) {
        if self.reset != Some(DecoderReset::Reopen) {
            self.reset = Some(reset);
        }
        self.epoch += 1;
        self.needs_keyframe = true;
        self.request_on_ready = false;
        self.packets.clear();
    }

    fn push(&mut self, packet: Packet) -> bool {
        if self.closed || self.paused {
            return false;
        }
        let now = Instant::now();
        let fresh = |p: &Packet| now.saturating_duration_since(p.received) <= Self::MAX_AGE;
        let aged = self.packets.front().is_some_and(|old| !fresh(old));
        let overflow = self.packets.len() >= 8 || aged;
        if overflow {
            // A burst can contain the very IDR we would otherwise request.
            // Keep its complete suffix only if dropping the prefix frees space.
            let restart = self.packets.iter().rposition(|p| p.keyframe && fresh(p));
            let retained = restart
                .filter(|&index| index > 0 && !packet.keyframe)
                .map(|index| self.packets.split_off(index));
            self.reset_decoder(DecoderReset::References);
            if let Some(packets) = retained {
                self.packets = packets;
                self.needs_keyframe = false;
            }
            self.request_on_ready = self.needs_keyframe && !packet.keyframe;
        }
        if self.needs_keyframe && !packet.keyframe {
            return overflow;
        }
        if packet.keyframe {
            self.needs_keyframe = false;
            self.request_on_ready = false;
        }
        self.packets.push_back(packet);
        overflow
    }
}
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub pipeline: crate::telemetry::PipelineStats,
    #[serde(skip)]
    metrics: crate::telemetry::Metrics,
    pub fps: u32,
    pub displayed_fps: u32,
    pub bitrate_kbps: u32,
    pub frames: u64,
    pub displayed: u64,
    pub last_decoded_at_us: Option<u64>,
    pub last_submitted_at_us: Option<u64>,
    pub dropped_decoded: u64,
    pub queue_size: usize,
    pub lag_ms: u32,
    pub p95_ms: u32,
    pub decode_ms: f64,
    pub pending_ms: f64,
    pub submit_ms: f64,
    pub acquire_ms: f64,
    pub gpu_ms: Option<f64>,
    pub decoder_name: String,
    pub hardware_decode: bool,
    pub reason: String,
    #[serde(skip)]
    pub bytes: u64,
}
#[derive(Default)]
struct PresentationCounters {
    last_submitted: AtomicU64,
    superseded: AtomicU64,
}

// The latest slot, previews and window painters can all hold the same picture.
// Only the last holder knows that a replaced picture can no longer be painted.
struct PictureSubmission {
    sequence: u64,
    counters: Arc<PresentationCounters>,
    replaced: AtomicBool,
    submitted: AtomicBool,
}

impl PictureSubmission {
    fn new(sequence: u64, counters: &Arc<PresentationCounters>) -> Self {
        Self {
            sequence,
            counters: counters.clone(),
            replaced: AtomicBool::new(false),
            submitted: AtomicBool::new(false),
        }
    }

    fn record_submission(&self) -> bool {
        self.submitted.store(true, Ordering::Relaxed);
        self.counters
            .last_submitted
            .fetch_max(self.sequence, Ordering::AcqRel)
            < self.sequence
    }
}

impl Drop for PictureSubmission {
    fn drop(&mut self) {
        if *self.replaced.get_mut() && !*self.submitted.get_mut() {
            self.counters.superseded.fetch_add(1, Ordering::Relaxed);
        }
    }
}

type ReadyFrame = (
    Arc<Frame>,
    Instant,
    Instant,
    Option<Arc<PictureSubmission>>,
    crate::telemetry::DecodedTrace,
);
// Recover a missing tail without putting a half-refined picture on screen.
const REFINEMENT_IDLE_TIMEOUT: Duration = Duration::from_millis(500);

struct Stream {
    config: StreamConfig,
    cursor: crate::cursor::Cursor,
    queue: Arc<(Mutex<Queue>, Condvar)>,
    latest: Arc<Mutex<Option<ReadyFrame>>>,
    presentation: Arc<PresentationCounters>,
    stats: Arc<Mutex<Stats>>,
    worker: Option<JoinHandle<()>>,
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.queue.0.lock().unwrap().closed = true;
        self.queue.1.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
pub type Event = Arc<dyn Fn(serde_json::Value) + Send + Sync>;
pub type Keyframe = Arc<dyn Fn(u32, u32) + Send + Sync>;
#[derive(Default)]
struct Wake {
    window_changed: tokio::sync::watch::Sender<()>,
}
impl Wake {
    fn notify(&self) {
        self.window_changed.send_replace(());
    }
}

impl Stream {
    fn new(
        config: StreamConfig,
        held_picture: Option<ReadyFrame>,
        hardware: bool,
        devices: Arc<Devices>,
        request: Keyframe,
        event: Event,
        wake: Arc<Wake>,
    ) -> Self {
        let queue = Arc::new((
            Mutex::new(Queue {
                needs_keyframe: true,
                ..Default::default()
            }),
            Condvar::new(),
        ));
        let latest = Arc::new(Mutex::new(held_picture));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let presentation = Arc::new(PresentationCounters::default());
        let counters = presentation.clone();
        let (q, output, status, cfg) =
            (queue.clone(), latest.clone(), stats.clone(), config.clone());
        let worker = std::thread::Builder::new().name(format!("video-decode-{}", config.stream_id)).spawn(move || {
            let downgrade = |reason: String| {
                let notify = q.0.lock().unwrap().close();
                if notify { event(serde_json::json!({"type":"videoFormatDowngrade","streamId":cfg.stream_id,"generation":cfg.generation,"epoch":cfg.epoch,"reason":reason})); }
            };
            let mut decoder: Option<Decoder> = None;
            #[cfg(not(target_os="linux"))]
            let mut canvas = crate::regions::RegionCanvas::default();
            let mut use_hardware = hardware || !crate::SOFTWARE_DECODE_SUPPORTED;
            let mut hardware_failures = 0;
            let mut sequence = 0;
            let mut gpu=devices.current();
            let mut arrivals=VecDeque::new();
            let mut refinement_idle_since: Option<Instant> = None;
            let publish = |ready| {
                let old = output.lock().unwrap().replace(ready);
                if let Some((_, _, _, Some(previous), _)) = old {
                    previous.replaced.store(true, Ordering::Relaxed);
                }
                wake.notify();
            };
            'decode: loop {
                let (packet, reset, epoch) = {
                    let mut state = q.0.lock().unwrap();
                    while state.packets.is_empty() && !state.closed && state.reset.is_none() {
                        if let Some(since) = refinement_idle_since {
                            let wait = REFINEMENT_IDLE_TIMEOUT.saturating_sub(since.elapsed());
                            if wait.is_zero() {
                                // Ask once per stall. A late tail can still finish this pass.
                                refinement_idle_since = None;
                                drop(state);
                                request(cfg.stream_id, cfg.generation);
                                continue 'decode;
                            }
                            state = q.1.wait_timeout(state, wait).unwrap().0;
                            continue;
                        }
                        if !state.waiting_for_keyframe() {
                            state = q.1.wait(state).unwrap();
                            continue;
                        }
                        // A blocked decoder can outlive multiple queue deadlines.
                        // Request once after flushing, when it can consume the IDR.
                        if std::mem::take(&mut state.request_on_ready) {
                            drop(state);
                            request(cfg.stream_id, cfg.generation);
                            continue 'decode;
                        }
                        // A reliable IDR request can race control setup or queue
                        // pressure. Deltas can keep arriving on a broken chain.
                        // Match the host's 500 ms gate, even under repeated wakes.
                        let (waiting, timeout) = q.1.wait_timeout_while(
                            state,
                            Duration::from_millis(500),
                            |queue| queue.waiting_for_keyframe(),
                        ).unwrap();
                        state = waiting;
                        if timeout.timed_out() && state.waiting_for_keyframe() {
                            drop(state);
                            request(cfg.stream_id, cfg.generation);
                            continue 'decode;
                        }
                    }
                    if state.closed { break; }
                    let reset = state.reset.take();
                    (state.packets.pop_front(), reset,state.epoch)
                };
                if let Some(reset) = reset {
                    // A queue discontinuity invalidates references, not the device.
                    // Flush on the decoder thread, outside the producer lock.
                    match reset {
                        DecoderReset::References => {
                            if let Some(active) = &mut decoder {
                                active.reset_references();
                            }
                        }
                        DecoderReset::Reopen => decoder = None,
                    }
                    #[cfg(not(target_os="linux"))]
                    {canvas = Default::default();}
                    refinement_idle_since = None;
                    arrivals.clear();
                }
                let Some(packet) = packet else { continue; };
                let current_gpu=devices.current();
                if !Arc::ptr_eq(&current_gpu,&gpu) {
                    decoder=None;
                    #[cfg(not(target_os="linux"))]
                    {canvas=Default::default();}
                    refinement_idle_since = None;
                    arrivals.clear();gpu=current_gpu;}
                if decoder.is_none() {
                    let opened = Decoder::new(&cfg.codec, cfg.width, cfg.height, use_hardware, &gpu);
                    match opened {
                        Ok(d) => decoder = Some(d),
                        Err(error) if cfg.video_format != 0 => { downgrade(error.to_string()); break; }
                        Err(error) if use_hardware && crate::SOFTWARE_DECODE_SUPPORTED => {
                            use_hardware = false;
                            status.lock().unwrap().reason = format!("硬解初始化失败，使用软件解码：{error}");
                            match Decoder::new(&cfg.codec, cfg.width, cfg.height, false, &gpu) {
                                Ok(d) => decoder = Some(d),
                                Err(e) => { event(serde_json::json!({"type":"rendererError","streamId":cfg.stream_id,"generation":cfg.generation,"reason":e.to_string()})); break; }
                            }
                        }
                        Err(e) => { event(serde_json::json!({"type":"rendererError","streamId":cfg.stream_id,"generation":cfg.generation,"reason":e.to_string()})); break; }
                    }
                    let mut s = status.lock().unwrap();
                    s.hardware_decode = use_hardware;
                    #[cfg(target_os="linux")]
                    {s.decoder_name=decoder.as_ref().unwrap().backend().into();}
                    #[cfg(not(target_os="linux"))]
                    {s.decoder_name = if use_hardware { if cfg!(windows) { "D3D11VA" } else { "VideoToolbox" } }
                        else if cfg.codec == "av1" { "dav1d" } else { "FFmpeg software" }.into();}
                }
                let started = Instant::now();
                arrivals.push_back((packet.pts,packet.received,packet.trace.clone(),vnt_proto::transport::now_us()));
                if arrivals.len()>32 {arrivals.pop_front();}
                let region=packet.trace.region_base.is_some();
                let decoder_ref=decoder.as_mut().unwrap();
                let result=if region {
                    #[cfg(target_os="linux")]
                    {Err(anyhow::anyhow!("Linux 仅协商完整视频帧"))}
                    #[cfg(not(target_os="linux"))]
                    canvas.apply(&cfg,&gpu,decoder_ref,&packet.trace,&packet.data,packet.pts).map(|f|vec![f])
                } else {
                    let canvas_base = cfg.video_capabilities & vnt_proto::VIDEO_CAP_REGIONS != 0;
                    decoder_ref.decode_for_canvas(&packet.data, packet.pts, canvas_base)
                        .map(|frames| frames.into_iter().map(Arc::new).collect::<Vec<_>>())
                };
                let skipped = decoder_ref.take_skipped_imports();
                if skipped > 0 {
                    status.lock().unwrap().metrics.drop_frame("presentationPoolFull", skipped);
                }
                match result {
                    Ok(frames) => {
                        if cfg.video_format != 0 && frames.iter().any(|f| !f.info.matches_format(cfg.video_format)) {
                            downgrade("硬件解码未保持协商的视频格式或 HDR 色彩信息".into()); break;
                        }
                        if cfg.video_format != 0 && sequence == 0 {
                            if let Some(frame) = frames.first() {
                                if let Err(error) = gpu.probe_import(frame.clone()) { downgrade(error.to_string()); break 'decode; }
                            }
                        }
                        let state=q.0.lock().unwrap();
                        if state.closed || state.epoch!=epoch {continue;}
                        let mut s = status.lock().unwrap();
                        s.decode_ms = started.elapsed().as_secs_f64() * 1000.0;
                        for frame in frames {
                            if !crate::SOFTWARE_DECODE_SUPPORTED { hardware_failures = 0; }
                            sequence += 1; s.frames += 1;
                            s.last_decoded_at_us = Some(vnt_proto::transport::now_us());
                            let (_,received,trace,decode_started_us)=arrivals.iter().position(|(pts,..)|*pts as i64==frame.info.pts)
                                .and_then(|index|arrivals.remove(index)).unwrap_or((packet.pts,packet.received,Default::default(),0));
                            #[cfg(not(target_os="linux"))]
                            if cfg.video_capabilities & vnt_proto::VIDEO_CAP_REGIONS != 0 {
                                if !region {
                                    canvas.replace(frame.clone(),&trace,packet.keyframe);
                                }
                                refinement_idle_since = canvas.refining().then(Instant::now);
                                if region && trace.refinement_continues {
                                    continue;
                                }
                            }
                            let trace=crate::telemetry::DecodedTrace{frame:trace,decode_started_us,decoded_us:vnt_proto::transport::now_us()};
                            let picture = Arc::new(PictureSubmission::new(sequence, &counters));
                            publish((frame, received, Instant::now(), Some(picture), trace));
                        }
                    }
                    Err(error) => {
                        // A reset during decode may already have queued a valid
                        // replacement chain. Only this epoch can invalidate it.
                        let mut state = q.0.lock().unwrap();
                        if state.closed || state.epoch != epoch { continue; }
                        if !region && cfg.video_format != 0 {
                            drop(state);
                            downgrade(error.to_string());
                            break;
                        }
                        state.reset_decoder(DecoderReset::Reopen);
                        state.request_on_ready = true;
                        drop(state);
                        if region {
                            event(serde_json::json!({"type":"regionCanvasReset","streamId":cfg.stream_id,"generation":cfg.generation,"reason":error.to_string()}));
                        }
                        status.lock().unwrap().metrics.drop_frame("decodeFailure",1);
                        if !region && use_hardware {
                            hardware_failures += 1;
                            if crate::SOFTWARE_DECODE_SUPPORTED {
                                if sequence == 0 || hardware_failures >= 2 { use_hardware = false; }
                            } else if hardware_failures >= 2 {
                                event(serde_json::json!({"type":"rendererError","streamId":cfg.stream_id,"generation":cfg.generation,"reason":format!("硬件解码重建失败：{error}")}));
                                break;
                            }
                        }
                        status.lock().unwrap().reason = if !use_hardware && hardware {format!("硬解失败，已降级软件解码：{error}")} else {format!("解码重建：{error}")};
                        wake.notify();
                    }
                }
            }
        }).expect("video decoder worker");
        Self {
            config,
            cursor: Default::default(),
            queue,
            latest,
            presentation,
            stats,
            worker: Some(worker),
        }
    }
}

pub struct WindowFrame {
    pub(crate) frame: Arc<Frame>,
    pub(crate) cursor: crate::cursor::Overlay,
    submission: Option<Arc<PictureSubmission>>,
    trace: crate::telemetry::DecodedTrace,
    stats: Arc<Mutex<Stats>>,
    fps: u32,
    received: Instant,
    decoded: Instant,
    /// Stream ID, generation, stream epoch, picture sequence and cursor revision.
    pub stamp: [u64; 5],
    pub cursor_embedded: bool,
    pub input_geometry_matches: bool,
}

pub struct FramePreview {
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub stamp: [u64; 5],
    pub received_age_ms: u64,
    pub held: bool,
    pub rgba8: Vec<u8>,
}

impl WindowFrame {
    /// Absent for idle refinement updates with no new source capture.
    pub fn capture_start_us(&self) -> Option<u64> {
        self.trace
            .frame
            .host
            .as_ref()
            .map(|timing| timing.capture_start_us)
    }

    /// Elapsed time to the caller's submission point, using this frame's clock sample.
    pub fn capture_age_us(&self, now_us: u64) -> Option<u64> {
        let clock = self.trace.frame.clock?.current(now_us)?;
        now_us.checked_sub(clock.local(self.capture_start_us()?)?)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.frame.info.width, self.frame.info.height)
    }
    pub fn is_held(&self) -> bool {
        self.stamp[3] == 0
    }
    pub fn is_resolution_transition(&self) -> bool {
        self.is_held() && !self.input_geometry_matches
    }
    /// # Safety
    /// The target is borrowed from GPUI and belongs to the painter's device.
    pub unsafe fn paint(
        &self,
        painter: &mut crate::gpu::WindowPainter,
        target: crate::gpu::WindowTarget,
        viewport: Viewport,
    ) -> Result<()> {
        let acquired = Instant::now();
        let acquired_us = vnt_proto::transport::now_us();
        #[cfg(target_os = "linux")]
        let window_wait = painter.paint(target, self.frame.clone(), &self.cursor, viewport)?;
        #[cfg(not(target_os = "linux"))]
        let window_wait =
            unsafe { painter.paint(target, self.frame.clone(), &self.cursor, viewport)? };
        self.record_paint(acquired, acquired_us, window_wait);
        Ok(())
    }

    pub(crate) fn record_paint(
        &self,
        acquired: Instant,
        acquired_us: u64,
        window_wait: Option<crate::gpu::WindowWait>,
    ) {
        if self
            .submission
            .as_deref()
            .is_some_and(PictureSubmission::record_submission)
        {
            let submitted_us = vnt_proto::transport::now_us();
            let mut stats = self.stats.lock().unwrap();
            stats.displayed += 1;
            stats.last_submitted_at_us = Some(submitted_us);
            stats.lag_ms = self.received.elapsed().as_millis() as u32;
            stats.pending_ms = acquired
                .saturating_duration_since(self.decoded)
                .as_secs_f64()
                * 1000.;
            stats.submit_ms = acquired.elapsed().as_secs_f64() * 1000.;
            stats
                .metrics
                .submitted(&self.trace, acquired_us, submitted_us, self.fps);
            drop(stats);
            crate::telemetry::record(
                self.stamp[0] as u32,
                self.stamp[1] as u32,
                self.frame.info.pts,
                &self.trace,
                acquired_us,
                submitted_us,
                window_wait,
            );
        }
    }
}
pub struct Session {
    pub(crate) devices: Arc<Devices>,
    streams: Arc<Mutex<HashMap<u32, Stream>>>,
    wake: Arc<Wake>,
    metadata: Mutex<HashMap<String, serde_json::Value>>,
    hardware_codecs: Vec<String>,
    show_remote_cursor: AtomicBool,
    event: Event,
    request: Keyframe,
}
impl Session {
    pub fn window_stats(&self, id: u32) -> Option<Stats> {
        let streams = self.streams.lock().unwrap();
        let stream = streams.get(&id)?;
        let queue_size = stream.queue.0.lock().unwrap().packets.len();
        // Keep the decoder from publishing another picture between the counts.
        let current = stream.stats.lock().unwrap();
        let mut stats = current.clone();
        stats.dropped_decoded = stream.presentation.superseded.load(Ordering::Relaxed);
        drop(current);
        drop(streams);
        stats.queue_size = queue_size;
        stats.pipeline = stats.metrics.snapshot();
        if stats.dropped_decoded > 0 {
            stats
                .pipeline
                .drops
                .insert("supersededDecoded", stats.dropped_decoded);
        }
        stats.p95_ms = stats
            .pipeline
            .stages
            .get("receiveToSubmit")
            .map_or(0, |q| q.p95_ms.round() as u32);
        Some(stats)
    }

    pub fn observe_window_frames(&self) -> tokio::sync::watch::Receiver<()> {
        self.wake.window_changed.subscribe()
    }
    pub fn window_frame(&self, id: u32) -> Option<WindowFrame> {
        let streams = self.streams.lock().unwrap();
        let stream = streams.get(&id)?;
        let (frame, received, decoded, submission, trace) =
            stream.latest.lock().unwrap().as_ref()?.clone();
        let sequence = submission.as_ref().map_or(0, |picture| picture.sequence);
        let cursor_embedded = trace.frame.cursor_embedded;
        let input_geometry_matches = sequence != 0
            || (frame.info.width, frame.info.height) == (stream.config.width, stream.config.height);
        let draw_cursor = self.show_remote_cursor.load(Ordering::Relaxed)
            && !cursor_embedded
            && input_geometry_matches;
        let cursor = if draw_cursor {
            stream.cursor.overlay(cursor_embedded)
        } else {
            Default::default()
        };
        Some(WindowFrame {
            frame,
            cursor,
            cursor_embedded,
            input_geometry_matches,
            trace,
            stats: stream.stats.clone(),
            fps: stream.config.fps,
            received,
            decoded,
            submission,
            stamp: [
                u64::from(id),
                u64::from(stream.config.generation),
                stream.config.epoch,
                sequence,
                if draw_cursor {
                    stream.cursor.revision
                } else {
                    0
                },
            ],
        })
    }
    pub fn preview_rgba8(
        &self,
        id: u32,
        max_width: u32,
        max_height: u32,
    ) -> Result<Option<FramePreview>> {
        anyhow::ensure!(
            max_width > 0 && max_height > 0,
            "Frame preview bounds must be non-zero"
        );
        anyhow::ensure!(
            u64::from(max_width) * u64::from(max_height) <= 1920 * 1080,
            "Frame preview exceeds the pixel limit"
        );
        let Some(frame) = self.window_frame(id) else {
            return Ok(None);
        };
        let (source_width, source_height) = frame.size();
        anyhow::ensure!(
            source_width > 0 && source_height > 0,
            "Decoded frame has invalid dimensions"
        );
        let scale = (f64::from(max_width) / f64::from(source_width))
            .min(f64::from(max_height) / f64::from(source_height))
            .min(1.0);
        let width = (f64::from(source_width) * scale).floor().max(1.0) as u32;
        let height = (f64::from(source_height) * scale).floor().max(1.0) as u32;
        let viewport = Viewport {
            x: 0,
            y: 0,
            width,
            height,
            window_width: width,
            window_height: height,
            visible: true,
        };
        let rgba8 = self.devices.current().readback_rgba8(
            &frame.frame,
            viewport,
            &frame.cursor,
            Vec::new(),
        )?;
        Ok(Some(FramePreview {
            width,
            height,
            source_width,
            source_height,
            stamp: frame.stamp,
            received_age_ms: frame.received.elapsed().as_millis() as u64,
            held: frame.is_held(),
            rgba8,
        }))
    }
    pub fn new(
        gpu: Arc<Gpu>,
        hardware_codecs: Vec<String>,
        event: Event,
        request: Keyframe,
    ) -> Arc<Self> {
        Arc::new(Self {
            devices: Arc::new(Devices::new(gpu)),
            streams: Default::default(),
            wake: Default::default(),
            metadata: Default::default(),
            hardware_codecs,
            show_remote_cursor: AtomicBool::new(true),
            event,
            request,
        })
    }
    /// Set the negotiated cursor policy before attaching any views.
    pub fn set_remote_cursor_visible(&self, visible: bool) {
        self.show_remote_cursor.store(visible, Ordering::Relaxed);
    }

    pub fn text(&self, value: serde_json::Value) {
        let kind = value["type"].as_str().unwrap_or("");
        if kind == "cursor" {
            if !self.show_remote_cursor.load(Ordering::Relaxed) {
                return;
            }
            let Some(id) = value["streamId"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
            else {
                return;
            };
            let mut streams = self.streams.lock().unwrap();
            let Some(stream) = streams.get_mut(&id) else {
                return;
            };
            if value["generation"].as_u64() != Some(stream.config.generation as u64) {
                return;
            }
            if stream.cursor.apply(value.clone()).is_none() {
                return;
            }
        } else if kind == "streamInfo" {
            if let Ok(config) = serde_json::from_value::<StreamConfig>(value.clone()) {
                let mut streams = self.streams.lock().unwrap();
                let previous = streams.get(&config.stream_id);
                if previous.is_some_and(|stream| {
                    (stream.config.generation, stream.config.epoch)
                        > (config.generation, config.epoch)
                }) {
                    return;
                }
                if previous.is_none_or(|stream| stream.config != config) {
                    let request_keyframe = previous.is_some();
                    let generation = config.generation;
                    let held_picture = previous.and_then(|stream| {
                        let (frame, received, decoded, _, trace) =
                            stream.latest.lock().unwrap().as_ref()?.clone();
                        // A held picture belongs to the retired decoder's statistics.
                        Some((frame, received, decoded, None, trace))
                    });
                    let hardware = self.hardware_codecs.contains(&config.codec);
                    let id = config.stream_id;
                    let stream = Stream::new(
                        config,
                        held_picture,
                        hardware,
                        self.devices.clone(),
                        self.request.clone(),
                        self.event.clone(),
                        self.wake.clone(),
                    );
                    let old = streams.insert(id, stream);
                    drop(streams);
                    drop(old);
                    if request_keyframe {
                        // A resolution/format generation starts with an empty
                        // reference chain. Ask immediately so a lost first IDR
                        // cannot leave the viewer waiting for the next GOP.
                        (self.request)(id, generation);
                    }
                }
            }
        } else if kind == "screensState" {
            if self
                .metadata
                .lock()
                .unwrap()
                .get("screensState:null")
                .is_some_and(|previous| previous["revision"].as_u64() > value["revision"].as_u64())
            {
                return;
            }
            if let Some(screens) = value["screens"].as_array() {
                let ids: Vec<_> = screens
                    .iter()
                    .filter_map(|s| s["streamId"].as_u64())
                    .collect();
                self.metadata.lock().unwrap().retain(|_, message| {
                    message["streamId"]
                        .as_u64()
                        .is_none_or(|id| ids.contains(&id))
                });
                let old: Vec<_> = {
                    let mut streams = self.streams.lock().unwrap();
                    let removed: Vec<_> = streams
                        .keys()
                        .copied()
                        .filter(|id| !ids.contains(&(*id as u64)))
                        .collect();
                    removed
                        .into_iter()
                        .filter_map(|id| streams.remove(&id))
                        .collect()
                };
                drop(old);
            }
            if let Some(streams) = value["streams"].as_object() {
                for stream in streams.values() {
                    for key in ["config", "desktop"] {
                        if stream[key].is_object() {
                            self.text(stream[key].clone());
                        }
                    }
                }
            }
        } else if kind == "videoReset" || kind == "desktopState" {
            let mut streams = self.streams.lock().unwrap();
            let generation = value["generation"].as_u64();
            for stream in streams.values_mut() {
                if value["streamId"]
                    .as_u64()
                    .is_some_and(|id| id != stream.config.stream_id as u64)
                {
                    continue;
                }
                let current = u64::from(stream.config.generation);
                if generation.is_some_and(|generation| generation < current) {
                    continue;
                }
                let mut q = stream.queue.0.lock().unwrap();
                if kind == "desktopState" {
                    let Some(ready) = value["ready"].as_bool() else {
                        continue;
                    };
                    if ready {
                        if q.paused && generation.is_none_or(|generation| generation == current) {
                            q.paused = false;
                            stream.queue.1.notify_one();
                        }
                        continue;
                    }
                    q.paused = true;
                    *stream.latest.lock().unwrap() = None;
                }
                q.reset_decoder(if kind == "desktopState" {
                    DecoderReset::Reopen
                } else {
                    DecoderReset::References
                });
                stream.cursor.hide();
                stream.queue.1.notify_one();
            }
        }
        if matches!(
            kind,
            "screensState"
                | "streamInfo"
                | "desktopState"
                | "transportState"
                | "screenStats"
                | "inputStats"
        ) {
            self.metadata.lock().unwrap().insert(
                format!(
                    "{kind}:{}",
                    if kind == "transportState" {
                        &value["kind"]
                    } else {
                        &value["streamId"]
                    }
                ),
                value.clone(),
            );
        }
        (self.event)(value);
        self.wake.notify();
    }
    pub fn packet(&self, stream_id: u32, generation: u32, keyframe: bool, pts: u32, data: Bytes) {
        self.packet_received(stream_id, generation, keyframe, pts, data, Instant::now());
    }
    pub fn packet_received(
        &self,
        stream_id: u32,
        generation: u32,
        keyframe: bool,
        pts: u32,
        data: Bytes,
        received: Instant,
    ) {
        self.packet_timed(
            stream_id,
            generation,
            keyframe,
            pts,
            data,
            received,
            Default::default(),
        );
    }
    #[allow(clippy::too_many_arguments)]
    pub fn packet_timed(
        &self,
        stream_id: u32,
        generation: u32,
        keyframe: bool,
        pts: u32,
        data: Bytes,
        received: Instant,
        trace: vnt_proto::timing::FrameTrace,
    ) {
        let streams = self.streams.lock().unwrap();
        let Some(stream) = streams
            .get(&stream_id)
            .filter(|s| s.config.generation == generation)
        else {
            return;
        };
        // A late keyframe must not unlock or evict the current chain.
        if trace.epoch != 0 && trace.epoch != stream.config.epoch {
            stream
                .stats
                .lock()
                .unwrap()
                .metrics
                .drop_frame("staleEpoch", 1);
            return;
        }
        stream.stats.lock().unwrap().bytes += data.len() as u64;
        let overflow = stream.queue.0.lock().unwrap().push(Packet {
            trace,
            data,
            pts,
            keyframe,
            received,
        });
        stream.queue.1.notify_one();
        if overflow {
            stream
                .stats
                .lock()
                .unwrap()
                .metrics
                .drop_frame("decodeQueueExpiredOrFull", 1);
        }
    }
    pub fn snapshot(&self) -> Vec<serde_json::Value> {
        let values = self.metadata.lock().unwrap();
        let mut output: Vec<_> = values.values().cloned().collect();
        output.sort_by_key(|v| if v["type"] == "screensState" { 0 } else { 1 });
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_picture_can_finish_painting_before_its_last_reference_is_released() {
        let counters = Arc::new(PresentationCounters::default());
        let latest = Arc::new(PictureSubmission::new(1, &counters));
        let painting = latest.clone();
        latest.replaced.store(true, Ordering::Relaxed);
        drop(latest);
        assert_eq!(counters.superseded.load(Ordering::Relaxed), 0);
        assert!(painting.record_submission());
        assert!(
            !painting.record_submission(),
            "cursor repaint counted twice"
        );
        drop(painting);
        assert_eq!(counters.superseded.load(Ordering::Relaxed), 0);

        let preview = Arc::new(PictureSubmission::new(2, &counters));
        let other_view = preview.clone();
        preview.replaced.store(true, Ordering::Relaxed);
        drop(preview);
        assert_eq!(counters.superseded.load(Ordering::Relaxed), 0);
        drop(other_view);
        assert_eq!(counters.superseded.load(Ordering::Relaxed), 1);

        // A pause clears the current picture without replacing it.
        drop(PictureSubmission::new(3, &counters));
        assert_eq!(counters.superseded.load(Ordering::Relaxed), 1);
    }

    fn packet(pts: u32, keyframe: bool) -> Packet {
        Packet {
            trace: Default::default(),
            data: Bytes::new(),
            pts,
            keyframe,
            received: Instant::now(),
        }
    }
    #[test]
    fn overflow_waits_for_a_new_keyframe() {
        let mut q = Queue::default();
        for i in 0..8 {
            assert!(!q.push(packet(i, false)));
        }
        assert!(q.push(packet(9, false)));
        assert!(q.packets.is_empty());
        assert!(q.request_on_ready);
        assert!(!q.push(packet(10, false)));
        assert!(q.packets.is_empty());
        assert!(q.request_on_ready);
        assert!(!q.push(packet(11, true)));
        assert!(!q.request_on_ready);
        assert_eq!(q.packets.len(), 1);
        assert_eq!(q.reset, Some(DecoderReset::References));
    }
    #[test]
    fn backlog_keeps_the_latest_fresh_keyframe_and_all_its_dependents() {
        let mut q = Queue::default();
        for pts in 0..8 {
            assert!(!q.push(packet(pts, matches!(pts, 1 | 5))));
        }
        assert!(q.push(packet(8, false)));
        let retained: Vec<_> = q.packets.iter().map(|p| p.pts).collect();
        assert_eq!(retained, [5, 6, 7, 8]);
        assert!(!q.needs_keyframe);
        assert!(!q.request_on_ready);
        assert_eq!(q.reset, Some(DecoderReset::References));
        assert_eq!(q.epoch, 1);
        for pts in 9..13 {
            assert!(!q.push(packet(pts, false)));
        }
        // Keeping the IDR at the head would exceed the eight-packet limit.
        assert!(q.push(packet(13, false)));
        assert!(q.needs_keyframe && q.packets.is_empty());
    }
    #[test]
    fn incoming_keyframe_replaces_backlog_without_spending_a_recovery_request() {
        let mut q = Queue::default();
        for pts in 0..8 {
            assert!(!q.push(packet(pts, pts == 4)));
        }
        assert!(q.push(packet(8, true)));
        assert_eq!(q.packets.len(), 1);
        assert_eq!(q.packets[0].pts, 8);
        assert!(!q.needs_keyframe);
        q.reset_decoder(DecoderReset::Reopen);
        q.reset_decoder(DecoderReset::References);
        assert_eq!(q.reset, Some(DecoderReset::Reopen));
        assert!(q.needs_keyframe && q.packets.is_empty());
    }
    #[test]
    fn timestamp_jump_alone_does_not_discard_fresh_work() {
        let mut q = Queue::default();
        q.push(packet(0, true));
        assert!(!q.push(packet(10000, false)));
        assert_eq!(q.packets.len(), 2);
    }
    #[test]
    fn stale_wall_clock_backlog_recovers_even_when_timestamps_stop() {
        let mut q = Queue::default();
        let mut old = packet(1, true);
        old.received = Instant::now() - Duration::from_millis(101);
        q.push(old);
        assert!(q.push(packet(1, false)));
        assert!(q.needs_keyframe);
        assert!(q.packets.is_empty());
        assert_eq!(q.epoch, 1);
    }
    fn until(mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(
                Instant::now() < deadline,
                "native video worker did not reach the expected state"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    #[ignore = "requires a D3D11/Metal GPU and native codec runtime"]
    fn refinement_commits_every_reference_but_presents_only_the_finished_canvas() {
        use vnt_proto::timing::FrameTrace;
        use vnt_regions::{BiPlanar, Move, Plan, Rect, Route};

        let (request, requested) = std::sync::mpsc::channel();
        let session = Session::new(
            Gpu::new().unwrap(),
            vec!["h264".into()],
            Arc::new(|event| assert_ne!(event["type"], "regionCanvasReset", "{event}")),
            Arc::new(move |id, generation| request.send((id, generation)).unwrap()),
        );
        session.text(serde_json::json!({
            "type":"streamInfo", "streamId":1, "generation":1, "epoch":1,
            "videoFormat":0, "codec":"h264", "width":192, "height":128, "fps":30,
            "videoCapabilities":vnt_proto::VIDEO_CAP_ALL_SDR
        }));
        let send = |id: u64, data: Bytes, more, capture: Option<u64>| {
            session.packet_timed(
                1,
                1,
                id == 1,
                id as u32,
                data,
                Instant::now(),
                FrameTrace {
                    epoch: 1,
                    frame_id: id,
                    region_base: (id > 1).then_some(id - 1),
                    refinement_continues: more,
                    host: capture.map(|us| vnt_proto::pb::FrameTiming {
                        capture_start_us: us,
                        capture_end_us: us,
                        encode_start_us: us,
                        encode_end_us: us,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            until(|| session.window_stats(1).unwrap().frames == id);
        };
        send(1, Bytes::from_static(crate::PROBES[0].1), false, None);
        let original = session.window_frame(1).unwrap();
        let patch = |base, x| {
            let plan = Plan {
                route: Route::Atlas,
                tier: Some(1),
                moves: Vec::new(),
                copies: vec![Move {
                    src_x: 0,
                    src_y: 0,
                    dst: Rect {
                        x,
                        y: 0,
                        w: 32,
                        h: 32,
                    },
                }],
                near: false,
                packed_444: false,
            };
            let y = vec![235; 192 * 128];
            let uv = vec![128; 192 * 64];
            let planes = BiPlanar::new(&y, 192, &uv, 192, 192, 128, false).unwrap();
            Bytes::from(vnt_regions::inline(&plan, planes, base).unwrap())
        };
        let white_blocks = || {
            let preview = session.preview_rgba8(1, 192, 128).unwrap().unwrap();
            (0..192)
                .step_by(32)
                .filter(|&x| {
                    let offset = (16 * 192 + x + 16) * 4;
                    preview.rgba8[offset..offset + 3].iter().all(|v| *v >= 245)
                })
                .collect::<Vec<usize>>()
        };
        send(2, patch(1, 0), true, None);
        assert!(Arc::ptr_eq(
            &original.frame,
            &session.window_frame(1).unwrap().frame
        ));
        // A live capture between batches must be visible immediately, without
        // the scattered repairs. Both kinds of update remain in the reference.
        send(3, patch(2, 64), false, Some(3_000));
        assert_eq!(
            session.window_frame(1).unwrap().capture_start_us(),
            Some(3_000)
        );
        assert_eq!(white_blocks(), [64]);
        send(4, patch(3, 32), true, None);
        assert_eq!(session.window_frame(1).unwrap().frame.info.pts, 3);
        send(5, patch(4, 96), false, Some(5_000));
        assert_eq!(white_blocks(), [64, 96]);
        send(6, patch(5, 128), false, None);
        assert_eq!(session.window_frame(1).unwrap().frame.info.pts, 6);
        assert_eq!(white_blocks(), [0, 32, 64, 96, 128]);

        // An idle timeout requests recovery once, but still accepts a late tail.
        send(7, patch(6, 160), true, None);
        assert_eq!(
            requested.recv_timeout(Duration::from_secs(2)).unwrap(),
            (1, 1)
        );
        assert_eq!(session.window_frame(1).unwrap().frame.info.pts, 6);
        send(8, patch(7, 0), false, None);
        assert_eq!(white_blocks(), [0, 32, 64, 96, 128, 160]);
        send(9, patch(8, 0), true, None);
        session.text(serde_json::json!({"type":"desktopState", "ready":false}));
        std::thread::sleep(REFINEMENT_IDLE_TIMEOUT);
        assert!(requested.try_recv().is_err());
        assert!(session.window_frame(1).is_none());
    }

    #[test]
    #[ignore = "requires a D3D11/Metal GPU and native codec runtime"]
    fn stalled_decoder_requests_one_recovery_frame_only_when_ready() {
        use std::sync::mpsc;

        // Hold the worker in its initial retry callback while the producer
        // overflows twice. Neither response could be consumed during the hold.
        let (tx, rx) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let gate = Mutex::new(Some(gate));
        let session = Session::new(
            Gpu::new().unwrap(),
            vec!["h264".into()],
            Arc::new(|event| assert_ne!(event["type"], "rendererError", "{event}")),
            Arc::new(move |id, generation| {
                let wait = gate.lock().unwrap().take();
                let _ = tx.send((id, generation, std::thread::current().id()));
                if let Some(wait) = wait {
                    let _ = wait.recv_timeout(Duration::from_secs(5));
                }
            }),
        );
        session.text(
            serde_json::json!({"type":"streamInfo","videoFormat":0,"epoch":1,
            "streamId":7,"generation":2,"codec":"h264","width":192,"height":128,"fps":60}),
        );
        let (_, _, worker) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let data = Bytes::from_static(include_bytes!("../fixtures/h264.bin"));
        for pts in 0..18 {
            session.packet(7, 2, pts % 9 == 0, pts, data.clone());
        }
        let premature = rx.try_recv();
        resume.send(()).unwrap();
        assert!(premature.is_err(), "premature request: {premature:?}");
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(400)).unwrap(),
            (7, 2, worker)
        );
        session.packet(7, 2, true, 18, data);
        until(|| session.window_frame(7).is_some());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    #[ignore = "requires a D3D11/Metal GPU and native codec runtime"]
    fn hevc_stream_reset_preserves_the_picture_until_a_new_keyframe() {
        let session = Session::new(
            Gpu::new().unwrap(),
            Vec::new(),
            Arc::new(|event| assert_ne!(event["type"], "rendererError", "{event}")),
            Arc::new(|_, _| {}),
        );
        let config = |generation| {
            serde_json::json!({"type":"streamInfo","streamId":1,"generation":generation,
                "epoch":generation,"videoFormat":0,"codec":"hevc","width":192,"height":crate::HEVC_PROBE_HEIGHT,"fps":30})
        };
        let data = Bytes::from_static(include_bytes!("../fixtures/hevc.bin"));
        session.text(config(1));
        session.packet(1, 1, true, 1, data.clone());
        until(|| session.window_frame(1).is_some());
        let before = session.window_frame(1).unwrap();
        let preview = session.preview_rgba8(1, 64, 64).unwrap().unwrap();
        assert_eq!((preview.width, preview.height), (64, 53));
        assert_eq!(preview.rgba8.len(), 64 * 53 * 4);
        assert!(!preview.held);

        session.text(config(2));
        let held = session
            .window_frame(1)
            .expect("stream reset cleared the picture");
        assert!(Arc::ptr_eq(&held.frame, &before.frame));
        assert!(held.is_held() && held.input_geometry_matches);
        assert_eq!(session.window_stats(1).unwrap().frames, 0);

        session.packet(1, 1, true, 2, data.clone()); // Late frame from the retired generation.
        session.packet(1, 2, false, 3, Bytes::from_static(&[0xff]));
        assert!(session.streams.lock().unwrap()[&1]
            .queue
            .0
            .lock()
            .unwrap()
            .packets
            .is_empty());
        assert!(Arc::ptr_eq(
            &session.window_frame(1).unwrap().frame,
            &before.frame
        ));

        session.packet(1, 2, true, 4, data.clone());
        until(|| {
            session
                .window_frame(1)
                .is_some_and(|frame| frame.frame.info.pts == 4)
        });
        session.text(serde_json::json!({"type":"videoReset","streamId":1,"generation":2}));
        until(|| {
            session.streams.lock().unwrap()[&1]
                .queue
                .0
                .lock()
                .unwrap()
                .reset
                .is_none()
        });
        assert_eq!(session.window_frame(1).unwrap().frame.info.pts, 4);

        // A late IDR from the previous epoch must not release the wait for
        // this epoch's keyframe, even when the stream generation matches.
        session.packet_timed(
            1,
            2,
            true,
            5,
            data.clone(),
            Instant::now(),
            vnt_proto::timing::FrameTrace {
                epoch: 1,
                ..Default::default()
            },
        );
        assert!(session.streams.lock().unwrap()[&1]
            .queue
            .0
            .lock()
            .unwrap()
            .waiting_for_keyframe());
        session.packet(1, 2, true, 5, data.clone());
        until(|| {
            session
                .window_frame(1)
                .is_some_and(|f| f.frame.info.pts == 5)
        });

        session.text(
            serde_json::json!({"type":"desktopState","streamId":1,"generation":2,"ready":false}),
        );
        assert!(session.window_frame(1).is_none());
        session.packet(1, 2, true, 5, data.clone());
        assert!(session.streams.lock().unwrap()[&1]
            .queue
            .0
            .lock()
            .unwrap()
            .packets
            .is_empty());
        session.text(
            serde_json::json!({"type":"desktopState","streamId":1,"generation":2,"ready":true}),
        );
        session.packet(1, 2, true, 6, data);
        until(|| {
            session
                .window_frame(1)
                .is_some_and(|frame| frame.frame.info.pts == 6)
        });

        session.text(
            serde_json::json!({"type":"desktopState","streamId":1,"generation":2,"ready":false}),
        );
        session.text(config(3));
        assert!(session.window_frame(1).is_none());
    }

    #[test]
    #[ignore = "requires a D3D11/Metal GPU and native codec runtime"]
    fn mismatched_extended_format_requests_one_scoped_downgrade_and_reopens_420() {
        for format in [1, 2, 3] {
            let (tx, rx) = std::sync::mpsc::channel();
            let session = Session::new(
                Gpu::new().unwrap(),
                vec!["hevc".into()],
                Arc::new(move |event| {
                    if matches!(
                        event["type"].as_str(),
                        Some("videoFormatDowngrade" | "rendererError")
                    ) {
                        let _ = tx.send(event);
                    }
                }),
                Arc::new(|_, _| {}),
            );
            let config = |epoch, format| serde_json::json!({"type":"streamInfo","streamId":7,"generation":4,"epoch":epoch,"videoFormat":format,"codec":"hevc","width":192,"height":crate::HEVC_PROBE_HEIGHT,"fps":30});
            let data = Bytes::from_static(include_bytes!("../fixtures/hevc.bin"));
            session.text(config(11, format));
            session.packet(7, 4, true, 0, data.clone());
            let event = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(event["type"], "videoFormatDowngrade");
            assert_eq!(event["streamId"], 7);
            assert_eq!(event["generation"], 4);
            assert_eq!(event["epoch"], 11);
            assert!(
                session.streams.lock().unwrap()[&7]
                    .queue
                    .0
                    .lock()
                    .unwrap()
                    .closed
            );
            session.packet(7, 4, true, 1, data.clone());
            assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
            assert!(session.streams.lock().unwrap()[&7]
                .latest
                .lock()
                .unwrap()
                .is_none());
            session.text(config(12, 0));
            session.packet(7, 4, true, 2, data);
            until(|| {
                session.streams.lock().unwrap()[&7]
                    .stats
                    .lock()
                    .unwrap()
                    .frames
                    > 0
            });
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    #[ignore = "requires a D3D11/Metal GPU and native codec runtime"]
    fn native_stream_recovery_generation_and_resolution() {
        let gpu = Gpu::new().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let session = Session::new(
            gpu,
            vec!["h264".into()],
            Arc::new(|e| {
                assert_ne!(e["type"], "rendererError", "{e}");
            }),
            Arc::new(move |id, generation| {
                let _ = tx.send((id, generation));
            }),
        );
        let config = |generation, width, height| serde_json::json!({"type":"streamInfo","videoFormat":0,"epoch":1,"streamId":1,"generation":generation,"codec":"h264","width":width,"height":height,"fps":60});
        session.text(config(1, 192, 128));
        let data = Bytes::from_static(include_bytes!("../fixtures/h264.bin"));
        session.packet(1, 1, true, 0, data.clone());
        until(|| {
            session.streams.lock().unwrap()[&1]
                .stats
                .lock()
                .unwrap()
                .frames
                > 0
        });
        let started_hardware = session.streams.lock().unwrap()[&1]
            .stats
            .lock()
            .unwrap()
            .hardware_decode;
        if started_hardware {
            for (attempt, hardware) in [(1, true), (2, !crate::SOFTWARE_DECODE_SUPPORTED)] {
                session.packet(1, 1, false, attempt * 2, Bytes::from_static(&[0xFF]));
                assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), (1, 1));
                session.packet(1, 1, true, attempt * 2 + 1, data.clone());
                until(|| {
                    session.streams.lock().unwrap()[&1]
                        .stats
                        .lock()
                        .unwrap()
                        .frames
                        > attempt as u64
                });
                assert_eq!(
                    session.streams.lock().unwrap()[&1]
                        .stats
                        .lock()
                        .unwrap()
                        .hardware_decode,
                    hardware
                );
            }
        }
        let before_resize = session.window_frame(1).unwrap();
        session.text(config(2, 256, 144));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            (1, 2),
            "a new stream generation must request an immediate keyframe"
        );
        // A late completion from the previous reference chain.
        session.packet(1, 1, true, 20, data);
        // Lose the first request. Deltas cannot start the new reference chain.
        session.packet(1, 2, false, 20, Bytes::from_static(&[0xff]));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), (1, 2));
        let held = session.window_frame(1).expect("resize cleared the picture");
        assert!(Arc::ptr_eq(&held.frame, &before_resize.frame));
        assert!(held.is_held() && !held.input_geometry_matches);
        session.packet(
            1,
            2,
            true,
            21,
            Bytes::from_static(include_bytes!("../fixtures/h264-resize.bin")),
        );
        until(|| {
            session
                .window_frame(1)
                .is_some_and(|frame| !frame.is_held())
        });
        let resized = session.window_frame(1).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err());
        assert_eq!(resized.size(), (256, 144));
        assert!(resized.input_geometry_matches);
        session.text(
            serde_json::json!({"type":"desktopState","streamId":1,"generation":2,"ready":false}),
        );
        assert!(session.streams.lock().unwrap()[&1]
            .latest
            .lock()
            .unwrap()
            .is_none());
        // Closing while the decoder waits for a keyframe must wake and join it.
        drop(session);
    }
}
