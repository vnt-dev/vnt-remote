//! QUIC reliable streams carry session control and files. Each screen has a
//! local capture worker. The screen router sends media over QUIC DATAGRAM.

#[cfg(test)]
mod agent_tests;
#[cfg(test)]
mod browser_fixture;
mod congestion;
#[cfg(test)]
mod managed_session_tests;
#[cfg(test)]
mod multiscreen_tests;
mod portable;
mod video;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::EventSink;
use congestion::{FeedbackInbox, FeedbackSample, KeyframeGate, SendCongestion};
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use vnt_capture::{CaptureCancelHandle, SharedCapture};
use vnt_codec::VideoEncoder;
use vnt_net::datagram::Datagram as UdpSocket;
use vnt_net::tcp::ControlChannel;
use vnt_proto::control::ControlMessage;
mod input;
use vnt_proto::negotiate::negotiate_format;
use vnt_proto::pb;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub password: String,
    pub port: u16,
    pub monitor_index: u32,
    pub region: Option<vnt_capture::ScreenRegion>,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Windows、Linux 可关闭硬件编码。macOS 始终要求硬件编码。
    pub hardware_encode: bool,
    pub audio: bool,
    /// 仅共享屏幕（观看模式）：忽略客户端输入事件，剪贴板同步强制关闭。
    pub view_only: bool,
    /// 剪贴板同步服务（会话注册/进度事件出口）。
    pub clipboard: Arc<crate::clipboard::ClipboardService>,
    /// 测试用：合成帧源代替真实抓屏（无人值守桌面 WGC 无新帧时保证可测）。
    #[doc(hidden)]
    pub synthetic: bool,
}

// Standalone fixtures such as android_fixture link the library without cfg(test).
// Keep their synthetic capture, region validation and announced topology identical.
fn synthetic_monitor(index: u32) -> vnt_capture::MonitorInfo {
    match std::env::var("VNT_TEST_RESOLUTION").as_deref() {
        Ok("3840x2160") => return vnt_capture::synthetic_monitor(index, 3840, 2160),
        Ok("2560x1440") => return vnt_capture::synthetic_monitor(index, 2560, 1440),
        Ok("1920x1080") => return vnt_capture::synthetic_monitor(index, 1920, 1080),
        _ if std::env::var_os("VNT_TEST_1080P").is_some() => {
            return vnt_capture::synthetic_monitor(index, 1920, 1080);
        }
        _ => {}
    }
    vnt_capture::synthetic_monitor(index, 1280, 720)
}

fn synthetic_capture() -> SharedCapture {
    let monitor = synthetic_monitor(0);
    SharedCapture::synthetic(monitor.width, monitor.height)
}

impl ServerConfig {
    fn encoder_mode(&self, requested: pb::EncoderMode) -> Result<pb::EncoderMode, &'static str> {
        use pb::EncoderMode::{Auto, Hardware, Software};
        if cfg!(target_os = "macos") {
            return match requested {
                Software => Err("macOS 被控端仅支持 VideoToolbox 硬件编码，请选择自动或硬件编码"),
                Auto | Hardware => Ok(Hardware),
            };
        }
        match requested {
            Hardware if !self.hardware_encode => {
                Err("被控端已关闭硬件编码，请在被控端开启硬件编码或更改主控端的编码方式")
            }
            Auto if !self.hardware_encode => Ok(Software),
            _ => Ok(requested),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub transport: vnt_proto::Transport,
    pub session_id: u32,
    pub peer: String,
    pub codec: String,
    pub hardware: bool,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    /// 仅共享屏幕（观看模式）会话。
    pub view_only: bool,
    pub audio_enabled: bool,
}

pub struct ServerHandle {
    #[cfg(target_os = "linux")]
    grant: Option<vnt_linux::portal::Grant>,
    overlay_context: ServerContext,
    pub port: u16,
    active: SessionRegistry,
    capture: SharedCapture,
    audio: vnt_audio::SharedAudio,
    stop_tx: tokio::sync::watch::Sender<bool>,
    /// 监听/UDP 等基础任务。
    tasks: Vec<tokio::task::JoinHandle<()>>,
    quic_drivers: Option<TaskTracker>,
    /// 已建立的会话任务（含仍在握手中的），stop 时逐一终止。
    sessions: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl ServerHandle {
    pub fn is_running(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.grant.as_ref().is_some_and(|grant| !grant.active()) {
            return false;
        }
        !*self.stop_tx.borrow()
    }
    pub fn accept_overlay(
        &self,
        channel: vnt_net::session::SessionChannel,
        peer: SocketAddr,
        media: Arc<UdpSocket>,
    ) {
        if !self.is_running() {
            return;
        }
        let mut context = self.overlay_context.clone();
        context.udp = Some(media);
        let task = tokio::spawn(async move {
            if let Err(error) = handle_channel(channel, peer, context).await {
                tracing::warn!("VNT 被控会话结束：{error}");
            }
        });
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|t| !t.is_finished());
        sessions.push(task);
    }

    pub fn active_sessions(&self) -> Vec<SessionInfo> {
        self.active
            .lock()
            .unwrap()
            .values()
            .filter_map(|a| a.info.clone())
            .collect()
    }

