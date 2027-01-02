//! 控制端会话：连接被控端 → 协商 → TCP/UDP 收流 → 回环 WS 桥 → webview。
//!
//! 输入事件：顺序边界走可靠控制通道，鼠标移动优先走认证数据报。

pub mod address;
pub use vnt_keymap as keymap;
pub mod bridge;
pub mod clipboard;
mod feedback;
mod input_lane;
pub mod platform;
pub mod screens;
pub mod visibility;
use platform::Outputs;
pub use vnt_proto::{EventSink, NoopEventSink};

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use tokio::sync::mpsc;
use vnt_proto::control::ControlMessage;
use vnt_proto::pb;

use crate::bridge::{BridgeHandle, BridgeMsg};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectParams {
    #[serde(default)]
    pub keymap: vnt_keymap::Config,
    #[serde(default)]
    pub virtual_display: Option<pb::VirtualDisplay>,
    #[serde(default)]
    pub view_only: bool,
    #[serde(default)]
    pub encoder_mode: pb::EncoderMode,
    #[serde(default)]
    pub chroma_sampling: String,
    #[serde(default)]
    pub hdr: bool,
    #[serde(skip)]
    pub hevc_hdr: bool,
    #[serde(skip)]
    pub hevc_hdr444: bool,
    #[serde(skip)]
    pub hevc444: bool,
    #[serde(default)]
    pub mouse_mode: String,
    #[serde(default)]
    pub server_config_id: Option<String>,
    #[serde(default)]
    pub server_node_id: Option<String>,
    #[serde(default)]
    pub server_network_code: Option<String>,
    pub color_depth: u32,
    pub show_wallpaper: bool,
    pub drag_full_windows: bool,
    pub resolution_mode: String,
    pub target_width: u32,
    pub target_height: u32,
    pub host: String,
    pub port: u16,
    pub password: String,
    /// 前端 WebCodecs 探测出的可解码列表（["h264","hevc","av1"] 之类）。
    pub codecs: Vec<String>,
    /// 前端探测且启用的硬件解码能力；无可用能力时传空列表。
    pub hardware_codecs: Vec<String>,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub clipboard_enabled: bool,
    pub audio_enabled: bool,
    /// 本机播放端点 ID，仅用于本地播放，不发送给被控端。
    pub audio_device_id: Option<String>,
}

impl ConnectParams {
    fn accepts_format(&self, format: i32) -> bool {
        match format {
            0 => true,
            1 => self.chroma_sampling == "444" && self.hevc444,
            2 => self.hdr && self.hevc_hdr,
            3 => self.hdr && self.chroma_sampling == "444" && self.hevc_hdr444,
            _ => false,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        self.keymap.compile("", "")?;
        if let Some(spec) = &self.virtual_display {
            spec.normalized()?;
        }
        if !matches!(self.chroma_sampling.as_str(), "" | "420" | "444") {
            return Err("无效的色度采样参数".into());
        }
        if !matches!(self.mouse_mode.as_str(), "" | "absolute" | "relative") {
            return Err("无效的鼠标模式".into());
        }
        if !vnt_proto::color_depth::valid(self.color_depth) {
            return Err("颜色深度须为 15、16、24 或 32 位".into());
        }
        if !matches!(self.resolution_mode.as_str(), "none" | "scale" | "change")
            || self.target_width > 16384
            || self.target_height > 16384
        {
            return Err("分辨率参数无效".into());
        }
        if self
            .audio_device_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 2048 || id.contains('\0'))
        {
            return Err("音频播放设备标识无效".into());
        }
        if self
            .server_config_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 128)
        {
            return Err("服务端配置标识无效".into());
        }
        if self.server_node_id.is_some()
            && (self
                .server_node_id
                .as_ref()
                .is_none_or(|id| id.is_empty() || id.len() > 64)
                || self
                    .server_network_code
                    .as_ref()
                    .is_some_and(|code| code.is_empty() || code.len() > 32))
        {
            return Err("服务端节点身份无效".into());
        }
        let overlay_target = self
            .server_node_id
            .as_ref()
            .is_some_and(|id| !id.is_empty());
        if self.port == 0
            || (!overlay_target
                && (!address::valid_host(self.host.trim()) || self.host.trim().is_empty()))
        {
            return Err(address::ADDRESS_ERROR.into());
        }
        if self.password.len() > 1024 {
            return Err("密码过长".into());
        }
        if !(1..=144).contains(&self.fps)
            || !vnt_proto::validation::valid_target_bitrate(self.bitrate_kbps)
        {
            return Err("帧率须为 1–144 fps，目标码率须为 1–500 Mbps 整数".into());
        }
        if self.codecs.is_empty()
            || self
                .codecs
                .iter()
                .any(|codec| !matches!(codec.as_str(), "h264" | "hevc" | "av1"))
        {
            return Err("请选择支持的视频编码协议".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSessionInfo {
    pub video_format: i32,
    pub video_format_reason: String,
    pub mouse_mode: String,
    pub local_system: &'static str,
    pub remote_system: &'static str,
    pub capabilities: u32,
    pub fec_enabled: bool,
    pub fec_reason: String,
    pub screens: Vec<serde_json::Value>,
    pub resolution_reason: String,
    pub resolution_mode: String,
    pub target_width: u32,
    pub target_height: u32,
    pub transport: vnt_proto::Transport,
    pub bitrate_kbps: u32,
    pub ws_port: u16,
    pub token: String,
    pub codec: String,
    pub hardware: bool,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub session_id: u32,
    pub clipboard_connection_id: String,
    pub clipboard_enabled: bool,
    pub audio_enabled: bool,
    pub audio_reason: String,
    /// 被控端「仅共享屏幕」：本会话只能观看（服务端已忽略输入与剪贴板）。
    pub view_only: bool,
    pub host_edition: &'static str,
}

struct SessionEnd {
    closed: AtomicBool,
    local_close: AtomicBool,
    control_available: Arc<AtomicBool>,
    cancel: CancellationToken,
    sink: Arc<dyn EventSink>,
    session_id: u32,
    bridge_shutdown: tokio::sync::watch::Sender<bool>,
}

impl SessionEnd {
    fn finish(&self, reason: &str) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.control_available.store(false, Ordering::Release);
            tracing::info!(
                session_id = self.session_id,
                local_close = self.local_close.load(Ordering::Acquire),
                reason,
                "远程控制会话结束"
            );
            self.cancel.cancel();
            let _ = self.bridge_shutdown.send(true);
            self.sink.emit_json(
                "client://closed",
                serde_json::json!({
                    "reason": reason, "sessionId": self.session_id,
                })
                .to_string(),
            );
        }
    }
}

pub struct ClientHandle {
    keymap: input_lane::Mapping,
    remote_system: &'static str,
    display_caps: u32,
    pub visibility: Arc<std::sync::Mutex<crate::visibility::Visibility>>,
    pub screens: screens::State,
    pub screen_input_enabled: Arc<AtomicBool>,
    end: Arc<SessionEnd>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    pub bridge: BridgeHandle,
    disconnect_writer:
        Option<vnt_net::tcp::TcpWriter<tokio::io::WriteHalf<tokio::io::DuplexStream>>>,
    pub control_tx: mpsc::Sender<ControlMessage>,
    input_reset: Arc<tokio::sync::Notify>,
    sas_allowed: bool,
    paste_allowed: bool,
    paste_pending: Arc<
        std::sync::Mutex<
            std::collections::HashMap<u32, tokio::sync::oneshot::Sender<pb::ClipboardPasteResult>>,
        >,
    >,
    /// 剪贴板会话守卫：drop 即注销（取消进行中的收发传输）。
    clipboard: Option<Box<dyn crate::clipboard::ClipboardRegistration>>,
}

impl ClientHandle {
    pub fn set_keymap(&self, cfg: vnt_keymap::Config) -> Result<(), String> {
        let mapper = cfg.compile(
            vnt_proto::system::name(vnt_proto::system::local()),
            self.remote_system,
        )?;
        let mut mapping = self.keymap.lock().unwrap();
        self.reset_screen_input()?;
        *mapping = mapper;
        Ok(())
    }
    pub fn set_virtual_display(&self, spec: pb::VirtualDisplay) -> Result<(), String> {
        let spec = spec.normalized()?;
        let required = if spec.mode == "exclusive" {
            vnt_proto::CAP_EXCLUSIVE
        } else {
            vnt_proto::CAP_VIRTUAL
        };
        if self.display_caps & required == 0 || !self.control_available() {
            return Err("被控端未授权此虚拟屏模式".into());
        }
        self.reset_screen_input()?;
        let state = self.screens.lock().unwrap();
        let previous = self.screen_input_enabled.swap(false, Ordering::AcqRel);
        self.control_tx
            .try_send(ControlMessage::ScreenCommand(pb::ScreenCommand {
                action: pb::screen_command::Action::Virtual as i32,
                stream_id: state.active_stream_id,
                revision: state.revision,
                virtual_display: Some(spec),
            }))
            .map_err(|e| {
                self.screen_input_enabled.store(previous, Ordering::Release);
                e.to_string()
            })
    }
    pub fn is_closed(&self) -> bool {
        self.end.closed.load(Ordering::Acquire)
    }

    pub fn session_id(&self) -> u32 {
        self.end.session_id
    }

    pub fn clipboard_enabled(&self) -> bool {
        !self.is_closed()
            && self.display_caps
                & (vnt_proto::CAP_TEXT | vnt_proto::CAP_IMAGE | vnt_proto::CAP_FILES)
                != 0
            && self.clipboard.as_ref().is_some_and(|c| c.is_enabled())
    }

    /// One-shot, bounded request. Completion is emitted as client://paste; it is never retried.
    pub fn paste_text(&self, text: String) -> Result<u32, String> {
        self.send_paste(
            pb::ClipboardPaste {
                text,
                ..Default::default()
            },
            None,
        )
    }

