mod remote_options;
use crate::AppHandle;
use cpui::{App, AppControl, Bitmap, Options, Ui, Window};
use cpui_desktop::{Tray, TrayEvent, TrayItem, TrayMenu};
use std::{path::Path, sync::mpsc::Receiver};

use crate::{
    commands,
    config::AppConfig,
    preferences::{self, Device, Preferences, Video},
    ServerStatus,
};
use std::time::Duration;
use vnt_host::{
    config::{CaptureTarget, PasswordAction},
    link::{LinkConfig, ProfileStatus},
};

pub(crate) enum UiEvent {
    Show,
    Hide,
    Exit,
    Refresh,
    Opened(String, String),
    Snapshot(Box<Result<(ServerStatus, Vec<ProfileStatus>), String>>),
    Audio(Vec<vnt_audio::PlaybackDevice>),
    Finished(Result<String, String>),
    Loaded(Box<AppConfig>),
    #[cfg(target_os = "macos")]
    SharingRestored(Result<(), String>),
    Profiles(Vec<LinkConfig>),
    Update(crate::updates::Status),
    #[cfg(any(windows, target_os = "macos"))]
    Region(vnt_capture::ScreenRegion),
    #[cfg(target_os = "macos")]
    MainThread(Box<dyn FnOnce() + Send>),
}

struct Desktop {
    app: AppHandle,
    inbox: Receiver<UiEvent>,
    tray: Option<Tray>,
    icon: Bitmap,
    page: u8,
    message: String,
    pending: bool,
    #[cfg(target_os = "macos")]
    permission_check: crate::platform::PermissionCheck,
    store: preferences::Store,
    prefs: Preferences,
    writable: bool,
    device: Device,
    global_keymap: vnt_client::keymap::Config,
    device_editor: remote_options::Editor,
    global_editor: remote_options::Editor,
    qr: Option<(String, Bitmap)>,
    active_devices: std::collections::HashMap<String, String>,
    audio: Vec<vnt_audio::PlaybackDevice>,
    cfg: AppConfig,
    address: String,
    status: ServerStatus,
    links: Vec<ProfileStatus>,
    profile: LinkConfig,
    addresses: String,
    skill_installed: bool,
    updater: Option<crate::updates::Updater>,
    refresh: std::sync::Arc<tokio::sync::Notify>,
}

fn new_profile() -> LinkConfig {
    LinkConfig {
        enabled: true,
        mode: "manual".into(),
        device_name: commands::computer_name(),
        ..Default::default()
    }
}

fn main_window_options(icon: &Bitmap) -> Options {
    Options::new("VNT Remote")
        .size(1080, 740)
        .min_size(860, 600)
        .centered()
        .app_id(crate::APP_ID)
        .icon(icon.clone())
}

pub(super) fn run(
    app: AppHandle,
    inbox: Receiver<UiEvent>,
    data: &Path,
    error: Option<String>,
) -> anyhow::Result<()> {
    let icon = Bitmap::from_png(include_bytes!("../icons/64x64.png"))
        .map_err(|e| anyhow::anyhow!("加载图标失败 {e}"))?;
    let store = preferences::Store::new(data);
    let (prefs, writable, message) = match store.load() {
        Ok(p) => (p, true, error.unwrap_or_default()),
        Err(e) => (
            Preferences::default(),
            false,
            format!("设备列表读取失败，已暂停写入。{e:#}"),
        ),
    };
    let mut cfg = app.state.config.lock().unwrap().clone();
    cfg.password.clear();
    #[cfg(target_os = "macos")]
    let restoring = cfg.share_on_startup;
    #[cfg(not(target_os = "macos"))]
    let restoring = false;
    #[cfg(target_os = "macos")]
    if let Err(error) = crate::platform::platform_info() {
        tracing::warn!(%error, "读取 macOS 权限失败");
    }
    let refresh = std::sync::Arc::new(tokio::sync::Notify::new());
    let poll = refresh.clone();
    let worker = app.clone();
    let task = tokio::spawn(async move {
        #[cfg(target_os = "macos")]
        if restoring {
            let result = commands::server_start(&worker).await;
            worker.post(UiEvent::SharingRestored(result));
        }
        loop {
            let result = async {
                let status = commands::server_status(&worker).await?;
                let links = commands::server_link_status(&worker).await?;
                Ok((status, links))
            }
            .await;
            worker.post(UiEvent::Snapshot(Box::new(result)));
            tokio::select! {_ = tokio::time::sleep(Duration::from_secs(3))=>{},_ = poll.notified()=>{}}
        }
    });
    refresh_audio(app.clone());
    let device = Device {
        video: prefs.defaults.clone(),
        ..Default::default()
    };
    let updater = crate::updates::Updater::start(app.clone(), prefs.automatic_updates);
    let result = cpui::run(
        main_window_options(&icon),
        Desktop {
            app,
            inbox,
            tray: None,
            icon,
            page: 0,
            message,
            pending: restoring,
            #[cfg(target_os = "macos")]
            permission_check: Default::default(),
            store,
            global_keymap: prefs.keymap.clone(),
            device_editor: Default::default(),
            global_editor: Default::default(),
            qr: None,
            prefs,
            writable,
            device,
            updater,
            active_devices: Default::default(),
            audio: Vec::new(),
            cfg,
            address: commands::local_ip().unwrap_or_default(),
            status: Default::default(),
            links: Vec::new(),
            profile: new_profile(),
            addresses: String::new(),
            skill_installed: commands::agent_skill_status().is_ok_and(|s| s.installed),
            refresh,
        },
    );
    task.abort();
    result?;
    Ok(())
}

