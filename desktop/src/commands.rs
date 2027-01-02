//! Native desktop operations shared by the main window, remote windows and agent.

use crate::client::ConnectParams;
use crate::config::AppConfig;
use crate::AppState;

pub fn computer_name() -> String {
    vnt_host::link::default_device_name()
}

pub fn app_edition() -> &'static str {
    if crate::config::INSTALLED {
        "installed"
    } else {
        "portable"
    }
}

pub fn agent_skill_status() -> Result<crate::agent_skill::SkillStatus, String> {
    crate::agent_skill::status()
}

pub fn set_agent_skill_installed(enabled: bool) -> Result<crate::agent_skill::SkillStatus, String> {
    crate::agent_skill::set_installed(enabled)
}

pub fn open_release_page() -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::{
            core::PCWSTR,
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        };
        let url = vnt_host::windows::native::wide(
            "https://github.com/vnt-dev/vnt-remote/releases/latest",
        );
        let verb = vnt_host::windows::native::wide("open");
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(url.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize > 32 {
            Ok(())
        } else {
            Err(format!(
                "无法打开发布页：Windows 错误 {}",
                result.0 as isize
            ))
        }
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg("https://github.com/vnt-dev/vnt-remote/releases/latest")
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        vnt_macos::json(
            3,
            &serde_json::json!("https://github.com/vnt-dev/vnt-remote/releases/latest"),
        )
        .map(|_| ())
    }
}

// ---------- 配置 ----------

pub async fn get_config(app: &crate::AppHandle) -> Result<AppConfig, String> {
    let state = app.state.as_ref();
    #[cfg(windows)]
    let cfg = if crate::config::INSTALLED {
        app.service()?.read_config().await?
    } else {
        state.store.load()?
    };
    #[cfg(not(windows))]
    let cfg = state.store.load()?;
    *state.config.lock().unwrap() = cfg.clone();
    Ok(cfg)
}

/// 本机局域网出口地址，用于「允许访问本机」横幅展示与复制。
///
/// UDP connect 只选择路由不实际发包，按常见网段依次探测；
/// 全部失败（如纯离线多网卡）时返回错误，前端降级为仅显示端口。
pub fn local_ip() -> Result<String, String> {
    for probe in ["8.8.8.8:80", "192.168.1.1:80", "10.255.255.5:80"] {
        let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if sock.connect(probe).is_ok() {
            if let Ok(addr) = sock.local_addr() {
                if !addr.ip().is_loopback() {
                    return Ok(addr.ip().to_string());
                }
            }
        }
    }
    Err("未能获取本机局域网地址".into())
}

/// 安装版由服务串行校验并保存；非安装模式保留用户目录直接保存。
pub async fn set_config(app: &crate::AppHandle, mut config: AppConfig) -> Result<(), String> {
    let state = app.state.as_ref();
    config.validate()?;
    let _guard = state.config_update.lock().await;
    #[cfg(windows)]
    if crate::config::INSTALLED {
        return app
            .service()?
            .request(vnt_host::windows::local::Action::SaveConfig(config))
            .await
            .map(|_| ());
    }
    let previous = state.store.load()?;
    config.servers = previous.servers.clone();
    #[cfg(target_os = "macos")]
    {
        // The host editor can predate a stop or a change to the startup option.
        config.share_on_startup = previous.share_on_startup;
    }
    if config.port != previous.port {
        let status = host_status(app).await?;
        status.validate_port_change(config.port)?;
    }
    config.apply_password_update(&previous);
    if config != previous {
        state.store.save(&config)?;
    }
    vnt_capture::set_capture_border(config.capture_border);
    *state.config.lock().unwrap() = config;
    Ok(())
}