    pub fn paste_files(
        &self,
        clipboard_key: u64,
        files: pb::ClipboardOffer,
        target: ScreenInputTarget,
    ) -> Result<u32, String> {
        if self
            .clipboard
            .as_ref()
            .is_none_or(|registration| registration.key() != clipboard_key)
        {
            return Err("剪贴板连接已变化，请重新拖入文件".into());
        }
        let required = vnt_proto::CAP_FILES | vnt_proto::CAP_FILE_PASTE;
        if self.display_caps & required != required {
            return Err("对端不支持自动粘贴文件".into());
        }
        self.send_paste(
            pb::ClipboardPaste {
                files: Some(files),
                ..Default::default()
            },
            Some((target.stream_id, target.generation, target.revision)),
        )
    }

    fn send_paste(
        &self,
        mut request: pb::ClipboardPaste,
        route: Option<(u32, u32, u64)>,
    ) -> Result<u32, String> {
        if self.is_closed()
            || !self.paste_allowed
            || !self.clipboard_enabled()
            || !self.control_available()
            || !self.screen_input_enabled.load(Ordering::Acquire)
        {
            return Err("当前会话不能粘贴".into());
        }
        if !vnt_proto::validation::valid_clipboard_text(&request.text) {
            return Err("文本超过协议上限".into());
        }
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let request_id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "粘贴请求编号耗尽")?;
        request.request_id = request_id;
        let message = screens::input(
            &self.screens,
            ControlMessage::ClipboardPaste(request),
            route,
        )
        .ok_or("当前屏幕不可用")?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut pending = self.paste_pending.lock().unwrap();
            if pending.len() >= 8 {
                return Err("粘贴请求过多，请稍后再试".into());
            }
            pending.insert(request_id, tx);
        }
        if self.control_tx.try_send(message).is_err() {
            self.paste_pending.lock().unwrap().remove(&request_id);
            return Err("粘贴通道拥塞".into());
        }
        let pending = self.paste_pending.clone();
        let end = self.end.clone();
        tokio::spawn(async move {
            let result = tokio::select! {biased; _=end.cancel.cancelled()=>None,
            result=tokio::time::timeout(Duration::from_secs(5),rx)=>Some(match result {
                Ok(Ok(result))=>result,
                _=>pb::ClipboardPasteResult{request_id,success:false,reason:"远端粘贴未确认，请检查远端；请求不会自动重试".into()},
            })};
            pending.lock().unwrap().remove(&request_id);
            if let Some(result) = result {
                end.sink.emit_json("client://paste",serde_json::json!({"requestId":request_id,"success":result.success,"reason":result.reason,"sessionId":end.session_id}).to_string());
            }
        });
        Ok(request_id)
    }
    pub fn send_sas(&self) -> Result<(), String> {
        if !self.sas_allowed {
            return Err("当前被控不支持 Ctrl+Alt+Del（需要安装版且允许控制）".into());
        }
        self.control_tx
            .try_send(ControlMessage::SendSas)
            .map_err(|e| e.to_string())
    }

    pub fn reset_screen_input(&self) -> Result<(), String> {
        if let Some(message) = screens::input(
            &self.screens,
            ControlMessage::ResetInput(pb::ResetInput::default()),
            None,
        ) {
            self.control_tx
                .try_send(message)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub fn control_flag(&self) -> Arc<AtomicBool> {
        self.end.control_available.clone()
    }

    pub fn control_available(&self) -> bool {
        self.end.control_available.load(Ordering::Acquire)
    }

    pub fn end(&self, reason: &str) {
        self.end.finish(reason);
    }

    pub fn failure_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let reset = self.input_reset.clone();
        Arc::new(move || reset.notify_one())
    }

    pub fn request_input_reset(&self) {
        self.input_reset.notify_one();
    }

    pub fn disconnect(self) {
        // Drop performs a bounded graceful close before cancelling the reader.
    }

    /// Complete the bounded terminal exchange before the owner shuts down its runtime.
    pub async fn disconnect_and_wait(mut self) {
        self.begin_disconnect();
        if !self.end.closed.load(Ordering::Acquire) && !self.end.cancel.is_cancelled() {
            if let Some(mut writer) = self.disconnect_writer.take() {
                self.end.send_disconnect(&mut writer).await;
            }
        }
    }

    fn begin_disconnect(&self) {
        self.end.local_close.store(true, Ordering::Release);
        self.end.control_available.store(false, Ordering::Release);
        self.bridge.shutdown();
    }
}

impl SessionEnd {
    async fn send_disconnect(
        &self,
        writer: &mut vnt_net::tcp::TcpWriter<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    ) {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            writer
                .send_owned(ControlMessage::SessionEnd(pb::SessionEnd {
                    reason: "客户端主动断开".into(),
                }))
                .await?;
            self.cancel.cancelled().await;
            Ok::<_, std::io::Error>(())
        })
        .await;
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.begin_disconnect();
        let tasks = std::mem::take(&mut self.tasks);
        let clipboard = self.clipboard.take();
        let end = self.end.clone();
        if !end.closed.load(Ordering::Acquire) && !end.cancel.is_cancelled() {
            if let Some(mut writer) = self.disconnect_writer.take() {
                let cleanup = async move {
                    // Keep the receiver and clipboard registration alive until the
                    // terminal packet is sent. Dropping either first cancels the
                    // managed session before SessionEnd can reach the host.
                    end.send_disconnect(&mut writer).await;
                    drop(clipboard);
                    end.finish("连接已结束");
                    for task in tasks {
                        task.abort();
                    }
                };
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(cleanup);
                } else {
                    std::thread::spawn(move || {
                        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            rt.block_on(cleanup);
                        }
                    });
                }
                return;
            }
        }
        drop(clipboard);
        end.finish("连接已结束");
        for task in tasks {
            task.abort();
        }
    }
}

/// 前端输入事件（serde 反序列化目标）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum InputArg {
    Reset,
    Heartbeat,
    MouseRelative {
        total_x: i64,
        total_y: i64,
    },
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseButton {
        button: u8,
        down: bool,
    },
    Wheel {
        dx: f32,
        dy: f32,
    },
    Key {
        scancode: u16,
        extended: bool,
        down: bool,
    },
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenInputTarget {
    pub stream_id: u32,
    pub generation: u32,
    pub revision: u64,
}

pub async fn send_screen_input_events(
    tx: &mpsc::Sender<ControlMessage>,
    events: Vec<InputArg>,
    state: &screens::State,
    target: Option<ScreenInputTarget>,
) -> Result<(), String> {
    if events.len() > 64 {
        return Err("输入批次超过 64 个事件".into());
    }
    for event in events {
        let message = event.into_message()?;
        if let Some(message) = screens::input(
            state,
            message,
            target.map(|t| (t.stream_id, t.generation, t.revision)),
        ) {
            tokio::time::timeout(Duration::from_secs(2), tx.send(message))
                .await
                .map_err(|_| "输入通道超时".to_string())?
                .map_err(|_| "输入通道关闭".to_string())?;
        }
    }
    Ok(())
}

impl InputArg {
    pub fn into_message(self) -> Result<ControlMessage, String> {
        let ev = match self {
            InputArg::Reset => return Ok(ControlMessage::ResetInput(Default::default())),
            InputArg::Heartbeat => pb::input_event::Ev::Heartbeat(pb::InputHeartbeat {}),
            InputArg::MouseRelative { total_x, total_y } => {
                pb::input_event::Ev::MouseRelative(pb::MouseRelative { total_x, total_y })
            }
            InputArg::MouseMove { x, y } => pb::input_event::Ev::MouseMove(pb::MouseMove { x, y }),
            InputArg::MouseButton { button, down } => {
                let b = match button {
                    1 => pb::MouseButton::MouseLeft,
                    2 => pb::MouseButton::MouseRight,
                    3 => pb::MouseButton::MouseMiddle,
                    4 => pb::MouseButton::MouseX1,
                    5 => pb::MouseButton::MouseX2,
                    _ => pb::MouseButton::MouseNone,
                };
                pb::input_event::Ev::MouseButton(pb::MouseButtonEvent {
                    button: b.into(),
                    down,
                })
            }
            InputArg::Wheel { dx, dy } => pb::input_event::Ev::Wheel(pb::WheelEvent { dx, dy }),
            InputArg::Key {
                scancode,
                extended,
                down,
            } => pb::input_event::Ev::Key(pb::KeyEvent {
                scancode: scancode as u32,
                extended,
                down,
            }),
        };
        let event = pb::InputEvent {
            order: None,
            ev: Some(ev),
        };
        if !vnt_proto::validation::valid_input(&event) {
            return Err("无效的输入事件".into());
        }
        Ok(ControlMessage::InputEvent(event))
    }
}

fn path_probe_interval() -> tokio::time::Interval {
    let mut probes = tokio::time::interval(Duration::from_millis(50));
    // Replaying missed ticks after suspension queues two stale probes per tick.
    probes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    probes
}

/// 连接并建立会话，返回句柄与前端需要的会话信息。
///
/// `clipboard` 是进程内剪贴板同步服务：本会话注册后，本机剪贴板变化
/// 会送给对端，对端剪贴板也会写进本机。句柄 drop 即注销。
pub async fn connect_with(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<dyn clipboard::ClipboardService>,
    outputs: Outputs,
    prepared: Option<vnt_net::overlay::Prepared>,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    connect_with_cancel(
        sink,
        params,
        clipboard,
        outputs,
        prepared,
        CancellationToken::new(),
    )
    .await
}

