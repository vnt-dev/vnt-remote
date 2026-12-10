//! Desktop adapter between the network receiver and the native decoder.
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread::JoinHandle,
};
use vnt_client::bridge::{BridgeMsg, MediaSink};

fn gpu() -> Result<Arc<vnt_render::gpu::Gpu>, String> {
    static GPU: OnceLock<Mutex<Option<Arc<vnt_render::gpu::Gpu>>>> = OnceLock::new();
    let mut slot = GPU.get_or_init(Default::default).lock().unwrap();
    if let Some(gpu) = slot.as_ref().filter(|gpu| !gpu.is_lost()) {
        return Ok(gpu.clone());
    }
    let gpu = vnt_render::gpu::Gpu::new().map_err(|e| e.to_string())?;
    *slot = Some(gpu.clone());
    Ok(gpu)
}
type CapabilityCache = (Arc<vnt_render::gpu::Gpu>, Vec<serde_json::Value>);
fn capabilities() -> Result<Vec<serde_json::Value>, String> {
    static CACHE: OnceLock<Mutex<Option<CapabilityCache>>> = OnceLock::new();
    let device = gpu()?;
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
    if let Some((previous, result)) = cache
        .as_ref()
        .filter(|(previous, _)| Arc::ptr_eq(previous, &device))
    {
        let _ = previous;
        return Ok(result.clone());
    }
    let result = vnt_render::probe(&device);
    *cache = Some((device, result.clone()));
    Ok(result)
}
pub async fn negotiate_on(
    params: &mut crate::client::ConnectParams,
    device: Arc<vnt_render::gpu::Gpu>,
) -> Result<(), String> {
    let caps = tauri::async_runtime::spawn_blocking(move || vnt_render::probe(&device))
        .await
        .map_err(|e| e.to_string())?;
    params.codecs.retain(|codec| {
        caps.iter().any(|c| {
            c["codec"] == codec.as_str() && (c["hardware"] == true || c["software"] == true)
        })
    });
    params.hardware_codecs.retain(|codec| {
        caps.iter()
            .any(|c| c["codec"] == codec.as_str() && c["hardware"] == true)
    });
    params.hevc444 = params.hardware_codecs.iter().any(|c| c == "hevc")
        && caps
            .iter()
            .any(|c| c["codec"] == "hevc" && c["hevc444"] == true);
    params.hevc_hdr444 = params.hardware_codecs.iter().any(|c| c == "hevc")
        && caps
            .iter()
            .any(|c| c["codec"] == "hevc" && c["hevcHdr444"] == true);
    params.hevc_hdr = params.hardware_codecs.iter().any(|c| c == "hevc")
        && caps
            .iter()
            .any(|c| c["codec"] == "hevc" && c["hevcHdr"] == true);
    if params.codecs.is_empty() {
        return Err("本机没有可用的视频解码器".into());
    }
    Ok(())
}