pub async fn server_link_status(
    app: &crate::AppHandle,
) -> Result<Vec<vnt_host::link::ProfileStatus>, String> {
    let state = app.state.as_ref();
    #[cfg(windows)]
    if crate::config::INSTALLED {
        return app.service()?.link_status().await;
    }
    Ok(state.link.snapshot().await)
}
pub async fn server_link_apply(
    app: &crate::AppHandle,
    config: vnt_host::link::LinkConfig,
) -> Result<(), String> {
    let state = app.state.as_ref();
    config.validate()?;
    let _guard = state.config_update.lock().await;
    #[cfg(windows)]
    if crate::config::INSTALLED {
        return app
            .service()?
            .request(vnt_host::windows::local::Action::ConfigureLink(config))
            .await
            .map(|_| ());
    }
    let mut saved = state.store.load()?;
    saved.upsert_server(config)?;
    state.store.save(&saved)?;
    *state.config.lock().unwrap() = saved.clone();
    state.link.configure(saved.servers).await
}

pub async fn server_link_remove(app: &crate::AppHandle, config_id: String) -> Result<(), String> {
    let state = app.state.as_ref();
    let _guard = state.config_update.lock().await;
    #[cfg(windows)]
    if crate::config::INSTALLED {
        return app
            .service()?
            .request(vnt_host::windows::local::Action::RemoveLink(config_id))
            .await
            .map(|_| ());
    }
    let previous = state.store.load()?;
    let mut saved = previous.clone();
    saved.servers.retain(|s| s.id != config_id);
    // Stop removed instances before committing the deletion.
    state.link.configure(saved.servers.clone()).await?;
    if let Err(error) = state.store.save(&saved) {
        state.link.configure(previous.servers).await?;
        return Err(error);
    }
    *state.config.lock().unwrap() = saved;
    Ok(())
}

// ---------- 剪贴板 ----------

pub fn clipboard_host_file_offers(state: &AppState) -> Vec<(String, u32)> {
    state.host_clipboard.file_offer_connections()
}

pub fn clipboard_file_offer(
    state: &AppState,
    connection_id: String,
) -> Result<Option<vnt_host::clipboard::FileOfferInfo>, String> {
    let key = connection_id.parse().map_err(|_| "连接标识无效")?;
    Ok(state
        .clipboard
        .file_offer(key)
        .or_else(|| state.host_clipboard.file_offer(key)))
}
pub async fn clipboard_save_files(
    state: &AppState,
    connection_id: String,
    offer_id: u32,
) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        let key = connection_id.parse().map_err(|_| "连接标识无效")?;
        let service = if state.clipboard.file_offer(key).is_some() {
            state.clipboard.clone()
        } else {
            state.host_clipboard.clone()
        };
        tokio::task::spawn_blocking(move || {
            let Some(destination) = vnt_macos::choose_folder() else {
                return Ok(false);
            };
            service.save_files(key, offer_id, &destination)?;
            Ok(true)
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, connection_id, offer_id);
        Err("请在文件资源管理器中粘贴文件".into())
    }
}

/// 取消一个剪贴板文件传输（前端"取消"按钮）。
///
/// 被控端与控制端会话共用：找到即广播取消，收发任务各自清理。
pub fn clipboard_cancel_transfer(
    state: &AppState,
    connection_id: String,
    transfer_id: u32,
) -> Result<(), String> {
    if !state.clipboard.cancel_transfer(
        connection_id.parse().map_err(|_| "连接标识无效")?,
        transfer_id,
    ) && !state.host_clipboard.cancel_transfer(
        connection_id.parse().map_err(|_| "连接标识无效")?,
        transfer_id,
    ) {
        return Err("传输不存在或已结束".into());
    }
    Ok(())
}

pub fn client_clipboard_enabled(state: &AppState, connection_id: String) -> Result<bool, String> {
    Ok(state
        .clipboard
        .session_enabled(connection_id.parse().map_err(|_| "连接标识无效")?))
}