pub async fn connect_with_cancel(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<dyn clipboard::ClipboardService>,
    outputs: Outputs,
    prepared: Option<vnt_net::overlay::Prepared>,
    cancelled: CancellationToken,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    params.validate()?;
    let display_transport = if prepared.is_some() {
        vnt_proto::Transport::Vnt
    } else {
        vnt_proto::Transport::Quic
    };
    let prepare = async {
        match prepared {
            Some(connection) => Ok(connection),
            None if params.server_node_id.is_some() => Err("VNT 设备尚未建立应用连接".into()),
            None => {
                let addresses = address::resolve(&params.host, params.port).await?;
                vnt_net::QuicMedia::direct(addresses, &params.password).await
            }
        }
    };
    let connection = tokio::select! {
        biased;
        _ = cancelled.cancelled() => return Err("连接已取消".into()),
        result = prepare => result?,
    };
    let mut writer = connection.channel.fork_writer();
    let connecting = connect_transport(
        sink,
        params,
        clipboard,
        outputs,
        connection,
        display_transport,
    );
    tokio::pin!(connecting);
    tokio::select! {
        _ = cancelled.cancelled() => {
            // The host can own a display lease before Welcome. Keep this future
            // and its channel alive while a separate producer terminates it.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                if let Some(writer) = writer.as_mut() {
                    let _ = writer.send_owned(ControlMessage::SessionEnd(pb::SessionEnd {
                        reason: "客户端取消连接".into(),
                    })).await;
                }
                if let Ok((handle, _)) = (&mut connecting).await {
                    handle.disconnect_and_wait().await;
                }
            }).await;
            Err("连接已取消".into())
        },
        result = &mut connecting => result,
    }
}