    /// 停止服务：通知所有会话（含管线线程）退出，等待清理完成后兜底 abort。
    pub async fn stop(mut self) {
        // 1) 广播停止：会话 reader 循环 select 感知，会话的停止看门狗
        //    取消帧队列直接唤醒管线线程
        self.capture.cancel();
        self.audio.stop();
        let _ = self.stop_tx.send(true);
        // 2) 立即终止监听/UDP 基础任务（不再接受新连接/新绑定）
        for t in self.tasks.drain(..) {
            t.abort();
            let _ = t.await;
        }
        // 3) 等待会话任务自行清理（发送 SessionEnd、停管线、释放会话槽），
        //    最多 3 秒，超时强制 abort（此时管线线程也会因帧队列取消自行退出）
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let sessions: Vec<_> = self.sessions.lock().unwrap().drain(..).collect();
        for jh in sessions {
            while !jh.is_finished() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if !jh.is_finished() {
                tracing::warn!("会话任务未及时退出，强制终止");
                jh.abort();
            }
            let _ = jh.await; // Abort requests cancellation; await its resource cleanup.
        }
        if let Some(drivers) = &self.quic_drivers {
            drivers.close();
            if tokio::time::timeout_at(deadline, drivers.wait())
                .await
                .is_err()
            {
                tracing::warn!("等待 QUIC 释放 UDP socket 超时");
            }
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.capture.cancel();
        self.audio.stop();
        let _ = self.stop_tx.send(true);
        for task in &self.tasks {
            task.abort();
        }
        for task in self.sessions.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

type SessionRegistry = Arc<std::sync::Mutex<HashMap<u32, ActiveSession>>>;

/// Registration is removed on all exits, including failed handshakes and abort.
struct SessionRegistration {
    sessions: SessionRegistry,
    id: u32,
    sink: Arc<dyn EventSink>,
    reason: String,
}
impl Drop for SessionRegistration {
    fn drop(&mut self) {
        let removed = self.sessions.lock().unwrap().remove(&self.id);
        if removed.is_some_and(|a| a.info.is_some()) {
            self.sink.emit_json(
                "server://session-end",
                serde_json::json!({
                    "sessionId": self.id, "reason": self.reason,
                })
                .to_string(),
            );
        }
    }
}

/// Bridge cancellation that can precede the lazy capture subscription.
#[derive(Clone, Default)]
struct SessionCapture(Arc<std::sync::Mutex<SessionCaptureState>>);

#[derive(Default)]
struct SessionCaptureState {
    cancelled: bool,
    handle: Option<CaptureCancelHandle>,
}

impl SessionCapture {
    fn attach(&self, handle: CaptureCancelHandle) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.cancelled {
            drop(state);
            handle.cancel();
            return false;
        }
        state.handle = Some(handle);
        true
    }

    fn cancel(&self) {
        let handle = {
            let mut state = self.0.lock().unwrap();
            state.cancelled = true;
            state.handle.take()
        };
        if let Some(handle) = handle {
            handle.cancel();
        }
    }

    fn wake(&self) {
        if let Some(handle) = &self.0.lock().unwrap().handle {
            handle.wake();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.0.lock().unwrap().cancelled
    }
}

/// Task abort must also stop the synchronous pipeline and close its sockets.
struct SessionResources {
    capture_session: SessionCapture,
    pipeline_cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Capture EOF and thread panics must terminate the session just like explicit
/// encoder errors; otherwise TCP heartbeats keep a frozen video session alive.
struct PipelineExit(tokio::sync::watch::Sender<bool>, SessionCapture);

impl Drop for PipelineExit {
    fn drop(&mut self) {
        if !self.1.is_cancelled() {
            let _ = self.0.send(true);
        }
    }
}
impl Drop for SessionResources {
    fn drop(&mut self) {
        self.pipeline_cancel.cancel();
        self.capture_session.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[derive(Clone)]
struct ActiveSession {
    info: Option<SessionInfo>,
}

/// Includes pending authentication and established sessions, so incomplete
/// handshakes cannot allocate an unbounded number of tasks and frame buffers.
pub const MAX_CONNECTIONS: usize = 32;

pub async fn start(sink: Arc<dyn EventSink>, cfg: ServerConfig) -> Result<ServerHandle, String> {
    start_inner(sink, cfg, None).await
}

pub async fn start_portable(
    sink: Arc<dyn EventSink>,
    cfg: ServerConfig,
    config_path: std::path::PathBuf,
) -> Result<ServerHandle, String> {
    #[cfg(windows)]
    if !cfg.synthetic {
        crate::windows::desktop_effects::initialize();
    }
    start_inner(sink, cfg, Some(portable::Portable::new(config_path))).await
}

async fn start_inner(
    sink: Arc<dyn EventSink>,
    cfg: ServerConfig,
    portable: Option<Arc<portable::Portable>>,
) -> Result<ServerHandle, String> {
    start_with_source(sink, cfg, portable, None).await
}

/// Test/benchmark entry point with a deterministic capture source. The first
/// StreamReset advertises its actual dimensions, as for a monitor mode change.
#[doc(hidden)]
pub async fn start_with_capture(
    sink: Arc<dyn EventSink>,
    cfg: ServerConfig,
    capture: SharedCapture,
) -> Result<ServerHandle, String> {
    start_with_source(sink, cfg, None, Some(capture)).await
}

async fn start_with_source(
    sink: Arc<dyn EventSink>,
    cfg: ServerConfig,
    portable: Option<Arc<portable::Portable>>,
    source: Option<SharedCapture>,
) -> Result<ServerHandle, String> {
    if !(1..=144).contains(&cfg.fps)
        || !vnt_proto::validation::valid_target_bitrate(cfg.bitrate_kbps)
    {
        return Err("帧率或码率超出支持范围".into());
    }
    #[cfg(target_os = "linux")]
    let (cfg, grant) = if !cfg.synthetic && source.is_none() {
        let mut cfg = cfg;
        let grant = if vnt_linux::wayland() {
            let grant = vnt_linux::portal::authorize(
                !cfg.view_only,
                !cfg.view_only && cfg.clipboard.is_enabled(),
            )
            .await
            .map_err(|e| format!("Wayland 授权失败：{e:#}"))?;
            cfg.view_only |= !grant.control();
            if !grant.clipboard() {
                cfg.clipboard.set_enabled(false);
            }
            Some(grant)
        } else {
            None
        };
        let virtual_allowed = portable.as_ref().is_some_and(|local| {
            crate::store::load_existing_from(&local.path)
                .is_ok_and(|saved| saved.virtual_display && saved.allow_control)
        });
        let screens = match tokio::task::spawn_blocking(vnt_capture::list_available_monitors)
            .await
            .map_err(|e| e.to_string())?
        {
            Ok(list) => list,
            Err(vnt_capture::CaptureError::NoMonitor) if virtual_allowed => Vec::new(),
            Err(e) => return Err(e.to_string()),
        };
        if !(screens.is_empty() && virtual_allowed)
            && !screens
                .iter()
                .any(|screen| screen.index == cfg.monitor_index)
        {
            return Err("未授权所选屏幕".into());
        }
        (cfg, grant)
    } else {
        (cfg, None)
    };
    // Establish the process clock before capturing a frame. Otherwise the first
    // encode can initialize it after capture and produce an invalid zero stamp.
    let _ = vnt_proto::transport::now_us();
    let socket = tokio::net::UdpSocket::bind(("0.0.0.0", cfg.port))
        .await
        .map_err(|e| format!("QUIC 绑定端口 {} 失败: {e}", cfg.port))?;
    let port = socket.local_addr().map_err(|e| e.to_string())?.port();
    tracing::info!("被控端监听 QUIC 0.0.0.0:{port}");

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let clipboard = cfg.clipboard.clone();
    if cfg.synthetic {
        if let Some(portable) = &portable {
            portable.capture_available.store(true, Ordering::Release);
        }
    }
    let audio = vnt_audio::SharedAudio::new(cfg.synthetic);
    let session_slot: SessionRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let mut listener = {
        let portable = portable.clone();
        let password = cfg.password.clone();
        let passwords: vnt_net::quic::Password = Arc::new(move || {
            if let Some(portable) = &portable {
                crate::store::load_existing_from(&portable.path)
                    .map(|cfg| cfg.password)
                    .map_err(std::io::Error::other)
            } else {
                Ok(password.clone())
            }
        });
        vnt_net::quic::Listener::new(socket, cfg.password.clone(), passwords)
            .await
            .map_err(|e| format!("初始化 QUIC 监听失败: {e}"))?
    };
    let quic_drivers = Some(listener.driver_tasks());
    let input_owners = Arc::new(std::sync::Mutex::new(InputOwners::default()));
    let capture = source.unwrap_or_else(|| {
        if cfg.synthetic {
            synthetic_capture()
        } else if let Some(portable) = &portable {
            SharedCapture::resilient_monitor(
                cfg.monitor_index,
                portable.desktop.clone(),
                portable.capture_available.clone(),
            )
        } else {
            SharedCapture::monitor(cfg.monitor_index)
        }
    });
    // Keep all capabilities; each session filters its own configuration snapshot.
    let caps = vnt_codec::probe_caps();
    if let Some(portable) = &portable {
        portable
            .captures
            .lock()
            .unwrap()
            .insert(cfg.monitor_index, capture.clone());
    }
    for c in &caps {
        tracing::info!("编码能力: {c:?}");
    }
    let sessions: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut tasks = Vec::new();
    if let Some(portable) = portable.clone() {
        clipboard.set_enabled(false);
        tasks.push(tokio::spawn(
            portable.watch(Some(clipboard.clone()), stop_rx.clone()),
        ));
    }

    #[cfg(target_os = "linux")]
    if let Some(grant) = &grant {
        let mut revoked = grant.revoked();
        let stop = stop_tx.clone();
        let screen = capture.clone();
        let sound = audio.clone();
        let events = sink.clone();
        let clip = clipboard.clone();
        tasks.push(tokio::spawn(async move {
            let _ = revoked.wait_for(|closed| *closed).await;
            stop.send_replace(true);
            screen.cancel();
            sound.stop();
            clip.set_enabled(false);
            events.emit_json(
                "server://sessionEnded",
                "{\"reason\":\"portalClosed\"}".into(),
            );
        }));
    }
    let overlay_context = ServerContext {
        worker: false,
        snapshot: None,
        service_desktop: None,
        portable: portable.clone(),
        capture: capture.clone(),
        audio: audio.clone(),
        input_owners: input_owners.clone(),
        cfg: cfg.clone(),
        caps: caps.clone(),
        session_slot: session_slot.clone(),
        udp: None,
        sink: sink.clone(),
        stop_rx: stop_rx.clone(),
        clipboard: clipboard.clone(),
    };
    let admission = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    if let Some(local) = &portable {
        let path = local.path.clone();
        let context = overlay_context.clone();
        let read = path.clone();
        let load: vnt_webrtc::Load = Arc::new(move || {
            let cfg = crate::store::load_existing_from(&read)?;
            Ok((cfg.web, cfg.password, cfg.allow_control))
        });
        let permits = admission.clone();
        let open: vnt_webrtc::Open = Arc::new(move |hello, channel| {
            let context = context.clone();
            let path = path.clone();
            let permits = permits.clone();
            Box::pin(async move {
                let _permit = permits.try_acquire_owned()?;
                let mut cfg =
                    tokio::task::spawn_blocking(move || crate::store::load_existing_from(&path))
                        .await??;
                anyhow::ensure!(cfg.web.enabled, "网页访问已关闭");
                cfg.allow_control &= !hello.view_only;
                #[cfg(target_os = "linux")]
                if vnt_linux::wayland() {
                    let (control, clipboard) = vnt_linux::portal::permissions();
                    cfg.allow_control &= control;
                    cfg.clipboard &= clipboard;
                }
                cfg.clipboard &= cfg.allow_control;
                serve_screens(channel, ([127, 0, 0, 1], 0).into(), context, cfg, hello)
                    .await
                    .map_err(anyhow::Error::msg)
            })
        });
        let mut stop = stop_rx.clone();
        tasks.push(tokio::spawn(async move {
            tokio::select! {_=stop.changed()=>{},_=vnt_webrtc::listen(load,open)=>{}}
        }));
    }
    {
        let context = overlay_context.clone();
        let sessions = sessions.clone();
        let admission = admission.clone();
        tasks.push(tokio::spawn(async move {
            #[cfg(target_os = "macos")]
            let _activity = (!context.cfg.synthetic).then(vnt_macos::HostActivity::begin);
            let mut stopping = context.stop_rx.clone();
            while !*stopping.borrow() {
                let accepted = tokio::select! {
                    biased;
                    _ = stopping.changed() => break,
                    value = listener.accept() => match value {
                        Some(v) => v,
                        None => {
                            tracing::error!(port, code="LISTENER_CLOSED", "QUIC 监听意外结束");
                            break;
                        }
                    },
                };
                let Ok(permit) = admission.clone().try_acquire_owned() else {
                    let mut channel = accepted.channel;
                    let _ = channel
                        .send(&ControlMessage::Denied(pb::Denied {
                            reason: "已达到最大连接数".into(),
                        }))
                        .await;
                    continue;
                };
                let mut context = context.clone();
                context.udp = Some(accepted.media);
                let task = tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) =
                        handle_channel(accepted.channel, accepted.peer, context).await
                    {
                        tracing::warn!("QUIC 被控会话结束: {error}");
                    }
                });
                let mut sessions = sessions.lock().unwrap();
                sessions.retain(|task| !task.is_finished());
                sessions.push(task);
            }
        }));
    }
    Ok(ServerHandle {
        #[cfg(target_os = "linux")]
        grant,
        overlay_context,
        port,
        active: session_slot,
        capture,
        audio,
        stop_tx,
        tasks,
        quic_drivers,
        sessions,
    })
}

#[derive(Clone)]
struct ServerContext {
    /// Internal per-screen capture channel; never selected from peer input.
    worker: bool,
    snapshot: Option<crate::config::AppConfig>,
    service_desktop: Option<Arc<vnt_capture::DesktopCapture>>,
    portable: Option<Arc<portable::Portable>>,
    capture: SharedCapture,
    audio: vnt_audio::SharedAudio,
    input_owners: Arc<std::sync::Mutex<InputOwners>>,
    cfg: ServerConfig,
    caps: Vec<vnt_proto::negotiate::EncoderCap>,
    session_slot: SessionRegistry,
    udp: Option<Arc<UdpSocket>>,
    sink: Arc<dyn EventSink>,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    clipboard: Arc<crate::clipboard::ClipboardService>,
}

fn session_ready(portable: &portable::Portable, video_stopped: &AtomicBool) -> bool {
    portable.normal_desktop() && (portable.available() || video_stopped.load(Ordering::Acquire))
}

// Display enumeration can wait for WindowServer during a display transition.
// Leave the async executor free to accept the next QUIC handshake.
async fn session_monitors() -> Result<Vec<vnt_capture::MonitorInfo>, String> {
    tokio::task::spawn_blocking(vnt_capture::list_monitors)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn serve_screens<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
    mut channel: ControlChannel<S>,
    peer: SocketAddr,
    context: ServerContext,
    saved: crate::config::AppConfig,
    hello: pb::Hello,
) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
    Box::pin(async move {
        let monitors = if context.cfg.synthetic {
            vec![synthetic_monitor(0)]
        } else {
            match tokio::task::spawn_blocking(vnt_capture::list_available_monitors)
                .await
                .map_err(|e| e.to_string())?
            {
                Ok(monitors) => monitors,
                Err(vnt_capture::CaptureError::NoMonitor) if saved.virtual_display => Vec::new(),
                Err(error) => {
                    let _ = channel
                        .send(&ControlMessage::Denied(pb::Denied {
                            reason: error.to_string(),
                        }))
                        .await;
                    return Ok(());
                }
            }
        };
        #[cfg(target_os = "linux")]
        let saved = if !context.cfg.synthetic && vnt_linux::wayland() {
            // Portal node IDs are ephemeral. The current grant is the complete selection.
            let mut selected = saved;
            selected.selected_targets = monitors
                .iter()
                .map(|m| crate::config::CaptureTarget::Monitor {
                    name: m.name.clone(),
                })
                .collect();
            selected
        } else {
            saved
        };
        let (display, targets) =
            match crate::virtual_display::Session::prepare(&saved, &hello, &monitors, false, false)
                .await
            {
                Ok(targets) => targets,
                Err(reason) => {
                    let _ = channel
                        .send(&ControlMessage::Denied(pb::Denied { reason }))
                        .await;
                    return Ok(());
                }
            };
        if targets.iter().all(|t| !t.info.available) {
            let _ = channel
                .send(&ControlMessage::Denied(pb::Denied {
                    reason: "所有采集目标均不可用".into(),
                }))
                .await;
            return Ok(());
        }
        let mut token = vec![0; 16];
        getrandom::fill(&mut token).map_err(|e| e.to_string())?;
        let peer_target = Arc::new(RwLock::new(
            matches!(hello.transport, 3 | 4).then_some(peer),
        ));
        let (tx, rx) = mpsc::channel(64);
        let (input_moves, moves) = tokio::sync::watch::channel(None);
        let id = {
            let mut sessions = context.session_slot.lock().unwrap();
            loop {
                let mut bytes = [0; 4];
                getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
                let id = u32::from_be_bytes(bytes).max(1);
                if let std::collections::hash_map::Entry::Vacant(e) = sessions.entry(id) {
                    e.insert(ActiveSession { info: None });
                    break id;
                }
            }
        };
        let mut registration = SessionRegistration {
            sessions: context.session_slot.clone(),
            id,
            sink: context.sink.clone(),
            reason: "多屏会话结束".into(),
        };
        tx.send(ControlMessage::Welcome(pb::Welcome {
            system: vnt_proto::system::local() as i32,
            bind_token: token.clone(),
            ..Default::default()
        }))
        .await
        .map_err(|e| e.to_string())?;
        let cancel = CancellationToken::new();
        let watcher_cancel = cancel.clone();
        let mut stop = context.stop_rx.clone();
        let watcher = tokio::spawn(async move {
            if !*stop.borrow() {
                let _ = stop.changed().await;
            }
            watcher_cancel.cancel();
        });
        let guard = AbortTask(watcher);
        let udp = if hello.transport != 2 {
            context.udp.clone()
        } else {
            None
        };
        let _pointer_task = if matches!(hello.transport, 3 | 4) {
            udp.as_ref().map(|udp| {
                AbortTask(vnt_net::input::receive(
                    udp.clone(),
                    id,
                    token,
                    peer,
                    cancel.clone(),
                    input_moves,
                ))
            })
        } else {
            None
        };
        let open_context = context.clone();
        let open: crate::screens::Open = Arc::new(move |mut snapshot, hello| {
            let mut context = open_context.clone();
            Box::pin(async move {
                if !context.cfg.synthetic {
                    crate::screens::resolve_backend(&mut snapshot, &session_monitors().await?)?;
                }
                context.worker = true;
                context.snapshot = Some(snapshot.clone());
                context.session_slot = Default::default();
                context.sink = Arc::new(crate::NoopEventSink);
                let (local, remote) = vnt_net::session::local_pair();
                let task = tokio::spawn(async move {
                    let _ = Box::pin(handle_channel(remote, peer, context)).await;
                });
                crate::screens::handshake(local, hello, &snapshot.password, task).await
            })
        });
        let registry = context.session_slot.clone();
        let sink = context.sink.clone();
        let browser = peer.port() == 0;
        let started = Arc::new(move |welcome: &pb::Welcome| {
            let info = SessionInfo {
                transport: vnt_proto::Transport::from_wire(welcome.transport)
                    .unwrap_or(vnt_proto::Transport::Tcp),
                session_id: id,
                peer: if browser {
                    format!("WebRTC · {id}")
                } else {
                    peer.to_string()
                },
                codec: vnt_proto::Codec::from_proto(welcome.codec())
                    .map(|c| c.as_str())
                    .unwrap_or("h264")
                    .into(),
                hardware: welcome.hardware,
                encoder_name: welcome.encoder_name.clone(),
                width: welcome.width,
                height: welcome.height,
                view_only: welcome.view_only,
                audio_enabled: welcome.audio_enabled,
            };
            if let Some(active) = registry.lock().unwrap().get_mut(&id) {
                active.info = Some(info.clone());
            }
            sink.emit_json(
                "server://session",
                serde_json::to_string(&info).unwrap_or_default(),
            );
        });
        let result = crate::screens::serve(
            channel,
            hello,
            targets,
            open,
            crate::screens::Transport {
                display,
                browser,
                moves: Some(moves),
                session_id: id,
                udp,
                peer: peer_target,
                updates: rx,
                cancel,
                started,
            },
        )
        .await;
        drop(guard);
        if let Err(reason) = &result {
            registration.reason.clone_from(reason);
        }
        tracing::info!(session_id = id, reason = %registration.reason, "被控端释放多屏会话");
        result
    })
}

pub(crate) struct AbortTask(pub(crate) tokio::task::JoinHandle<()>);
impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn handle_conn<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    peer: SocketAddr,
    context: ServerContext,
) -> Result<(), String> {
    handle_channel(ControlChannel::new(stream), peer, context).await
}

async fn handle_channel<
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
>(
    mut channel: ControlChannel<S>,
    peer: SocketAddr,
    context: ServerContext,
) -> Result<(), String> {
    let parent_context = context.clone();
    let ServerContext {
        worker,
        snapshot,
        service_desktop,
        portable,
        capture,
        audio,
        input_owners,
        cfg,
        caps,
        session_slot,
        udp,
        sink,
        mut stop_rx,
        clipboard,
    } = context;
    // ---- 握手 ----
    let hello = tokio::time::timeout(Duration::from_secs(10), channel.recv())
        .await
        .map_err(|_| "握手超时".to_string())?;
    let mut hello = match hello {
        Ok(Some(ControlMessage::Hello(h))) => h,
        Ok(_) => return Ok(()),
        Err(_) => return Ok(()),
    };
    if vnt_proto::system::from_wire(hello.system).is_err() {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "主控系统信息缺失或无效，请同步升级双方程序".into(),
            }))
            .await;
        return Ok(());
    }
    hello.video_capabilities =
        vnt_proto::system::video_capabilities(hello.system, hello.video_capabilities);
    if hello.proto_ver != vnt_proto::PROTO_VER || hello.desktop_effects.is_none() {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "协议版本不匹配，请同步升级主控与被控".into(),
            }))
            .await;
        return Ok(());
    }
    // External sessions have exactly one media contract. Internal worker IPC
    // remains a reliable local stream and is the only place where TCP is valid.
    if !worker
        && (hello.transport != vnt_proto::Transport::Quic.to_proto() as i32
            || hello.fec_version != vnt_net::fec::VERSION)
    {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "仅支持 QUIC 数据通道；旧 TCP/Hybrid/UDP 模式已停用".into(),
            }))
            .await;
        return Ok(());
    }
    let (nonce, proof) = vnt_net::auth::challenge(&mut channel)
        .await
        .map_err(|e| format!("密码认证失败: {e}"))?;
    // One snapshot supplies authentication and all policies for this session.
    // Updating a session must never change the shared clipboard policy.
    let mut cfg = cfg;
    let mut capture = capture;
    let original_monitor = cfg.monitor_index;
    let mut portable = portable;
    let mut saved_config = None;
    let clipboard_enabled = if let Some(portable) = &portable {
        let saved = match snapshot
            .clone()
            .map(Ok)
            .unwrap_or_else(|| crate::store::load_existing_from(&portable.path))
        {
            Ok(saved) => saved,
            Err(error) => {
                let _ = channel
                    .send(&ControlMessage::Denied(pb::Denied {
                        reason: "被控端无法读取配置，请检查配置文件".into(),
                    }))
                    .await;
                return Err(format!("读取被控配置失败: {error}"));
            }
        };
        #[cfg(target_os = "linux")]
        let saved = if !cfg.synthetic && vnt_linux::wayland() {
            let mut authorized = saved;
            let (control, clipboard) = vnt_linux::portal::permissions();
            authorized.allow_control &= control;
            authorized.clipboard &= clipboard;
            authorized
        } else {
            saved
        };
        saved_config = Some(saved.clone());
        cfg.region = match if snapshot.is_none() {
            Ok(None)
        } else {
            saved.selected_region()
        } {
            Ok(region) => region,
            Err(reason) => {
                let _ = channel
                    .send(&ControlMessage::Denied(pb::Denied { reason }))
                    .await;
                return Ok(());
            }
        };
        cfg.password = saved.password;
        cfg.monitor_index = saved.monitor_index;
        cfg.hardware_encode = saved.hardware_encode;
        cfg.audio = saved.audio;
        cfg.view_only = !saved.allow_control;
        saved.clipboard
    } else {
        clipboard.is_enabled()
    };
    cfg.view_only |= hello.view_only;
    let authenticated = vnt_proto::auth::verify_remote(&cfg.password, &nonce, &proof);
    if !authenticated {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "密码错误".into(),
            }))
            .await;
        tracing::warn!("客户端 {peer} 密码错误");
        return Ok(());
    }
    #[cfg(windows)]
    let _effects = if snapshot.is_none() && portable.is_some() && !cfg.synthetic && !cfg.view_only {
        let settings = crate::windows::desktop_effects::Settings::from(
            hello
                .desktop_effects
                .as_ref()
                .expect("validated desktop effects"),
        );
        tokio::task::spawn_blocking(move || {
            crate::windows::desktop_effects::Lease::acquire(settings)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    if !worker {
        let saved = if let Some(mut saved) = saved_config {
            saved.allow_control &= !hello.view_only;
            saved
        } else {
            let monitors = if cfg.synthetic {
                vec![synthetic_monitor(0)]
            } else {
                tokio::task::spawn_blocking(vnt_capture::list_available_monitors)
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?
            };
            let mut saved = crate::config::AppConfig::initial(&monitors);
            saved.password = cfg.password.clone();
            saved.hardware_encode = cfg.hardware_encode;
            saved.audio = cfg.audio;
            saved.allow_control = !cfg.view_only;
            saved.clipboard = clipboard_enabled;
            if let Some(region) = &cfg.region {
                saved.screen_regions = vec![region.clone()];
                saved.selected_targets = vec![crate::config::CaptureTarget::Region {
                    id: region.id.clone(),
                }];
            } else if let Some(monitor) = monitors.iter().find(|m| m.index == cfg.monitor_index) {
                saved.selected_targets = vec![crate::config::CaptureTarget::Monitor {
                    name: monitor.name.clone(),
                }];
            }
            saved
        };
        return serve_screens(channel, peer, parent_context, saved, hello).await;
    }
    if portable.is_none() {
        if let Some(saved) = &snapshot {
            cfg.monitor_index = saved.monitor_index;
            cfg.region = saved.selected_region()?;
        }
    }
    if portable.as_ref().is_some_and(|p| !p.normal_desktop()) {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "免安装版仅支持当前用户的普通桌面，请解锁后重试".into(),
            }))
            .await;
        return Ok(());
    }
    if vnt_proto::color_depth::from_wire(hello.color_depth).is_none()
        || hello.fec_version > vnt_net::fec::VERSION
        || (hello.transport == 2 && hello.fec_version != 0)
        || pb::ChromaSampling::try_from(hello.chroma_sampling).is_err()
        || pb::EncoderMode::try_from(hello.encoder_mode).is_err()
        || !(1..=144).contains(&hello.fps)
        || !vnt_proto::validation::valid_target_bitrate(hello.bitrate_kbps)
        || !crate::resolution::validate(
            hello.resolution_mode,
            hello.target_width,
            hello.target_height,
        )
    {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "视频参数超出允许范围".into(),
            }))
            .await;
        return Ok(());
    }
    let requested_encoder_mode = hello.encoder_mode();
    let encoder_mode = match cfg.encoder_mode(requested_encoder_mode) {
        Ok(mode) => mode,
        Err(reason) => {
            let _ = channel
                .send(&ControlMessage::Denied(pb::Denied {
                    reason: reason.into(),
                }))
                .await;
            return Ok(());
        }
    };
    let transport = match vnt_proto::Transport::from_wire(hello.transport) {
        Ok(mode) if mode == vnt_proto::Transport::Tcp || udp.is_some() => mode,
        result => {
            let reason = match result {
                Err(e) => e,
                _ => "UDP 不可用，请选择纯 TCP",
            };
            let _ = channel
                .send(&ControlMessage::Denied(pb::Denied {
                    reason: reason.into(),
                }))
                .await;
            return Ok(());
        }
    };
    if let Some(region) = &cfg.region {
        let result = if !portable::normal_desktop() && !cfg.synthetic {
            Err("区域共享在锁屏或安全桌面暂停".to_string())
        } else {
            let monitors = if cfg.synthetic {
                Ok(vec![synthetic_monitor(0)])
            } else {
                session_monitors().await
            };
            monitors.and_then(|monitors| region.resolve(&monitors).map(|m| m.index))
        };
        match result {
            Ok(index) => cfg.monitor_index = index,
            Err(reason) => {
                let _ = channel
                    .send(&ControlMessage::Denied(pb::Denied { reason }))
                    .await;
                return Ok(());
            }
        }
    }
    if cfg.monitor_index != original_monitor {
        if let Some(root) = &portable {
            let selected = root
                .monitors
                .lock()
                .unwrap()
                .entry(cfg.monitor_index)
                .or_insert_with(|| {
                    let monitor = portable::Portable::new(root.path.clone());
                    #[cfg(test)]
                    let monitor = {
                        let mut monitor = monitor;
                        Arc::get_mut(&mut monitor).unwrap().probe = root.probe.clone();
                        monitor
                    };
                    monitor
                        .desktop
                        .store(root.normal_desktop(), Ordering::Release);
                    monitor
                        .capture_available
                        .store(cfg.synthetic, Ordering::Release);
                    tokio::spawn(monitor.clone().watch(None, stop_rx.clone()));
                    monitor
                })
                .clone();
            portable = Some(selected);
        }
    }
    if let Some(portable) = &portable {
        capture = portable
            .captures
            .lock()
            .unwrap()
            .entry(cfg.monitor_index)
            .or_insert_with(|| {
                if cfg.synthetic {
                    synthetic_capture()
                } else {
                    SharedCapture::resilient_monitor(
                        cfg.monitor_index,
                        portable.desktop.clone(),
                        portable.capture_available.clone(),
                    )
                }
            })
            .clone();
    }
    if let (Some(base), Some(region)) = (&portable, &cfg.region) {
        portable = Some(portable::Portable::for_region(
            base.clone(),
            region.clone(),
            cfg.monitor_index,
        ));
    }
    let caps: Vec<_> = caps
        .into_iter()
        .filter(|cap| match encoder_mode {
            pb::EncoderMode::Auto => true,
            pb::EncoderMode::Hardware => cap.hardware,
            pb::EncoderMode::Software => !cap.hardware,
        })
        .collect();
    cfg.fps = hello.fps;
    cfg.bitrate_kbps = hello.bitrate_kbps;
    let view_only = cfg.view_only;
    let mut bind_token = if transport != vnt_proto::Transport::Tcp {
        vec![0u8; 16]
    } else {
        Vec::new()
    };
    getrandom::fill(&mut bind_token).map_err(|e| format!("生成会话凭证失败: {e}"))?;
    let (control_tx, control_rx) = mpsc::channel::<ControlMessage>(64);
    let udp_peer = Arc::new(RwLock::new(
        matches!(
            transport,
            vnt_proto::Transport::Vnt | vnt_proto::Transport::Quic
        )
        .then_some(peer),
    ));
    // Reserve a collision-free ID atomically without replacing another peer.
    let session_id = {
        let mut sessions = session_slot.lock().unwrap();
        loop {
            let mut bytes = [0u8; 4];
            getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
            let id = u32::from_be_bytes(bytes).max(1);
            if let std::collections::hash_map::Entry::Vacant(entry) = sessions.entry(id) {
                entry.insert(ActiveSession { info: None });
                break id;
            }
        }
    };
    let mut registration = SessionRegistration {
        sessions: session_slot.clone(),
        id: session_id,
        sink: sink.clone(),
        reason: "connection ended".into(),
    };
    let _wire_budget = udp
        .as_ref()
        .and_then(|socket| vnt_net::transport::SessionBudget::new(socket, session_id).ok());

    // ---- 协商 ----
    let client_codecs: Vec<vnt_proto::Codec> = hello
        .codecs
        .iter()
        .filter_map(|c| {
            pb::Codec::try_from(*c)
                .ok()
                .and_then(vnt_proto::Codec::from_proto)
        })
        .collect();
    let client_hardware_codecs: Vec<_> = hello
        .hardware_codecs
        .iter()
        .filter_map(|c| {
            pb::Codec::try_from(*c)
                .ok()
                .and_then(vnt_proto::Codec::from_proto)
        })
        .collect();
    let Some((cap, video_format)) = negotiate_format(
        &caps,
        &client_codecs,
        &client_hardware_codecs,
        hello.chroma_sampling(),
        hello.hdr,
        hello.hevc_hdr,
        hello.hevc_hdr444,
        hello.hevc444,
    ) else {
        let description = if encoder_mode == pb::EncoderMode::Software
            && client_codecs.as_slice() == [vnt_proto::Codec::Hevc]
        {
            "HEVC 需要硬件编码，请启用硬件编码或选择 H.264"
        } else if encoder_mode == pb::EncoderMode::Software
            && client_codecs.as_slice() == [vnt_proto::Codec::Av1]
        {
            "AV1 需要硬件编码，请启用硬件编码或选择 H.264"
        } else {
            match encoder_mode {
                pb::EncoderMode::Auto => "无共同支持的编解码",
                pb::EncoderMode::Hardware => "被控端无兼容的硬件编码器",
                pb::EncoderMode::Software => "被控端无兼容的软件编码器",
            }
        };
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: format!("{description}（客户端可解: {client_codecs:?}）"),
            }))
            .await;
        return Ok(());
    };

    #[cfg(windows)]
    if cap.codec == vnt_proto::Codec::H264 && !cap.hardware {
        let prepared = tokio::task::spawn_blocking(vnt_codec::x264::prepare)
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
        if let Err(reason) = prepared {
            let _ = channel
                .send(&ControlMessage::Denied(pb::Denied { reason }))
                .await;
            return Ok(());
        }
    }

    // ---- 显示器 ----
    let monitors = match if cfg.synthetic {
        Ok(vec![synthetic_monitor(cfg.monitor_index)])
    } else {
        session_monitors().await
    } {
        Ok(m) => m,
        Err(e) => {
            let _ = channel
                .send(&ControlMessage::Denied(pb::Denied {
                    reason: format!("枚举显示器失败: {e}"),
                }))
                .await;
            return Err(format!("枚举显示器失败: {e}"));
        }
    };
    let selected = service_desktop.as_ref().and_then(|d| d.snapshot().monitor);
    let secure = service_desktop.as_ref().is_some_and(|d| {
        !d.snapshot()
            .desktop
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("default"))
    });
    let Some(monitor) = selected
        .as_ref()
        .or_else(|| {
            monitors
                .iter()
                .find(|m| !secure && m.index == cfg.monitor_index)
        })
        .or_else(|| {
            service_desktop
                .as_ref()
                .and_then(|_| monitors.iter().find(|m| m.primary).or(monitors.first()))
        })
    else {
        let _ = channel
            .send(&ControlMessage::Denied(pb::Denied {
                reason: "指定的显示器不存在".into(),
            }))
            .await;
        return Err("指定的显示器不存在".into());
    };
    let mut monitor = monitor.clone();
    if cfg.synthetic {
        // Keep test workload independent of a 4K/8K host display and whether
        // its GPU is available; real-desktop tests still use native dimensions.
        let source = synthetic_monitor(cfg.monitor_index);
        monitor.width = source.width;
        monitor.height = source.height;
    }

    // Physical display changes are owned by the Windows broker, never by a
    // disposable capture worker. Direct servers fall back to session scaling.
    let resolution_mode = if hello.resolution_mode == 2 {
        1
    } else {
        hello.resolution_mode
    };
    let resolution_reason = if hello.resolution_mode == 2 {
        "当前运行方式不支持修改显示模式，已回退软件缩放".to_string()
    } else {
        String::new()
    };
    let color_depth = vnt_proto::color_depth::from_wire(hello.color_depth).unwrap();
    let scale_target = (resolution_mode == 1).then_some((hello.target_width, hello.target_height));
    let (source_width, source_height) = cfg
        .region
        .as_ref()
        .map(|r| (r.width, r.height))
        .unwrap_or((monitor.width, monitor.height));
    let (output_width, output_height) = scale_target
        .map(|target| crate::resolution::dimensions(source_width, source_height, target))
        .unwrap_or((source_width, source_height));
    let fec =
        vnt_net::fec::Sender::negotiated(hello.fec_version, transport != vnt_proto::Transport::Tcp);
    let audio_enabled = cfg.audio && hello.audio_enabled;
    let mut capabilities = hello.capabilities & vnt_proto::platform_capabilities();
    if !clipboard_enabled || view_only {
        capabilities &= !(vnt_proto::CAP_TEXT
            | vnt_proto::CAP_IMAGE
            | vnt_proto::CAP_FILES
            | vnt_proto::CAP_FILE_PASTE);
    }
    if channel
        .send(&ControlMessage::Welcome(pb::Welcome {
            virtual_display: None,
            encoder_mode: requested_encoder_mode as i32,
            system: vnt_proto::system::local() as i32,
            color_depth,
            capabilities,
            fec_version: if fec.is_some() {
                vnt_net::fec::VERSION
            } else {
                0
            },
            screens: Vec::new(),
            host_edition: pb::HostEdition::Portable as i32,
            resolution_mode,
            resolution_reason,
            audio_enabled,
            session_token: Vec::new(),
            transport: transport.to_proto() as i32,
            proto_ver: vnt_proto::PROTO_VER,
            session_id,
            bind_token,
            video_format_reason: vnt_proto::negotiate::format_reason(
                hello.chroma_sampling(),
                hello.hdr,
                video_format,
            ),
            video_format: video_format as i32,
            codec: cap.codec.to_proto().into(),
            width: output_width,
            height: output_height,
            fps: cfg.fps,
            hardware: cap.hardware,
            decoder_config: Vec::new(), // Annex B 参数集随 IDR 内联
            encoder_name: cap.name.clone(),
            view_only: cfg.view_only,
            video_capabilities: hello.video_capabilities
                & (vnt_proto::VIDEO_CAP_ALL_SDR | vnt_proto::VIDEO_CAP_HDR),
        }))
        .await
        .is_err()
    {
        return Ok(());
    }
    tracing::info!(
        "客户端 {peer} 接入: transport={transport:?} codec={:?} hw={} encoder={} view_only={}",
        cap.codec,
        cap.hardware,
        cap.name,
        cfg.view_only
    );

    // ---- 会话资源（会话槽已在握手阶段原子占用）----
    let (reader, writer) = channel.into_split();
    let (net_tx, net_rx) = mpsc::channel::<VideoOut>(2);
    let (video_repair, _repair_task) = if transport != vnt_proto::Transport::Tcp {
        let (repair, task) =
            vnt_net::repair::VideoRepair::start(udp.as_ref().unwrap().clone(), udp_peer.clone());
        (Some(repair), Some(task))
    } else {
        (None, None)
    };
    // Cancellation exists before the lazy capture subscription is registered.
    let capture_session = SessionCapture::default();
    // 关键帧闸门 + 接收端求助计数：reader 与管线线程共享，统一节流所有
    // 关键帧请求（客户端请求、发送队列打满），避免拥塞时 IDR 风暴
    let keyframe_gate = Arc::new(KeyframeGate::new());
    let receiver_distress = Arc::new(AtomicU32::new(0));
    let feedback = Arc::new(FeedbackInbox::default());
    let background = Arc::new(AtomicBool::new(false));
    let format_downgrade = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let sent_stats = Arc::new(SentStats(
        Default::default(),
        (transport == vnt_proto::Transport::Tcp).then(|| writer.traffic()),
    ));
    // 管线故障中止信号：抓屏/编码失败时终止整个会话（而非静默占用槽）
    let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);

    let info = SessionInfo {
        transport,
        session_id,
        peer: peer.to_string(),
        codec: cap.codec.as_str().to_string(),
        hardware: cap.hardware,
        encoder_name: cap.name.clone(),
        width: output_width,
        height: output_height,
        view_only: cfg.view_only,
        audio_enabled,
    };
    session_slot
        .lock()
        .unwrap()
        .get_mut(&session_id)
        .unwrap()
        .info = Some(info.clone());
    sink.emit_json(
        "server://session",
        serde_json::to_string(&info).unwrap_or_default(),
    );
    let mut resources = SessionResources {
        capture_session: capture_session.clone(),
        pipeline_cancel: CancellationToken::new(),
        tasks: Vec::new(),
    };

    let video_stopped = Arc::new(AtomicBool::new(false));
    let (audio_tx, mut audio_rx) = mpsc::channel::<Arc<vnt_audio::EncodedFrame>>(4);
    if audio_enabled {
        match audio.subscribe() {
            Ok(mut subscription) => {
                let portable_audio = portable.clone();
                let audio_video_stopped = video_stopped.clone();
                let control = control_tx.clone();
                let udp = udp.clone();
                let peer = udp_peer.clone();
                let fec = fec.clone();
                resources.tasks.push(tokio::spawn(async move {
                    let initial = subscription.state.borrow_and_update().clone();
                    if control.send(ControlMessage::AudioState(initial)).await.is_err() { return; }
                    let mut send_failed = false;
                    loop {
                        tokio::select! {
                            biased;
                            changed = subscription.state.changed() => {
                                if changed.is_err() { break; }
                                let state = subscription.state.borrow_and_update().clone();
                                if control.send(ControlMessage::AudioState(state)).await.is_err() { break; }
                            }
                            frame = subscription.frames.recv() => {
                                let frame = match frame {
                                    Ok(frame) => frame,
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                    Err(_) => break,
                                };
                                if portable_audio.as_ref().is_some_and(|p| !session_ready(p,&audio_video_stopped) || frame.captured_at < *p.invalid_before.lock().unwrap()) { continue; }
                                if frame.captured_at.elapsed() > Duration::from_millis(60) { continue; }
                                if transport == vnt_proto::Transport::Tcp {
                                    // Drop on backpressure; never wait behind desktop/file data.
                                    let _ = audio_tx.try_send(frame);
                                } else if let Some(target) = *peer.read().await {
                                    {
                                        match tokio::time::timeout(Duration::from_millis(10), vnt_net::udp::send_audio(udp.as_ref().unwrap(),target,session_id,&frame.packet,fec.as_ref())).await {
                                            Ok(Err(error)) if !send_failed => {
                                                send_failed = true;
                                                let _ = control.send(ControlMessage::AudioState(pb::AudioState {
                                                    generation: frame.packet.generation, available: false,
                                                    reason: format!("音频发送失败：{error}").chars().take(250).collect(),
                                                })).await;
                                            }
                                            Ok(Ok(_)) if send_failed => {
                                                send_failed = false;
                                                let state = subscription.state.borrow().clone();
                                                let _ = control.send(ControlMessage::AudioState(state)).await;
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }));
            }
            Err(error) => {
                let _ = control_tx.try_send(ControlMessage::AudioState(pb::AudioState {
                    generation: 0,
                    available: false,
                    reason: format!("音频启动失败：{error}"),
                }));
            }
        }
    } else {
        drop(audio_tx);
    }

    // Bounded writes keep backpressure from blocking session shutdown indefinitely.
    let writer_abort = abort_tx.clone();
    let mut net_rx = Some(net_rx);
    let mut tcp_net_rx = if transport == vnt_proto::Transport::Tcp {
        net_rx.take()
    } else {
        None
    };
    // 剪贴板批量通道：按需读取的数据回复。容量小 → 天然背压，分片流量不会
    // 把 Pong/统计/输入回复挤到后面（控制消息在 select 中优先级更高）。
    let (clip_tx, clip_rx) = mpsc::channel::<ControlMessage>(crate::clipboard::OUT_QUEUE);
    // 对端剪贴板消息入口：reader 循环写、服务内的接收任务读
    let (clip_in_tx, clip_in_rx) =
        mpsc::channel::<crate::clipboard::InboundClipboard>(crate::clipboard::INBOUND_QUEUE);
    // 守卫 drop（含握手后的所有退出路径）即注销会话：取消进行中的传输
    let clipboard_guard = clipboard.register(crate::clipboard::SessionSpec {
        capabilities,
        session_id,
        file_tx: clip_tx,
        control_tx: control_tx.clone(),
        in_rx: clip_in_rx,
        session_cancel: CancellationToken::new(),
        sink: sink.clone(),
        // 观看模式：会话注册即禁用——本地复制不下发，对端消息也进不来
        enabled: clipboard_enabled && !view_only,
    });
    let clipboard_key = clipboard_guard.key();
    if !view_only {
        clipboard.allow_remote_paste(clipboard_key);
    }
    if let Some(portable) = &portable {
        clipboard.control_changed(clipboard_key, portable.available());
    }
    let control_connected = Arc::new(AtomicBool::new(true));
    let udp_reconfigure = Arc::new(AtomicBool::new(false));
    let mut clip_rx = clip_rx;
    let separate_files = writer.fork();
    let files_managed = separate_files.is_some();
    if let Some(mut files) = separate_files {
        let (_, empty) = mpsc::channel(1);
        let mut incoming = std::mem::replace(&mut clip_rx, empty);
        resources.tasks.push(tokio::spawn(async move {
            while let Some(message) = incoming.recv().await {
                if files.send_owned(message).await.is_err() {
                    break;
                }
            }
        }));
    }
    let (video_configured_tx, video_configured_rx) = tokio::sync::watch::channel(0u64);
    // A managed video producer can wait on its own bounded media lane without
    // parking the control writer (Pong/input/state must survive media pressure).
    if tcp_net_rx.is_some() {
        if let Some(mut media_writer) = writer.fork() {
            let mut videos = tcp_net_rx.take().unwrap();
            let media_portable = portable.clone();
            let media_desktop = service_desktop.clone();
            let media_cancel = resources.pipeline_cancel.clone();
            let media_abort = abort_tx.clone();
            let mut video_configured = video_configured_rx;
            resources.tasks.push(tokio::spawn(async move {
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = media_cancel.cancelled() => break,
                        frame = videos.recv() => match frame { Some(frame) => frame, None => break },
                    };
                    if !frame.current_for(media_portable.as_deref(),media_desktop.as_deref()) { continue; }
                    // The independent producer must not overtake a StreamReset
                    // which is still waiting in the application control inbox.
                    while *video_configured.borrow_and_update() < frame.config_revision {
                        tokio::select! {
                            biased;
                            _ = media_cancel.cancelled() => return,
                            changed = video_configured.changed() => if changed.is_err() { return; },
                        }
                    }
                    let sent = tokio::select! {
                        biased;
                        _ = media_cancel.cancelled() => break,
                        sent = media_writer.send_owned(frame.into_message(media_desktop.is_some())) => sent,
                    };
                    if sent.is_err() {
                        let _ = media_abort.send(true);
                        break;
                    }
                }
            }));
        }
    }
    let writer_index = resources.tasks.len();
    let writer_portable = portable.clone();
    let writer_video_stopped = video_stopped.clone();
    let writer_desktop = service_desktop.clone();
    resources.tasks.push(tokio::spawn(async move {
        let mut writer = writer;
        let mut control_rx = control_rx;
        let mut clip_rx = clip_rx;
        loop {
            let msg = tokio::select! {
                biased;
                msg = control_rx.recv() => match msg { Some(msg) => msg, None => break },
                frame = audio_rx.recv(), if !audio_rx.is_closed() || !audio_rx.is_empty() => {
                    let Some(frame) = frame else { continue };
                    if writer_portable.as_ref().is_some_and(|p| !session_ready(p,&writer_video_stopped) || frame.captured_at < *p.invalid_before.lock().unwrap()) { continue; }
                    if frame.captured_at.elapsed() > Duration::from_millis(60) { continue; }
                    ControlMessage::AudioFrame((*frame.packet).clone())
                }
                // Randomized inner selection gives file replies and video a
                // fair turn after the reliable-control and audio priorities.
                bulk = async {
                    tokio::select! {
                        video = async {
                            loop {
                                let video = tcp_net_rx.as_mut().unwrap().recv().await;
                                if video.as_ref().is_some_and(|v| !v.current_for(writer_portable.as_deref(),writer_desktop.as_deref())) { continue; }
                                break video;
                            }
                        }, if tcp_net_rx.is_some() => {
                            video.map(|v| v.into_message(writer_desktop.is_some()))
                        }
                        clip = clip_rx.recv(), if !files_managed => clip,
                    }
                }, if tcp_net_rx.is_some() || !files_managed => match bulk { Some(msg) => msg, None => break },
            };
            let ending = matches!(msg, ControlMessage::SessionEnd(_));
            let configures_video=matches!(msg,ControlMessage::StreamReset(_)) || matches!(&msg,ControlMessage::Agent(m) if matches!(m.payload,Some(pb::agent_message::Payload::Config(_))));
 if let ControlMessage::Agent(m)=&msg {
 if matches!(m.payload,Some(pb::agent_message::Payload::Video(_) | pb::agent_message::Payload::Config(_))) && writer_desktop.as_ref().is_some_and(|d|!d.accepts(m.generation)) {
 if configures_video { video_configured_tx.send_modify(|r|*r+=1); } continue;
 }
 }
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), writer.send_owned(msg)).await,
                Ok(Ok(()))
            ) {
                let _ = writer_abort.send(true);
                break;
            }
            if configures_video {
                video_configured_tx.send_modify(|revision| *revision += 1);
            }
            if ending { break; }
        }
    }));

    // UDP sender（分片发送视频帧）
    if transport != vnt_proto::Transport::Tcp {
        let net_rx = net_rx.take().unwrap();
        let bitrate = cfg.bitrate_kbps;
        let udp = udp.clone().unwrap();
        let udp_peer = udp_peer.clone();
        let sent_stats = sent_stats.clone();
        let keyframe_gate = keyframe_gate.clone();
        let udp_reconfigure = udp_reconfigure.clone();
        let udp_portable = portable.clone();
        let udp_desktop = service_desktop.clone();
        let fec = fec.clone();
        let video_repair = video_repair.clone();
        resources.tasks.push(tokio::spawn(async move {
            let mut net_rx = net_rx;
            let mut waiting_keyframe = false;
            let mut expected_seq = None;
            let mut wire_seq = vnt_net::udp::VideoSequence::default();

            let mut sender = vnt_net::udp::UdpFrameSender::default();
            sender.set_fec(fec);
            sender.set_repair(video_repair);
            while let Some(v) = net_rx.recv().await {
                if !v.current_for(udp_portable.as_deref(), udp_desktop.as_deref()) {
                    waiting_keyframe = true;
                    continue;
                }
                if udp_reconfigure.load(Ordering::Acquire) {
                    continue;
                }
                let Some(target) = *udp_peer.read().await else {
                    continue; // 客户端尚未绑定 UDP，丢弃（保留最近关键帧更好，v1 简化）
                };
                if v.dependencies.is_none() && expected_seq.is_some_and(|seq| seq != v.seq) {
                    waiting_keyframe = true;
                }
                expected_seq = Some(v.seq.wrapping_add(1));
                if v.dependencies.is_none() && waiting_keyframe && !v.keyframe {
                    keyframe_gate.request(Instant::now());
                    continue;
                }
                if let Err(error) = sender
                    .send_encoded_frame(
                        &udp,
                        target,
                        session_id,
                        wire_seq.take(),
                        v.keyframe,
                        v.pts_ms,
                        &v.data,
                        v.dependencies.as_ref(),
                        bitrate,
                    )
                    .await
                {
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) {
                        if v.dependencies.is_none() {
                            waiting_keyframe = true;
                            keyframe_gate.request(Instant::now());
                        }
                        continue;
                    }
                    tracing::error!("UDP 视频发送失败: {error}");
                    break;
                }
                waiting_keyframe = false;
                let mut sent = sent_stats.0.lock().unwrap();
                sent.0 += 1;
                sent.1 += v.data.len() as u64;
            }
        }));
    }

    if let Some(portable) = portable.as_ref().filter(|p| p.region.is_some()) {
        resources
            .tasks
            .push(tokio::spawn(portable.clone().watch(None, stop_rx.clone())));
    }
    // 输入注入器（会话槽已注册，此后的失败都必须走清理路径，不能 ? 提前返回）
    // 观看模式不注入键鼠：用空注入器占位，会话清理路径（held 释放等）保持
    // 统一，且注入器不可用的机器也依然可以共享屏幕
    let input_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let input_ticket = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let injector: Arc<dyn vnt_input::InputInjector + Send + Sync> = if view_only || cfg.synthetic {
        Arc::new(NoopInjector)
    } else {
        #[cfg(windows)]
        let result = if let Some(desktop) = &service_desktop {
            crate::windows::input::DesktopInjector::for_switching(
                desktop.clone(),
                input_generation.clone(),
                input_ticket.clone(),
            )
        } else if let Some(region) = cfg.region.as_ref().filter(|_| portable.is_some()) {
            crate::windows::input::DesktopInjector::for_user_region(region.clone())
        } else if portable.is_some() {
            crate::windows::input::DesktopInjector::for_user_monitor(monitor.hmonitor as isize)
        } else {
            crate::windows::input::DesktopInjector::for_monitor(monitor.hmonitor as isize)
        };
        #[cfg(target_os = "macos")]
        let result = vnt_input::MacInputInjector::for_display(monitor.index);
        #[cfg(target_os = "linux")]
        let result = vnt_input::LinuxInputInjector::for_display(&monitor.name);
        match result {
            Ok(injector) => Arc::new(injector),
            Err(error) => {
                let _ = control_tx
                    .send(ControlMessage::SessionEnd(pb::SessionEnd {
                        reason: format!("输入线程不可用：{error}"),
                    }))
                    .await;
                tracing::error!("输入线程不可用：{error}");
                return Ok(());
            }
        }
    };

    let injector: Arc<dyn vnt_input::InputInjector + Send + Sync> =
        if let Some(region) = &cfg.region {
            Arc::new(crate::region::RegionInjector {
                inner: injector,
                region: region.clone(),
            })
        } else {
            injector
        };
    let cursor_negotiated = hello.capabilities & vnt_proto::CAP_CURSOR != 0;
    let _cursor_images = if cursor_negotiated {
        let tx = control_tx.clone();
        vnt_capture::CursorImageObserver::start(
            monitor.name.clone(),
            cfg.region.clone(),
            move |cursor| tx.try_send(ControlMessage::CursorUpdate(cursor)).is_ok(),
        )
    } else {
        None
    };
    let _cursor = if snapshot.is_some() || service_desktop.is_some() {
        let tx = control_tx.clone();
        vnt_capture::CursorObserver::start(monitor.name.clone(), move |sample| {
            let _ = tx.try_send(ControlMessage::CursorPosition(pb::CursorPosition {
                x: sample.x,
                y: sample.y,
                available: sample.available,
                monitor_x: sample.monitor_x,
                monitor_y: sample.monitor_y,
                monitor_width: sample.monitor_width,
                monitor_height: sample.monitor_height,
            }));
        })
    } else {
        None
    };
    // 每个会话只持有独立编码器，抓屏源在服务内共享。
    let injector: Arc<dyn vnt_input::InputInjector + Send + Sync> =
        Arc::new(SessionInputInjector {
            desktop: service_desktop.clone(),
            id: session_id,
            inner: injector,
            owners: input_owners.clone(),
            feedback: feedback.clone(),
        });

    if let Some(desktop) = &service_desktop {
        let desktop = desktop.clone();
        let input_generation = input_generation.clone();
        let tx = control_tx.clone();
        let cancel = resources.pipeline_cancel.clone();
        resources.tasks.push(tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_millis(50));
            let mut previous = None;
            loop {
                tokio::select! {_=cancel.cancelled()=>break,_=timer.tick()=>{}}
                let snapshot = desktop.snapshot();
                let input_ready =
                    view_only || input_generation.load(Ordering::Acquire) == snapshot.generation;
                if snapshot.capture_ready
                    && !input_ready
                    && snapshot.changed_at.elapsed() >= Duration::from_secs(10)
                {
                    desktop.request_restart();
                }
                let next = (snapshot.generation, snapshot.capture_ready, input_ready);
                if previous == Some(next) {
                    continue;
                }
                previous = Some(next);
                let state = pb::AgentDesktop {
                    desktop: snapshot.desktop.unwrap_or_default(),
                    capture_ready: snapshot.capture_ready,
                    input_ready,
                    reason: snapshot.error.chars().take(256).collect(),
                    monitors_json: serde_json::to_vec(&snapshot.monitors).unwrap_or_default(),
                };
                if tx
                    .send(agent_message(
                        snapshot.generation,
                        pb::agent_message::Payload::Desktop(state),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    if let Some(portable) = &portable {
        let _ = control_tx
            .send(portable.state(false, 0, "等待普通桌面画面"))
            .await;
    }
    let expected_monitor = snapshot
        .as_ref()
        .and_then(|saved| saved.selected_targets.first())
        .and_then(|target| match target {
            crate::config::CaptureTarget::Monitor { name } => Some(name.clone()),
            _ => None,
        });
    let mut pipeline = Some({
        let service_desktop = service_desktop.clone();
        let portable = portable.clone();
        let region = cfg.region.clone();
        let codec = cap.codec;
        let fps = cfg.fps;
        let bitrate = cfg.bitrate_kbps;
        let capture_session = capture_session.clone();
        let keyframe_gate = keyframe_gate.clone();
        let receiver_distress = receiver_distress.clone();
        let feedback = feedback.clone();
        let background = background.clone();
        let format_downgrade = format_downgrade.clone();
        let pipeline_control_tx = control_tx.clone();
        let pipeline_peer = udp_peer.clone();
        let control_connected = control_connected.clone();
        let udp_reconfigure = udp_reconfigure.clone();
        let net_tx = net_tx.clone();
        let abort_tx = abort_tx.clone();
        let pipeline_cancel = resources.pipeline_cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        match std::thread::Builder::new()
            .name("server-pipeline".into())
            .spawn(move || {
                let _on_exit = PipelineExit(abort_tx.clone(), capture_session.clone());
                // A successful TCP handshake alone must not allocate a capture
                // and GPU encoder in hybrid mode. TCP video is ready after Welcome.
                while transport != vnt_proto::Transport::Tcp
                    && pipeline_peer
                        .try_read()
                        .map(|p| p.is_none())
                        .unwrap_or(true)
                {
                    if capture_session.is_cancelled() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if capture_session.is_cancelled() {
                    return;
                }
                pipeline_loop(
                    PipelineContext {
                        video_capabilities: hello.video_capabilities
                            & (vnt_proto::VIDEO_CAP_ALL_SDR | vnt_proto::VIDEO_CAP_HDR),
                        full_chroma: matches!(
                            video_format,
                            pb::VideoFormat::VideoYuv4448 | pb::VideoFormat::VideoHdr44410
                        ),
                        hdr: matches!(
                            video_format,
                            pb::VideoFormat::VideoHdr42010 | pb::VideoFormat::VideoHdr44410
                        ),
                        format_downgrade,
                        cursor_composition: cursor_negotiated,
                        expected_monitor,
                        region,
                        service_desktop,
                        portable,
                        scale_target,
                        color_depth,
                        control_connected,
                        udp_reconfigure,
                        adapt_local_wait: transport == vnt_proto::Transport::Tcp && files_managed,
                        codec,
                        capture,
                        fps,
                        bitrate_kbps: bitrate,
                        encoder_mode,
                        capture_session,
                        keyframe_gate,
                        receiver_distress,
                        feedback,
                        background,
                        sent_stats,
                        control_tx: pipeline_control_tx,
                        net_tx,
                        abort_tx,
                        pipeline_cancel,
                        runtime,
                    },
                    video::create_encoder,
                );
            }) {
            Ok(h) => h,
            Err(e) => {
                // 线程创建失败：按会话结束清理，避免卡死客户端
                let _ = control_tx
                    .send(ControlMessage::SessionEnd(pb::SessionEnd {
                        reason: format!("管线线程创建失败: {e}"),
                    }))
                    .await;
                return Ok(());
            }
        }
    });

    // 服务停止必须直接取消订阅唤醒管线：reader 循环可能长时间阻塞在
    // 控制通道发送上（客户端不收包时 TCP 写阻塞、通道打满），不能依赖
    // 它中转停止信号
    let server_stop_cancel = capture_session.clone();
    let pipeline_stop_cancel = resources.pipeline_cancel.clone();
    let mut watcher_stop_rx = stop_rx.clone();
    resources.tasks.push(tokio::spawn(async move {
        if !*watcher_stop_rx.borrow() {
            // Ok=服务已停止；Err=Server 已 drop（发送端消失），同样收尾
            let _ = watcher_stop_rx.changed().await;
        }
        server_stop_cancel.cancel();
        pipeline_stop_cancel.cancel();
    }));

    // 会话内按住状态：连接异常中断时（控制端崩溃/断网）释放全部，
    // 避免远端卡键/卡鼠标
    let input_allowed = {
        let portable = portable.clone();
        let stopped = video_stopped.clone();
        let connected = control_connected.clone();
        Arc::new(move || {
            !view_only
                && connected.load(Ordering::Acquire)
                && portable.as_ref().is_none_or(|p| session_ready(p, &stopped))
        })
    };
    let input_dispatch = input::Dispatcher::new(
        injector.clone(),
        input_ticket.clone(),
        service_desktop.clone(),
        input_allowed,
        control_tx.clone(),
    )
    .map_err(|e| e.to_string())?;
    let mut desktop_rx = portable.as_ref().map(|p| p.ready.subscribe());

    // ---- TCP reader 主循环 ----
    // 同时感知：客户端消息（带 2s 轮询超时做存活判断）、管线故障、服务停止
    let mut reader = reader;
    let mut abort_rx = abort_rx;
    let mut last_activity = tokio::time::Instant::now();
    let session_started = last_activity;
    // 客户端 Ping（2s 一次）驱动存活判断：连续 30s 无任何消息视为
    // 半开/僵死连接，主动收尾以释放会话槽与按住的键
    const SERVER_LIVENESS: Duration = Duration::from_secs(30);
    let reason = loop {
        if transport != vnt_proto::Transport::Tcp
            && session_started.elapsed() >= Duration::from_secs(10)
            && udp_peer.read().await.is_none()
        {
            let reason = "客户端未建立 UDP 视频通道";
            let _ = control_tx.try_send(ControlMessage::SessionEnd(pb::SessionEnd {
                reason: reason.into(),
            }));
            break reason.to_string();
        }
        let msg: Option<Result<Option<ControlMessage>, std::io::Error>> = tokio::select! {
            _ = async { if let Some(rx) = &mut desktop_rx { let _ = rx.changed().await; } else { std::future::pending::<()>().await; } } => {
                if let Some(portable) = &portable {
                    clipboard.control_changed(clipboard_key,
                        session_ready(portable,&video_stopped) && control_connected.load(Ordering::Acquire));
                    if !session_ready(portable,&video_stopped) {
                        input_dispatch.reset();
                        let _ = control_tx.send(portable.state(false, 0, if portable.region.is_some() { "屏幕区域暂不可用，已暂停画面与输入，恢复原桌面和显示模式后自动继续" } else { "普通桌面暂不可访问，免安装版已暂停，返回桌面后自动恢复" })).await;
                    } else {
                        input_dispatch.reset();
                        keyframe_gate.request_urgent();
                    }
                }
                continue;
            },
            recv = tokio::time::timeout(Duration::from_secs(2), reader.recv()) => match recv {
                Ok(m) => Some(m),
                Err(_) => {
                    // 超时：仅做存活检查，不视为断连
                    if last_activity.elapsed() > SERVER_LIVENESS {
                        break "客户端无响应（心跳超时）".to_string();
                    }
                    None
                }
            },
            res = abort_rx.changed() => {
                let aborted = matches!(res, Ok(())) && *abort_rx.borrow() || res.is_err();
                if aborted {
                    let _ = control_tx
                        .send(ControlMessage::SessionEnd(pb::SessionEnd {
                            reason: "服务端推流故障".into(),
                        }))
                        .await;
                    break "服务端推流故障".to_string();
                }
                None
            }
            res = stop_rx.changed() => {
                let stopped = matches!(res, Ok(())) && *stop_rx.borrow() || res.is_err();
                if stopped {
                    let _ = control_tx
                        .send(ControlMessage::SessionEnd(pb::SessionEnd {
                            reason: "服务已停止".into(),
                        }))
                        .await;
                    break "服务已停止".to_string();
                }
                None
            }
        };
        let Some(msg) = msg else { continue };
        last_activity = tokio::time::Instant::now();
        let mut input_epoch = 0;
        let msg = match msg {
            Ok(Some(ControlMessage::Agent(message))) if service_desktop.is_some() => {
                let desktop = service_desktop.as_ref().unwrap();
                if !desktop.accepts(message.generation)
                    || input_generation.load(Ordering::Acquire) != message.generation
                {
                    continue;
                }
                if let Some(pb::agent_message::Payload::Input(event)) = message.payload {
                    input_epoch = message.generation;
                    Ok(Some(ControlMessage::InputEvent(event)))
                } else {
                    continue;
                }
            }
            Ok(Some(ControlMessage::InputEvent(_))) if service_desktop.is_some() => continue,
            other => other,
        };
        match msg {
            Ok(Some(ControlMessage::StopVideo(stop))) if !stop.acknowledged => {
                video_stopped.store(true, Ordering::Release);
                if let Some(portable) = &portable {
                    clipboard.control_changed(
                        clipboard_key,
                        session_ready(portable, &video_stopped)
                            && control_connected.load(Ordering::Acquire),
                    );
                }
                capture_session.cancel();
                resources.pipeline_cancel.cancel();
                if let Some(thread) = pipeline.take() {
                    let _ = tokio::task::spawn_blocking(move || thread.join()).await;
                }
                let _ = control_tx
                    .send(ControlMessage::StopVideo(pb::StopVideo {
                        acknowledged: true,
                    }))
                    .await;
            }
            Ok(Some(ControlMessage::ResetInput(_))) => {
                clipboard.cancel_remote_paste(clipboard_key);
                input_dispatch.reset();
            }
            Ok(Some(ControlMessage::TransportState(state))) => {
                if state.kind == 0 {
                    control_connected.store(state.available, Ordering::Release);
                    clipboard.control_changed(clipboard_key, state.available);
                    if !state.available {
                        input_dispatch.reset();
                    } else {
                        udp_reconfigure.store(false, Ordering::Release);
                        keyframe_gate.request_urgent();
                    }
                }
                if state.kind == 1 {
                    clipboard.transport_changed(clipboard_key, state.available);
                }
            }
            Ok(Some(ControlMessage::InputEvent(ev))) => {
                // 观看模式：输入只观看不注入（校验也一并跳过）
                if !view_only
                    && portable
                        .as_ref()
                        .is_none_or(|p| session_ready(p, &video_stopped))
                    && !input_dispatch.push(ev, input_epoch)
                {
                    break "输入队列拥塞".into();
                }
            }
            Ok(Some(ControlMessage::VideoFormatDowngrade(request))) if worker => {
                format_downgrade.store(request.epoch, Ordering::Release);
                capture_session.wake();
            }
            Ok(Some(ControlMessage::ScreenThrottle(state))) => {
                if background.swap(state.background, Ordering::AcqRel) && !state.background {
                    keyframe_gate.request_urgent();
                }
            }
            Ok(Some(ControlMessage::LinkFeedback(report))) => {
                if let Some(fec) = &fec {
                    fec.feedback(&report);
                }
                feedback.publish(report, Instant::now());
            }
            Ok(Some(ControlMessage::TransportFeedback(report))) => {
                if report.session_id == session_id {
                    if let (Some(socket), Some(target)) = (&udp, *udp_peer.read().await) {
                        if let Some(budget) =
                            vnt_net::transport::feedback(socket, target, &report, true)
                        {
                            feedback.set_budget(budget);
                        }
                    }
                }
            }
            Ok(Some(ControlMessage::TransportEstimate(estimate))) => {
                // Both in-process screen workers and service-agent IPC can
                // have independent file lanes. Only the trusted worker context
                // identifies estimates produced by the connection scheduler.
                if worker {
                    feedback.set_budget(estimate);
                }
            }
            Ok(Some(ControlMessage::VideoNack(nack))) => {
                if let Some(repair) = &video_repair {
                    repair.request(nack);
                }
            }
            Ok(Some(ControlMessage::RequestKeyframe)) => {
                // 统一走闸门节流；重复请求且 IDR 欠太久 → 记为拥塞证据，
                // 驱动管线降码率（链路在丢包但发送队列未必打得满）
                if keyframe_gate.request_from_receiver(Instant::now()) {
                    receiver_distress.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(Some(ControlMessage::ClockSync(p))) => {
                if let Some(reply) = vnt_proto::timing::reply(&p, session_id) {
                    let _ = control_tx.try_send(ControlMessage::ClockSync(reply));
                }
            }
            Ok(Some(ControlMessage::Ping(p))) => {
                let _ = control_tx
                    .send(ControlMessage::Pong(pb::Pong {
                        timestamp_ms: p.timestamp_ms,
                    }))
                    .await;
            }
            Ok(Some(ControlMessage::SendSas)) => {
                // Only the service broker can send SAS. Unsupported commands must
                // not change desktop readiness or trigger video recovery.
                tracing::debug!("忽略非服务被控端的 Ctrl+Alt+Del 请求");
            }
            Ok(Some(
                msg @ (ControlMessage::ClipboardImageReady(_)
                | ControlMessage::ClipboardImage(_)
                | ControlMessage::ClipboardImageChunk(_)
                | ControlMessage::ClipboardImageCancel(_)
                | ControlMessage::ClipboardText(_)
                | ControlMessage::ClipboardPaste(_)
                | ControlMessage::ClipboardOffer(_)
                | ControlMessage::ClipboardRequest(_)
                | ControlMessage::ClipboardReply(_)),
            )) => {
                // 观看模式不同步剪贴板：对端消息直接丢弃（会话注册也已禁用，
                // 这里再挡一道，省去无效的通道转发）
                if !view_only
                    && portable
                        .as_ref()
                        .is_none_or(|p| session_ready(p, &video_stopped))
                {
                    dispatch_clipboard(&clipboard, clipboard_key, &clip_in_tx, msg).await;
                }
            }
            Ok(Some(ControlMessage::SessionEnd(se))) => break se.reason,
            Ok(Some(_)) => {}
            Ok(None) => break "客户端断开".to_string(),
            Err(e) => break format!("连接错误: {e}"),
        }
    };

    // ---- 清理 ----
    drop(input_dispatch);
    // 注销剪贴板会话：结束操作并释放源文件句柄
    drop(clipboard_guard);
    // All background tasks are owned by resources; normal and aborted exits cancel them.
    // 取消订阅：直接唤醒阻塞在收帧上的管线线程
    capture_session.cancel();
    resources.pipeline_cancel.cancel();
    registration.reason = reason.clone();
    drop(registration);
    drop(net_tx);
    drop(control_tx);
    // 管线线程由订阅取消自行退出（阻塞 join 会卡死异步 worker，
    // 且 abort 无法打断同步等待，曾导致 stop() 后进程挂起）
    drop(pipeline);
    // Give the writer a bounded chance to deliver SessionEnd, then close its TCP half.
    let mut writer_task = resources.tasks.remove(writer_index);
    if tokio::time::timeout(Duration::from_millis(300), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
    // Release UDP socket clones before a configuration change rebinds the port.
    for task in resources.tasks.drain(..) {
        task.abort();
        let _ = task.await;
    }
    tracing::info!("客户端 {peer} 会话结束: {reason}");
    Ok(())
}

#[derive(Default)]
struct SentStats(
    std::sync::Mutex<(u64, u64)>,
    Option<vnt_net::traffic::TrafficCounters>,
);

impl SentStats {
    fn take(&self) -> (u64, u64) {
        let mut previous = self.0.lock().unwrap();
        if let Some(traffic) = &self.1 {
            let current = traffic.video_snapshot();
            let delta = (
                current.0.wrapping_sub(previous.0),
                current.1.wrapping_sub(previous.1),
            );
            *previous = current;
            delta
        } else {
            std::mem::take(&mut *previous)
        }
    }
}

/// 把对端剪贴板消息转交接收任务。
///
/// 失败只记日志：reader 循环必须继续分发输入事件，不能因剪贴板积压卡住。
async fn dispatch_clipboard(
    clipboard: &crate::clipboard::ClipboardService,
    connection_key: u64,
    tx: &mpsc::Sender<crate::clipboard::InboundClipboard>,
    message: crate::clipboard::InboundClipboard,
) {
    if let Err(e) = crate::clipboard::dispatch_inbound(clipboard, connection_key, tx, message).await
    {
        tracing::debug!("剪贴板消息分发失败: {e}");
    }
}

pub(crate) fn agent_message(
    generation: u64,
    payload: pb::agent_message::Payload,
) -> ControlMessage {
    ControlMessage::Agent(pb::AgentMessage {
        generation,
        payload: Some(payload),
    })
}
fn stream_config(local: bool, generation: u64, config: pb::StreamReset) -> ControlMessage {
    if local {
        agent_message(generation, pb::agent_message::Payload::Config(config))
    } else {
        ControlMessage::StreamReset(config)
    }
}
/// 管线输出帧。
struct VideoOut {
    dependencies: Option<pb::VideoDependencies>,
    config_revision: u64,
    desktop_generation: u64,
    seq: u16,
    keyframe: bool,
    pts_ms: u32,
    data: Vec<u8>,
}

impl VideoOut {
    fn into_message(self, local: bool) -> ControlMessage {
        let frame = pb::VideoFrame {
            dependencies: self.dependencies,
            keyframe: self.keyframe,
            pts_ms: self.pts_ms,
            data: self.data,
        };
        if local {
            agent_message(
                self.desktop_generation,
                pb::agent_message::Payload::Video(frame),
            )
        } else {
            ControlMessage::VideoFrame(frame)
        }
    }
    fn current_for(
        &self,
        portable: Option<&portable::Portable>,
        desktop: Option<&vnt_capture::DesktopCapture>,
    ) -> bool {
        if desktop.is_some_and(|d| !d.accepts(self.desktop_generation)) {
            return false;
        }
        portable.is_none_or(|p| {
            p.available() && self.desktop_generation == p.generation.load(Ordering::Acquire) as u64
        })
    }
}

/// 共享帧订阅 + 独立编码循环（专用线程）。
/// 会话停止或服务级停止都经订阅的取消信号直接唤醒（无轮询睡眠）；
/// 采集端退出（排空残余帧后）或下行通道关闭同样立即退出，
/// 防止无消费者时空转。
struct PipelineContext {
    video_capabilities: u32,
    full_chroma: bool,
    hdr: bool,
    format_downgrade: Arc<std::sync::atomic::AtomicU64>,
    cursor_composition: bool,
    expected_monitor: Option<String>,
    region: Option<vnt_capture::ScreenRegion>,
    service_desktop: Option<Arc<vnt_capture::DesktopCapture>>,
    portable: Option<Arc<portable::Portable>>,
    scale_target: Option<(u32, u32)>,
    color_depth: u32,
    control_connected: Arc<AtomicBool>,
    udp_reconfigure: Arc<AtomicBool>,
    // Agent IPC always uses TCP framing, including when the Broker paces UDP.
    // Only an actual managed TCP network writer can infer pressure from waits.
    adapt_local_wait: bool,
    codec: vnt_proto::Codec,
    capture: SharedCapture,
    fps: u32,
    bitrate_kbps: u32,
    encoder_mode: pb::EncoderMode,
    /// 会话独立的订阅取消状态，可在订阅创建前取消。
    capture_session: SessionCapture,
    /// 关键帧闸门（与会话 reader 共享）：节流所有关键帧请求。
    keyframe_gate: Arc<KeyframeGate>,
    /// 接收端"长时间拿不到 IDR"的累计次数（reader 写、管线采样）。
    receiver_distress: Arc<AtomicU32>,
    feedback: Arc<FeedbackInbox>,
    background: Arc<AtomicBool>,
    sent_stats: Arc<SentStats>,
    control_tx: mpsc::Sender<ControlMessage>,
    net_tx: mpsc::Sender<VideoOut>,
    abort_tx: tokio::sync::watch::Sender<bool>,
    pipeline_cancel: CancellationToken,
    runtime: tokio::runtime::Handle,
}

fn pipeline_loop(
    context: PipelineContext,
    create_encoder: impl Fn(
        vnt_proto::Codec,
        pb::EncoderMode,
        &Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn VideoEncoder>, vnt_codec::EncodeError>,
) {
    let _timer = vnt_net::timing::TimerResolution::acquire();
    let PipelineContext {
        video_capabilities,
        mut full_chroma,
        mut hdr,
        format_downgrade,
        cursor_composition,
        expected_monitor,
        region,
        service_desktop,
        portable,
        scale_target,
        color_depth,
        control_connected,
        udp_reconfigure,
        adapt_local_wait,
        codec,
        capture,
        fps,
        bitrate_kbps,
        mut encoder_mode,
        capture_session,
        keyframe_gate,
        receiver_distress,
        feedback,
        background,
        sent_stats,
        control_tx,
        net_tx,
        abort_tx,
        pipeline_cancel,
        runtime,
    } = context;

    /// 致命错误：通知会话结束（否则客户端永久等待、会话槽被占用）
    macro_rules! fatal {
        ($($arg:tt)*) => {{
            tracing::error!($($arg)*);
            let _ = abort_tx.send(true);
        }};
    }

    let mut subscription = match capture.subscribe(fps) {
        Ok(subscription) => subscription,
        Err(e) => {
            fatal!("订阅共享抓屏失败: {e}");
            return;
        }
    };

    subscription.set_full_chroma(full_chroma);
    subscription.set_hdr(hdr);
    let require_hdr_capture = !capture.is_synthetic();
    #[cfg(any(windows, target_os = "macos"))]
    let mut hdr_wait_since: Option<Instant> = None;
    let mut runtime_format_reason = String::new();
    if !capture_session.attach(subscription.cancel_handle()) {
        return;
    }

    let capture_wake = subscription.cancel_handle();
    let encoder_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || capture_wake.wake());
    let mut encoder: Box<dyn VideoEncoder> =
        match create_encoder(codec, encoder_mode, &encoder_wake) {
            Ok(e) => e,
            Err(e) => {
                fatal!("创建编码器失败: {e}");
                drop(subscription);
                return;
            }
        };
    let mut output_permits = HashMap::<u64, (mpsc::OwnedPermit<VideoOut>, Instant)>::new();
    let mut cur_params: Option<EncodeParamsNow> = None;
    #[cfg(windows)]
    let mut still_source: Option<video::StillSource> = None;
    #[cfg(windows)]
    let mut last_submitted_texture = None;
    tracing::info!(
        encoder = encoder.name(),
        hardware = encoder.is_hardware(),
        ?codec,
        "视频管线使用编码器"
    );
    let mut congestion = SendCongestion::new(bitrate_kbps, fps);
    let mut cur_quality = None;
    let mut last_encode_slot: Option<Instant> = None;
    let mut first_capture_pts = None;
    let mut capture_eof = false;
    let mut encode_failures = 0;
    let mut configure_failures = 0;
    let mut video_seq: u16 = 0;
    let mut config_revision = 0u64;
    let mut dependencies = vnt_codec::dependencies::FrameTracker::new(codec);
    let mut frame_timings = std::collections::VecDeque::<(u64, pb::FrameTiming, bool, bool)>::new();
    let mut cursor_cpu_fallback_logged = false;
    let mut last_stats = std::time::Instant::now();
    let mut stats_frames: u32 = 0;
    let mut stats_inputs: u32 = 0;
    let mut stats_encode_us: u64 = 0;
    #[cfg(windows)]
    let trace_stages = std::env::var("VNT_DIAGNOSTIC_STAGES").as_deref() == Ok("1");
    let mut stats_capture_ms: u64 = 0;
    let mut stats_dropped: u64 = 0; // 已见淘汰帧总数（帧队列 dropped_frames 水位）
    let mut stats_send_wait = Duration::ZERO;
    let mut stats_queue_peak = 0;
    let mut stats_keyframes = 0u32;
    let mut stats_config_skipped = 0u64;
    let mut stats_distress: u64 = 0; // 本秒接收端"拿不到 IDR"求助次数
    let mut distress_seen: u32 = 0; // 已处理的接收端求助累计值

    // 帧到达、采集端退出、取消信号均由帧队列直接唤醒，无睡眠轮询；
    // 取消时残余帧不再交付
    let mut cropper = crate::region::Cropper::default();
    let mut scaler = crate::resolution::Scaler::new(scale_target);
    let mut colors = crate::color_depth::Quantizer::new(color_depth);
    #[cfg(windows)]
    let mut desktop_input = vnt_codec::native::DesktopInput::default();
    #[cfg(target_os = "macos")]
    let mut upload = vnt_macos::BgraUpload::default();
    let mut region_encoder: Option<vnt_codec::RegionEncoder> = None;
    let mut region_cursor = true;
    let mut last_region_pts = None::<u64>;
    #[cfg(target_os = "linux")]
    let damage_driven = vnt_linux::wayland();
    #[cfg(target_os = "linux")]
    let mut sent_picture = false;
    let session_clock = Instant::now();
    let mut desktop_generation = 0;
    macro_rules! announce_config {
        ($width:expr, $height:expr, $fps:expr, $reason:expr) => {{
            let epoch = dependencies.epoch() + 1;
            if !control_connected.load(Ordering::Acquire) {
                udp_reconfigure.store(true, Ordering::Release);
            }
            // StreamReset must reach the writer before the new reference.
            // A temporary full queue can drain under the writer's deadline.
            let Some((slot, _)) = video::reserve_output(&runtime, &control_tx, &pipeline_cancel)
            else {
                if !pipeline_cancel.is_cancelled() {
                    fatal!("流参数更新无法送达，结束会话");
                }
                break;
            };
            slot.send(stream_config(
                service_desktop.is_some(),
                desktop_generation,
                pb::StreamReset {
                    codec: codec.to_proto() as i32,
                    video_format: match (hdr, full_chroma) {
                        (false, false) => pb::VideoFormat::VideoYuv4208,
                        (false, true) => pb::VideoFormat::VideoYuv4448,
                        (true, false) => pb::VideoFormat::VideoHdr42010,
                        (true, true) => pb::VideoFormat::VideoHdr44410,
                    } as i32,
                    video_format_reason: runtime_format_reason.clone(),
                    epoch,
                    width: $width,
                    height: $height,
                    fps: $fps,
                    decoder_config: Vec::new(),
                    video_capabilities,
                },
            ));
            tracing::info!(
                reset_reason = $reason,
                epoch,
                desktop_generation,
                width = $width,
                height = $height,
                fps = $fps,
                "Advertising video stream reset"
            );
            config_revision += 1;
            dependencies.reset(config_revision);
            let mut params =
                vnt_codec::EncodeParams::new($width, $height, $fps, congestion.applied().kbps);
            params.full_chroma = full_chroma;
            params.hdr = hdr;
            region_encoder =
                vnt_codec::RegionEncoder::new(params, codec, encoder_mode, video_capabilities);
        }};
    }
    macro_rules! deliver {
        ($packets:expr) => {{
            let mut downstream_closed = false;
            for mut p in $packets {
                if service_desktop
                    .as_ref()
                    .is_some_and(|d| !d.accepts(desktop_generation))
                {
                    break;
                }
                let pts = (p.pts_ms.min(u32::MAX as u64)) as u32;
                if p.data.len() > vnt_proto::udp::MAX_FRAME_BYTES {
                    fatal!("编码帧超过传输上限");
                    downstream_closed = true;
                    break;
                }
                let seq = video_seq;
                video_seq = video_seq.wrapping_add(1);
                let permit = match output_permits.remove(&p.pts_ms) {
                    Some((permit, _)) => permit,
                    None => {
                        let Some((permit, waited)) =
                            video::reserve_output(&runtime, &net_tx, &pipeline_cancel)
                        else {
                            downstream_closed = true;
                            break;
                        };
                        stats_send_wait += waited;
                        if adapt_local_wait {
                            congestion.on_send_wait(Instant::now(), waited);
                        }
                        permit
                    }
                };
                let mut dependency = if let Some(regions) = &mut region_encoder {
                    match regions.finish(&mut p, &mut dependencies) {
                        Ok(d) if p.data.len() <= vnt_proto::udp::MAX_FRAME_BYTES => d,
                        result => {
                            tracing::warn!(?result, "区域参考失效，重建整屏基准");
                            regions.reset();
                            keyframe_gate.request_urgent();
                            frame_timings.retain(|(pts, ..)| *pts != p.pts_ms);
                            continue;
                        }
                    }
                } else {
                    dependencies.frame(&p.data, p.keyframe)
                };
                let frame_id = dependency.frame_id;
                if let Some((_, mut timing, embedded, fresh_capture)) = frame_timings
                    .iter()
                    .position(|(pts, ..)| *pts == p.pts_ms)
                    .and_then(|index| frame_timings.remove(index))
                {
                    timing.encode_end_us = p
                        .encode_end_us
                        .unwrap_or_else(vnt_proto::transport::now_us)
                        .max(timing.encode_start_us);
                    stats_encode_us += timing.encode_end_us - timing.encode_start_us;
                    dependency.cursor_embedded = embedded;
                    // An IDR or quality refresh can reuse an old DXGI surface.
                    // Its new encode timestamp must not invent a fresh capture.
                    dependency.timing = fresh_capture.then_some(timing);
                } else {
                    dependency.cursor_embedded = region_cursor;
                }
                region_cursor = dependency.cursor_embedded;
                permit.send(VideoOut {
                    dependencies: Some(dependency),
                    config_revision,
                    desktop_generation,
                    seq,
                    keyframe: p.keyframe,
                    pts_ms: pts,
                    data: p.data,
                });
                if let Some(regions) = &mut region_encoder {
                    regions.commit(frame_id);
                    last_region_pts = Some(p.pts_ms);
                }
                stats_queue_peak = stats_queue_peak.max(net_tx.max_capacity() - net_tx.capacity());
                if p.keyframe {
                    stats_keyframes += 1;
                    keyframe_gate.mark_emitted(Instant::now());
                }
            }
            !downstream_closed
        }};
    }
    // Rebuild once in 4:2:0. The next successful configuration publishes a new
    // epoch before any output; old async callbacks and reserved permits are retired.
    macro_rules! downgrade {
        () => {{
            runtime_format_reason = if hdr {
                "HDR 链路运行失败，已回退 SDR 4:2:0"
            } else {
                "4:4:4 链路运行失败，已回退 4:2:0"
            }
            .into();
            full_chroma = false;
            hdr = false;
            subscription.set_hdr(false);
            subscription.set_full_chroma(false);
            match create_encoder(codec, encoder_mode, &encoder_wake) {
                Ok(fresh) => {
                    encoder = fresh;
                }
                Err(error) => {
                    fatal!("4:2:0 编码器创建失败: {error}");
                    break;
                }
            }
            output_permits.clear();
            frame_timings.clear();
            cur_params = None;
            configure_failures = 0;
            encode_failures = 0;
            keyframe_gate.request_urgent();
            tracing::warn!("{runtime_format_reason}");
            continue;
        }};
    }
    loop {
        let requested_epoch = format_downgrade.swap(0, Ordering::AcqRel);
        if (full_chroma || hdr) && requested_epoch != 0 && requested_epoch == dependencies.epoch() {
            downgrade!();
        }
        let mut completed = Vec::new();
        if let Err(error) = encoder.poll_output(&mut completed) {
            if full_chroma || hdr {
                downgrade!();
            }
            fatal!("异步编码输出失败: {error}");
            break;
        }
        stats_frames += completed.len() as u32;
        if !deliver!(completed) {
            break;
        }
        if output_permits
            .values()
            .any(|(_, started)| started.elapsed() >= Duration::from_secs(5))
        {
            if full_chroma || hdr {
                downgrade!();
            }
            fatal!("异步编码输出超时");
            break;
        }
        if capture_eof {
            if output_permits.is_empty() {
                break;
            }
            if matches!(
                subscription.wait_output(Duration::from_secs(5)),
                vnt_capture::CaptureEvent::Closed
            ) {
                break;
            }
            continue;
        }
        let delay = encoder.submission_delay();
        if delay != Some(Duration::ZERO) {
            let wait = delay
                .unwrap_or(Duration::from_secs(5))
                .min(Duration::from_secs(5));
            if matches!(
                subscription.recv_event(false, Some(wait)),
                vnt_capture::CaptureEvent::Closed
            ) {
                if capture_session.is_cancelled() || subscription.cancel_handle().is_cancelled() {
                    break;
                }
                // EOF may still leave the newest raw frame in the mailbox.
                // Wait for encoder capacity before consuming that final frame.
                if matches!(
                    subscription.wait_output(wait),
                    vnt_capture::CaptureEvent::Closed
                ) {
                    break;
                }
            }
            continue;
        }
        // Wait *before* taking a raw frame. The capture mailbox keeps only the
        // newest pixels while the network is busy; encoded references survive.
        let Some((permit, waited)) = video::reserve_output(&runtime, &net_tx, &pipeline_cancel)
        else {
            break;
        };
        stats_send_wait += waited;
        // UDP queue waits include our intentional byte pacing, which says
        // nothing about link capacity. Reducing bitrate from that wait creates
        // a self-throttling feedback loop. UDP loss/socket recovery is separate.
        if adapt_local_wait {
            congestion.on_send_wait(Instant::now(), waited);
        }
        let refine_delay = region_encoder.as_mut().and_then(|regions| {
            let rate = congestion.applied();
            regions.set_rate(rate.fps, rate.kbps);
            regions.refine_delay(vnt_proto::transport::now_us())
        });
        let wait =
            refine_delay.or_else(|| (!output_permits.is_empty()).then_some(Duration::from_secs(5)));
        #[cfg(target_os = "linux")]
        let wait = if damage_driven {
            Some(
                wait.unwrap_or(Duration::MAX)
                    .min(Duration::from_millis(120)),
            )
        } else {
            wait
        };
        let mut source_frame = match subscription.recv_event(true, wait) {
            vnt_capture::CaptureEvent::Frame(frame) => frame,
            vnt_capture::CaptureEvent::Wake => {
                #[cfg(target_os = "linux")]
                if damage_driven && (!sent_picture || keyframe_gate.due(Instant::now())) {
                    subscription.request_snapshot();
                }
                if refine_delay.is_none()
                    || keyframe_gate.due(Instant::now())
                    || portable.as_ref().is_some_and(|p| {
                        !p.available()
                            || !p.normal_desktop()
                            || p.generation.load(Ordering::Acquire) as u64 != desktop_generation
                    })
                    || service_desktop
                        .as_ref()
                        .is_some_and(|d| !d.accepts(desktop_generation))
                {
                    continue;
                }
                let pts = last_region_pts.unwrap_or(0).saturating_add(1);
                match region_encoder
                    .as_mut()
                    .unwrap()
                    .refine(pts, vnt_proto::transport::now_us())
                {
                    Ok(vnt_codec::RegionAction::Ready(packet)) => {
                        output_permits.insert(pts, (permit, Instant::now()));
                        stats_frames += 1;
                        if !deliver!([packet]) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error,"区域清晰补发失败");
                        region_encoder.as_mut().unwrap().reset();
                        keyframe_gate.request_urgent();
                    }
                }
                continue;
            }
            vnt_capture::CaptureEvent::Closed => {
                if capture_session.is_cancelled() || subscription.cancel_handle().is_cancelled() {
                    break;
                }
                capture_eof = true;
                continue;
            }
        };
        // 原始帧只被本管线持有：编码后（或提前 continue/break 时）随之释放，
        // 不归还采集端、不做缓冲复用
        if portable.as_ref().is_some_and(|p| {
            !p.available()
                || !p.normal_desktop()
                || source_frame.captured_at < *p.invalid_before.lock().unwrap()
        }) {
            continue;
        }
        if let Some(desktop) = &service_desktop {
            let Some(frame_generation) = desktop.frame_generation(&source_frame) else {
                continue;
            };
            if frame_generation != desktop_generation {
                desktop_generation = frame_generation;
                match create_encoder(codec, encoder_mode, &encoder_wake) {
                    Ok(fresh) => {
                        encoder = fresh;
                        output_permits.clear();
                        frame_timings.clear();
                    }
                    Err(error) => {
                        fatal!("恢复编码器失败: {error}");
                        break;
                    }
                }
                cur_params = None;
                keyframe_gate.request_urgent();
                let snapshot = desktop.snapshot();
                if snapshot.generation != desktop_generation {
                    continue;
                }
                let state = pb::AgentDesktop {
                    desktop: snapshot.desktop.unwrap_or_default(),
                    capture_ready: true,
                    input_ready: false,
                    reason: String::new(),
                    monitors_json: serde_json::to_vec(&snapshot.monitors).unwrap_or_default(),
                };
                if control_tx
                    .blocking_send(agent_message(
                        desktop_generation,
                        pb::agent_message::Payload::Desktop(state),
                    ))
                    .is_err()
                {
                    break;
                }
            }
        }
        if expected_monitor.as_ref().is_some_and(|name| {
            source_frame
                .source_monitor
                .as_ref()
                .is_some_and(|m| &m.name != name)
        }) {
            continue;
        }
        #[cfg(target_os = "macos")]
        if full_chroma
            && source_frame
                .native
                .as_ref()
                .is_some_and(|native| native.is_subsampled())
        {
            continue; // Wait for the capture pool's BGRA transition, never upscale 4:2:0 into 4:4:4.
        }
        #[cfg(any(windows, target_os = "macos"))]
        if hdr && require_hdr_capture {
            if source_frame
                .native
                .as_ref()
                .is_none_or(|native| !native.is_hdr())
            {
                if hdr_wait_since.get_or_insert_with(Instant::now).elapsed()
                    >= Duration::from_secs(2)
                {
                    downgrade!();
                }
                continue;
            }
            hdr_wait_since = None;
        }
        let now = Instant::now();
        if let Some((mut budget, updated_at)) = feedback.budget() {
            let accepts_peak = cfg!(windows)
                && codec == vnt_proto::Codec::Hevc
                && !full_chroma
                && !hdr
                && (!encoder.is_hardware() || fps <= 30);
            if !accepts_peak {
                budget.video_peak_kbps = 0;
            }
            congestion.constrain_budget(budget, updated_at);
        }
        let transport_budget_age = congestion.budget_age(now);
        feedback.update(&mut congestion, now);
        congestion.set_background(background.load(Ordering::Acquire));
        congestion.tick(now);
        congestion.apply_pacing();
        // Preserve the selected geometry under pressure. Both capture paths still
        // use resolution::dimensions to align odd sizes for the codec.
        scaler.target = scale_target.or(Some((source_frame.width, source_frame.height)));
        let Some(frame) =
            crate::region::FramePlan::new(&source_frame, region.as_ref(), scaler.target)
        else {
            continue;
        };
        // Shared capture may predate this session. Keep the wire timestamps
        // relative to the first frame received by this encoder.
        let pts_ms = if portable.is_some() || service_desktop.is_some() {
            session_clock.elapsed().as_millis() as u64
        } else {
            frame
                .pts_ms
                .saturating_sub(*first_capture_pts.get_or_insert(frame.pts_ms))
        };
        if let Some(portable) = &portable {
            let generation = portable.generation.load(Ordering::Acquire);
            if generation as u64 != desktop_generation {
                desktop_generation = generation as u64;
                match create_encoder(codec, encoder_mode, &encoder_wake) {
                    Ok(fresh) => {
                        encoder = fresh;
                        output_permits.clear();
                        frame_timings.clear();
                    }
                    Err(error) => {
                        fatal!("恢复编码器失败: {error}");
                        break;
                    }
                }
                cur_params = None;
                keyframe_gate.request_urgent();
                if control_tx
                    .blocking_send(portable.state(true, pts_ms as u32, ""))
                    .is_err()
                {
                    break;
                }
            }
        }

        // 接收端长时间拿不到关键帧（重复请求）：与队列打满等同的拥塞证据，
        // 覆盖"发送侧队列不满、但链路在丢包"的情形
        let distress = receiver_distress.load(Ordering::Relaxed);
        if distress != distress_seen {
            stats_distress += distress.wrapping_sub(distress_seen) as u64;
            distress_seen = distress;
            congestion.on_pressure(now);
        }

        // Report from fresh capture ticks, including ticks that reuse a native image.
        let el = last_stats.elapsed();
        if el >= Duration::from_secs(1) {
            let secs = el.as_secs_f64();
            if let Some(regions) = &mut region_encoder {
                tracing::info!(routes=%regions.stats(),"UHR 视频路由");
            }
            let (sent_frames, sent_bytes) = sent_stats.take();
            let target = congestion.target();
            let transport_budget_kbps = congestion.transport_budget_kbps().unwrap_or_default();
            let feedback_sample: Option<FeedbackSample> = congestion.feedback_sample(now);
            if control_tx.capacity() > 8 {
                let _ = control_tx.try_send(ControlMessage::StatsReport(pb::StatsReport {
                    fps: (sent_frames as f64 / secs) as u32,
                    bitrate_kbps: (sent_bytes as f64 * 8.0 / 1000.0 / secs) as u32,
                    encode_ms: (stats_encode_us / stats_frames.max(1) as u64 / 1000) as u32,
                    capture_ms: (stats_capture_ms / stats_inputs.max(1) as u64) as u32,
                    target_fps: target.fps,
                    target_bitrate_kbps: target.kbps,
                    applied_fps: congestion.applied().fps,
                    applied_bitrate_kbps: congestion.applied().kbps,
                    loss_permille: congestion.loss_permille(now),
                    transport_budget_kbps,
                    transport_budget_age_ms: transport_budget_age
                        .map(|age| age.as_millis().min(u32::MAX as u128) as u32),
                    rate_control_reason: congestion.reason.to_owned(),
                    feedback_received_frames: feedback_sample.map(|sample| sample.received_frames),
                    feedback_lost_frames: feedback_sample.map(|sample| sample.lost_frames),
                    feedback_interval_ms: feedback_sample.map(|sample| sample.interval_ms),
                    feedback_age_ms: feedback_sample.map(|sample| sample.age_ms),
                    encoder: Some(pb::EncoderStatus {
                        name: encoder.name().to_owned(),
                        hardware: encoder.is_hardware(),
                        fallback_reason: encoder.fallback_reason().to_owned(),
                        gpu_transform: Some(encoder.runtime_capabilities().gpu_transform),
                        input_queue_depth: encoder.input_queue_depth(),
                        input_drops: encoder.dropped_input_frames(),
                    }),
                }));
            }
            let cap_dropped = subscription.dropped_frames();
            if !stats_send_wait.is_zero()
                || stats_distress > 0
                || cap_dropped > stats_dropped
                || target.fps < fps
                || target.kbps < bitrate_kbps
            {
                tracing::debug!(
                    "管线: 本秒淘汰原始帧 {}、发送等待 {} ms、接收求助 {}、目标 {} fps / {} kbps",
                    cap_dropped - stats_dropped,
                    stats_send_wait.as_millis(),
                    stats_distress,
                    target.fps,
                    target.kbps
                );
            }
            tracing::info!(
                send_wait_ms = stats_send_wait.as_millis() as u64,
                queue_peak = stats_queue_peak,
                raw_dropped = cap_dropped - stats_dropped,
                keyframes = stats_keyframes,
                config_skipped = stats_config_skipped,
                input_fps = stats_inputs as f64 / secs,
                encoded_fps = stats_frames as f64 / secs,
                sent_fps = sent_frames as f64 / secs,
                capture_ms = stats_capture_ms / stats_inputs.max(1) as u64,
                encode_ms = stats_encode_us / stats_frames.max(1) as u64 / 1000,
                "视频发送诊断"
            );
            stats_frames = 0;
            stats_inputs = 0;
            stats_encode_us = 0;
            stats_capture_ms = 0;
            stats_dropped = cap_dropped;
            stats_send_wait = Duration::ZERO;
            stats_queue_peak = 0;
            stats_keyframes = 0;
            stats_config_skipped = 0;
            stats_distress = 0;
            last_stats = std::time::Instant::now();
        }

        // 分辨率变化 / 首帧：重配编码器并通知客户端
        let dims_changed = cur_params
            .as_ref()
            .map(|p| p.width != frame.width || p.height != frame.height)
            .unwrap_or(true);
        #[cfg(windows)]
        let mut held_quality_refresh = false;
        #[cfg(windows)]
        let mut keep_held_picture = false;
        #[cfg(windows)]
        {
            let native = source_frame
                .native
                .as_ref()
                .filter(|_| !dims_changed && cursor_composition && output_permits.is_empty());
            if let Some(native) = native {
                let content = native.content_id();
                let embedded = source_frame.cursor_embedded;
                if let Some(held) = still_source
                    .as_mut()
                    .filter(|held| held.matches(content, embedded) && !keyframe_gate.due(now))
                {
                    if held.idle(now) {
                        congestion.on_unchanged_frame(now);
                        // The committed region canvas can already contain sharper
                        // text than any new full CBR picture at this rate.
                        held_quality_refresh =
                            region_encoder.is_none() && congestion.held_quality_refresh_due(now);
                    }
                    if !held_quality_refresh
                        && held.idle(now)
                        && congestion.held_budget_probe_due(now, transport_budget_age)
                    {
                        // A normal predicted frame is sufficient to obtain a new
                        // transport ACK. Forcing an IDR here blurs a settled screen.
                        congestion.attempted_held_budget_probe(now);
                    } else if !held_quality_refresh
                        && (region_encoder.is_some()
                            || !congestion.can_refine_still(now)
                            || !held.take_refinement(now))
                    {
                        if !congestion.reconfigure_due(now) {
                            continue;
                        }
                        keep_held_picture = true;
                    }
                }
            }
        }
        if dims_changed {
            let target = congestion.target();
            let mut params =
                vnt_codec::EncodeParams::new(frame.width, frame.height, fps, target.encoder_kbps);
            #[cfg(windows)]
            {
                // Desktop receivers can explicitly request recovery, so avoid
                // periodic quality jumps from a short GOP on CBR and fallback encoders.
                params.gop = fps.saturating_mul(30);
            }
            params.full_chroma = full_chroma;
            params.hdr = hdr;
            params.peak_bitrate_kbps = target.peak_kbps;
            let mut configured = configure_for_frame(&params, &mut configure_failures, || {
                #[cfg(windows)]
                if let Some(native) = &source_frame.native {
                    return encoder.configure_for_source(&params, native);
                }
                encoder.configure(&params)
            });
            if (full_chroma || hdr) && !matches!(configured, Ok(true)) {
                downgrade!();
            }
            // Drivers can reject valid even region dimensions (for example very small crops).
            // Preserve the negotiated codec and exact visible rectangle with a software encoder.
            if encoder_mode == pb::EncoderMode::Auto
                && region.is_some()
                && matches!(configured, Ok(false))
                && encoder.is_hardware()
            {
                if let Ok(mut software) =
                    create_encoder(codec, pb::EncoderMode::Software, &encoder_wake)
                {
                    if software.configure(&params).is_ok() {
                        tracing::info!(
                            encoder = software.name(),
                            width = params.width,
                            height = params.height,
                            "区域尺寸不受硬件编码器支持，回退同格式软件编码"
                        );
                        encoder = software;
                        encoder_mode = pb::EncoderMode::Software;
                        configure_failures = 0;
                        configured = Ok(true);
                    }
                }
            }
            match configured {
                Ok(true) => {}
                Ok(false) => {
                    stats_config_skipped += 1;
                    continue;
                }
                Err(e) => {
                    fatal!("编码器连续配置失败: {e}");
                    break;
                }
            }
            // Quality presets are applied separately; unsupported fallback
            // backends report that fact through ReconfigureResult.
            match encoder.reconfigure(&params, congestion.quality()) {
                Ok(result) => {
                    cur_quality = (encoder.runtime_capabilities().quality_tiers
                        && !matches!(
                            result,
                            vnt_codec::ReconfigureResult::Rebuilt {
                                quality_applied: false
                            }
                        ))
                    .then_some(congestion.quality());
                }
                Err(error) => {
                    congestion.attempted(now);
                    if full_chroma || hdr {
                        downgrade!();
                    }
                    tracing::warn!("画质档位应用失败，保留当前编码器: {error}");
                }
            }
            congestion.applied_successfully(target);
            // First capture may already differ from the monitor dimensions in
            // Welcome (a display mode switch can race the handshake).
            let reset_reason = if cur_params.is_some() {
                "capture_dimensions_changed"
            } else {
                "initial_stream_configuration"
            };
            announce_config!(frame.width, frame.height, target.fps, reset_reason);
            encoder.take_stream_restart();
            output_permits.clear();
            frame_timings.clear();
            if let Some(old) = cur_params.take() {
                tracing::info!(
                    "分辨率变化 {}x{} → {}x{}",
                    old.width,
                    old.height,
                    frame.width,
                    frame.height
                );
            }
            cur_params = Some(EncodeParamsNow {
                width: frame.width,
                height: frame.height,
            });
            // 客户端要凭这个 IDR 重配解码器：紧急请求，绕过节流
            keyframe_gate.request_urgent();
        }
        // 模式切换回到旧尺寸也代表已恢复，不能累积上次切换的失败次数。
        configure_failures = 0;

        // Commit only after configuration succeeds; failures leave the applied
        // stream and subscription unchanged and are retried at most once/sec.
        let requested_quality = congestion.quality();
        let quality_changed =
            encoder.runtime_capabilities().quality_tiers && cur_quality != Some(requested_quality);
        if congestion.reconfigure_due(now) || (quality_changed && congestion.retry_ready(now)) {
            let target = congestion.target();
            let applied = congestion.applied();
            let (cur_fps, cur_bitrate) = (applied.fps, applied.kbps);
            congestion.attempted(now);
            let mut params =
                vnt_codec::EncodeParams::new(frame.width, frame.height, fps, target.encoder_kbps);
            #[cfg(windows)]
            {
                params.gop = fps.saturating_mul(30);
            }
            params.full_chroma = full_chroma;
            params.hdr = hdr;
            params.peak_bitrate_kbps = target.peak_kbps;
            let result = encoder.reconfigure(&params, requested_quality);
            match result {
                Ok(result) => {
                    tracing::debug!(?result, "编码器重配结果");
                    if matches!(result, vnt_codec::ReconfigureResult::Rebuilt { .. }) {
                        tracing::warn!(
                            reset_reason = "adaptive_encoder_rebuilt",
                            target_fps = target.fps,
                            target_bitrate_kbps = target.kbps,
                            target_peak_bitrate_kbps = target.peak_kbps,
                            applied_bitrate_kbps = applied.kbps,
                            ?result,
                            "Adaptive encoder rebuild resets the stream"
                        );
                        announce_config!(
                            frame.width,
                            frame.height,
                            target.fps,
                            "adaptive_encoder_rebuilt"
                        );
                        encoder.take_stream_restart();
                        output_permits.clear();
                        frame_timings.clear();
                        keyframe_gate.request_urgent();
                    }
                    #[cfg(windows)]
                    // A smaller budget does not improve a settled image. Keep
                    // the reference if the encoder accepted an in-place cut.
                    // Rebuilds and recovery requests still force their own IDR.
                    if held_quality_refresh && target.encoder_kbps >= applied.encoder_kbps {
                        keyframe_gate.request_urgent();
                    }
                    cur_quality = (encoder.runtime_capabilities().quality_tiers
                        && !matches!(
                            result,
                            vnt_codec::ReconfigureResult::Rebuilt {
                                quality_applied: false
                            }
                        ))
                    .then_some(requested_quality);
                    tracing::info!(
                        "自适应调整：{cur_fps}fps/{cur_bitrate}kbps → {}fps/{}kbps，编码时基 {fps}fps/{}kbps，原因：{}",
                        target.fps,
                        target.kbps,
                        target.encoder_kbps,
                        congestion.reason
                    );
                    congestion.applied_successfully(target);
                }
                Err(e) => {
                    if full_chroma || hdr {
                        downgrade!();
                    }
                    tracing::warn!(
                        "自适应重配失败，保留 {cur_fps}fps/{cur_bitrate}kbps，至少 1 秒后重试: {e}"
                    );
                }
            }
        }

        let force_keyframe = keyframe_gate.due(now);
        #[cfg(windows)]
        if keep_held_picture && !force_keyframe {
            continue;
        }
        let cur_fps = congestion.applied().fps;
        let cur_bitrate = congestion.applied().kbps;
        // Recompute the next slot from the previous one so a larger QUIC window
        // takes effect immediately. Do not accumulate catch-up frames during idle.
        if cur_fps < fps && !force_keyframe {
            let interval = Duration::from_secs_f64(1.0 / cur_fps as f64);
            let next = last_encode_slot.map_or(now, |last| last + interval);
            if now + Duration::from_millis(1) < next {
                continue;
            }
            last_encode_slot = Some(if now.saturating_duration_since(next) >= interval {
                now
            } else {
                next
            });
        } else {
            last_encode_slot = Some(now);
        }
        if force_keyframe {
            let _ = encoder.force_keyframe();
        }

        let mut packets = Vec::new();
        if service_desktop
            .as_ref()
            .is_some_and(|d| !d.accepts(desktop_generation))
        {
            continue;
        }
        let gpu_input = encoder.runtime_capabilities().gpu_transform;
        #[cfg(any(windows, target_os = "linux"))]
        let gpu_cursor = if gpu_input && !cursor_composition {
            vnt_capture::frame_cursor(&source_frame)
        } else {
            None
        };
        if !cursor_composition && !gpu_input {
            match vnt_capture::embed_cursor(&source_frame) {
                Ok(Some(embedded)) => {
                    if !cursor_cpu_fallback_logged {
                        tracing::info!("对端未协商独立光标：启用显式 CPU 光标合成回退");
                        cursor_cpu_fallback_logged = true;
                    }
                    source_frame = Arc::new(embedded);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error,"未协商光标合成：CPU 光标回退失败");
                    continue;
                }
            }
        }
        let pts_ms = last_region_pts.map_or(pts_ms, |last| pts_ms.max(last.saturating_add(1)));
        let encode_start_us = vnt_proto::transport::now_us();
        let capture_start_us =
            encode_start_us.saturating_sub(source_frame.captured_at.elapsed().as_micros() as u64);
        #[cfg(windows)]
        let texture = source_frame
            .native
            .as_ref()
            .map(|native| native.content_id());
        #[cfg(windows)]
        let fresh_capture = texture.is_none() || texture != last_submitted_texture;
        #[cfg(not(windows))]
        let fresh_capture = true;
        if frame_timings.len() >= 32 {
            frame_timings.pop_front();
        }
        let embedded = source_frame.cursor_embedded;
        #[cfg(any(windows, target_os = "linux"))]
        let embedded = embedded || gpu_cursor.is_some();
        frame_timings.push_back((
            pts_ms,
            pb::FrameTiming {
                capture_start_us,
                capture_end_us: capture_start_us
                    .saturating_add(frame.capture_ms as u64 * 1000)
                    .min(encode_start_us),
                encode_start_us,
                ..Default::default()
            },
            embedded,
            fresh_capture,
        ));
        output_permits.insert(pts_ms, (permit, Instant::now()));
        let encode_result = (|| -> Result<bool, vnt_codec::EncodeError> {
            let force = force_keyframe || embedded != region_cursor;
            #[cfg(target_os = "linux")]
            if gpu_input {
                return encoder.encode_linux(
                    vnt_codec::LinuxInput {
                        native: source_frame.native.as_deref(),
                        bgra: &source_frame.bgra,
                        width: source_frame.width,
                        height: source_frame.height,
                        crop: frame.crop,
                        depth: color_depth,
                        cursor: gpu_cursor.as_ref(),
                    },
                    pts_ms,
                    &mut packets,
                );
            }
            if let Some(regions) = &mut region_encoder {
                regions.set_rate(cur_fps, cur_bitrate);
            }
            #[cfg(any(windows, target_os = "macos"))]
            if gpu_input {
                #[cfg(windows)]
                let (native, crop) = desktop_input.prepare(
                    vnt_codec::native::DesktopSource {
                        native: source_frame.native.as_ref(),
                        bgra: &source_frame.bgra,
                        size: [source_frame.width, source_frame.height],
                        crop: frame.crop,
                        depth: if hdr { 32 } else { color_depth },
                        cursor: gpu_cursor.as_ref(),
                    },
                    [frame.width, frame.height],
                )?;
                #[cfg(target_os = "macos")]
                let (native, crop) = {
                    encoder.set_color_depth(if hdr { 32 } else { color_depth });
                    let image = match &source_frame.native {
                        Some(frame) => Arc::clone(frame),
                        None => Arc::new(
                            upload
                                .frame(&source_frame.bgra, source_frame.width, source_frame.height)
                                .map_err(vnt_codec::EncodeError::Encode)?,
                        ),
                    };
                    (image, frame.crop)
                };
                if let Some(regions) = &mut region_encoder {
                    match regions.native(&mut *encoder, &native, crop) {
                        Ok(true) => match regions.plan(pts_ms, encode_start_us, force)? {
                            vnt_codec::RegionAction::Unchanged => {
                                congestion.on_unchanged_frame(now);
                                return Ok(false);
                            }
                            vnt_codec::RegionAction::Skip => return Ok(false),
                            vnt_codec::RegionAction::Ready(p) => {
                                packets.push(p);
                                return Ok(true);
                            }
                            vnt_codec::RegionAction::Full { keyframe } => {
                                if keyframe {
                                    encoder.force_keyframe()?;
                                }
                            }
                        },
                        other => {
                            tracing::warn!(?other, "采集平面不可用，当前代次退至整屏编码");
                            region_encoder = None;
                            encoder.force_keyframe()?;
                        }
                    }
                }
                if encoder.encode_native_region(&native, crop, pts_ms, &mut packets)? {
                    return Ok(true);
                }
                if encoder.is_hardware() {
                    return Err(vnt_codec::EncodeError::Encode(
                        "硬件编码器无法接收 GPU 输入".into(),
                    ));
                }
                // A backend change invalidates both the pending GPU job and its atlas tracks.
                region_encoder = None;
            }
            if hdr && require_hdr_capture {
                return Err(vnt_codec::EncodeError::Encode(
                    "HDR 必须保留原生采集路径".into(),
                ));
            }
            let cropped = cropper
                .process(&source_frame, region.as_ref())
                .ok_or_else(|| vnt_codec::EncodeError::Encode("Invalid crop".into()))?;
            let software_frame = scaler
                .process(cropped)
                .map_err(|e| vnt_codec::EncodeError::Encode(e.to_string()))?;
            let pixels = software_frame
                .pixels()
                .map_err(|e| vnt_codec::EncodeError::Encode(e.to_string()))?;
            let pixels = colors.process(pixels);
            if let Some(regions) = &mut region_encoder {
                regions.bgra(pixels)?;
                match regions.plan(pts_ms, encode_start_us, force)? {
                    vnt_codec::RegionAction::Unchanged => {
                        congestion.on_unchanged_frame(now);
                        return Ok(false);
                    }
                    vnt_codec::RegionAction::Skip => return Ok(false),
                    vnt_codec::RegionAction::Ready(p) => {
                        packets.push(p);
                        return Ok(true);
                    }
                    vnt_codec::RegionAction::Full { keyframe } => {
                        if keyframe {
                            encoder.force_keyframe()?;
                        }
                    }
                }
            }
            encoder.encode(pixels, pts_ms, &mut packets)?;
            Ok(true)
        })();
        if matches!(encode_result, Ok(false)) {
            output_permits.remove(&pts_ms);
            frame_timings.retain(|(pts, ..)| *pts != pts_ms);
            continue;
        }
        #[cfg(windows)]
        if trace_stages && region_encoder.is_none() && matches!(encode_result, Ok(true)) {
            if let Some(stages) = encoder.last_stages() {
                tracing::info!(
                    pts_ms,
                    transfer_us = stages.transfer_us,
                    transform_us = stages.transform_us,
                    codec_us = stages.codec_us,
                    "Encoder stages"
                );
            }
        }
        if encode_result.is_err() || (!encoder.independent_output() && packets.is_empty()) {
            if let Some(regions) = &mut region_encoder {
                regions.reset();
                keyframe_gate.request_urgent();
            }
        }
        if let Err(e) = encode_result {
            output_permits.remove(&pts_ms);
            frame_timings.retain(|(pts, ..)| *pts != pts_ms);
            if full_chroma || hdr {
                downgrade!();
            }
            tracing::warn!("编码失败: {e}");
            keyframe_gate.request_urgent(); // A failed output may have broken the reference chain.
            encode_failures += 1;
            if encode_failures >= 5 {
                fatal!("连续编码失败，结束会话");
                break;
            }
            continue;
        }
        if encoder.take_stream_restart() {
            // The replacement may already have produced its first keyframe.
            // Keep this submission's permit and timing under the new epoch.
            announce_config!(
                frame.width,
                frame.height,
                cur_fps,
                "encoder_reported_restart"
            );
            output_permits.retain(|pts, _| *pts == pts_ms);
            frame_timings.retain(|(pts, ..)| *pts == pts_ms);
            if !packets.iter().any(|packet| packet.keyframe) {
                keyframe_gate.request_urgent();
            }
        }
        encode_failures = 0;
        #[cfg(windows)]
        {
            // Advance the baseline only after submission. A paced-out or failed
            // capture still needs its first transmission on the next tick.
            if let Some(native) = source_frame.native.as_ref().filter(|_| cursor_composition) {
                let content = native.content_id();
                let embedded = source_frame.cursor_embedded;
                let packet = packets.iter().find(|p| p.pts_ms == pts_ms);
                if dims_changed || held_quality_refresh || packet.is_some_and(|p| p.keyframe) {
                    still_source = Some(video::StillSource::new(content, embedded, now));
                } else if fresh_capture || embedded != region_cursor {
                    let bounds = native
                        .damage
                        .filter(|d| Some(d.previous_id) == last_submitted_texture)
                        .map(|d| d.bounds);
                    let minor = packet.is_some_and(|p| {
                        video::minor_change(bounds, frame.crop, p.data.len(), cur_bitrate, cur_fps)
                    });
                    if let Some(held) = still_source
                        .as_mut()
                        .filter(|_| minor && embedded == region_cursor)
                    {
                        held.minor_update(content, now);
                    } else {
                        still_source = Some(video::StillSource::new(content, embedded, now));
                    }
                }
            } else {
                still_source = None;
            }
            last_submitted_texture = texture;
        }
        #[cfg(target_os = "linux")]
        {
            sent_picture = true;
        }
        if fresh_capture {
            stats_inputs += 1;
            stats_capture_ms += frame.capture_ms as u64;
        }
        // 按实际取到的输出计帧率：异步编码的输出可能延迟到下一轮才取走，
        // 数提交帧数会让上报帧率偏离真实送达速率
        stats_frames += packets.len() as u32;

        if !deliver!(packets) {
            break;
        }
        if !encoder.independent_output() {
            output_permits.remove(&pts_ms);
        }

        // The lease also returns pixels on every continue/error/exit path.
        drop(source_frame);
    }
    // Remove only this subscriber. The capture source stops with its last lease.
    drop(subscription);
    tracing::info!("管线线程退出");
}

/// 观看模式占位注入器：所有输入都是空操作。
struct NoopInjector;
impl vnt_input::InputInjector for NoopInjector {
    fn mouse_move(&self, _: f32, _: f32) -> vnt_input::InputResult<()> {
        Ok(())
    }
    fn wheel(&self, _: f32, _: f32) -> vnt_input::InputResult<()> {
        Ok(())
    }
    fn mouse_button(&self, _: vnt_input::MouseButton, _: bool) -> vnt_input::InputResult<()> {
        Ok(())
    }
    fn key(&self, _: u16, _: bool, _: bool) -> vnt_input::InputResult<()> {
        Ok(())
    }
}

/// Ownership prevents one departing controller from releasing another's keys.
#[derive(Default)]
struct InputOwners {
    generation: u64,
    keys: HashMap<(u16, bool), std::collections::HashSet<u32>>,
    buttons: HashMap<vnt_input::MouseButton, std::collections::HashSet<u32>>,
}

struct SessionInputInjector {
    desktop: Option<Arc<vnt_capture::DesktopCapture>>,
    id: u32,
    inner: Arc<dyn vnt_input::InputInjector + Send + Sync>,
    owners: Arc<std::sync::Mutex<InputOwners>>,
    feedback: Arc<FeedbackInbox>,
}

fn owned_input<K: Eq + std::hash::Hash + Copy>(
    owners: &mut HashMap<K, std::collections::HashSet<u32>>,
    key: K,
    id: u32,
    down: bool,
    inject: impl FnOnce() -> vnt_input::InputResult<()>,
) -> vnt_input::InputResult<()> {
    if down {
        inject()?;
        owners.entry(key).or_default().insert(id);
        return Ok(());
    }
    let Some(held) = owners.get_mut(&key) else {
        return Ok(());
    };
    if !held.contains(&id) {
        return Ok(());
    }
    if held.len() > 1 {
        held.remove(&id);
        return Ok(());
    }
    let result = inject();
    if result.is_ok() {
        owners.remove(&key);
    }
    result
}

impl SessionInputInjector {
    fn current_owners(&self) -> std::sync::MutexGuard<'_, InputOwners> {
        let mut owners = self.owners.lock().unwrap();
        if let Some(d) = &self.desktop {
            let generation = d.snapshot().generation;
            if owners.generation != generation {
                owners.keys.clear();
                owners.buttons.clear();
                owners.generation = generation;
            }
        }
        owners
    }
}
impl vnt_input::InputInjector for SessionInputInjector {
    fn mouse_relative(&self, dx: i32, dy: i32) -> vnt_input::InputResult<()> {
        self.inner.mouse_relative(dx, dy)
    }
    fn mouse_move(&self, x: f32, y: f32) -> vnt_input::InputResult<()> {
        self.inner.mouse_move(x, y)
    }
    fn wheel(&self, dx: f32, dy: f32) -> vnt_input::InputResult<()> {
        self.inner.wheel(dx, dy)?;
        if dx != 0.0 || dy != 0.0 {
            self.feedback.on_scroll(Instant::now());
        }
        Ok(())
    }
    fn mouse_button(
        &self,
        button: vnt_input::MouseButton,
        down: bool,
    ) -> vnt_input::InputResult<()> {
        owned_input(
            &mut self.current_owners().buttons,
            button,
            self.id,
            down,
            || self.inner.mouse_button(button, down),
        )
    }
    fn key(&self, scancode: u16, extended: bool, down: bool) -> vnt_input::InputResult<()> {
        owned_input(
            &mut self.current_owners().keys,
            (scancode, extended),
            self.id,
            down,
            || self.inner.key(scancode, extended, down),
        )
    }
}

impl Drop for SessionInputInjector {
    fn drop(&mut self) {
        let mut owners = self.current_owners();
        let keys: Vec<_> = owners
            .keys
            .iter()
            .filter(|(_, ids)| ids.contains(&self.id))
            .map(|(&key, _)| key)
            .collect();
        let buttons: Vec<_> = owners
            .buttons
            .iter()
            .filter(|(_, ids)| ids.contains(&self.id))
            .map(|(&button, _)| button)
            .collect();
        for (sc, ext) in keys {
            let _ = owned_input(&mut owners.keys, (sc, ext), self.id, false, || {
                self.inner.key(sc, ext, false)
            });
        }
        for button in buttons {
            let _ = owned_input(&mut owners.buttons, button, self.id, false, || {
                self.inner.mouse_button(button, false)
            });
        }
        // A failed OS release must not leave a dead session as an owner forever.
        owners.keys.retain(|_, ids| {
            ids.remove(&self.id);
            !ids.is_empty()
        });
        owners.buttons.retain(|_, ids| {
            ids.remove(&self.id);
            !ids.is_empty()
        });
    }
}

struct EncodeParamsNow {
    width: u32,
    height: u32,
}

/// 每帧尝试一次；模式切换期间丢弃尺寸不匹配的帧，最多跨后续帧重试两次。
/// 只有成功配置后，调用方才能更新尺寸并发送 StreamReset。
fn configure_for_frame(
    params: &vnt_codec::EncodeParams,
    failures: &mut u8,
    configure: impl FnOnce() -> Result<(), vnt_codec::EncodeError>,
) -> Result<bool, vnt_codec::EncodeError> {
    match configure() {
        Ok(()) => {
            *failures = 0;
            Ok(true)
        }
        Err(error) => {
            *failures = failures.saturating_add(1);
            if *failures >= 3 {
                return Err(error);
            }
            tracing::warn!(
                "编码器配置 {}x{} 失败（{}/3），等待下一帧重试: {error}",
                params.width,
                params.height,
                failures,
            );
            Ok(false)
        }
    }
}

/// 会话内按住状态（连接异常中断时据此释放，避免远端卡键/卡鼠标）。
#[derive(Default)]
struct HeldInput {
    relative: pb::MouseRelative,
    /// (scancode, extended)
    keys: std::collections::HashSet<(u16, bool)>,
    buttons: std::collections::HashSet<vnt_input::MouseButton>,
}

impl HeldInput {
    fn release_all(&self, injector: &dyn vnt_input::InputInjector) {
        if self.keys.is_empty() && self.buttons.is_empty() {
            return;
        }
        tracing::info!(
            "会话结束，释放 {} 键 / {} 鼠标键",
            self.keys.len(),
            self.buttons.len()
        );
        for &(sc, ext) in &self.keys {
            let _ = injector.key(sc, ext, false);
        }
        for &b in &self.buttons {
            let _ = injector.mouse_button(b, false);
        }
    }
}

enum InputOutcome {
    Applied,
    Rejected,
    Failed(String),
}

fn apply_input(
    injector: &dyn vnt_input::InputInjector,
    ev: &pb::InputEvent,
    held: &mut HeldInput,
) -> InputOutcome {
    if !vnt_proto::validation::valid_input(ev) {
        return InputOutcome::Rejected;
    }
    use vnt_input::MouseButton;
    let Some(ev) = &ev.ev else {
        return InputOutcome::Rejected;
    };
    let r = match ev {
        pb::input_event::Ev::MouseMove(m) => {
            held.relative = Default::default();
            injector.mouse_move(m.x, m.y)
        }
        pb::input_event::Ev::MouseRelative(m) => {
            let dx = m.total_x.saturating_sub(held.relative.total_x);
            let dy = m.total_y.saturating_sub(held.relative.total_y);
            held.relative = *m;
            // A reset/timeout or malicious jump must not replay unbounded motion.
            if dx.abs() > 1_000_000 || dy.abs() > 1_000_000 {
                return InputOutcome::Rejected;
            }
            if dx == 0 && dy == 0 {
                Ok(())
            } else {
                injector.mouse_relative(dx as i32, dy as i32)
            }
        }
        pb::input_event::Ev::Heartbeat(_) => Ok(()),
        pb::input_event::Ev::MouseButton(b) => {
            let btn = match b.button() {
                pb::MouseButton::MouseLeft => MouseButton::Left,
                pb::MouseButton::MouseRight => MouseButton::Right,
                pb::MouseButton::MouseMiddle => MouseButton::Middle,
                pb::MouseButton::MouseX1 => MouseButton::X1,
                pb::MouseButton::MouseX2 => MouseButton::X2,
                _ => return InputOutcome::Rejected,
            };
            if b.down {
                held.buttons.insert(btn);
            }
            let result = injector.mouse_button(btn, b.down);
            // 松开失败时仍按“可能按住”跟踪，会话清理才能重试释放。
            if !b.down && result.is_ok() {
                held.buttons.remove(&btn);
            }
            result
        }
        pb::input_event::Ev::Wheel(w) => injector.wheel(w.dx, w.dy),
        pb::input_event::Ev::Key(k) => {
            let sc = (k.scancode as u16, k.extended);
            if k.down {
                held.keys.insert(sc);
            }
            let result = injector.key(sc.0, sc.1, k.down);
            if !k.down && result.is_ok() {
                held.keys.remove(&sc);
            }
            result
        }
    };
    match r {
        Ok(()) => InputOutcome::Applied,
        Err(error) => InputOutcome::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod capture_session_tests {
    use super::*;

    #[test]
    fn cancellation_before_subscription_registration_cancels_the_new_subscription() {
        let session = SessionCapture::default();
        session.cancel();
        let capture = SharedCapture::synthetic(16, 16);
        let mut subscription = capture.subscribe(30).unwrap();
        assert!(!session.attach(subscription.cancel_handle()));
        assert!(subscription.recv().is_none());
    }

    #[test]
    fn concurrent_registration_and_session_cancellation_cannot_lose_the_stop_signal() {
        for _ in 0..32 {
            let capture = SharedCapture::synthetic(16, 16);
            let mut subscription = capture.subscribe(30).unwrap();
            let session = SessionCapture::default();
            let other = session.clone();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let start = barrier.clone();
            let worker = std::thread::spawn(move || {
                start.wait();
                other.cancel();
            });
            barrier.wait();
            session.attach(subscription.cancel_handle());
            worker.join().unwrap();
            assert!(session.is_cancelled());
            assert!(subscription.recv().is_none());
        }
    }

    #[test]
    fn resource_drop_wakes_a_pipeline_blocked_in_capture_receive() {
        let capture = SharedCapture::synthetic(16, 16);
        let mut subscription = capture.subscribe(1).unwrap();
        subscription.recv().unwrap();
        let session = SessionCapture::default();
        session.attach(subscription.cancel_handle());
        let resources = SessionResources {
            capture_session: session,
            pipeline_cancel: CancellationToken::new(),
            tasks: Vec::new(),
        };
        let (done, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            done.send(subscription.recv().is_none()).unwrap();
        });
        drop(resources);
        assert!(received.recv_timeout(Duration::from_secs(1)).unwrap());
        worker.join().unwrap();
    }
}

#[cfg(test)]
mod configure_tests {
    use super::*;
    use vnt_codec::{EncodeError, EncodeParams, EncodedPacket};

    struct Encoder {
        outcomes: std::collections::VecDeque<bool>,
        configured_width: u32,
        attempts: Vec<u32>,
    }

    impl VideoEncoder for Encoder {
        fn codec(&self) -> vnt_proto::Codec {
            vnt_proto::Codec::H264
        }
        fn is_hardware(&self) -> bool {
            false
        }
        fn name(&self) -> &str {
            "configuration probe"
        }
        fn configure(&mut self, p: &EncodeParams) -> Result<(), EncodeError> {
            self.attempts.push(p.width);
            if self.outcomes.pop_front().unwrap() {
                self.configured_width = p.width;
                Ok(())
            } else {
                Err(EncodeError::Reconfigure("display mode switching".into()))
            }
        }
        fn encode(
            &mut self,
            _: &[u8],
            _: u64,
            _: &mut Vec<EncodedPacket>,
        ) -> Result<(), EncodeError> {
            panic!("configuration attempts must not encode a mismatched frame")
        }
        fn force_keyframe(&mut self) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    #[test]
    fn transient_failure_can_recover_on_the_third_frame() {
        let mut encoder = Encoder {
            outcomes: [false, false, true, false].into(),
            configured_width: 640,
            attempts: Vec::new(),
        };
        let p = EncodeParams::new(1280, 720, 30, 4000);
        let mut failures = 0;
        for _ in 0..2 {
            assert!(!configure_for_frame(&p, &mut failures, || encoder.configure(&p)).unwrap());
            assert_eq!(encoder.configured_width, 640);
        }
        assert!(configure_for_frame(&p, &mut failures, || encoder.configure(&p)).unwrap());
        assert_eq!(encoder.configured_width, 1280);
        assert_eq!(failures, 0);
        // A later display switch gets a fresh retry budget and its own parameters.
        let next = EncodeParams::new(1920, 1080, 30, 4000);
        assert!(!configure_for_frame(&next, &mut failures, || encoder.configure(&next)).unwrap());
        assert_eq!(encoder.attempts, [1280, 1280, 1280, 1920]);
    }

    #[test]
    fn persistent_failure_is_fatal_after_two_retries_even_if_sizes_keep_changing() {
        let mut encoder = Encoder {
            outcomes: [false, false, false].into(),
            configured_width: 640,
            attempts: Vec::new(),
        };
        let mut failures = 0;
        for width in [1280, 1920] {
            let p = EncodeParams::new(width, 720, 30, 4000);
            assert!(!configure_for_frame(&p, &mut failures, || encoder.configure(&p)).unwrap());
        }
        let p = EncodeParams::new(2560, 1440, 30, 4000);
        let error = configure_for_frame(&p, &mut failures, || encoder.configure(&p)).unwrap_err();
        assert!(error.to_string().contains("display mode switching"));
        assert_eq!(encoder.attempts.len(), 3);
        assert_eq!(encoder.configured_width, 640);
    }
}

#[cfg(test)]
mod encoder_restart_tests {
    use super::*;
    use vnt_codec::{EncodeError, EncodeParams, EncodedPacket};

    #[derive(Default)]
    struct SwitchingEncoder {
        submissions: u32,
        restarted: bool,
    }

    impl VideoEncoder for SwitchingEncoder {
        fn codec(&self) -> vnt_proto::Codec {
            vnt_proto::Codec::H264
        }
        fn is_hardware(&self) -> bool {
            self.submissions < 2
        }
        fn name(&self) -> &str {
            if self.is_hardware() {
                "native test"
            } else {
                "software test"
            }
        }
        fn fallback_reason(&self) -> &str {
            if self.is_hardware() {
                ""
            } else {
                "native encoder failed"
            }
        }
        fn take_stream_restart(&mut self) -> bool {
            std::mem::take(&mut self.restarted)
        }
        fn configure(&mut self, _: &EncodeParams) -> Result<(), EncodeError> {
            Ok(())
        }
        fn encode(
            &mut self,
            _: &[u8],
            pts_ms: u64,
            out: &mut Vec<EncodedPacket>,
        ) -> Result<(), EncodeError> {
            self.submissions += 1;
            self.restarted = self.submissions == 2;
            out.push(EncodedPacket {
                data: vec![1],
                pts_ms,
                keyframe: self.submissions <= 2,
                encode_end_us: None,
            });
            Ok(())
        }
        fn force_keyframe(&mut self) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacement_keyframe_uses_announced_epoch_and_reports_active_encoder() {
        let (control_tx, mut control_rx) = mpsc::channel(32);
        let busy_writer = control_tx.clone();
        let blocked = busy_writer.try_reserve_many(32).unwrap();
        let (net_tx, mut net_rx) = mpsc::channel(2);
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let resources = SessionResources {
            capture_session: SessionCapture::default(),
            pipeline_cancel: CancellationToken::new(),
            tasks: Vec::new(),
        };
        let context = PipelineContext {
            video_capabilities: 0,
            full_chroma: false,
            hdr: false,
            format_downgrade: Default::default(),
            cursor_composition: true,
            expected_monitor: None,
            region: None,
            service_desktop: None,
            portable: None,
            scale_target: None,
            color_depth: 24,
            control_connected: Arc::new(AtomicBool::new(true)),
            udp_reconfigure: Default::default(),
            adapt_local_wait: false,
            codec: vnt_proto::Codec::H264,
            capture: SharedCapture::synthetic(64, 64),
            fps: 30,
            bitrate_kbps: 8000,
            encoder_mode: pb::EncoderMode::Auto,
            capture_session: resources.capture_session.clone(),
            keyframe_gate: Default::default(),
            receiver_distress: Default::default(),
            feedback: Default::default(),
            background: Default::default(),
            sent_stats: Default::default(),
            control_tx,
            net_tx,
            abort_tx,
            pipeline_cancel: resources.pipeline_cancel.clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let worker = std::thread::spawn(move || {
            pipeline_loop(context, |_, _, _| Ok(Box::new(SwitchingEncoder::default())));
        });

        let verified = tokio::time::timeout(Duration::from_secs(5), async {
            // Neither a frame nor an EOF should overtake the blocked StreamReset.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), net_rx.recv())
                    .await
                    .is_err()
            );
            drop(blocked);
            for revision in 1..=2 {
                let frame = net_rx.recv().await.unwrap();
                let ControlMessage::StreamReset(config) = control_rx.try_recv().unwrap() else {
                    panic!("expected configuration before encoding output");
                };
                assert!(frame.keyframe);
                assert_eq!(frame.config_revision, revision);
                let dependencies = frame.dependencies.unwrap();
                assert_eq!(dependencies.epoch, config.epoch);
                assert_eq!(dependencies.frame_id, 1);
                assert!(dependencies.timing.is_some());
            }
            let status = loop {
                tokio::select! {
                    message = control_rx.recv() => {
                        let ControlMessage::StatsReport(report) = message.unwrap() else {
                            panic!("unexpected extra stream reset");
                        };
                        break report.encoder.unwrap();
                    }
                    frame = net_rx.recv() => assert_eq!(frame.unwrap().config_revision, 2),
                }
            };
            assert_eq!(status.name, "software test");
            assert!(!status.hardware);
            assert_eq!(status.fallback_reason, "native encoder failed");
        })
        .await;
        drop(resources);
        worker.join().unwrap();
        verified.unwrap();
        assert!(!*abort_rx.borrow());
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;
    use std::sync::Mutex;
    use vnt_input::{InputError, InputInjector, InputResult, MouseButton};

    #[derive(Default)]
    struct Injector {
        fail_release: std::sync::atomic::AtomicBool,
        releases: Mutex<Vec<String>>,
    }

    impl Injector {
        fn release(&self, name: String, down: bool) -> InputResult<()> {
            if down {
                return Ok(());
            }
            self.releases.lock().unwrap().push(name);
            if self.fail_release.load(Ordering::Relaxed) {
                Err(InputError::Os("simulated transient failure".into()))
            } else {
                Ok(())
            }
        }
    }

    impl InputInjector for Injector {
        fn mouse_move(&self, _: f32, _: f32) -> InputResult<()> {
            Ok(())
        }
        fn wheel(&self, _: f32, _: f32) -> InputResult<()> {
            Ok(())
        }
        fn mouse_button(&self, button: MouseButton, down: bool) -> InputResult<()> {
            self.release(format!("{button:?}"), down)
        }
        fn key(&self, scancode: u16, extended: bool, down: bool) -> InputResult<()> {
            self.release(format!("{scancode}:{extended}"), down)
        }
    }

    #[test]
    fn disconnect_releases_only_the_departing_controllers_keys_and_buttons() {
        let injector = Arc::new(Injector::default());
        let owners = Arc::new(Mutex::new(InputOwners::default()));
        let first = SessionInputInjector {
            desktop: None,
            id: 1,
            inner: injector.clone(),
            owners: owners.clone(),
            feedback: Default::default(),
        };
        let second = SessionInputInjector {
            desktop: None,
            id: 2,
            inner: injector.clone(),
            owners: owners.clone(),
            feedback: Default::default(),
        };
        for input in [&first, &second] {
            input.key(30, false, true).unwrap();
            input.mouse_button(MouseButton::Left, true).unwrap();
        }
        // An unrelated peer's keyup cannot release either owner's key.
        let unrelated = SessionInputInjector {
            desktop: None,
            id: 3,
            inner: injector.clone(),
            owners: owners.clone(),
            feedback: Default::default(),
        };
        unrelated.key(30, false, false).unwrap();
        drop(first);
        assert!(injector.releases.lock().unwrap().is_empty());
        drop(second);
        assert_eq!(injector.releases.lock().unwrap().len(), 2);
        assert!(owners.lock().unwrap().keys.is_empty());
        assert!(owners.lock().unwrap().buttons.is_empty());
    }

    #[test]
    fn session_drop_retries_failed_release_without_leaving_a_dead_input_owner() {
        let injector = Arc::new(Injector::default());
        let owners = Arc::new(Mutex::new(InputOwners::default()));
        let input = SessionInputInjector {
            desktop: None,
            id: 1,
            inner: injector.clone(),
            owners: owners.clone(),
            feedback: Default::default(),
        };
        input.key(30, false, true).unwrap();
        injector.fail_release.store(true, Ordering::Relaxed);
        assert!(input.key(30, false, false).is_err());
        assert_eq!(owners.lock().unwrap().keys.len(), 1);
        injector.fail_release.store(false, Ordering::Relaxed);
        drop(input);
        assert!(owners.lock().unwrap().keys.is_empty());
        assert_eq!(injector.releases.lock().unwrap().len(), 2);
    }

    #[test]
    fn failed_releases_remain_tracked_for_session_cleanup() {
        let injector = Injector::default();
        let mut held = HeldInput::default();
        let events = [
            pb::input_event::Ev::Key(pb::KeyEvent {
                scancode: 30,
                extended: true,
                down: true,
            }),
            pb::input_event::Ev::MouseButton(pb::MouseButtonEvent {
                button: pb::MouseButton::MouseLeft.into(),
                down: true,
            }),
        ];
        for ev in &events {
            assert!(matches!(
                apply_input(
                    &injector,
                    &pb::InputEvent {
                        order: None,
                        ev: Some(*ev)
                    },
                    &mut held
                ),
                InputOutcome::Applied
            ));
        }
        injector.fail_release.store(true, Ordering::Relaxed);
        for mut ev in events {
            match &mut ev {
                pb::input_event::Ev::Key(k) => k.down = false,
                pb::input_event::Ev::MouseButton(b) => b.down = false,
                _ => unreachable!(),
            }
            assert!(matches!(
                apply_input(
                    &injector,
                    &pb::InputEvent {
                        order: None,
                        ev: Some(ev)
                    },
                    &mut held
                ),
                InputOutcome::Failed(_)
            ));
        }
        assert_eq!(held.keys.len(), 1);
        assert_eq!(held.buttons.len(), 1);
        injector.fail_release.store(false, Ordering::Relaxed);
        held.release_all(&injector);
        let releases = injector.releases.lock().unwrap();
        assert_eq!(releases.iter().filter(|s| *s == "30:true").count(), 2);
        assert_eq!(releases.iter().filter(|s| *s == "Left").count(), 2);
    }

    #[test]
    fn successful_releases_do_not_repeat_at_session_cleanup() {
        let injector = Injector::default();
        let mut held = HeldInput::default();
        for down in [true, false] {
            for ev in [
                pb::input_event::Ev::Key(pb::KeyEvent {
                    scancode: 30,
                    extended: false,
                    down,
                }),
                pb::input_event::Ev::MouseButton(pb::MouseButtonEvent {
                    button: pb::MouseButton::MouseX1.into(),
                    down,
                }),
            ] {
                apply_input(
                    &injector,
                    &pb::InputEvent {
                        order: None,
                        ev: Some(ev),
                    },
                    &mut held,
                );
            }
        }
        assert!(held.keys.is_empty());
        assert!(held.buttons.is_empty());
        held.release_all(&injector);
        assert_eq!(injector.releases.lock().unwrap().len(), 2);
    }
}

/// Instantiated only by a service-created process in the interactive session.
pub struct AgentHost {
    targets: std::sync::Mutex<HashMap<vnt_capture::ScreenRegion, std::sync::Weak<AgentHost>>>,
    cfg: ServerConfig,
    capture: SharedCapture,
    audio: vnt_audio::SharedAudio,
    owners: Arc<std::sync::Mutex<InputOwners>>,
    slots: SessionRegistry,
    caps: Vec<vnt_proto::negotiate::EncoderCap>,
    desktop: Option<Arc<vnt_capture::DesktopCapture>>,
}
impl AgentHost {
    pub fn new(cfg: ServerConfig) -> Self {
        let caps = vnt_codec::probe_caps()
            .into_iter()
            .filter(|c| cfg!(target_os = "macos") || cfg.hardware_encode || !c.hardware)
            .collect();
        Self {
            targets: Default::default(),
            desktop: None,
            capture: if cfg.synthetic {
                SharedCapture::synthetic(1280, 720)
            } else {
                SharedCapture::monitor(cfg.monitor_index)
            },
            audio: vnt_audio::SharedAudio::new(cfg.synthetic),
            owners: Default::default(),
            slots: Default::default(),
            caps,
            cfg,
        }
    }
    pub fn with_desktop(cfg: ServerConfig, desktop: Arc<vnt_capture::DesktopCapture>) -> Self {
        let mut host = Self::new(cfg);
        host.capture = if host.cfg.synthetic {
            SharedCapture::switching_synthetic(desktop.clone(), 1280, 720)
        } else {
            SharedCapture::switching(desktop.clone())
        };
        host.desktop = Some(desktop);
        host
    }
    pub fn for_region(&self, region: vnt_capture::ScreenRegion) -> Arc<Self> {
        let mut targets = self.targets.lock().unwrap();
        targets.retain(|_, host| host.strong_count() > 0);
        if let Some(host) = targets.get(&region).and_then(|h| h.upgrade()) {
            return host;
        }
        let mut cfg = self.cfg.clone();
        cfg.region = Some(region.clone());
        let desktop = self
            .desktop
            .as_ref()
            .map(|d| vnt_capture::DesktopCapture::region_view(d.clone(), region.clone()));
        let host = Arc::new(Self {
            targets: Default::default(),
            cfg,
            desktop,
            capture: self.capture.clone(),
            audio: self.audio.clone(),
            owners: Default::default(),
            slots: Default::default(),
            caps: self.caps.clone(),
        });
        targets.insert(region, Arc::downgrade(&host));
        host
    }
    pub async fn serve<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
        &self,
        stream: S,
    ) -> Result<(), String> {
        self.serve_with_cancel(stream, CancellationToken::new())
            .await
    }
    pub async fn serve_with_cancel<
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    >(
        &self,
        stream: S,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let watcher = tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = stop.send(true);
        });
        let result = handle_conn(
            stream,
            "127.0.0.1:0".parse().unwrap(),
            ServerContext {
                worker: true,
                snapshot: None,
                service_desktop: self.desktop.clone(),
                portable: None,
                capture: self.capture.clone(),
                audio: self.audio.clone(),
                input_owners: self.owners.clone(),
                cfg: self.cfg.clone(),
                caps: self.caps.clone(),
                session_slot: self.slots.clone(),
                udp: None,
                sink: Arc::new(crate::NoopEventSink),
                stop_rx,
                clipboard: self.cfg.clipboard.clone(),
            },
        )
        .await;
        watcher.abort();
        result
    }
}