/// 控制窗口的剪贴板同步开关（运行时，不持久化）。
pub fn client_set_clipboard_enabled(
    app: &crate::AppHandle,
    connection_id: String,
    enabled: bool,
) -> Result<(), String> {
    let state = app.state.as_ref();
    let key = connection_id.parse().map_err(|_| "连接标识无效")?;
    let mut clients = state.client.lock().unwrap();
    let connection = clients
        .values_mut()
        .find(|c| {
            c.info
                .as_ref()
                .is_some_and(|info| info.clipboard_connection_id == connection_id)
        })
        .ok_or("会话不存在")?;
    let handle = connection.handle.as_ref().ok_or("连接已断开")?;
    let info = connection.info.as_mut().ok_or("会话不存在")?;
    if handle.is_closed() {
        return Err("连接已断开".into());
    }
    if info.view_only
        || info.capabilities & (vnt_proto::CAP_TEXT | vnt_proto::CAP_IMAGE | vnt_proto::CAP_FILES)
            == 0
    {
        return Err("当前会话不允许共享剪贴板".into());
    }
    if enabled && (!handle.control_available() || !handle.bridge.desktop_ready()) {
        return Err("远端桌面暂不可用，请恢复后开启剪贴板共享".into());
    }
    if !state.clipboard.set_session_enabled(key, enabled) {
        return Err("会话不存在".into());
    }
    info.clipboard_enabled = enabled;
    drop(clients);
    app.post(crate::UiEvent::Refresh);
    Ok(())
}

// ---------- 被控端 ----------

#[cfg(windows)]
fn require_service() -> Result<(), String> {
    let status = vnt_host::windows::management::scm_status().map_err(|e| e.to_string())?;
    if !status.installed {
        return Err("请先安装程序".into());
    }
    Ok(())
}
#[cfg(target_os = "macos")]
fn save_startup_sharing(state: &AppState, enabled: bool) -> Result<(), String> {
    let mut cfg = state.store.load()?;
    if cfg.share_on_startup != enabled {
        cfg.share_on_startup = enabled;
        state.store.save(&cfg)?;
    }
    state.config.lock().unwrap().share_on_startup = enabled;
    Ok(())
}

#[cfg(target_os = "macos")]
pub async fn set_startup_sharing(app: &crate::AppHandle, enabled: bool) -> Result<(), String> {
    let state = app.state.as_ref();
    let _guard = state.config_update.lock().await;
    if enabled
        && !state
            .host
            .lock()
            .await
            .as_ref()
            .is_some_and(|h| h.is_running())
    {
        return Err("请先开启共享".into());
    }
    save_startup_sharing(state, enabled)
}

pub async fn server_start(app: &crate::AppHandle) -> Result<(), String> {
    let state = app.state.as_ref();
    let _guard = state.config_update.lock().await;
    if !crate::config::INSTALLED {
        let mut host = state.host.lock().await;
        if host.as_ref().is_some_and(|h| h.is_running()) {
            return Ok(());
        }
        if let Some(ended) = host.take() {
            ended.stop().await;
        }
        let cfg = state.store.load()?;
        crate::platform::check_host_permissions(cfg.allow_control)?;
        vnt_capture::set_capture_border(cfg.capture_border);
        state
            .host_clipboard
            .set_enabled(cfg.clipboard && cfg.allow_control);
        let started = crate::server::start_portable(
            std::sync::Arc::new(crate::HostEvents(app.events.clone())),
            crate::server::ServerConfig {
                password: cfg.password,
                port: cfg.port,
                monitor_index: cfg.monitor_index,
                region: None,
                fps: 60,
                bitrate_kbps: 30000,
                hardware_encode: cfg.hardware_encode,
                audio: cfg.audio,
                view_only: !cfg.allow_control,
                clipboard: state.host_clipboard.clone(),
                synthetic: false,
            },
            state.store.portable_path(),
        )
        .await;
        if started.is_err() {
            state.host_clipboard.set_enabled(false);
        }
        *host = Some(started?);
        return Ok(());
    }
    #[cfg(windows)]
    {
        require_service()?;
        app.service()?
            .request(vnt_host::windows::local::Action::StartHost)
            .await
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        Err("当前平台不支持 Windows 服务操作".into())
    }
}
pub async fn server_stop(app: &crate::AppHandle) -> Result<(), String> {
    let state = app.state.as_ref();
    let _guard = state.config_update.lock().await;
    if !crate::config::INSTALLED {
        // An explicit stop revokes the opt-in. Process shutdown uses shutdown_all.
        #[cfg(target_os = "macos")]
        let saved = if state.config.lock().unwrap().share_on_startup {
            save_startup_sharing(state, false)
        } else {
            Ok(())
        };
        if let Some(host) = state.host.lock().await.take() {
            host.stop().await;
        }
        state.host_clipboard.set_enabled(false);
        #[cfg(target_os = "macos")]
        saved.map_err(|e| format!("共享已停止，但启动设置保存失败，请取消自动开启共享。{e}"))?;
        return Ok(());
    }
    #[cfg(windows)]
    {
        require_service()?;
        app.service()?
            .request(vnt_host::windows::local::Action::StopHost)
            .await
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        Err("当前平台不支持 Windows 服务操作".into())
    }
}
pub async fn server_set_auto_start(state: &AppState, enabled: bool) -> Result<(), String> {
    #[cfg(not(windows))]
    let _ = enabled;
    let _guard = state.config_update.lock().await;
    if !crate::config::INSTALLED {
        return Err("当前应用模式不支持 Windows 服务开机启动".into());
    }
    #[cfg(windows)]
    {
        require_service()?;
        vnt_host::windows::management::elevated(vnt_host::windows::management::Request::AutoStart(
            enabled,
        ))
        .await
        .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        Err("当前平台不支持 Windows 服务操作".into())
    }
}
pub async fn server_status(app: &crate::AppHandle) -> Result<crate::ServerStatus, String> {
    host_status(app).await
}