fn refresh_audio(app: AppHandle) {
    tokio::spawn(async move {
        if let Ok(devices) = commands::list_audio_playback_devices().await {
            app.post(UiEvent::Audio(devices));
        }
    });
}

impl App for Desktop {
    fn close_requested(&mut self, _: Window) -> bool {
        if self.tray.is_none() {
            self.app.quit();
        } else if cfg!(target_os = "macos") {
            // CPUI also asks here for Dock Quit and Cmd+Q. Accept both: a normal
            // close removes only the window and our update keeps the tray alive.
            return true;
        } else {
            self.app.post(UiEvent::Hide);
        }
        false
    }

    fn update(&mut self, control: &mut AppControl<'_>) {
        if self.app.events.waker.set(control.waker()).is_ok() {
            if let Ok(tray) = Tray::new(crate::APP_ID, &self.icon) {
                tray.wake_with(control.waker());
                tray.set_tooltip("VNT Remote");
                tray.set_menu(
                    &TrayMenu::new()
                        .item(TrayItem::new("open", "打开 VNT Remote"))
                        .separator()
                        .item(TrayItem::new("quit", "退出")),
                );
                self.tray = Some(tray);
            }
        }
        if control.reopened() {
            self.app.post(UiEvent::Show);
        }
        if let Some(tray) = &self.tray {
            for event in tray.events() {
                match event {
                    TrayEvent::Menu(id) if id == "quit" => self.app.quit(),
                    TrayEvent::Menu(_) | TrayEvent::Clicked => self.app.post(UiEvent::Show),
                    _ => {}
                }
            }
        }
        while let Ok(event) = self.inbox.try_recv() {
            match event {
                UiEvent::Show => {
                    if control.windows().contains(&Window::MAIN) {
                        control.show_window(Window::MAIN);
                        control.focus_window(Window::MAIN);
                    } else {
                        control.open_window(Window::MAIN, main_window_options(&self.icon));
                    }
                }
                UiEvent::Hide => control.hide_window(Window::MAIN),
                UiEvent::Exit => {
                    control.quit();
                    return;
                }
                UiEvent::Opened(label, id) => {
                    if !id.is_empty() {
                        self.active_devices.insert(label, id.clone());
                        if let Some(d) = self.prefs.devices.iter_mut().find(|d| d.id == id) {
                            d.last_used = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                        }
                    }
                }
                UiEvent::Refresh => self.refresh.notify_one(),
                UiEvent::Snapshot(result) => match *result {
                    Ok((status, profiles)) => {
                        self.links = profiles;
                        self.status = status;
                        let clients = self.app.state.client.lock().unwrap();
                        self.active_devices
                            .retain(|key, _| clients.contains_key(key));
                    }
                    Err(error) => self.message = error,
                },
                UiEvent::Audio(audio) => self.audio = audio,
                #[cfg(target_os = "macos")]
                UiEvent::SharingRestored(result) => {
                    self.pending = false;
                    if let Err(error) = result {
                        tracing::warn!(%error, "启动时未能恢复共享");
                        self.page = 2;
                        self.message = format!("未恢复共享。{error}");
                    }
                }
                UiEvent::Finished(result) => {
                    self.pending = false;
                    self.message = match result {
                        Ok(s) => s,
                        Err(e) => format!("操作失败，{e}"),
                    };
                    self.refresh.notify_one();
                }
                UiEvent::Loaded(cfg) => {
                    self.cfg = *cfg;
                    self.cfg.password.clear();
                }
                UiEvent::Profiles(profiles) => {
                    self.cfg.servers = profiles;
                    self.profile = new_profile();
                    self.addresses.clear();
                }
                UiEvent::Update(status) => {
                    if let Some(updater) = &mut self.updater {
                        updater.status = status;
                    }
                }
                #[cfg(any(windows, target_os = "macos"))]
                UiEvent::Region(region) => {
                    self.cfg.selected_targets.push(CaptureTarget::Region {
                        id: region.id.clone(),
                    });
                    self.cfg.screen_regions.push(region);
                }
                #[cfg(target_os = "macos")]
                UiEvent::MainThread(action) => action(),
            }
        }
    }
    fn ui(&mut self, ui: &mut Ui<'_>) {
        #[cfg(target_os = "macos")]
        if let Some(permission) = self
            .permission_check
            .on_focus(ui.window_focused(), self.pending)
        {
            self.message = permission
                .check_after_return()
                .unwrap_or_else(|error| error);
        }
        ui.set_appearance(match self.prefs.theme.as_str() {
            "light" => cpui::Appearance::Light,
            "dark" => cpui::Appearance::Dark,
            _ => cpui::Appearance::System,
        });
        match ui.file_dialog_outcome("export-logs") {
            Some(cpui::FileDialogOutcome::Chosen([directory])) => {
                self.run_action("正在打包日志…", crate::logging::export(directory.clone()));
            }
            Some(cpui::FileDialogOutcome::Unavailable) => {
                self.message = "无法打开目录选择器".into();
            }
            _ => {}
        }
        ui.column().w_fill().h_fill().p(24).gap(16).children(|ui| {
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.image(&self.icon).size(32, 32);
                ui.heading("VNT Remote");
                ui.spacer();
                ui.text(&self.address).muted();
                ui.badge(if self.status.running {
                    "允许访问本机"
                } else {
                    "本机未共享"
                });
            });
            ui.tabs(
                &mut self.page,
                &[
                    (0, "远程控制"),
                    (1, "常用设备"),
                    (2, "访问本机"),
                    (3, "组网"),
                    (4, "设置"),
                ],
            )
            .line();
            if !self.message.is_empty() {
                ui.text(&self.message);
            }
            ui.scroll()
                .w_fill()
                .h_fill()
                .gap(16)
                .children(|ui| match self.page {
                    0 => self.connection(ui),
                    1 => self.devices(ui),
                    2 => self.host(ui),
                    3 => self.network(ui),
                    _ => self.settings(ui),
                });
        });
    }
}

