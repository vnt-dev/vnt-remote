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
}
#[derive(Clone)]
struct Packet {
    trace: vnt_proto::timing::FrameTrace,
    data: Bytes,
    pts: u32,
    keyframe: bool,
    received: Instant,
}
#[derive(Default)]
struct Queue {
    packets: VecDeque<Packet>,
    closed: bool,
    paused: bool,
    reset: bool,
    needs_keyframe: bool,
    epoch: u64,
}
impl Queue {
    /// Decoder and presenter may fail concurrently; only the first failure
    /// owns the reliable downgrade request. Closing also invalidates queued work.
    fn close(&mut self) -> bool {
        let was_open = !self.closed;
        self.closed = true;
        self.packets.clear();
        was_open
    }

    fn reset_decoder(&mut self) {
        self.packets.clear();
        self.reset = true;
        self.needs_keyframe = true;
        self.epoch += 1;
    }

    fn push(&mut self, packet: Packet) -> bool {
        if self.closed || self.paused {
            return false;
        }
        let aged = self
            .packets
            .front()
            .is_some_and(|old| old.received.elapsed() > Duration::from_millis(100));
        let overflow = self.packets.len() >= 8 || aged;
        if overflow {
            self.reset_decoder();
        }
        if self.needs_keyframe && !packet.keyframe {
            return overflow;
        }
        if packet.keyframe {
            self.needs_keyframe = false;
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
type ReadyFrame = (
    Arc<Frame>,
    Instant,
    Instant,
    u64,
    crate::telemetry::DecodedTrace,
);
struct Stream {
    config: StreamConfig,
    cursor: crate::cursor::Cursor,
    queue: Arc<(Mutex<Queue>, Condvar)>,
    latest: Arc<Mutex<Option<ReadyFrame>>>,
    acquired: Arc<AtomicU64>,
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
        let acquired = Arc::new(AtomicU64::new(0));
        let presented = acquired.clone();
        let (q, output, status, cfg) =
            (queue.clone(), latest.clone(), stats.clone(), config.clone());
        let worker = std::thread::Builder::new().name(format!("video-decode-{}", config.stream_id)).spawn(move || {
            let downgrade = |reason: String| {
                let notify = q.0.lock().unwrap().close();
                if notify { event(serde_json::json!({"type":"videoFormatDowngrade","streamId":cfg.stream_id,"generation":cfg.generation,"epoch":cfg.epoch,"reason":reason})); }
            };
            let mut decoder = None;
            let mut use_hardware = hardware;
            let mut hardware_failures = 0;
            let mut sequence = 0;
            let mut gpu=devices.current();
            let mut arrivals=VecDeque::new();
            'decode: loop {
                let (packet, reset, epoch) = {
                    let mut state = q.0.lock().unwrap();
                    while state.packets.is_empty() && !state.closed && !state.reset { state = q.1.wait(state).unwrap(); }
                    if state.closed { break; }
                    let reset = std::mem::take(&mut state.reset);
                    (state.packets.pop_front(), reset,state.epoch)
                };
                if reset { decoder = None; arrivals.clear(); }
                let Some(packet) = packet else { continue; };
                let current_gpu=devices.current();
                if !Arc::ptr_eq(&current_gpu,&gpu) {decoder=None;gpu=current_gpu;}
                if decoder.is_none() {
                    let opened = Decoder::new(&cfg.codec, cfg.width, cfg.height, use_hardware, &gpu);
                    match opened {
                        Ok(d) => decoder = Some(d),
                        Err(error) if cfg.video_format != 0 => { downgrade(error.to_string()); break; }
                        Err(error) if use_hardware => {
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
                    s.decoder_name = if use_hardware { if cfg!(windows) { "D3D11VA" } else { "VideoToolbox" } }
                        else if cfg.codec == "av1" { "dav1d" } else { "FFmpeg software" }.into();
                }
                let started = Instant::now();
                arrivals.push_back((packet.pts,packet.received,packet.trace.clone(),vnt_proto::transport::now_us()));
                if arrivals.len()>32 {arrivals.pop_front();}
                match decoder.as_mut().unwrap().decode(&packet.data, packet.pts) {
                    Ok(frames) => {
                        if cfg.video_format != 0 && frames.iter().any(|f| !f.info.matches_format(cfg.video_format)) {
                            downgrade("硬件解码未保持协商的视频格式或 HDR 色彩信息".into()); break;
                        }
                        let frames: Vec<_> = frames.into_iter().map(Arc::new).collect();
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
                            sequence += 1; s.frames += 1;
                            s.last_decoded_at_us = Some(vnt_proto::transport::now_us());
                            let (_,received,trace,decode_started_us)=arrivals.iter().position(|(pts,..)|*pts as i64==frame.info.pts)
                                .and_then(|index|arrivals.remove(index)).unwrap_or((packet.pts,packet.received,Default::default(),0));
                            let trace=crate::telemetry::DecodedTrace{frame:trace,decode_started_us,decoded_us:vnt_proto::transport::now_us()};
                            let old = output.lock().unwrap().replace((frame, received, Instant::now(), sequence,trace));
                            if old.is_some_and(|(_,_,_,sequence,_)|sequence>presented.load(Ordering::Acquire)) {
                                s.dropped_decoded += 1; s.metrics.drop_frame("supersededDecoded",1);
                            }
                        }
                        wake.notify();
                    }
                    Err(error) => {
                        if cfg.video_format != 0 { downgrade(error.to_string()); break; }
                        status.lock().unwrap().metrics.drop_frame("decodeFailure",1);
                        decoder = None; arrivals.clear();
                        if use_hardware { hardware_failures += 1; if sequence==0 || hardware_failures >= 2 { use_hardware = false; } }
                        status.lock().unwrap().reason = if !use_hardware && hardware {format!("硬解失败，已降级软件解码：{error}")} else {format!("解码重建：{error}")};
                        let mut state = q.0.lock().unwrap();
                        state.packets.clear(); state.needs_keyframe = true;state.epoch+=1;
                        drop(state); wake.notify(); request(cfg.stream_id, cfg.generation);
                    }
                }
            }
        }).expect("video decoder worker");
        Self {
            config,
            cursor: Default::default(),
            queue,
            latest,
            acquired,
            stats,
            worker: Some(worker),
        }
    }
}

pub struct WindowFrame {
    frame: Arc<Frame>,
    cursor: crate::cursor::Overlay,
    acquired: Arc<AtomicU64>,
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
    pub fn size(&self) -> (u32, u32) {
        (self.frame.info.width, self.frame.info.height)
    }
    pub fn is_held(&self) -> bool {
        self.stamp[3] == 0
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
        unsafe {
            painter.paint(target, self.frame.clone(), &self.cursor, viewport)?;
        }
        let sequence = self.stamp[3];
        if self.acquired.fetch_max(sequence, Ordering::AcqRel) < sequence {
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
            );
        }
        Ok(())
    }
}
pub struct Session {
    devices: Arc<Devices>,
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
        let mut stats = stream.stats.lock().unwrap().clone();
        drop(streams);
        stats.queue_size = queue_size;
        stats.pipeline = stats.metrics.snapshot();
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
        let (frame, received, decoded, sequence, trace) =
            stream.latest.lock().unwrap().as_ref()?.clone();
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
            acquired: stream.acquired.clone(),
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
        let rgba8 = self
            .devices
            .current()
            .readback_rgba8(&frame.frame, viewport, &frame.cursor)?;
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
                    let held_picture = previous.and_then(|stream| {
                        let (frame, received, decoded, _, trace) =
                            stream.latest.lock().unwrap().as_ref()?.clone();
                        // A held picture belongs to the retired decoder's statistics.
                        Some((frame, received, decoded, 0, trace))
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
                        if generation.is_none_or(|generation| generation == current) {
                            q.paused = false;
                        }
                        continue;
                    }
                    q.paused = true;
                    *stream.latest.lock().unwrap() = None;
                }
                q.reset_decoder();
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
        let request = {
            let streams = self.streams.lock().unwrap();
            let Some(stream) = streams
                .get(&stream_id)
                .filter(|s| s.config.generation == generation)
            else {
                return;
            };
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
            overflow
        };
        if request {
            (self.request)(stream_id, generation);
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
        assert!(!q.push(packet(10, false)));
        assert!(q.packets.is_empty());
        assert!(!q.push(packet(11, true)));
        assert_eq!(q.packets.len(), 1);
        assert!(q.reset);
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
                "epoch":generation,"videoFormat":0,"codec":"hevc","width":192,"height":128,"fps":30})
        };
        let data = Bytes::from_static(include_bytes!("../fixtures/hevc.bin"));
        session.text(config(1));
        session.packet(1, 1, true, 1, data.clone());
        until(|| session.window_frame(1).is_some());
        let before = session.window_frame(1).unwrap();
        let preview = session.preview_rgba8(1, 64, 64).unwrap().unwrap();
        assert_eq!((preview.width, preview.height), (64, 42));
        assert_eq!(preview.rgba8.len(), 64 * 42 * 4);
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
            !session.streams.lock().unwrap()[&1]
                .queue
                .0
                .lock()
                .unwrap()
                .reset
        });
        assert_eq!(session.window_frame(1).unwrap().frame.info.pts, 4);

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
            let config = |epoch, format| serde_json::json!({"type":"streamInfo","streamId":7,"generation":4,"epoch":epoch,"videoFormat":format,"codec":"hevc","width":192,"height":128,"fps":30});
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
            for (attempt, hardware) in [(1, true), (2, false)] {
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
        session.packet(1, 1, true, 20, data); // A late completion from the previous reference chain.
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