#[derive(Default)]
struct Inbox {
    messages: VecDeque<(std::time::Instant, BridgeMsg)>,
    waiting: HashSet<(u32, u32)>,
    closed: bool,
}
pub struct VideoSession {
    pub renderer: Arc<vnt_render::Session>,
    control: Arc<Mutex<Option<tokio::sync::mpsc::Sender<vnt_proto::control::ControlMessage>>>>,
    inbox: Arc<(Mutex<Inbox>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}
impl MediaSink for VideoSession {
    fn send(&self, message: BridgeMsg) {
        // Network callbacks only enqueue. Codec opens, teardown and UI delivery run
        // on separate workers. Keep each reference chain bounded even during teardown.
        let mut inbox = self.inbox.0.lock().unwrap();
        let received = std::time::Instant::now();
        if inbox.closed {
            return;
        }
        if let BridgeMsg::Video {
            stream_id,
            generation,
            keyframe,
            ..
        } = &message
        {
            let route = (*stream_id, *generation);
            let queued = inbox
                .messages
                .iter()
                .filter(|(_, m)| matches!(m,BridgeMsg::Video{stream_id:id,..} if id==stream_id))
                .count();
            let stale = inbox
                .messages
                .iter()
                .find(|(_, m)| matches!(m,BridgeMsg::Video{stream_id:id,..} if id==stream_id))
                .is_some_and(|(arrival, _)| {
                    received.duration_since(*arrival) > std::time::Duration::from_millis(100)
                });
            if queued >= 8 || stale {
                inbox.messages.retain(
                    |(_, m)| !matches!(m,BridgeMsg::Video{stream_id:id,..} if id==stream_id),
                );
                inbox.waiting.insert(route);
                inbox.messages.push_back((received,BridgeMsg::Text(serde_json::json!({"type":"videoReset","streamId":stream_id,"generation":generation}).to_string())));
                if let Some(tx) = self.control.lock().unwrap().as_ref() {
                    let _ = tx.try_send(vnt_proto::screen::wrap(
                        *stream_id,
                        *generation,
                        vnt_proto::control::ControlMessage::RequestKeyframe,
                    ));
                }
            }
            if inbox.waiting.contains(&route) && !keyframe {
                return;
            }
            if *keyframe {
                inbox.waiting.remove(&route);
            }
        }
        if inbox.messages.len() >= 512 {
            inbox.closed = true;
        } else {
            inbox.messages.push_back((received, message));
        }
        self.inbox.1.notify_one();
    }
}
impl Drop for VideoSession {
    fn drop(&mut self) {
        self.inbox.0.lock().unwrap().closed = true;
        self.inbox.1.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl VideoSession {
    pub fn new_on(
        device: Arc<vnt_render::gpu::Gpu>,
        hardware: Vec<String>,
        event: vnt_render::session::Event,
    ) -> Result<Arc<Self>, String> {
        let control: Arc<
            Mutex<Option<tokio::sync::mpsc::Sender<vnt_proto::control::ControlMessage>>>,
        > = Default::default();
        let sender = control.clone();
        let request = Arc::new(move |stream, generation| {
            if let Some(tx) = sender.lock().unwrap().as_ref() {
                let _ = tx.try_send(vnt_proto::screen::wrap(
                    stream,
                    generation,
                    vnt_proto::control::ControlMessage::RequestKeyframe,
                ));
            }
        });
        let format_sender = control.clone();
        let notify = event.clone();
        let renderer_event = Arc::new(move |value: serde_json::Value| {
            if value["type"] == "videoFormatDowngrade" {
                if let (Some(stream), Some(generation), Some(epoch)) = (
                    value["streamId"].as_u64(),
                    value["generation"].as_u64(),
                    value["epoch"].as_u64(),
                ) {
                    if let Some(tx) = format_sender.lock().unwrap().as_ref() {
                        let tx = tx.clone();
                        // Reliable control backpressure must not lose the sole downgrade request.
                        tauri::async_runtime::spawn(async move {
                            let _ = tx
                                .send(vnt_proto::screen::wrap(
                                    stream as u32,
                                    generation as u32,
                                    vnt_proto::control::ControlMessage::VideoFormatDowngrade(
                                        vnt_proto::pb::VideoFormatDowngrade { epoch },
                                    ),
                                ))
                                .await;
                        });
                    }
                }
            }
            notify(value);
        });
        let renderer = vnt_render::Session::new(device, hardware, renderer_event, request);
        let inbox = Arc::new((Mutex::new(Inbox::default()), Condvar::new()));
        let (queue, render) = (inbox.clone(), renderer.clone());
        let worker = std::thread::Builder::new()
            .name("video-receive".into())
            .spawn(move || loop {
                let (received,message) = {
                    let mut state = queue.0.lock().unwrap();
                    while state.messages.is_empty() && !state.closed {
                        state = queue.1.wait(state).unwrap();
                    }
                    if state.closed {
                        if state.messages.len()>=512 {event(serde_json::json!({"type":"rendererError","reason":"原生视频控制队列溢出"}));}
                        break;
                    }
                    state.messages.pop_front().unwrap()
                };
                match message {
                    BridgeMsg::Text(text) => {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                            if value["type"]=="streamInfo" {
                                if let (Some(id),Some(generation))=(value["streamId"].as_u64(),value["generation"].as_u64()) {
                                    queue.0.lock().unwrap().waiting.retain(|(stream,epoch)|*stream!=id as u32 || *epoch>=generation as u32);
                                }
                            } else if value["type"]=="screensState" {
                                if let Some(screens)=value["screens"].as_array() {
                                    queue.0.lock().unwrap().waiting.retain(|(id,_)|screens.iter().any(|screen|screen["streamId"]==*id));
                                }
                            }
                            render.text(value);
                        }
                    }
                    BridgeMsg::Video {
                        stream_id,
                        generation,
                        keyframe,
                        pts_ms,
                        data,
                        trace,
                    } => render.packet_timed(stream_id, generation, keyframe, pts_ms, data,received,trace),
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Self {
            renderer,
            control,
            inbox,
            worker: Some(worker),
        }))
    }
    pub fn set_control(&self, tx: tokio::sync::mpsc::Sender<vnt_proto::control::ControlMessage>) {
        *self.control.lock().unwrap() = Some(tx);
    }
}

#[tauri::command]
pub async fn video_capabilities() -> Result<Vec<serde_json::Value>, String> {
    tauri::async_runtime::spawn_blocking(capabilities)
        .await
        .map_err(|e| e.to_string())?
}