async fn connect_transport(
    sink: Arc<dyn EventSink>,
    params: ConnectParams,
    clipboard: Arc<dyn clipboard::ClipboardService>,
    outputs: Outputs,
    connection: vnt_net::QuicMedia,
    display_transport: vnt_proto::Transport,
) -> Result<(ClientHandle, ClientSessionInfo), String> {
    let transport = vnt_proto::Transport::Quic;
    let vnt_net::QuicMedia {
        peer: addr,
        mut channel,
        media: media_socket,
    } = connection;
    let traffic = channel.traffic();
    let codecs: Vec<i32> = params
        .codecs
        .iter()
        .map(|c| {
            match c.as_str() {
                "hevc" | "h265" => pb::Codec::Hevc,
                "av1" => pb::Codec::Av1,
                _ => pb::Codec::H264,
            }
            .into()
        })
        .collect();
    let mut video_capabilities =
        vnt_proto::VIDEO_CAP_REGIONS | vnt_proto::VIDEO_CAP_TIERS | vnt_proto::VIDEO_CAP_DUAL_ATLAS;
    if params.hevc444 || params.hevc_hdr444 {
        video_capabilities |= vnt_proto::VIDEO_CAP_444;
    }
    if params.hdr && (params.hevc_hdr || params.hevc_hdr444) {
        video_capabilities |= vnt_proto::VIDEO_CAP_HDR;
    }
    let system = vnt_proto::system::local() as i32;
    channel
        .send(&ControlMessage::Hello(pb::Hello {
            virtual_display: params.virtual_display.clone(),
            view_only: params.view_only,
            encoder_mode: params.encoder_mode as i32,
            mouse_mode: i32::from(params.mouse_mode == "relative"),
            system,
            color_depth: params.color_depth,
            desktop_effects: Some(pb::DesktopEffects {
                show_wallpaper: params.show_wallpaper,
                drag_full_windows: params.drag_full_windows,
            }),
            capabilities: clipboard.capabilities()
                | vnt_proto::CAP_VIRTUAL
                | vnt_proto::CAP_EXCLUSIVE,
            fec_version: vnt_net::fec::VERSION,
            resolution_mode: match params.resolution_mode.as_str() {
                "scale" => 1,
                "change" => 2,
                _ => 0,
            },
            target_width: params.target_width,
            target_height: params.target_height,
            audio_enabled: params.audio_enabled,
            transport: transport.to_proto() as i32,
            video_capabilities: vnt_proto::system::video_capabilities(system, video_capabilities),
            proto_ver: vnt_proto::PROTO_VER,
            fps: params.fps,
            bitrate_kbps: params.bitrate_kbps,
            codecs,
            chroma_sampling: if params.chroma_sampling == "444" {
                2
            } else {
                1
            },
            hdr: params.hdr,
            hevc_hdr: params.hevc_hdr,
            hevc_hdr444: params.hevc_hdr444,
            hevc444: params.hevc444,
            hardware_codecs: params
                .hardware_codecs
                .iter()
                .filter(|c| params.codecs.contains(c))
                .filter_map(|c| match c.as_str() {
                    "h264" => Some(pb::Codec::H264 as i32),
                    "hevc" => Some(pb::Codec::Hevc as i32),
                    "av1" => Some(pb::Codec::Av1 as i32),
                    _ => None,
                })
                .collect(),
            client: Some(pb::ClientInfo {
                name: outputs.client_name.clone(),
            }),
        }))
        .await
        .map_err(|e| format!("发送握手失败: {e}"))?;

    vnt_net::auth::respond(&mut channel, &params.password)
        .await
        .map_err(|e| format!("密码认证失败: {e}"))?;

    let welcome = tokio::time::timeout(Duration::from_secs(30), channel.recv())
        .await
        .map_err(|_| "等待 Welcome 超时".to_string())?;
    let mut welcome = match welcome {
        Ok(Some(ControlMessage::Welcome(w))) => w,
        Ok(Some(ControlMessage::Denied(d))) => return Err(format!("被拒绝: {}", d.reason)),
        Ok(_) => return Err("连接被关闭".into()),
        Err(e) => return Err(format!("握手失败: {e}")),
    };
    // Protocol 5 hosts predating the optional request ignore it. Enforce it locally too.
    welcome.view_only |= params.view_only;
    if welcome.proto_ver != vnt_proto::PROTO_VER {
        return Err("协议版本不匹配".into());
    }
    if !vnt_proto::color_depth::confirmed(params.color_depth, welcome.color_depth) {
        return Err("被控返回的颜色深度与请求不一致".into());
    }
    let codec = vnt_proto::Codec::from_proto(welcome.codec()).ok_or("未知编码")?;
    validate_welcome(&welcome, &params.codecs, transport)?;
    validate_encoder_mode(params.encoder_mode, &welcome)?;
    if !params.accepts_format(welcome.video_format)
        || welcome
            .screens
            .iter()
            .any(|s| !params.accepts_format(s.video_format))
    {
        return Err("被控选择了未协商的视频格式".into());
    }
    if welcome.audio_enabled && !params.audio_enabled {
        return Err("服务端启用了未请求的音频".into());
    }
    if !matches!(welcome.resolution_mode, 0..=2) {
        return Err("被控返回了无效的分辨率模式".into());
    }
    let audio_enabled = welcome.audio_enabled;
    let audio_reason = if !params.audio_enabled {
        "主控未启用音频"
    } else if !audio_enabled {
        "被控未共享系统声音"
    } else {
        "正在初始化音频"
    }
    .to_string();
    let (audio_tx, mut audio_rx) = mpsc::channel::<pb::AudioFrame>(6);
    let (audio_state_tx, mut audio_state_rx) = tokio::sync::watch::channel(pb::AudioState {
        reason: audio_reason.clone(),
        ..Default::default()
    });
    let screen_state: screens::State = Arc::new(std::sync::Mutex::new(pb::ScreensState {
        display_error: String::new(),
        revision: 0,
        active_stream_id: welcome
            .screens
            .iter()
            .find(|s| s.available)
            .map_or(0, |s| s.stream_id),
        screens: welcome.screens.clone(),
    }));
    let screen_input_enabled = Arc::new(AtomicBool::new(true));
    let paste_pending = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
        u32,
        tokio::sync::oneshot::Sender<pb::ClipboardPasteResult>,
    >::new()));
    let bind_token = welcome.bind_token;
    tracing::info!(
        "接入成功: transport={transport:?} codec={codec:?} hw={} {}x{}@{} encoder={} view_only={}",
        welcome.hardware,
        welcome.width,
        welcome.height,
        welcome.fps,
        welcome.encoder_name,
        welcome.view_only
    );

    validate_fec(welcome.fec_version)?;
    let mut receiver = vnt_net::udp::UdpVideoReceiver::from_socket(media_socket, addr)
        .map_err(|e| format!("初始化媒体通道失败: {e}"))?;
    receiver.set_session(welcome.session_id);
    receiver.set_fec(welcome.fec_version == vnt_net::fec::VERSION);
    receiver.retain_screens(
        &welcome
            .screens
            .iter()
            .map(|s| s.stream_id)
            .collect::<Vec<_>>(),
    );
    receiver.set_traffic(traffic.clone());
    if audio_enabled {
        receiver.set_audio_sender(audio_tx.clone());
    }
    let input_socket = receiver.input_socket();

    // ---- 回环桥 ----
    // 流信息缓存：初始值 + StreamReset 更新；桥在每个新 WS 连接时重发，
    // 避免前端连接前到达的分辨率更新被广播通道丢弃
    let info = ClientSessionInfo {
        video_format: welcome.video_format,
        video_format_reason: welcome.video_format_reason.clone(),
        mouse_mode: params.mouse_mode.clone(),
        local_system: vnt_proto::system::name(vnt_proto::system::local()),
        remote_system: vnt_proto::system::name(vnt_proto::system::from_wire(welcome.system)?),
        capabilities: welcome.capabilities
            & (clipboard.capabilities() | vnt_proto::CAP_VIRTUAL | vnt_proto::CAP_EXCLUSIVE),
        fec_enabled: welcome.fec_version == vnt_net::fec::VERSION,
        fec_reason: "QUIC DATAGRAM 自适应恢复".into(),
        screens: welcome.screens.iter().map(screens::info).collect(),
        resolution_mode: match welcome.resolution_mode {
            1 => "scale",
            2 => "change",
            _ => "none",
        }
        .into(),
        resolution_reason: welcome.resolution_reason.clone(),
        target_width: params.target_width,
        target_height: params.target_height,
        transport: display_transport,
        bitrate_kbps: params.bitrate_kbps,
        ws_port: 0, // 桥启动后回填
        token: String::new(),
        codec: codec.as_str().to_string(),
        hardware: welcome.hardware,
        encoder_name: welcome.encoder_name.clone(),
        width: welcome.width,
        height: welcome.height,
        fps: welcome.fps,
        session_id: welcome.session_id,
        clipboard_connection_id: String::new(),
        clipboard_enabled: params.clipboard_enabled
            && clipboard.is_enabled()
            && !welcome.view_only
            && welcome.capabilities
                & (vnt_proto::CAP_TEXT | vnt_proto::CAP_IMAGE | vnt_proto::CAP_FILES)
                != 0,
        audio_enabled,
        audio_reason: audio_reason.clone(),
        view_only: welcome.view_only,
        host_edition: if welcome.host_edition == pb::HostEdition::Installed as i32 {
            "installed"
        } else {
            "portable"
        },
    };
    let stream_info_json = screens::json(&screen_state.lock().unwrap()).to_string();
    let stream_cache: crate::bridge::StreamInfoCache =
        std::sync::Arc::new(std::sync::Mutex::new(Some(stream_info_json)));
    let bridge = if let Some(media) = outputs.media.clone() {
        bridge::native(stream_cache.clone(), media)
    } else {
        bridge::start_with_capacity(stream_cache.clone(), 2 * welcome.screens.len().max(1) + 8)
            .await
            .map_err(|e| format!("启动视频桥失败: {e}"))?
    };
    tracing::info!(session_id = welcome.session_id, port = bridge.port, peer = %addr,
        "远程会话已绑定本地视频桥");
    let info = ClientSessionInfo {
        ws_port: bridge.port,
        token: bridge.token.clone(),
        ..info
    };

    let control_available = Arc::new(AtomicBool::new(true));
    let visibility = Arc::new(std::sync::Mutex::new(
        crate::visibility::Visibility::default(),
    ));
    let media_generation = Arc::new(AtomicU32::new(0));
    let (reader, writer) = channel.into_split();
    let disconnect_writer = writer.fork();
    let keymap = Arc::new(std::sync::Mutex::new(
        params
            .keymap
            .compile(info.local_system, info.remote_system)?,
    ));
    let (control_tx, control_rx) = mpsc::channel::<ControlMessage>(128);
    // 剪贴板批量通道：按需读取的数据回复。容量小 → 天然背压；控制消息
    // （输入/心跳/反馈）在 writer 的 select 中优先级更高，不被分片挤后。
    let (clip_tx, clip_rx) = mpsc::channel::<ControlMessage>(crate::clipboard::OUT_QUEUE);
    let (clip_in_tx, clip_in_rx) =
        mpsc::channel::<crate::clipboard::InboundClipboard>(crate::clipboard::INBOUND_QUEUE);
    let end = Arc::new(SessionEnd {
        closed: AtomicBool::new(false),
        local_close: AtomicBool::new(false),
        control_available: control_available.clone(),
        cancel: CancellationToken::new(),
        sink: sink.clone(),
        session_id: welcome.session_id,
        bridge_shutdown: bridge.shutdown_sender(),
    });
    let clipboard_registration = clipboard.clone().register(crate::clipboard::SessionSpec {
        capabilities: welcome.capabilities & clipboard.capabilities(),
        session_id: welcome.session_id,
        file_tx: clip_tx,
        control_tx: control_tx.clone(),
        in_rx: clip_in_rx,
        session_cancel: end.cancel.child_token(),
        sink: sink.clone(),
        // 发布会话前应用主控偏好及观看模式限制，避免等待界面加载的同步窗口。
        enabled: info.clipboard_enabled,
    });
    let clipboard_key = clipboard_registration.key();
    let info = ClientSessionInfo {
        clipboard_connection_id: clipboard_key.to_string(),
        ..info
    };
    let mut tasks = Vec::new();
    {
        let end = end.clone();
        // This task owns the native playback guard; cancellation and task abort
        // both stop its thread, even while the closed window still shows an overlay.
        let audio_device_id = params.audio_device_id.clone();
        let audio_factory = outputs.audio.clone();
        tasks.push(tokio::spawn(async move {
            let playback = if audio_enabled { Some(audio_factory.start(audio_device_id)) } else { None };
            let sender = playback.as_ref().and_then(|p| p.as_ref().ok()).map(|p| p.sender());
            if let Some(sender) = &sender { sender.set_state(audio_state_rx.borrow_and_update().clone()); }
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    biased;
                    _ = end.cancel.cancelled() => break,
                    state = audio_state_rx.changed() => {
                        if state.is_err() { break; }
                        let state = audio_state_rx.borrow_and_update().clone();
                        if let Some(sender) = &sender { sender.set_state(state); }
                    }
                    frame = audio_rx.recv() => {
                        let Some(frame) = frame else { break; };
                        if let Some(sender) = &sender { sender.send(frame); }
                    }
                    _ = interval.tick() => {
                        let status = sender.as_ref().map(|sender| sender.status());
                        let reason = match &playback {
                            Some(Err(error)) => format!("音频播放启动失败：{error}"),
                            _ => status.as_ref().map_or_else(|| audio_reason.clone(), |s| s.reason.clone()),
                        };
                        end.sink.emit_json("client://audio", serde_json::json!({
                            "sessionId": end.session_id, "enabled": audio_enabled,
                            "available": status.as_ref().is_some_and(|s| s.available),
                            "reason": reason, "bufferMs": status.as_ref().map_or(0, |s| s.buffer_ms),
                        }).to_string());
                    }
                }
            }
            drop(playback);
        }));
    }
    {
        let end = end.clone();
        let media = input_socket.0.clone();
        tasks.push(tokio::spawn(async move {
            let mut last = traffic.snapshot();
            let mut sampled_at = tokio::time::Instant::now();
            let mut interval = tokio::time::interval_at(
                sampled_at + Duration::from_secs(1),
                Duration::from_secs(1),
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = end.cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let now = tokio::time::Instant::now();
                        let seconds = now.duration_since(sampled_at).as_secs_f64();
                        let current = traffic.snapshot();
                        end.sink.emit_json(
                            "client://traffic",
                            serde_json::json!({
                                "sessionId": end.session_id,
                                "connectionId": clipboard_key.to_string(),
                                "route": media.application_path(),
                                "uploadBytesPerSecond": (current.0 - last.0) as f64 / seconds,
                                "downloadBytesPerSecond": (current.1 - last.1) as f64 / seconds,
                            }).to_string(),
                        );
                        last = current;
                        sampled_at = now;
                    }
                }
            }
        }));
    }
    // Echo matching uses a monotonic clock, independent of wall-clock changes.
    let pending_ping = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::<(
        u64,
        tokio::time::Instant,
    )>::new()));
    let recent_rtt = Arc::new(std::sync::Mutex::new(None::<(tokio::time::Instant, u32)>));
    let clock = Arc::new(std::sync::Mutex::new(
        vnt_proto::timing::ClockEstimator::default(),
    ));

    let mut clip_rx = clip_rx;
    let separate_files = writer.fork();
    let files_managed = separate_files.is_some();
    if let Some(mut files) = separate_files {
        let end = end.clone();
        let (_, empty) = mpsc::channel(1);
        let mut incoming = std::mem::replace(&mut clip_rx, empty);
        tasks.push(tokio::spawn(async move {
            loop {
                let message = tokio::select! { _=end.cancel.cancelled()=>break, m=incoming.recv()=>match m { Some(m)=>m, None=>break } };
                tokio::select! { _=end.cancel.cancelled()=>break, result=files.send_owned(message)=>if result.is_err() {break;} }
            }
        }));
    }
    // Route before either transport can block. Every worker is session-owned.
    let (reliable_tx, reliable_rx) = mpsc::channel(128);
    let moves = {
        let (socket, address) = input_socket;
        let (tx, mut rx) = tokio::sync::watch::channel(Vec::new());
        let end = end.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {biased; _=end.cancel.cancelled()=>break,
                changed=rx.changed()=>if changed.is_err(){break;}}
                let bytes = rx.borrow_and_update().clone();
                if bytes.is_empty() {
                    continue;
                }
                tokio::select! {biased; _=end.cancel.cancelled()=>break,
                _=tokio::time::timeout(Duration::from_millis(5),socket.send_to(&bytes,address))=>{}}
            }
        }));
        Some(tx)
    };
    {
        let end = end.clone();
        let input_token = bind_token.clone();
        let mapping = keymap.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(reason) = input_lane::route(
                mapping,
                control_rx,
                reliable_tx,
                moves,
                end.session_id,
                input_token,
                end.cancel.clone(),
            )
            .await
            {
                end.finish(reason);
            }
        }));
    }
    {
        let end = end.clone();
        tasks.push(tokio::spawn(async move {
            let mut writer = writer;
            let mut control_rx = reliable_rx;
            let mut clip_rx = clip_rx;
            let mut input_sent = false;
            loop {
                tokio::select! {
                    biased;
                    _ = end.cancel.cancelled() => break,
                    msg = control_rx.recv() => {
                        let Some(msg) = msg else { break };
                        let is_input = vnt_proto::input::event(&msg).is_some();
                        let result = tokio::select! {
                            biased;
                            _ = end.cancel.cancelled() => break,
                            result = tokio::time::timeout(Duration::from_secs(2), writer.send_owned(msg)) => result,
                        };
                        match result {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(session_id=end.session_id, code="CONTROL_WRITE_ERROR", %error, "控制通道写入失败");
                                end.finish(&format!("控制通道发送失败: {error}"));
                                break;
                            }
                            Err(_) => {
                                tracing::warn!(session_id=end.session_id, code="CONTROL_WRITE_TIMEOUT", "写入控制通道超过 2 秒");
                                end.finish("控制通道发送超时");
                                break;
                            }
                        }
                        if !input_sent && is_input {
                            input_sent = true;
                            tracing::info!("已通过远程控制通道发送首个键鼠输入事件");
                        }
                    }
                    clip = clip_rx.recv(), if !files_managed => {
                        let Some(msg) = clip else { break };
                        let result = tokio::select! {
                            biased;
                            _ = end.cancel.cancelled() => break,
                            result = tokio::time::timeout(Duration::from_secs(2), writer.send(&msg)) => result,
                        };
                        if !matches!(result, Ok(Ok(()))) {
                            end.finish("剪贴板通道发送失败或超时");
                            break;
                        }
                    }
                }
            }
        }));
    }
    let input_reset = Arc::new(tokio::sync::Notify::new());
    {
        let end = end.clone();
        let reset = input_reset.clone();
        let screens = screen_state.clone();
        let view_only = welcome.view_only;
        let heartbeat_tx = control_tx.clone();
        let pending_ping = pending_ping.clone();
        let clock = clock.clone();
        let session = welcome.session_id;
        tasks.push(tokio::spawn(async move {
            // Keep a 50 ms path sample for pacing/FEC feedback. QUIC's own RTT
            // remains authoritative; this probe captures application delay too.
            let mut interval = path_probe_interval();
            loop {
                tokio::select! {
                    biased;
                    _ = end.cancel.cancelled() => break,
                    _ = reset.notified(), if !view_only => {
                        // A hook cannot wait for capacity. Queue one ordered reset after
                        // earlier key downs, without blocking the window or closing video.
                        if !end.control_available.load(Ordering::Acquire) { continue; }
                        if let Some(message) = screens::input(&screens, ControlMessage::ResetInput(Default::default()), None) {
                            tracing::warn!(session_id=session, "本地输入队列异常，复位远端按键和鼠标");
                            tokio::select! {
                                _ = end.cancel.cancelled() => break,
                                result = heartbeat_tx.send(message) => if result.is_err() { break; }
                            }
                        }
                    }
                    _ = interval.tick() => {
                        if heartbeat_tx.capacity() < 2 { continue; }
                        let probe = clock.lock().unwrap().request(session, vnt_proto::transport::now_us());
                        let _ = heartbeat_tx.try_send(ControlMessage::ClockSync(probe));
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64).unwrap_or(0);
                        {
                            let mut pending = pending_ping.lock().unwrap();
                            if pending.len() == 8 { pending.pop_front(); }
                            pending.push_back((ts, tokio::time::Instant::now()));
                        }
                        let _ = heartbeat_tx.try_send(ControlMessage::Ping(pb::Ping { timestamp_ms: ts }));
                    }
                }
            }
        }));
    }
    {
        let end = end.clone();
        let control_tx = control_tx.clone();
        let bridge_tx = bridge.sender.clone();
        let sid = welcome.session_id;
        let clock = clock.clone();
        let screen_state = screen_state.clone();
        let recent_rtt = recent_rtt.clone();
        let media_generation = media_generation.clone();
        tasks.push(tokio::spawn(async move {
            receiver.set_recovery_sender(control_tx.clone());
            let mut fec_telemetry=feedback::FecTelemetry::default();
            let mut feedback = feedback::ReceiveWindow::new(tokio::time::Instant::now(), receiver.stats.lost_frames);
            let mut windows=std::collections::HashMap::<u32,feedback::ReceiveWindow>::new();
            let mut screen_last=std::collections::HashMap::<u32,tokio::time::Instant>::new();
            let mut screen_generations=std::collections::HashMap::<u32,u32>::new();
            let mut cursor_modes=std::collections::HashMap::new();
            let mut screen_requests=std::collections::HashMap::<u32,tokio::time::Instant>::new();
            let mut observed_generation = 0;
            let mut last_udp_diagnostic = tokio::time::Instant::now();
            let mut previous_reassembly = vnt_proto::udp::ReassemblyStats::default();
            let mut diagnostic_writer: Option<tokio::task::JoinHandle<()>> = None;

            loop {
                let now = tokio::time::Instant::now();
                if now.duration_since(last_udp_diagnostic) >= Duration::from_secs(5) {
                    // A synchronous log sink can stall for hundreds of ms. Keep just
                    // one owned snapshot in flight, never the socket or its locks.
                    let stats = receiver.stats;
                    if diagnostic_writer.as_ref().is_none_or(|task| task.is_finished()) {
                        let streams = receiver.recovery_diagnostics();
                        diagnostic_writer = Some(tokio::task::spawn_blocking(move || {
                            tracing::info!(session_id = sid,
                                lost_frames = stats.lost_frames.wrapping_sub(previous_reassembly.lost_frames),
                                timed_out_frames = stats.timed_out_frames.wrapping_sub(previous_reassembly.timed_out_frames),
                                late_fragments = stats.late_frags.wrapping_sub(previous_reassembly.late_frags),
                                "QUIC 全局重组诊断（5 秒窗口）");
                            for (route, recovery) in streams {
                                tracing::info!(session_id = sid, stream_id = route.stream, generation = route.generation,
                                    nack_requests = recovery.nack_requests, recovered_frames = recovery.recovered_frames,
                                    observed_missing_fragments = recovery.observed_missing_fragments,
                                    observed_missing_whole_frames = recovery.observed_missing_whole_frames,
                                    timed_out_frames = recovery.timed_out_frames, lost_frames = recovery.lost_frames,
                                    skipped_frames = recovery.skipped_frames, idr_requests = recovery.idr_requests,
                                    idr_early_retries = recovery.idr_early_retries,
                                    idr_missing_reference = recovery.idr_missing_reference,
                                    idr_unknown_dependencies = recovery.idr_unknown_dependencies,
                                    "QUIC 恢复诊断（累计）");
                            }
                        }));
                    }
                    previous_reassembly = stats;
                    last_udp_diagnostic = now;
                }
                let rtt = recent_rtt.lock().unwrap().filter(|(at, _)| now.duration_since(*at) <= Duration::from_secs(4)).map(|(_, ms)| ms);
                receiver.set_rtt(rtt);
                if let Some(mut report) = feedback.report(now, receiver.stats.lost_frames, rtt) {
                    report.fec=receiver.fec_reports(None);
                    if let Some(value)=fec_telemetry.update(sid,&report.fec){end.sink.emit_json("client://fec",value.to_string());}
                    // Telemetry cannot consume the reliable input/heartbeat reserve.
                    if control_tx.capacity() > 16 {
                        let _ = control_tx.try_send(ControlMessage::LinkFeedback(report));
                    }
                }
                {
                    let state=screen_state.lock().unwrap().clone();
                    let ids:Vec<_>=state.screens.iter().map(|s|s.stream_id).collect();
                    receiver.retain_screens(&ids);
                    windows.retain(|id,_|ids.contains(id));screen_last.retain(|id,_|ids.contains(id));
                    for screen in &state.screens {
                        let lost=receiver.screen_lost(screen.stream_id);
                        if screen_generations.insert(screen.stream_id,screen.generation)!=Some(screen.generation){if let Some(window)=windows.get_mut(&screen.stream_id){window.reset_generation(now,lost);}screen_last.remove(&screen.stream_id);}
                        let window=windows.entry(screen.stream_id).or_insert_with(||feedback::ReceiveWindow::new(now,lost));
                        let recovery = receiver.recovery_stats(screen.stream_id);
                        window.observe_skipped(recovery.skipped_frames, recovery.skipped_bytes);
                        if let Some(mut report)=window.report(now,lost,rtt){report.fec=receiver.fec_reports(Some(screen.stream_id));
                                if let Some(value)=fec_telemetry.update(sid,&report.fec){end.sink.emit_json("client://fec",value.to_string());}let _=control_tx.try_send(vnt_proto::screen::wrap(screen.stream_id,screen.generation,ControlMessage::LinkFeedback(report)));}
                        if screen.available && !screen_last.contains_key(&screen.stream_id) && screen_requests.get(&screen.stream_id).is_none_or(|last|now.duration_since(*last)>=Duration::from_secs(1)) {
                            let request = vnt_proto::screen::wrap(screen.stream_id, screen.generation, ControlMessage::RequestKeyframe);
                            if control_tx.try_send(request).is_ok() {
                                screen_requests.insert(screen.stream_id, now);
                            }
                        }
                    }
                }
                let current_generation = media_generation.load(Ordering::Acquire);
                if current_generation != observed_generation {
                    observed_generation = current_generation;
                    receiver.set_session(sid);
                    screen_last.clear();
                }
                let frame = tokio::select! {
                    biased;
                    _ = end.cancel.cancelled() => break,
                    result = tokio::time::timeout(Duration::from_millis(200), receiver.recv_screen_frame()) => result,
                };
                match frame {
                    Ok(Ok(Some((stream_id, generation, f)))) => {
                        let mut trace = f.trace;
                        if stream_id==0{continue;}
                        {
                            let valid=screen_state.lock().unwrap().screens.iter().any(|s|s.stream_id==stream_id && s.generation==generation && s.available);
                            if !valid{continue;}
                            let now=tokio::time::Instant::now();screen_last.insert(stream_id,now);
                            if let Some(window)=windows.get_mut(&stream_id){window.received(now,f.data.len());}
                            trace.clock = clock.lock().unwrap().estimate(vnt_proto::transport::now_us());
                            if cursor_modes.insert((stream_id,generation),trace.cursor_embedded)!=Some(trace.cursor_embedded){
                                cursor_modes.retain(|(id,epoch),_|*id!=stream_id||*epoch==generation);
                                let _=bridge_tx.send(BridgeMsg::Text(serde_json::json!({"type":"cursorMode","streamId":stream_id,"generation":generation,"embedded":trace.cursor_embedded}).to_string()));
                            }
                            let _=bridge_tx.send(BridgeMsg::Video{stream_id,generation,keyframe:f.keyframe,pts_ms:f.pts_ms,data:f.data.into(),trace});continue;
                        }
                    }
                    Ok(Err(_)) => {
                        end.finish("视频通道接收失败");
                        break;
                    }
                    _ => {}
                }
            }
        }));
    }
    {
        let end = end.clone();
        let control_tx = control_tx.clone();
        let bridge_tx = bridge.sender.clone();
        let info = info.clone();
        let screen_state = screen_state.clone();
        let screen_input_enabled = screen_input_enabled.clone();
        let visibility = visibility.clone();
        let control_available = control_available.clone();
        let media_generation = media_generation.clone();
        let paste_pending = paste_pending.clone();
        let clock = clock.clone();
        tasks.push(tokio::spawn(async move {
            let mut reader = reader;
            let mut rtt_ms = 0;
            let mut clipboard_before_switch = false;
            let mut previous_desktop_ready = true;
            let mut input_metrics=std::collections::HashMap::<(u32,u32),vnt_proto::timing::InputMetrics>::new();
            let reason = loop {
                let result = tokio::select! {
                    biased;
                    _ = end.cancel.cancelled() => return,
                    result = tokio::time::timeout(Duration::from_secs(15), reader.recv()) => result,
                };
                let msg = match result {
                    Ok(Ok(Some(msg))) => msg,
                    Ok(Ok(None)) if end.local_close.load(Ordering::Acquire) => break "客户端主动断开".to_string(),
                    Ok(Ok(None)) => break "控制通道关闭（EOF，未收到结束原因）".to_string(),
                    Ok(Err(e)) => break format!("连接错误: {e}"),
                    Err(_) => break "连接无响应（心跳超时）".to_string(),
                };
                match msg {
                    ControlMessage::ScreensState(state) => {
                        let mut current=screen_state.lock().unwrap();
                        if state.revision<current.revision {continue;}
                        if state.screens.is_empty() || state.screens.len()>128 || !state.screens.iter().any(|s|s.stream_id==state.active_stream_id) {break "被控返回了无效的屏幕列表".into();}
                        if !state.display_error.is_empty(){ end.sink.emit_json("client://displayError",serde_json::json!({"reason":state.display_error}).to_string()); }
                        *current=state;
                        screen_input_enabled.store(true,Ordering::Release);
                        let json=screens::cache_state(&stream_cache,&current);
                        let _=bridge_tx.send(BridgeMsg::Text(json));continue;
                    }
                    ControlMessage::ScreenPacket(packet) => {
                        let Some(message)=vnt_proto::screen::unwrap(&packet) else {continue;};
                        let screen=screen_state.lock().unwrap().screens.iter().find(|s|s.stream_id==packet.stream_id).cloned();
                        let Some(screen)=screen else {continue;};
                        if packet.generation<screen.generation{continue;}
                        match message {
                            ControlMessage::InputExecution(ack) if packet.generation==screen.generation => {
                                if input_metrics.len()>32 {input_metrics.clear();}
                                let now=vnt_proto::transport::now_us();
                                let estimate=clock.lock().unwrap().estimate(now);
                                if let Some(stats)=input_metrics.entry((packet.stream_id,packet.generation)).or_default().observe(&ack,now,estimate) {
                                    let json=serde_json::json!({"type":"inputStats","streamId":packet.stream_id,"generation":packet.generation,"stats":stats});
                                    let _=bridge_tx.send(BridgeMsg::Text(json.to_string()));
                                }
                            }
                            ControlMessage::CursorUpdate(cursor) if info.capabilities & vnt_proto::CAP_CURSOR!=0 && packet.generation==screen.generation => {
                                let shape=cursor.shape.map(|s|serde_json::json!({"id":s.id.to_string(),"width":s.width,"height":s.height,"hotspotX":s.hotspot_x,"hotspotY":s.hotspot_y,"rgba":s.rgba,"invert":s.invert}));
                                let json=serde_json::json!({"type":"cursor","streamId":packet.stream_id,"generation":packet.generation,"x":cursor.x,"y":cursor.y,"sourceWidth":cursor.source_width,"sourceHeight":cursor.source_height,"visible":cursor.visible,"shapeId":cursor.shape_id.to_string(),"shape":shape});
                                let _=bridge_tx.send(BridgeMsg::Text(json.to_string()));
                            }
                            ControlMessage::VideoFrame(_) => break "控制流不能承载视频".into(),
                            ControlMessage::StreamReset(reset)=>{
                                if !vnt_proto::validation::valid_stream_reset(&reset) || !params.accepts_format(reset.video_format){break "无效的屏幕流参数".into();}
                                let json=serde_json::json!({"type":"streamInfo","streamId":packet.stream_id,"generation":packet.generation,"codec":vnt_proto::Codec::from_proto(reset.codec()).map(|c|c.as_str()).unwrap_or("h264"),"videoFormat":reset.video_format,"videoFormatReason":reset.video_format_reason,"epoch":reset.epoch,"hardware":screen.hardware,"width":reset.width,"height":reset.height,"fps":reset.fps,"decoderConfig":reset.decoder_config,"videoCapabilities":reset.video_capabilities});
                                screens::cache_stream(&stream_cache,packet.stream_id,json.clone());let _=bridge_tx.send(BridgeMsg::Text(json.to_string()));
                            }
                            ControlMessage::DesktopState(state)=>{
                                let json=serde_json::json!({"type":"desktopState","streamId":packet.stream_id,"generation":packet.generation,"ready":state.ready,"reason":state.reason});
                                screens::cache_stream(&stream_cache,packet.stream_id,json.clone());let _=bridge_tx.send(BridgeMsg::Text(json.to_string()));
                            }
                            ControlMessage::StatsReport(stats)=>{
                                let json=screens::stats(packet.stream_id,packet.generation,&stats);
                                let _=bridge_tx.send(BridgeMsg::Text(json.to_string()));
                                if screen_state.lock().unwrap().active_stream_id == packet.stream_id {
                                    let mut stats = json;
                                    stats["sessionId"] = info.session_id.into(); stats["rttMs"] = rtt_ms.into();
                                    sink.emit_json("client://stats", stats.to_string());
                                }
                            }
                            _=>{}
                        }
                        continue;
                    }
                    ControlMessage::TransportState(state) => {
                        if !state.available && (state.kind == 0 || state.kind == 2) {clock.lock().unwrap().reset();}
                        if state.kind == 0 {
                            visibility.lock().unwrap().invalidate();
                            if state.synchronizing {
                                let _ = control_tx.send(ControlMessage::SessionPacket(pb::SessionPacket {
                                    op: pb::SessionOperation::SessionSyncAck as i32, kind: 0,
                                    session_id: info.session_id, generation: state.generation, state_revision: state.state_revision, ..Default::default()
                                })).await;
                            }
                            if state.available { media_generation.fetch_add(1, Ordering::AcqRel); }
                            control_available.store(state.available && !end.local_close.load(Ordering::Acquire) && !end.closed.load(Ordering::Acquire), Ordering::Release);
                            clipboard.control_changed(clipboard_key, state.available);
                        }
                        if state.kind == 1 { clipboard.transport_changed(clipboard_key, state.available); }
                        if state.kind == 2 {
                            media_generation.fetch_add(1, Ordering::AcqRel);
                            if !state.available {
                                audio_state_tx.send_replace(pb::AudioState { reason: "音视频通道恢复中".into(), ..Default::default() });
                            }
                        }
                        {
                            let mut cache = stream_cache.lock().unwrap();
                            if let Some(mut value) = cache.as_ref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()) {
                                let key = ["control", "files", "media"].get(state.kind as usize).copied();
                                if let Some(key) = key { value["transportState"][key] = state.available.into(); }
                                *cache = Some(value.to_string());
                            }
                        }
                        let _ = bridge_tx.send(BridgeMsg::Text(serde_json::json!({
                            "type":"transportState", "kind":state.kind, "available":state.available,
                            "generation":state.generation
                        }).to_string()));
                        continue;
                    }
                    ControlMessage::VideoFrame(_) | ControlMessage::StreamReset(_) | ControlMessage::StatsReport(_) => {
                        break "收到未指定屏幕的视频消息".into();
                    }
                    ControlMessage::AudioState(state) if audio_enabled => {
                        audio_state_tx.send_replace(state);
                        continue;
                    }
                    ControlMessage::AudioFrame(_) => break "控制流不能承载音频".into(),
                    ControlMessage::ClockSync(p) if p.session_id == info.session_id => {
                        if let Some(estimate) = clock.lock().unwrap().observe(&p,vnt_proto::transport::now_us()) {
                            let _ = bridge_tx.send(BridgeMsg::Text(serde_json::json!({"type":"clockEstimate","estimate":estimate}).to_string()));
                        }
                    }
                    ControlMessage::Pong(p) => {
                        let mut pending = pending_ping.lock().unwrap();
                        if let Some(index) = pending.iter().position(|(token, _)| *token == p.timestamp_ms) {
                            let (_, sent) = pending.remove(index).unwrap();
                            let now = tokio::time::Instant::now();
                            let ms = now.duration_since(sent).as_millis().min(60_000) as u32;
                            rtt_ms = ms;
                            *recent_rtt.lock().unwrap() = Some((now, ms));
                        }
                    }
                    ControlMessage::DesktopState(state) => {
                        if !state.ready && previous_desktop_ready {
                            clipboard_before_switch = clipboard.session_enabled(clipboard_key);
                            clipboard.set_session_enabled(clipboard_key, false);
                        } else if state.ready && !previous_desktop_ready {
                            clipboard.set_session_enabled(clipboard_key, clipboard_before_switch && !info.view_only && clipboard.is_enabled());
                        }
                        previous_desktop_ready = state.ready;
                        let json=serde_json::json!({"type":"desktopState","ready":state.ready,"desktop":state.desktop,"reason":state.reason,"generation":state.generation}).to_string();
                        {
                            let mut cached=stream_cache.lock().unwrap();
                            if let Some(value)=cached.as_ref().and_then(|s|serde_json::from_str::<serde_json::Value>(s).ok()) {
                                let mut value=value;value["desktopReady"]=state.ready.into();value["desktopReason"]=state.reason.clone().into();*cached=Some(value.to_string());
                            }
                        }
                        let _=bridge_tx.send(BridgeMsg::Text(json));
                        if state.ready { let _=control_tx.try_send(ControlMessage::RequestKeyframe); }
                    }
                    ControlMessage::ClipboardPasteResult(result)=>{
                        if let Some(tx)=paste_pending.lock().unwrap().remove(&result.request_id){let _=tx.send(result);}
                    }
                    ControlMessage::SessionEnd(se) => break se.reason,
                    ControlMessage::Ping(p) => {
                        let _ = control_tx.try_send(ControlMessage::Pong(pb::Pong { timestamp_ms: p.timestamp_ms }));
                    }
                    msg @ (ControlMessage::ClipboardImageReady(_) | ControlMessage::ClipboardImage(_) | ControlMessage::ClipboardImageChunk(_) | ControlMessage::ClipboardImageCancel(_) | ControlMessage::ClipboardText(_) | ControlMessage::ClipboardOffer(_)
                        | ControlMessage::ClipboardRequest(_) | ControlMessage::ClipboardReply(_)) => {
                        dispatch_clipboard(clipboard.as_ref(), clipboard_key, &clip_in_tx, msg).await;
                    }
                    _ => {}
                }

            };
            tracing::info!(session_id=info.session_id, reason, "控制通道结束，最后一次远端管线统计");
            end.finish(&reason);
        }));
    }
    Ok((
        ClientHandle {
            remote_system: info.remote_system,
            display_caps: if info.view_only { 0 } else { info.capabilities },
            keymap,
            visibility,
            screens: screen_state,
            screen_input_enabled,
            end,
            tasks,
            bridge,
            disconnect_writer,
            control_tx,
            input_reset,
            sas_allowed: welcome.host_edition == pb::HostEdition::Installed as i32
                && !welcome.view_only,
            paste_allowed: !info.view_only && info.capabilities & vnt_proto::CAP_TEXT != 0,
            paste_pending,
            clipboard: Some(clipboard_registration),
        },
        info,
    ))
}