impl Desktop {
    fn run_action(
        &mut self,
        description: &str,
        action: impl std::future::Future<Output = Result<String, String>> + Send + 'static,
    ) {
        if self.pending {
            return;
        }
        self.pending = true;
        self.message = description.into();
        let app = self.app.clone();
        tokio::spawn(async move {
            app.post(UiEvent::Finished(action.await));
        });
    }

    fn save(&mut self, next: Preferences) -> bool {
        if !self.writable {
            self.message = "请先恢复原设备列表再保存".into();
            return false;
        }
        match self.store.save(&next) {
            Ok(()) => {
                self.prefs = next;
                self.message = "已保存".into();
                true
            }
            Err(error) => {
                self.message = format!("保存失败，{error:#}");
                false
            }
        }
    }

    fn connect(&mut self, ui: &Ui<'_>) {
        let mut params = match self.device.connect(&self.audio) {
            Ok(p) => p,
            Err(error) => {
                self.message = error;
                return;
            }
        };
        let size = ui.window_monitor().map(|m| {
            (
                (m.bounds.w * m.scale).round() as u32,
                (m.bounds.h * m.scale).round() as u32,
            )
        });
        if self.device.keymap.is_none() {
            params.keymap = self.prefs.keymap.clone();
        }
        let id = self.device.id.clone();
        let app = self.app.clone();
        self.run_action("正在打开远程窗口…", async move {
            let label = commands::open_control_window_with_size(&app, params, size).await?;
            app.post(UiEvent::Opened(label, id));
            Ok(String::new())
        });
    }
    fn save_device(&mut self) {
        if let Err(error) = self.device.connect(&self.audio) {
            self.message = error;
            return;
        }
        let mut next = self.prefs.clone();
        let mut device = self.device.clone();
        if device.id.is_empty() {
            device.id = match preferences::new_id() {
                Ok(id) => id,
                Err(e) => {
                    self.message = e;
                    return;
                }
            };
        }
        if device.name.trim().is_empty() {
            device.name = device.addr.clone();
        }
        if let Some(current) = next.devices.iter_mut().find(|d| d.id == device.id) {
            *current = device.clone();
        } else {
            next.devices.push(device.clone());
        }
        if self.save(next) {
            self.device = device;
            self.apply_maps();
        }
    }
    fn connection(&mut self, ui: &mut Ui<'_>) {
        ui.card().gap(13).children(|ui| {
            ui.row().items_center().w_fill().gap(10).children(|ui| {
                ui.heading(if self.device.server_node_id.is_some() {
                    "连接组网设备"
                } else {
                    "连接远程设备"
                });
                ui.spacer();
                if ui.button("新建连接").ghost().clicked() {
                    self.device = Device {
                        video: self.prefs.defaults.clone(),
                        ..Default::default()
                    };
                    self.message.clear();
                }
            });
            ui.row().items_center().w_fill().gap(12).children(|ui| {
                if self.device.server_node_id.is_some() {
                    ui.text(format!("{} · ID {}", self.device.name, self.device.addr));
                } else if ui
                    .text_input(&mut self.device.addr)
                    .placeholder("IP 或主机名，可带端口")
                    .w_fill()
                    .changed()
                {
                    self.device.id.clear();
                }
                let submitted = ui
                    .text_input(&mut self.device.password)
                    .password()
                    .revealable()
                    .placeholder("访问密码")
                    .w(240)
                    .submitted();
                if (ui
                    .button("连接")
                    .primary()
                    .large()
                    .w(106)
                    .disabled(self.pending)
                    .clicked()
                    || submitted)
                    && !self.pending
                {
                    self.connect(ui);
                }
            });
            ui.row().items_center().gap(10).children(|ui| {
                ui.text_input(&mut self.device.name)
                    .placeholder("设备名称")
                    .w(260);
                if ui
                    .button(if self.device.id.is_empty() {
                        "添加到常用设备"
                    } else {
                        "保存设备"
                    })
                    .clicked()
                {
                    self.save_device();
                }
            });
        });
        ui.card().gap(14).children(|ui| {
            ui.heading("连接参数");
            video_options(ui, &mut self.device.video, &self.audio);
            ui.row().gap(10).children(|ui| {
                if ui.button("设为默认参数").clicked() {
                    let mut next = self.prefs.clone();
                    next.defaults = self.device.video.clone();
                    self.save(next);
                }
                if ui.button("恢复默认").ghost().clicked() {
                    self.device.video = self.prefs.defaults.clone();
                }
                if ui.button("刷新音频设备").ghost().clicked() {
                    refresh_audio(self.app.clone());
                }
            });
        });
        self.device_options(ui);
    }
    fn devices(&mut self, ui: &mut Ui<'_>) {
        if self.prefs.devices.is_empty() {
            ui.text("在远程控制页输入地址，选择「添加到常用设备」即可保存。")
                .muted();
        }
        let mut selected = None;
        let mut remove = None;
        for (i, device) in self.prefs.devices.iter().enumerate() {
            ui.card().children(|ui| {
                ui.row().w_fill().items_center().gap(14).children(|ui| {
                    ui.text(&device.name);
                    ui.text(&device.addr).muted();
                    if self.active_devices.values().any(|id| *id == device.id) {
                        ui.badge("远程中");
                    }
                    ui.spacer();
                    if ui.button("编辑").ghost().clicked() {
                        selected = Some((i, false));
                    }
                    if ui.button("移除").ghost().clicked() {
                        remove = Some(i);
                    }
                    if ui.button("连接").primary().disabled(self.pending).clicked() {
                        selected = Some((i, true));
                    }
                })
            });
        }
        if let Some((i, open)) = selected {
            self.device = self.prefs.devices[i].clone();
            if open {
                self.connect(ui);
            } else {
                self.page = 0;
                self.message.clear();
            }
        }
        if let Some(i) = remove {
            let mut next = self.prefs.clone();
            let removed = next.devices.remove(i);
            if self.save(next) && removed.id == self.device.id {
                self.device = Device {
                    video: self.prefs.defaults.clone(),
                    ..Default::default()
                };
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn mac_permissions(&mut self, ui: &mut Ui<'_>) {
        use crate::platform::{self, Permission, PermissionCheck};

        let snapshot = platform::platform_info();
        let info = snapshot.as_ref().ok();
        let scoped = info.is_some_and(|info| info.accessibility_scopes);
        let needs_control = info.is_none_or(|info| !info.accessibility);
        for (permission, label, purpose) in [
            (
                Permission::ScreenRecording,
                "屏幕录制",
                "共享屏幕和系统声音",
            ),
            (
                Permission::Accessibility,
                "辅助功能",
                if scoped {
                    "系统与 App 保护覆盖"
                } else {
                    "允许远端操作键盘和鼠标"
                },
            ),
        ] {
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.text(label);
                ui.text(permission.status(info));
                ui.text(purpose).muted();
                ui.spacer();
                if let Some(action) = permission.request_label(info) {
                    if ui.button(action).disabled(self.pending).clicked() {
                        self.permission_check = PermissionCheck::Requested(permission);
                        self.run_action("正在请求系统授权…", permission.request());
                    }
                }
                if ui.button("打开系统设置").ghost().clicked() {
                    match permission.open_settings() {
                        Ok(()) => {
                            self.permission_check = PermissionCheck::Requested(permission);
                            self.message.clear();
                        }
                        Err(error) => self.message = error,
                    }
                }
            });
        }
        if scoped && needs_control {
            ui.text(
                "在系统设置的主列表点「＋」添加 vnt-remote。整机控制请在添加时选「覆盖系统保护」。",
            )
            .muted();
        }
        ui.row().w_fill().items_center().gap(12).children(|ui| {
            if needs_control || info.is_none_or(|info| !info.screen_recording) {
                if ui.button("在访达中显示应用").clicked() {
                    self.message = platform::reveal_app().err().unwrap_or_default();
                }
                ui.text("从「选取 App…」添加访达中选中的应用。").muted();
            }
            ui.spacer();
            if ui
                .button("刷新权限")
                .ghost()
                .disabled(self.pending)
                .clicked()
            {
                self.permission_check = PermissionCheck::Idle;
                self.message = platform::refresh_permissions().err().unwrap_or_default();
            }
        });
    }

    fn host(&mut self, ui: &mut Ui<'_>) {
        ui.card().gap(12).children(|ui| {
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.heading("允许访问本机");
                ui.text(format!("{}:{}", self.address, self.status.port))
                    .muted();
                ui.spacer();
                let running = self.status.running;
                if ui
                    .button(if running {
                        "停止共享"
                    } else {
                        "保存并开启共享"
                    })
                    .primary()
                    .disabled(self.pending)
                    .clicked()
                {
                    if running {
                        let app = self.app.clone();
                        self.run_action("正在停止共享…", async move {
                            commands::server_stop(&app).await?;
                            Ok("已停止共享".into())
                        });
                    } else {
                        self.save_host(true);
                    }
                }
            });
            if let Some(error) = &self.status.error {
                ui.text(error);
            }
            for session in &self.status.sessions {
                ui.text(format!("已连接  {}", session.peer));
            }
            ui.row().items_center().gap(12).children(|ui| {
                ui.text("端口");
                ui.number_input(&mut self.cfg.port, 1..=65535).w(132);
                ui.text("访问密码");
                let hint = if self.cfg.password_configured {
                    "已设置，留空保留原密码"
                } else {
                    "设置访问密码"
                };
                if ui
                    .text_input(&mut self.cfg.password)
                    .placeholder(hint)
                    .w(255)
                    .password()
                    .revealable()
                    .changed()
                {
                    self.cfg.password_action = if self.cfg.password.is_empty() {
                        PasswordAction::Keep
                    } else {
                        PasswordAction::Set
                    };
                }
                if ui.button("清除密码").ghost().clicked() {
                    self.cfg.password.clear();
                    self.cfg.password_action = PasswordAction::Clear;
                    self.message = "保存后将清除访问密码".into();
                }
            });
            ui.row().gap(20).children(|ui| {
                ui.checkbox(&mut self.cfg.allow_control, "允许键鼠控制");
                ui.checkbox(&mut self.cfg.clipboard, "同步剪贴板")
                    .disabled(!self.cfg.allow_control);
                ui.checkbox(&mut self.cfg.audio, "共享系统声音");
                #[cfg(not(target_os = "macos"))]
                ui.checkbox(&mut self.cfg.hardware_encode, "硬件编码");
                #[cfg(windows)]
                ui.checkbox(&mut self.cfg.capture_border, "采集边框");
            });
            #[cfg(target_os = "macos")]
            {
                let mut auto = self.app.state.config.lock().unwrap().share_on_startup;
                ui.row().items_center().gap(12).children(|ui| {
                    let disabled = self.pending || (!self.status.running && !auto);
                    if ui
                        .checkbox(&mut auto, "启动时自动开启共享")
                        .disabled(disabled)
                        .changed()
                    {
                        let app = self.app.clone();
                        self.run_action("正在保存启动设置…", async move {
                            commands::set_startup_sharing(&app, auto).await?;
                            Ok("启动设置已保存".into())
                        });
                    }
                    ui.text(if self.status.running || auto {
                        "停止共享时会同时关闭此选项。"
                    } else {
                        "请先开启共享。"
                    })
                    .muted();
                });
                self.mac_permissions(ui);
            }
        });
        ui.card().gap(10).children(|ui| {
            ui.heading("共享屏幕");
            ui.row().gap(16).children(|ui|{
                ui.checkbox(&mut self.cfg.virtual_display,"允许虚拟屏").disabled(!self.cfg.allow_control);
                ui.checkbox(&mut self.cfg.exclusive_display,"允许独占虚拟屏").disabled(!self.cfg.allow_control || !self.cfg.virtual_display);
            });
            if cfg!(windows) && !self.status.installed {ui.text("创建虚拟屏需要 Windows 安装版及显示驱动。").muted();}
            #[cfg(target_os="linux")]
            if vnt_linux::wayland(){ui.text("开启共享时，在系统授权窗口中选择屏幕。系统仅提供屏幕共享时，请关闭允许键鼠控制。").muted();}
            for monitor in &self.status.monitors {
                let label=format!("{}   {} × {}",monitor.name,monitor.width,monitor.height);
                target(ui,&mut self.cfg.selected_targets,CaptureTarget::Monitor{name:monitor.name.clone()},&label);
            }
            let mut remove=None;
            for region in &self.cfg.screen_regions {
                ui.row().items_center().gap(12).children(|ui| {
                    target(ui,&mut self.cfg.selected_targets,CaptureTarget::Region{id:region.id.clone()},&format!("{}   {} × {}",region.name,region.width,region.height));
                    if ui.button("移除区域").ghost().clicked(){remove=Some(region.id.clone());}
                });
            }
            if let Some(id)=remove {
                self.cfg.screen_regions.retain(|r|r.id!=id);
                self.cfg.selected_targets.retain(|t|!matches!(t,CaptureTarget::Region{id:key} if key==&id));
            }
            ui.row().gap(12).children(|ui| {
                #[cfg(any(windows,target_os="macos"))]
                if ui.button("选取区域").disabled(self.pending).clicked(){
                    let app=self.app.clone();
                    self.run_action("选择屏幕区域…",async move {
                        if let Some(region)=commands::pick_screen_region(&app).await? {app.post(UiEvent::Region(region));}
                        Ok(String::new())
                    });
                }
                if ui.button("保存被控配置").primary().disabled(self.pending).clicked(){self.save_host(false);}
            });
        });
        self.browser_options(ui);
        if self.status.installed {
            ui.row().items_center().gap(12).children(|ui| {
                ui.text(format!("Windows 服务  {}", self.status.service_state));
                let mut auto = self.status.auto_start;
                if ui
                    .checkbox(&mut auto, "开机启动")
                    .disabled(self.pending)
                    .changed()
                {
                    let app = self.app.clone();
                    self.run_action("正在设置启动类型…", async move {
                        commands::server_set_auto_start(&app.state, auto).await?;
                        Ok("启动类型已更新".into())
                    });
                }
            });
        }
    }
    fn save_host(&mut self, start: bool) {
        let app = self.app.clone();
        let cfg = self.cfg.clone();
        self.run_action("正在保存配置…", async move {
            commands::set_config(&app, cfg).await?;
            let cfg = commands::get_config(&app).await?;
            app.post(UiEvent::Loaded(Box::new(cfg)));
            if start {
                commands::server_start(&app).await?;
                Ok("已开启共享".into())
            } else {
                Ok("已保存被控配置".into())
            }
        });
    }
    fn network(&mut self, ui: &mut Ui<'_>) {
        let mut selected = None;
        for profile in &self.links {
            ui.card().children(|ui| {
                ui.row().items_center().gap(10).children(|ui| {
                    ui.heading(&profile.name);
                    ui.text(format!(
                        "{}  {}",
                        profile.status.phase, profile.status.local_connection_id
                    ))
                    .muted();
                    if ui.button("编辑").ghost().clicked() {
                        if let Some(cfg) =
                            self.cfg.servers.iter().find(|c| c.id == profile.config_id)
                        {
                            self.profile = cfg.clone();
                            self.addresses = cfg.servers.join(", ");
                        }
                    }
                });
                if let Some(error) = &profile.status.error {
                    ui.text(error);
                }
                for device in &profile.status.devices {
                    ui.row().items_center().w_fill().gap(12).children(|ui| {
                        ui.text(&device.name);
                        ui.text(&device.connection_id).muted();
                        ui.spacer();
                        if ui.button("选择设备").clicked() {
                            selected = Some(Device {
                                server_node_id: Some(device.id.clone()),
                                server_config_id: Some(profile.config_id.clone()),
                                server_network_code: (!profile.status.network_code.is_empty())
                                    .then(|| profile.status.network_code.clone()),
                                addr: device.connection_id.clone(),
                                name: device.name.clone(),
                                video: self.prefs.defaults.clone(),
                                ..Default::default()
                            });
                        }
                    });
                }
            });
        }
        if let Some(device) = selected {
            self.device = device;
            self.page = 0;
            self.message.clear();
        }
        ui.card().gap(12).children(|ui| {
            ui.row().items_center().w_fill().gap(12).children(|ui| {
                ui.heading(if self.profile.id.is_empty() {
                    "添加服务端"
                } else {
                    "编辑服务端"
                });
                ui.spacer();
                if ui.button("新建").ghost().clicked() {
                    self.profile = new_profile();
                    self.addresses.clear();
                }
            });
            ui.row().items_center().w_fill().gap(12).children(|ui| {
                ui.text_input(&mut self.profile.name)
                    .placeholder("配置名称")
                    .w(224);
                ui.text_input(&mut self.profile.device_name)
                    .placeholder("本机名称")
                    .w(224);
                ui.checkbox(&mut self.profile.enabled, "启用");
            });
            ui.tabs(
                &mut self.profile.mode,
                &[
                    ("manual".into(), "手动配置"),
                    ("subscription".into(), "订阅"),
                ],
            );
            if self.profile.mode == "subscription" {
                ui.text_input(&mut self.profile.subscription)
                    .w_fill()
                    .placeholder("订阅地址")
                    .password()
                    .revealable();
            } else {
                ui.text_input(&mut self.addresses)
                    .w_fill()
                    .placeholder("服务器地址，多个地址用逗号分隔");
                ui.row().gap(10).w_fill().children(|ui| {
                    ui.text_input(&mut self.profile.network_code)
                        .placeholder("房间编号")
                        .w(175);
                    ui.text_input(&mut self.profile.connection_id)
                        .placeholder("连接 ID")
                        .w(175);
                    ui.text_input(&mut self.profile.encryption_password)
                        .placeholder("加密密码")
                        .password()
                        .revealable()
                        .w(225);
                });
            }
            ui.row().gap(12).children(|ui| {
                if ui
                    .button("保存服务端")
                    .primary()
                    .disabled(self.pending)
                    .clicked()
                {
                    self.save_profile(false);
                }
                if !self.profile.id.is_empty()
                    && ui.button("移除服务端").disabled(self.pending).clicked()
                {
                    self.save_profile(true);
                }
            });
        });
    }
    fn save_profile(&mut self, remove: bool) {
        let app = self.app.clone();
        if self.profile.id.is_empty() {
            self.profile.id = match preferences::new_id() {
                Ok(id) => id,
                Err(e) => {
                    self.message = e;
                    return;
                }
            };
        }
        self.profile.servers = self
            .addresses
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let profile = self.profile.clone();
        self.run_action("正在更新组网配置…", async move {
            if remove {
                commands::server_link_remove(&app, profile.id).await?;
            } else {
                commands::server_link_apply(&app, profile).await?;
            }
            let cfg = commands::get_config(&app).await?;
            app.post(UiEvent::Profiles(cfg.servers));
            Ok("组网配置已更新".into())
        });
    }
    fn settings(&mut self, ui: &mut Ui<'_>) {
        self.keymap_settings(ui);
        ui.card().gap(14).children(|ui| {
            ui.heading("外观");
            let mut theme = self.prefs.theme.clone();
            if ui
                .tabs(
                    &mut theme,
                    &[
                        ("system".into(), "跟随系统"),
                        ("light".into(), "浅色"),
                        ("dark".into(), "深色"),
                    ],
                )
                .changed()
            {
                let mut next = self.prefs.clone();
                next.theme = theme;
                self.save(next);
            }
            ui.separator();
            ui.heading("本机控制");
            if ui
                .checkbox(&mut self.skill_installed, "安装 VNT Remote 控制技能")
                .changed()
            {
                match commands::set_agent_skill_installed(self.skill_installed) {
                    Ok(status) => {
                        self.skill_installed = status.installed;
                        self.message.clear();
                    }
                    Err(e) => {
                        self.skill_installed = !self.skill_installed;
                        self.message = e;
                    }
                }
            }
        });
        ui.card().gap(12).children(|ui| {
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.heading("诊断日志");
                ui.text("保留 3 天，合计最多 100 MiB").muted();
                ui.spacer();
                if ui.button("导出日志").disabled(self.pending).clicked() {
                    ui.show_file_dialog(
                        "export-logs",
                        cpui::FileDialog::open_folder().title("选择日志压缩包的保存目录"),
                    );
                }
            });
        });
        ui.card().gap(12).children(|ui| {
            ui.heading(format!("VNT Remote  {}", env!("CARGO_PKG_VERSION")));
            if crate::config::INSTALLED {
                let mut automatic = self.prefs.automatic_updates;
                if ui
                    .checkbox(&mut automatic, "空闲时自动安装稳定版更新")
                    .changed()
                {
                    let mut next = self.prefs.clone();
                    next.automatic_updates = automatic;
                    if self.save(next) {
                        if let Some(updater) = &self.updater {
                            updater.set_automatic(automatic);
                        }
                    }
                }
            }
            if let Some(updater) = &mut self.updater {
                use crate::updates::Action;
                let label = match updater.status.action {
                    Action::Check => "检查更新",
                    Action::Download => "下载更新",
                    Action::Install => "安装并重启",
                };
                if ui
                    .button(label)
                    .primary()
                    .disabled(updater.status.busy)
                    .clicked()
                {
                    updater.request();
                }
                if !updater.status.message.is_empty() {
                    ui.text(&updater.status.message);
                }
            }
            if ui.button("打开版本发布页").clicked() {
                if let Err(e) = commands::open_release_page() {
                    self.message = e;
                }
            }
        });
        if ui.button("退出 VNT Remote").clicked() {
            self.app.quit();
        }
    }
}