pub async fn desktop_update_idle(app: &crate::AppHandle) -> Result<bool, String> {
    let state = app.state.as_ref();
    if !cfg!(windows) || !crate::config::INSTALLED {
        return Ok(false);
    }
    // Include connecting windows opened by the agent as well as the UI.
    let status = host_status(app).await?;
    Ok(status.installed
        && status.error.is_none()
        && matches!(status.state.as_str(), "running" | "stopped")
        && status.sessions.is_empty()
        && state.client.lock().unwrap().is_empty())
}

pub async fn desktop_update_handoff(app: &crate::AppHandle, preparing: bool) -> Result<(), String> {
    #[cfg(not(windows))]
    let _ = (app, preparing);
    if !crate::config::INSTALLED {
        return Ok(());
    }
    #[cfg(windows)]
    {
        app.service()?
            .request(if preparing {
                vnt_host::windows::local::Action::PrepareUpdate
            } else {
                vnt_host::windows::local::Action::CancelUpdate
            })
            .await
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        Err("当前平台不支持 Windows 服务操作".into())
    }
}

pub(crate) async fn host_status(app: &crate::AppHandle) -> Result<crate::ServerStatus, String> {
    let state = app.state.as_ref();
    #[cfg(windows)]
    if crate::config::INSTALLED {
        let mut status = app
            .service()?
            .request(vnt_host::windows::local::Action::Status)
            .await?;
        let service = vnt_host::windows::management::scm_status().map_err(|e| e.to_string())?;
        status.auto_start = service.auto_start;
        status.service_state = service.service_state;
        status.error = service.error.or(status.error);
        return Ok(status);
    }
    let host = state.host.lock().await;
    let host = host.as_ref().filter(|h| h.is_running());
    let cfg = state.config.lock().unwrap().clone();
    Ok(crate::ServerStatus {
        installed: false,
        running: host.is_some(),
        state: if host.is_some() { "running" } else { "stopped" }.into(),
        port: host.as_ref().map_or(cfg.port, |h| h.port),
        sessions: host.as_ref().map_or_else(Vec::new, |h| h.active_sessions()),
        password_configured: cfg.password_configured,
        monitors: vnt_capture::list_monitors().unwrap_or_default(),
        ..Default::default()
    })
}
pub async fn list_monitors(
    app: &crate::AppHandle,
) -> Result<Vec<vnt_capture::MonitorInfo>, String> {
    let status = host_status(app).await?;
    // The broker reports running before its asynchronous metadata probe completes.
    // Keep enumerating locally until the service has a usable monitor snapshot.
    if status.installed && status.state == "running" && !status.monitors.is_empty() {
        return Ok(status.monitors);
    }
    tokio::task::spawn_blocking(vnt_capture::list_monitors)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

pub async fn list_audio_playback_devices() -> Result<Vec<vnt_audio::PlaybackDevice>, String> {
    tokio::task::spawn_blocking(vnt_audio::list_playback_devices)
        .await
        .map_err(|e| e.to_string())?
}

// ---------- 控制端 ----------

pub(crate) async fn connect_control(
    app: &crate::AppHandle,
    label: &str,
    params: ConnectParams,
    gpu: std::sync::Arc<vnt_render::gpu::Gpu>,
) -> Result<crate::client::ClientSessionInfo, String> {
    let state = app.state.as_ref();
    params.validate()?;
    let resolution_notice = state
        .resolution_notices
        .lock()
        .unwrap()
        .get(label)
        .cloned()
        .unwrap_or_default();
    let label = label.to_owned();
    let (generation, cancel, epoch) = {
        let mut clients = state.client.lock().unwrap();
        let connection = clients.get_mut(&label).ok_or("控制窗口已关闭")?;
        let (generation, cancel) = connection.begin();
        (generation, cancel, connection.event_generation.clone())
    };
    let sink = std::sync::Arc::new(crate::WindowEventSink {
        label: label.clone(),
        generation,
        epoch,
    });
    let clipboard = state.clipboard.clone();
    let prepared = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("连接已取消".to_string()),
        result = async {
            let prepared = if params.server_node_id.is_some() {
                let node = params.server_node_id.clone().ok_or("请选择服务端在线设备")?;
                let config_id = params.server_config_id.clone().ok_or("请选择设备所属的服务端配置")?;
                let target = vnt_host::link::LinkTarget { config_id, network_code: params.server_network_code.clone(), node };
                #[cfg(windows)]
                let prepared = if crate::config::INSTALLED {
                    app.service()?.connect_overlay(target).await?
                } else {
                    vnt_engine::prepare_overlay(&state.link, &target).await?
                };
                #[cfg(not(windows))]
                let prepared = {
                    vnt_engine::prepare_overlay(&state.link, &target).await?
                };

                Some(prepared)
            } else {
                None
            };
            Ok::<_, String>(prepared)
        } => result,
    };
    let result = match prepared {
        Ok(prepared) => {
            vnt_engine::connect_with_cancel(params, gpu, sink, clipboard, prepared, cancel).await
        }
        Err(error) => Err(error),
    };
    let mut clients = state.client.lock().unwrap();
    let connections = clients.get_mut(&label).ok_or("控制窗口已关闭")?;
    connections.finish_pending(generation);
    let vnt_engine::Session {
        handle,
        mut info,
        video,
    } = result?;
    if !resolution_notice.is_empty() {
        info.resolution_reason = resolution_notice;
    }
    connections.commit(generation, handle)?;
    connections.video = Some(video);
    connections.info = Some(info.clone());
    Ok(info)
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardCaptureArea {
    #[serde(default)]
    pub relative: bool,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

pub(crate) async fn open_control_window_with_size(
    app: &crate::AppHandle,
    mut params: ConnectParams,
    size: Option<(u32, u32)>,
) -> Result<String, String> {
    let state = app.state.as_ref();
    params.validate()?;
    let notice = resolve_screen_target(&mut params, size);
    if params.virtual_display.is_none() {
        let (width, height) = size.unwrap_or((1920, 1080));
        let display = vnt_proto::pb::VirtualDisplay {
            mode: "auto".into(),
            width: width & !1,
            height: height & !1,
            hz: match params.fps {
                90 | 120 | 144 => params.fps,
                _ => 60,
            },
            hi_dpi: false,
        };
        params.virtual_display =
            Some(
                display
                    .normalized()
                    .unwrap_or_else(|_| vnt_proto::pb::VirtualDisplay {
                        mode: "auto".into(),
                        width: 1920,
                        height: 1080,
                        hz: 60,
                        hi_dpi: false,
                    }),
            );
    }
    let id = state
        .next_window
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let label = format!("remote-{id}");
    if let Some(notice) = notice {
        state
            .resolution_notices
            .lock()
            .unwrap()
            .insert(label.clone(), notice);
    }
    state
        .client
        .lock()
        .unwrap()
        .insert(label.clone(), Default::default());
    let result = crate::gpui_viewer::open(app.clone(), label.clone(), params).await;
    if let Err(error) = result {
        state.resolution_notices.lock().unwrap().remove(&label);
        if let Some(mut connection) = state.client.lock().unwrap().remove(&label) {
            connection.cancel();
        }
        return Err(format!("创建控制窗口失败: {error}"));
    }
    Ok(label)
}

#[cfg(any(windows, target_os = "macos"))]
pub async fn pick_screen_region(
    app: &crate::AppHandle,
) -> Result<Option<vnt_capture::ScreenRegion>, String> {
    app.post(crate::UiEvent::Hide);
    let region = tokio::task::spawn_blocking(|| {
        std::thread::sleep(std::time::Duration::from_millis(150));
        crate::region_picker::pick()
    })
    .await;
    app.post(crate::UiEvent::Show);
    region.map_err(|e| e.to_string())?
}

fn resolve_screen_target(params: &mut ConnectParams, screen: Option<(u32, u32)>) -> Option<String> {
    if params.resolution_mode == "none" {
        params.target_width = 0;
        params.target_height = 0;
        return None;
    }
    match screen {
        Some((width, height)) => {
            if params.target_width < 2
                || params.target_height < 2
                || params.target_width > width
                || params.target_height > height
            {
                params.target_width = width;
                params.target_height = height;
            }
            None
        }
        None => {
            params.resolution_mode = "none".into();
            params.target_width = 0;
            params.target_height = 0;
            Some("无法获取主控屏幕尺寸，按原分辨率连接".into())
        }
    }
}

#[cfg(test)]
mod screen_target_tests {
    use super::*;
    fn params(mode: &str, width: u32, height: u32) -> ConnectParams {
        serde_json::from_value(serde_json::json!({
            "colorDepth":24, "showWallpaper":true, "dragFullWindows":false,
            "fecEnabled":false, "resolutionMode":mode, "targetWidth":width,
            "targetHeight":height, "transport":"tcp", "host":"127.0.0.1",
            "port":29875, "password":"pw", "codecs":["h264"], "hardwareCodecs":[],
            "fps":30, "bitrateKbps":16000, "clipboardEnabled":true, "audioEnabled":false, "audioDeviceId":null
        }))
        .unwrap()
    }
    #[test]
    fn resolves_targets_from_configuration_monitor() {
        for mode in ["scale", "change"] {
            for (input, expected) in [
                ((0, 0), (2560, 1440)),
                ((1280, 720), (1280, 720)),
                ((3840, 2160), (2560, 1440)),
            ] {
                let mut p = params(mode, input.0, input.1);
                assert!(resolve_screen_target(&mut p, Some((2560, 1440))).is_none());
                assert_eq!((p.target_width, p.target_height), expected);
                assert_eq!(p.resolution_mode, mode);
            }
        }
        let mut p = params("none", 1280, 720);
        assert!(resolve_screen_target(&mut p, Some((2560, 1440))).is_none());
        assert_eq!((p.target_width, p.target_height), (0, 0));
    }
    #[test]
    fn unavailable_monitor_uses_original_resolution_with_notice() {
        let mut p = params("change", 1280, 720);
        assert!(resolve_screen_target(&mut p, None)
            .unwrap()
            .contains("无法获取主控屏幕尺寸"));
        assert_eq!(p.resolution_mode, "none");
        assert_eq!((p.target_width, p.target_height), (0, 0));
    }
}