/// 把对端剪贴板消息转交接收任务。
///
/// reader 循环调用：失败只记录——输入/心跳的分发不能被剪贴板积压阻塞。
async fn dispatch_clipboard(
    clipboard: &dyn crate::clipboard::ClipboardService,
    connection_key: u64,
    tx: &mpsc::Sender<crate::clipboard::InboundClipboard>,
    message: crate::clipboard::InboundClipboard,
) {
    if let Err(e) = clipboard
        .dispatch(connection_key, tx.clone(), message)
        .await
    {
        tracing::debug!("剪贴板消息分发失败: {e}");
    }
}

/// 把前端输入事件发往被控端。
///
/// 前端已经合并相邻移动；这里必须可靠发送所有事件，否则丢弃点击前的
/// 最后一次移动会让随后的点击/滚轮作用于旧位置。超时由调用方结束会话。
pub async fn send_input(tx: &mpsc::Sender<ControlMessage>, ev: InputArg) -> Result<(), String> {
    let msg = ev.into_message()?;
    tokio::time::timeout(Duration::from_secs(2), tx.send(msg))
        .await
        .map_err(|_| "可靠输入发送超时".to_string())?
        .map_err(|_| "输入通道已关闭".to_string())
}

pub fn validate_fec(confirmed: u32) -> Result<(), String> {
    if confirmed != vnt_net::fec::VERSION {
        return Err("对端返回无效的 FEC 协商结果".into());
    }
    Ok(())
}