fn target(ui: &mut Ui<'_>, targets: &mut Vec<CaptureTarget>, item: CaptureTarget, label: &str) {
    let mut selected = targets.contains(&item);
    if ui.checkbox(&mut selected, label).changed() {
        if selected {
            targets.push(item);
        } else {
            targets.retain(|s| s != &item);
        }
    }
}

fn video_options(ui: &mut Ui<'_>, v: &mut Video, audio: &[vnt_audio::PlaybackDevice]) {
    ui.row().items_center().gap(12).children(|ui| {
        ui.text("视频编码");
        ui.select(
            &mut v.protocol,
            &[
                ("auto".into(), "自动"),
                ("h264".into(), "H.264"),
                ("hevc".into(), "HEVC"),
                ("av1".into(), "AV1"),
            ],
        )
        .w(120);
        ui.text("被控端编码");
        ui.select(
            &mut v.encoder_mode,
            &[
                ("auto".into(), "自动"),
                ("hardware".into(), "硬件"),
                ("software".into(), "软件"),
            ],
        )
        .w(120);
        #[cfg(any(windows, target_os = "linux"))]
        ui.checkbox(&mut v.hw_decode, "硬件解码");
    });
    ui.row().items_center().gap(12).children(|ui| {
        ui.text("目标帧率");
        ui.select(
            &mut v.fps,
            &[
                (30, "30 fps"),
                (60, "60 fps"),
                (90, "90 fps"),
                (120, "120 fps"),
                (144, "144 fps"),
            ],
        )
        .w(120);
        ui.text("码率上限");
        let mut mbps = v.bitrate_kbps / 1000;
        if ui.number_input(&mut mbps, 1..=500).w(120).changed() {
            v.bitrate_kbps = mbps * 1000;
        }
        ui.text("Mbps").muted();
    });
    ui.row().items_center().gap(12).children(|ui| {
        ui.text("分辨率");
        ui.select(
            &mut v.resolution_mode,
            &[
                ("none".into(), "原始尺寸"),
                ("scale".into(), "缩放画面"),
                ("change".into(), "更改远端分辨率"),
            ],
        )
        .w(162);
        if v.resolution_mode != "none" {
            ui.text_input(&mut v.target_resolution)
                .w(125)
                .placeholder("1920x1080");
            if ui.button("当前屏幕").ghost().clicked() {
                v.target_resolution = "screen".into();
            }
        }
        ui.text("色深");
        ui.select(
            &mut v.color_depth,
            &[(15, "15 位"), (16, "16 位"), (24, "24 位"), (32, "32 位")],
        )
        .w(90);
        #[cfg(not(target_os = "linux"))]
        {
            ui.select(
                &mut v.chroma_sampling,
                &[("420".into(), "4:2:0"), ("444".into(), "4:4:4")],
            )
            .w(98);
            ui.checkbox(&mut v.hdr, "HDR");
        }
    });
    ui.row().gap(18).children(|ui| {
        ui.checkbox(&mut v.clipboard_sync, "同步剪贴板");
        ui.checkbox(&mut v.show_wallpaper, "显示壁纸");
        ui.checkbox(&mut v.drag_full_windows, "拖动时显示窗口内容");
    });
    ui.row().items_center().gap(12).children(|ui| {
        ui.text("鼠标模式");
        ui.select(
            &mut v.mouse_mode,
            &[
                ("absolute".into(), "绝对坐标"),
                ("relative".into(), "相对移动"),
            ],
        )
        .w(120);
        let mut outputs = vec![
            (None, "默认设备".to_owned()),
            (Some("off".to_owned()), "关闭声音".to_owned()),
        ];
        outputs.extend(audio.iter().map(|d| (Some(d.id.clone()), d.name.clone())));
        if let Some(id) = &v.audio_playback_device {
            if !outputs.iter().any(|(value, _)| value.as_ref() == Some(id)) {
                outputs.push((Some(id.clone()), "设备离线，声音已关闭".into()));
            }
        }
        ui.text("声音输出");
        ui.select(&mut v.audio_playback_device, &outputs).w(315);
    });
}