fn validate_encoder_mode(requested: pb::EncoderMode, welcome: &pb::Welcome) -> Result<(), String> {
    if requested == pb::EncoderMode::Auto {
        return Ok(());
    }
    if welcome.encoder_mode != requested as i32 {
        return Err("被控端未确认编码方式，请升级被控端或选择「跟随被控端」".into());
    }
    let hardware = requested == pb::EncoderMode::Hardware;
    if welcome.hardware != hardware
        || welcome
            .screens
            .iter()
            .any(|screen| screen.available && screen.hardware != hardware)
    {
        return Err("被控端选择的编码方式与请求不一致".into());
    }
    Ok(())
}

pub fn validate_welcome(
    welcome: &pb::Welcome,
    codecs: &[String],
    transport: vnt_proto::Transport,
) -> Result<(), String> {
    vnt_proto::system::from_wire(welcome.system)?;
    let mut ids = std::collections::HashSet::new();
    if welcome.screens.is_empty()
        || welcome.screens.len() > 128
        || welcome.screens.iter().any(|s| {
            s.stream_id == 0
                || s.stream_id > 128
                || !ids.insert(s.stream_id)
                || s.generation == 0
                || s.name.len() > 256
                || s.reason.len() > 1024
                || (s.available
                    && (!vnt_proto::validation::valid_video_size(s.width, s.height)
                        || !(1..=144).contains(&s.fps)
                        || !vnt_proto::validation::valid_video_format(s.codec, s.video_format)
                        || !vnt_proto::Codec::from_proto(s.codec()).is_some_and(|codec| {
                            codecs.iter().any(|offered| offered == codec.as_str())
                        })))
        })
    {
        return Err("服务端返回了无效的多屏参数".into());
    }
    if transport != vnt_proto::Transport::Quic || welcome.transport != pb::Transport::Quic as i32 {
        return Err("服务端确认的通信协议与请求不一致".into());
    }
    if !matches!(
        pb::HostEdition::try_from(welcome.host_edition),
        Ok(pb::HostEdition::Installed | pb::HostEdition::Portable)
    ) {
        return Err("服务端返回了无效的被控版本类型".into());
    }
    let codec = vnt_proto::Codec::from_proto(welcome.codec()).ok_or("未知编码")?;
    if welcome.session_id == 0 || welcome.bind_token.len() != 16 {
        return Err("服务端返回了无效的会话凭证".into());
    }
    if !codecs.iter().any(|offered| offered == codec.as_str()) {
        return Err("服务端选择了客户端未提供的编码格式".into());
    }
    if !vnt_proto::validation::valid_video_format(welcome.codec, welcome.video_format)
        || !vnt_proto::validation::valid_video_size(welcome.width, welcome.height)
        || !(1..=144).contains(&welcome.fps)
    {
        return Err("服务端返回了无效的视频参数".into());
    }
    Ok(())
}

pub async fn send_input_events(
    tx: &mpsc::Sender<ControlMessage>,
    events: Vec<InputArg>,
) -> Result<(), String> {
    // Never truncate: the omitted tail may contain the only key/button release.
    if events.len() > 256 {
        return Err("输入批次超过 256 个事件".into());
    }
    for event in events {
        send_input(tx, event).await?;
    }
    Ok(())
}

#[cfg(test)]
mod disconnect_tests {
    use super::*;

    struct UnusedOutputs;
    impl platform::AudioFactory for UnusedOutputs {
        fn start(&self, _: Option<String>) -> Result<Box<dyn platform::AudioPlayback>, String> {
            panic!("audio cannot start before Welcome")
        }
    }
    impl clipboard::ClipboardService for UnusedOutputs {
        fn capabilities(&self) -> u32 {
            0
        }
        fn is_enabled(&self) -> bool {
            false
        }
        fn session_enabled(&self, _: u64) -> bool {
            false
        }
        fn set_session_enabled(&self, _: u64, _: bool) -> bool {
            false
        }
        fn transport_changed(&self, _: u64, _: bool) {}
        fn control_changed(&self, _: u64, _: bool) {}
        fn register(
            self: Arc<Self>,
            _: clipboard::SessionSpec,
        ) -> Box<dyn clipboard::ClipboardRegistration> {
            panic!("clipboard cannot register before Welcome")
        }
        fn dispatch<'a>(
            &'a self,
            _: u64,
            _: mpsc::Sender<ControlMessage>,
            _: ControlMessage,
        ) -> clipboard::Dispatch<'a> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn cancelling_handshake_sends_terminal_before_runtime_drop() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let received = Arc::new(AtomicBool::new(false));
        runtime.block_on(async {
            let (channel, mut peer) = vnt_net::session::local_pair();
            let cancelled = CancellationToken::new();
            let cancel = cancelled.clone();
            let received = received.clone();
            let server = tokio::spawn(async move {
                assert!(matches!(
                    peer.recv().await.unwrap(),
                    Some(ControlMessage::Hello(_))
                ));
                cancel.cancel();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(1), peer.recv())
                        .await
                        .unwrap()
                        .unwrap(),
                    Some(ControlMessage::SessionEnd(_))
                ));
                received.store(true, Ordering::Release);
                tokio::time::sleep(Duration::from_millis(20)).await;
                peer.send_owned(ControlMessage::SessionEnd(pb::SessionEnd {
                    reason: "closed".into(),
                }))
                .await
                .unwrap();
            });
            let prepared = vnt_net::QuicMedia {
                channel,
                peer: "127.0.0.1:29875".parse().unwrap(),
                media: vnt_net::datagram::Datagram::Udp(
                    tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap(),
                ),
            };
            let result = connect_with_cancel(
                Arc::new(NoopEventSink),
                super::video_parameter_tests::params(),
                Arc::new(UnusedOutputs),
                Outputs {
                    client_name: "cancel regression".into(),
                    media: None,
                    audio: Arc::new(UnusedOutputs),
                },
                Some(prepared),
                cancelled,
            )
            .await;
            assert!(result.is_err());
            server.await.unwrap();
        });
        drop(runtime);
        assert!(received.load(Ordering::Acquire));
    }

    struct Media;
    impl bridge::MediaSink for Media {
        fn send(&self, _: BridgeMsg) {}
    }

    struct Registration(Arc<AtomicBool>);
    impl clipboard::ClipboardRegistration for Registration {
        fn key(&self) -> u64 {
            0
        }
        fn is_enabled(&self) -> bool {
            true
        }
    }
    impl Drop for Registration {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn paste_uses_live_clipboard_policy_and_keeps_negotiated_permissions() {
        struct SwitchableRegistration(Arc<AtomicBool>);
        impl clipboard::ClipboardRegistration for SwitchableRegistration {
            fn key(&self) -> u64 {
                17
            }
            fn is_enabled(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
        }
        let enabled = Arc::new(AtomicBool::new(false));
        let bridge = bridge::native(Default::default(), Arc::new(Media));
        let end = Arc::new(SessionEnd {
            closed: AtomicBool::new(false),
            local_close: AtomicBool::new(false),
            control_available: Arc::new(AtomicBool::new(true)),
            cancel: CancellationToken::new(),
            sink: Arc::new(NoopEventSink),
            session_id: 1,
            bridge_shutdown: bridge.shutdown_sender(),
        });
        let (control_tx, mut rx) = mpsc::channel(8);
        let mut handle = ClientHandle {
            keymap: Arc::new(std::sync::Mutex::new(
                vnt_keymap::Config::default()
                    .compile("windows", "windows")
                    .unwrap(),
            )),
            remote_system: "windows",
            display_caps: vnt_proto::CAP_TEXT,
            visibility: Default::default(),
            screens: Arc::new(std::sync::Mutex::new(pb::ScreensState {
                revision: 5,
                active_stream_id: 1,
                screens: vec![pb::ScreenInfo {
                    stream_id: 1,
                    generation: 2,
                    available: true,
                    ..Default::default()
                }],
                ..Default::default()
            })),
            screen_input_enabled: Arc::new(AtomicBool::new(true)),
            end,
            tasks: Vec::new(),
            bridge,
            disconnect_writer: None,
            control_tx,
            input_reset: Default::default(),
            sas_allowed: false,
            paste_allowed: true,
            paste_pending: Default::default(),
            clipboard: Some(Box::new(SwitchableRegistration(enabled.clone()))),
        };
        assert!(!handle.clipboard_enabled());
        assert!(handle.paste_text("not shared".into()).is_err());
        assert!(rx.try_recv().is_err());
        enabled.store(true, Ordering::Release);
        assert!(handle.clipboard_enabled());
        let request_id = handle.paste_text("中文 🦀".into()).unwrap();
        let ControlMessage::ScreenPacket(packet) = rx.try_recv().unwrap() else {
            panic!("paste must be bound to the current screen");
        };
        assert_eq!(
            (packet.stream_id, packet.generation, packet.revision),
            (1, 2, 5)
        );
        assert!(matches!(vnt_proto::screen::unwrap(&packet),
            Some(ControlMessage::ClipboardPaste(request)) if request.request_id == request_id && request.text == "中文 🦀"));
        enabled.store(false, Ordering::Release);
        assert!(handle.paste_text("disabled again".into()).is_err());
        assert!(rx.try_recv().is_err());
        enabled.store(true, Ordering::Release);
        // A runtime toggle cannot grant permissions omitted by the handshake.
        handle.paste_allowed = false;
        assert!(handle.paste_text("view only".into()).is_err());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn waited_disconnect_preserves_terminal_exchange_before_runtime_drop() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let received = Arc::new(AtomicBool::new(false));
        let unregistered = Arc::new(AtomicBool::new(false));
        let handle = runtime.block_on(async {
            // A slow, one-byte transport keeps the terminal write pending until
            // the runtime is driven. Merely spawning cleanup cannot pass.
            let (client, server) = tokio::io::duplex(1);
            let (mut reader, writer) = vnt_net::tcp::FramedChannel::new(client).into_split();
            let bridge = bridge::native(Default::default(), Arc::new(Media));
            let end = Arc::new(SessionEnd {
                closed: AtomicBool::new(false),
                local_close: AtomicBool::new(false),
                control_available: Arc::new(AtomicBool::new(true)),
                cancel: CancellationToken::new(),
                sink: Arc::new(NoopEventSink),
                session_id: 1,
                bridge_shutdown: bridge.shutdown_sender(),
            });
            let received = received.clone();
            let registered = unregistered.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut peer = vnt_net::tcp::FramedChannel::new(server);
                assert!(matches!(
                    peer.recv().await.unwrap(),
                    Some(ControlMessage::SessionEnd(_))
                ));
                assert!(!registered.load(Ordering::Acquire));
                received.store(true, Ordering::Release);
                peer.send_owned(ControlMessage::SessionEnd(pb::SessionEnd {
                    reason: "closed".into(),
                }))
                .await
                .unwrap();
            });
            let reader_end = end.clone();
            let reader = tokio::spawn(async move {
                assert!(matches!(
                    reader.recv().await.unwrap(),
                    Some(ControlMessage::SessionEnd(_))
                ));
                reader_end.finish("closed");
            });
            let (control_tx, _) = mpsc::channel(1);
            let system = vnt_proto::system::name(vnt_proto::system::local());
            ClientHandle {
                keymap: Arc::new(std::sync::Mutex::new(
                    vnt_keymap::Config::default()
                        .compile(system, system)
                        .unwrap(),
                )),
                remote_system: system,
                display_caps: 0,
                visibility: Default::default(),
                screens: Default::default(),
                screen_input_enabled: Arc::new(AtomicBool::new(true)),
                end,
                tasks: vec![reader],
                bridge,
                disconnect_writer: Some(writer),
                control_tx,
                input_reset: Default::default(),
                sas_allowed: false,
                paste_allowed: false,
                paste_pending: Default::default(),
                clipboard: Some(Box::new(Registration(unregistered.clone()))),
            }
        });
        runtime.block_on(handle.disconnect_and_wait());
        drop(runtime);
        assert!(received.load(Ordering::Acquire));
        assert!(unregistered.load(Ordering::Acquire));
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn path_probes_skip_suspended_time_without_flooding_control() {
    use futures_util::FutureExt;

    let mut probes = path_probe_interval();
    probes.tick().await;
    tokio::time::advance(Duration::from_secs(4)).await;
    probes.tick().await;
    assert!(probes.tick().now_or_never().is_none());
    tokio::time::advance(Duration::from_millis(50)).await;
    assert!(probes.tick().now_or_never().is_some());
}

#[cfg(test)]
mod video_parameter_tests {
    use super::*;
    pub(super) fn params() -> ConnectParams {
        serde_json::from_value(serde_json::json!({
            "host":"127.0.0.1","port":29875,"password":"test", "transport":"tcp",
            "codecs":["hevc"],"hardwareCodecs":["hevc"],"fps":144,"bitrateKbps":500000,
            "clipboardEnabled":false,"audioEnabled":false,"colorDepth":24,
            "resolutionMode":"none","targetWidth":0,"targetHeight":0,"showWallpaper":true,"dragFullWindows":false,
            "fecEnabled":false,"chromaSampling":"420","hdr":false,"hevcHdr":true,"hevc444":true,"hevcHdr444":true
        })).unwrap()
    }

    #[test]
    fn explicit_encoder_mode_requires_confirmation_and_matching_encoder_metadata() {
        use pb::EncoderMode::{Auto, Hardware, Software};

        assert_eq!(params().encoder_mode, Auto);
        let mut json = serde_json::to_value(params()).unwrap();
        json["encoderMode"] = "software".into();
        assert_eq!(
            serde_json::from_value::<ConnectParams>(json.clone())
                .unwrap()
                .encoder_mode,
            Software
        );
        json["encoderMode"] = "unknown".into();
        assert!(serde_json::from_value::<ConnectParams>(json).is_err());

        let mut welcome = pb::Welcome::default();
        assert!(validate_encoder_mode(Auto, &welcome).is_ok());
        assert!(validate_encoder_mode(Software, &welcome).is_err());
        welcome.encoder_mode = Software as i32;
        assert!(validate_encoder_mode(Software, &welcome).is_ok());
        welcome.encoder_mode = Hardware as i32;
        assert!(validate_encoder_mode(Hardware, &welcome).is_err());
        welcome.hardware = true;
        welcome.screens.push(pb::ScreenInfo::default());
        assert!(validate_encoder_mode(Hardware, &welcome).is_ok());
        welcome.screens[0].available = true;
        assert!(validate_encoder_mode(Hardware, &welcome).is_err());
    }

    #[test]
    fn independent_preferences_accept_only_requested_and_verified_formats() {
        let mut p = params();
        assert!(p.validate().is_ok());
        assert!(
            !p.hevc_hdr && !p.hevc444 && !p.hevc_hdr444,
            "capabilities must not come from browser parameters"
        );
        p.hevc_hdr = true;
        p.hevc444 = true;
        for chroma in ["420", "444"] {
            for hdr in [false, true] {
                p.chroma_sampling = chroma.into();
                p.hdr = hdr;
                assert!(p.accepts_format(0));
                assert_eq!(p.accepts_format(1), chroma == "444");
                assert_eq!(p.accepts_format(2), hdr);
                assert!(!p.accepts_format(3));
                p.hevc_hdr444 = true;
                assert_eq!(p.accepts_format(3), hdr && chroma == "444");
                p.hevc_hdr444 = false;
            }
        }
    }
    #[test]
    fn limits_accept_144fps_and_500mbps_without_accepting_out_of_range_values() {
        let mut p = params();
        assert!(p.validate().is_ok());
        for fps in [90, 144] {
            p.fps = fps;
            assert!(p.validate().is_ok());
        }
        p.fps = 145;
        assert!(p.validate().is_err());
        p.fps = 144;
        for bitrate in [1000, 8000, 14000, 30000, 500000] {
            p.bitrate_kbps = bitrate;
            assert!(p.validate().is_ok());
        }
        for bitrate in [0, 100, 999, 1001, 14500, 500001] {
            p.bitrate_kbps = bitrate;
            assert!(p.validate().is_err());
        }
        p.bitrate_kbps = 500000;
        p.chroma_sampling = "auto".into();
        assert!(p.validate().is_err());
    }
}
