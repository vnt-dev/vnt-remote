//! Remote desktop windows backed by the platform GPUI renderer.
mod clipboard;
mod details;
#[cfg(target_os = "macos")]
mod file_drop;
mod platform;

use crate::{
    client::{self, ClientSessionInfo, ConnectParams, InputArg, ScreenInputTarget},
    commands::KeyboardCaptureArea,
    keyboard::KeyboardCapture,
    video::VideoSession,
};
use gpui::{prelude::*, *};
use platform::{NativeWindow, PaintGuard, PaintTarget};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use vnt_proto::{control::ControlMessage, pb};
use vnt_render::{
    gpu::{Gpu, WindowPainter},
    Viewport,
};

type Telemetry = Arc<Mutex<HashMap<String, Value>>>;
static TELEMETRY: OnceLock<Mutex<HashMap<String, Telemetry>>> = OnceLock::new();
static DIAGNOSTICS: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
static VISIBILITY: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();

pub(crate) fn visibility() -> HashMap<String, bool> {
    VISIBILITY
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .clone()
}

pub(crate) fn event(label: &str, event: &str, value: &Value) {
    if let Some(record) = TELEMETRY
        .get()
        .and_then(|map| map.lock().unwrap().get(label).cloned())
    {
        record
            .lock()
            .unwrap()
            .insert(event.to_owned(), value.clone());
    }
}

pub(crate) fn diagnostics_snapshot(label: &str) -> Option<Value> {
    DIAGNOSTICS
        .get()
        .and_then(|map| map.lock().unwrap().get(label).cloned())
}

struct Open {
    app: crate::AppHandle,
    label: String,
    params: ConnectParams,
    ready: oneshot::Sender<Result<(), String>>,
}

fn receive_windows(mut rx: mpsc::Receiver<Open>, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(open) = rx.recv().await {
            let Open {
                app,
                label,
                params,
                ready,
            } = open;
            let result = cx
                .update(|cx| create(app, label, params, None, cx))
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
            let _ = ready.send(result);
        }
    })
    .detach();
}

pub(crate) async fn open(
    app: crate::AppHandle,
    label: String,
    params: ConnectParams,
) -> Result<(), String> {
    static RUNTIME: OnceLock<Result<mpsc::Sender<Open>, String>> = OnceLock::new();
    let runtime = RUNTIME
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel(16);
            platform::start(&app, rx)?;
            Ok(tx)
        })
        .as_ref()
        .map_err(Clone::clone)?;
    let (ready, result) = oneshot::channel();
    runtime
        .send(Open {
            app,
            label,
            params,
            ready,
        })
        .await
        .map_err(|_| "GPUI 窗口线程已退出")?;
    result.await.map_err(|_| "GPUI 窗口创建中断")?
}

fn create(
    app: crate::AppHandle,
    label: String,
    params: ConnectParams,
    detached: Option<Detached>,
    cx: &mut App,
) -> Task<anyhow::Result<WindowHandle<Viewer>>> {
    let title = format!("{} · VNT Remote", params.host);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1280.), px(800.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            window_min_size: Some(size(px(800.), px(520.))),
            #[cfg(target_os = "macos")]
            inactive_frame_interval: None,
            #[cfg(target_os = "macos")]
            low_power_frame_interval: None,
            ..Default::default()
        },
        move |window, cx| {
            #[cfg(target_os = "macos")]
            window.set_native_titlebar_visibility(false);
            cx.new(|cx| Viewer::new(app, label, params, detached, window, cx))
        },
    )
}

#[derive(Clone, Copy)]
struct Layout {
    bounds: Bounds<Pixels>,
    scale: f32,
}

#[derive(Default)]
struct VideoPaint {
    gpu: Option<(usize, Arc<Gpu>, WindowPainter)>,
    video: Option<Arc<VideoSession>>,
    stream: u32,
    layout: Option<Layout>,
    viewport: Viewport,
    last_frame: Option<[u64; 5]>,
    submitted: u64,
    embedded_cursor: bool,
    error: Option<String>,
}

fn viewport(layout: Layout, source: (u32, u32), output: (u32, u32), no_upscale: bool) -> Viewport {
    let bounds = layout.bounds;
    // A held frame with old dimensions is only a continuity placeholder.
    // Do not enlarge it to fill the newly sized remote desktop.
    fitted_viewport(
        (f32::from(bounds.origin.x), f32::from(bounds.origin.y)),
        (f32::from(bounds.size.width), f32::from(bounds.size.height)),
        layout.scale,
        source,
        output,
        no_upscale,
    )
}

fn fitted_viewport(
    origin: (f32, f32),
    bounds: (f32, f32),
    scale_factor: f32,
    source: (u32, u32),
    output: (u32, u32),
    no_upscale: bool,
) -> Viewport {
    if source.0 == 0 || source.1 == 0 || output.0 == 0 || output.1 == 0 {
        return Viewport::default();
    }
    let available_width = bounds.0 * scale_factor;
    let available_height = bounds.1 * scale_factor;
    let fit = (available_width / source.0 as f32).min(available_height / source.1 as f32);
    let scale = if no_upscale { fit.min(1.0) } else { fit };
    let width = (source.0 as f32 * scale).round();
    let height = (source.1 as f32 * scale).round();
    let x = (origin.0 * scale_factor + (available_width - width) / 2.).round();
    let y = (origin.1 * scale_factor + (available_height - height) / 2.).round();
    Viewport {
        x: x.max(0.) as u32,
        y: y.max(0.) as u32,
        width: width as u32,
        height: height as u32,
        window_width: output.0,
        window_height: output.1,
        visible: width > 0. && height > 0.,
    }
}

impl VideoPaint {
    fn paint(
        &mut self,
        target: PaintTarget,
        initialize: &mut Option<oneshot::Sender<Result<Arc<Gpu>, String>>>,
    ) -> bool {
        let device = target.device as usize;
        if self
            .gpu
            .as_ref()
            .is_none_or(|(previous, _, _)| *previous != device)
        {
            let new_device = unsafe { platform::borrow_device(&target) }
                .and_then(|gpu| Ok((device, gpu.clone(), WindowPainter::new(gpu)?)));
            match new_device {
                Ok(gpu) => {
                    if let Some(tx) = initialize.take() {
                        let _ = tx.send(Ok(gpu.1.clone()));
                    } else if self.gpu.is_some() {
                        self.error = Some("图形设备已重建，请重新连接".into());
                        self.video = None;
                    }
                    self.gpu = Some(gpu);
                }
                Err(error) => {
                    let error = format!("视频设备初始化失败: {error}");
                    if let Some(tx) = initialize.take() {
                        let _ = tx.send(Err(error.clone()));
                    }
                    self.error = Some(error);
                    return false;
                }
            }
        }
        let (Some(video), Some(layout), Some((_, _, painter))) =
            (&self.video, self.layout, &mut self.gpu)
        else {
            return false;
        };
        let Some(frame) = video.renderer.window_frame(self.stream) else {
            self.viewport = Viewport::default();
            return false;
        };
        let viewport = viewport(
            layout,
            frame.size(),
            (target.width, target.height),
            frame.is_resolution_transition(),
        );
        if !viewport.visible {
            self.viewport = Viewport::default();
            return false;
        }
        match unsafe { frame.paint(painter, target.target, viewport) } {
            Ok(()) => {
                self.viewport = if frame.input_geometry_matches {
                    viewport
                } else {
                    Viewport::default()
                };
                self.embedded_cursor = frame.cursor_embedded;
                let previous = self.last_frame.replace(frame.stamp);
                if !frame.is_held() && previous.is_none_or(|old| old[..4] != frame.stamp[..4]) {
                    self.submitted += 1;
                }
                true
            }
            Err(error) => {
                self.error = Some(format!("提交远程画面失败: {error}"));
                false
            }
        }
    }
}

#[derive(Clone)]
struct Detached {
    owner: String,
    generation: u64,
    stream: u32,
}

struct Viewer {
    app: crate::AppHandle,
    label: String,
    params: ConnectParams,
    detached: Option<Detached>,
    native: Option<NativeWindow>,
    focus: FocusHandle,
    telemetry: Telemetry,
    render: Rc<RefCell<VideoPaint>>,
    _paint_guard: Option<PaintGuard>,
    info: Option<ClientSessionInfo>,
    error: Option<String>,
    connecting: bool,
    details: bool,
    diagnostics: Value,
    diagnostics_error: Option<String>,
    screens_open: bool,
    display_open: bool,
    display_spec: pb::VirtualDisplay,
    display_message: String,
    clipboard_open: bool,
    clipboard_enabled: bool,
    clipboard_message: String,
    toolbar: bool,
    screens: Vec<pb::ScreenInfo>,
    route: Option<ScreenInputTarget>,
    keyboard: Option<KeyboardCapture>,
    #[cfg(target_os = "linux")]
    relative_origin: Option<Point<Pixels>>,
    buttons: u8,
    relative: bool,
    #[cfg(target_os = "macos")]
    relative_pointer: Option<platform::RelativePointer>,
    #[cfg(target_os = "macos")]
    file_drop: Option<file_drop::Status>,
    refresh_at: Instant,
    heartbeat: Instant,
    latest: Option<[u64; 5]>,
    fps: u64,
    previous_submitted: u64,
    minimized: bool,
}

impl Viewer {
    fn new(
        app: crate::AppHandle,
        label: String,
        params: ConnectParams,
        detached: Option<Detached>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (device, first_paint) = oneshot::channel();
        let render = Rc::new(RefCell::new(VideoPaint::default()));
        let paint = render.clone();
        let (native, guard) = match NativeWindow::new(window) {
            Ok(native) => {
                let mut initialize = Some(device);
                let guard = native.register_background(move |target| {
                    paint.borrow_mut().paint(target, &mut initialize)
                });
                (Some(native), Some(guard))
            }
            Err(error) => {
                let _ = device.send(Err(error));
                (None, None)
            }
        };
        window.activate_window();
        let telemetry = detached
            .as_ref()
            .and_then(|screen| TELEMETRY.get()?.lock().unwrap().get(&screen.owner).cloned())
            .unwrap_or_default();
        let minimized = native.as_ref().is_none_or(NativeWindow::minimized);
        TELEMETRY
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(label.clone(), telemetry.clone());
        VISIBILITY
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(label.clone(), minimized);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() {
                view.release();
            }
            cx.notify();
        })
        .detach();
        let connect_app = app.clone();
        let connect_label = label.clone();
        let connect_params = params.clone();
        let existing = detached.clone();
        let (send, connected) = oneshot::channel();
        tokio::task::spawn(async move {
            let result = match first_paint.await {
                Ok(Ok(device)) => {
                    let state = connect_app.state.as_ref();
                    if let Some(screen) = existing {
                        state
                            .client
                            .lock()
                            .unwrap()
                            .get(&screen.owner)
                            .filter(|connection| connection.is_current(screen.generation))
                            .and_then(|connection| connection.info.clone())
                            .ok_or("会话已结束".into())
                    } else {
                        crate::commands::connect_control(
                            &connect_app,
                            &connect_label,
                            connect_params,
                            device,
                        )
                        .await
                    }
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err("远程窗口已关闭".into()),
            };
            let _ = send.send(result);
        });
        cx.spawn(async move |view, cx| {
            if let Ok(result) = connected.await {
                let _ = view.update(cx, |view, cx| {
                    view.connected(result, cx);
                    cx.notify();
                });
            }
        })
        .detach();
        let window_handle = window.window_handle();
        cx.spawn(async move |view, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            match view.update(cx, |view, cx| {
                if view
                    .detached
                    .as_ref()
                    .is_some_and(|screen| !view.screen_exists(screen))
                {
                    return false;
                }
                let changed = view.update_video();
                // Windows may have a stationary pointer across activation, a new
                // stream generation or a screen switch. Do not synthesize motion.
                #[cfg(windows)]
                view.sync_keyboard();
                if changed {
                    cx.notify();
                }
                true
            }) {
                Ok(true) => {}
                Ok(false) => {
                    let _ = window_handle.update(cx, |_, window, _| window.remove_window());
                    break;
                }
                Err(_) => break,
            }
        })
        .detach();
        let display_spec = params
            .virtual_display
            .clone()
            .and_then(|d| d.normalized().ok())
            .unwrap_or_else(|| pb::VirtualDisplay {
                mode: "auto".into(),
                width: 1920,
                height: 1080,
                hz: 60,
                hi_dpi: false,
            });
        Self {
            app,
            label,
            params,
            display_spec,
            display_open: false,
            display_message: String::new(),
            clipboard_open: false,
            clipboard_enabled: false,
            clipboard_message: String::new(),
            detached,
            native,
            focus,
            telemetry,
            render,
            _paint_guard: guard,
            info: None,
            error: None,
            connecting: true,
            details: false,
            diagnostics: Value::Null,
            diagnostics_error: None,
            screens_open: false,
            toolbar: false,
            screens: Vec::new(),
            route: None,
            keyboard: None,
            #[cfg(target_os = "linux")]
            relative_origin: None,
            buttons: 0,
            relative: false,
            #[cfg(target_os = "macos")]
            relative_pointer: None,
            #[cfg(target_os = "macos")]
            file_drop: None,
            refresh_at: Instant::now(),
            heartbeat: Instant::now(),
            latest: None,
            fps: 0,
            previous_submitted: 0,
            minimized,
        }
    }

    fn connection<'a>(
        &self,
        clients: &'a HashMap<String, crate::connections::Connections>,
    ) -> Option<&'a crate::connections::Connections> {
        let owner = self
            .detached
            .as_ref()
            .map_or(&self.label, |screen| &screen.owner);
        clients.get(owner).filter(|connection| {
            self.detached
                .as_ref()
                .is_none_or(|screen| connection.is_current(screen.generation))
        })
    }

    fn screen_exists(&self, screen: &Detached) -> bool {
        let state = self.app.state.as_ref();
        let clients = state.client.lock().unwrap();
        self.connection(&clients)
            .and_then(|connection| connection.handle.as_ref())
            .is_some_and(|handle| {
                !handle.is_closed()
                    && handle
                        .bridge
                        .views
                        .lock()
                        .unwrap()
                        .get(&screen.stream)
                        .is_some_and(|view| view.label == self.label)
            })
    }

    fn needs_screen_activation(&self, stream: u32) -> bool {
        let state = self.app.state.as_ref();
        let clients = state.client.lock().unwrap();
        self.connection(&clients)
            .and_then(|connection| connection.handle.as_ref())
            .is_some_and(|handle| handle.screens.lock().unwrap().active_stream_id != stream)
    }

    fn connected(&mut self, result: Result<ClientSessionInfo, String>, cx: &mut Context<Self>) {
        self.connecting = false;
        match result {
            Ok(info) => {
                let state = self.app.state.as_ref();
                if let Some(connection) = state.client.lock().unwrap().get_mut(&self.label) {
                    connection.error = None;
                }
                let video = self
                    .connection(&state.client.lock().unwrap())
                    .and_then(|connection| connection.video.clone());
                if let Some(video) = video {
                    let mut frames = video.renderer.observe_window_frames();
                    self.render.borrow_mut().video = Some(video);
                    cx.spawn(async move |view, cx| {
                        while frames.changed().await.is_ok() {
                            if view
                                .update(cx, |view, cx| {
                                    if view.update_video() {
                                        cx.notify();
                                    }
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                }
                self.info = Some(info);
                self.error = None;
            }
            Err(error) => {
                let state = self.app.state.as_ref();
                if let Some(connection) = state.client.lock().unwrap().get_mut(&self.label) {
                    connection.fail(connection.generation(), error.clone());
                }
                self.error = Some(error);
            }
        }
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        if self.connecting || self.detached.is_some() {
            return;
        }
        let Some(device) = self
            .render
            .borrow()
            .gpu
            .as_ref()
            .map(|(_, gpu, _)| gpu.clone())
        else {
            return;
        };
        self.release();
        self.render.borrow_mut().video = None;
        self.render.borrow_mut().viewport = Viewport::default();
        self.telemetry.lock().unwrap().clear();
        self.info = None;
        self.clipboard_enabled = false;
        self.clipboard_message.clear();
        self.latest = None;
        self.connecting = true;
        self.error = None;
        let app = self.app.clone();
        let label = self.label.clone();
        let params = self.params.clone();
        let (send, receive) = oneshot::channel();
        tokio::task::spawn(async move {
            let result = crate::commands::connect_control(&app, &label, params, device).await;
            let _ = send.send(result);
        });
        cx.spawn(async move |view, cx| {
            if let Ok(result) = receive.await {
                let _ = view.update(cx, |view, cx| {
                    view.connected(result, cx);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn update_video(&mut self) -> bool {
        let mut changed = false;
        let screen_state = {
            let state = self.app.state.as_ref();
            let clients = state.client.lock().unwrap();
            self.connection(&clients).and_then(|connection| {
                let handle = connection.handle.as_ref()?;
                Some((
                    handle.screens.clone(),
                    handle.visibility.clone(),
                    handle.bridge.views.clone(),
                    handle.is_closed(),
                    handle.clipboard_enabled(),
                    connection.info.as_ref().map(|info| info.clipboard_enabled),
                ))
            })
        };
        if let Some((screens, visibility, views, closed, clipboard_enabled, clipboard_requested)) =
            screen_state
        {
            if self.clipboard_enabled != clipboard_enabled {
                self.clipboard_enabled = clipboard_enabled;
                changed = true;
            }
            if let Some(requested) = clipboard_requested {
                self.params.clipboard_enabled = requested;
            }
            if closed {
                self.release();
                let reason = self
                    .telemetry
                    .lock()
                    .unwrap()
                    .get("client://closed")
                    .and_then(|v| v["reason"].as_str())
                    .unwrap_or("连接已断开")
                    .to_owned();
                changed |= self.error.as_ref() != Some(&reason);
                self.error = Some(reason);
            } else {
                let mut screens = screens.lock().unwrap().clone();
                if screens.display_error != self.display_message {
                    self.display_message.clone_from(&screens.display_error);
                    if !self.display_message.is_empty() {
                        self.display_open = true;
                    }
                    changed = true;
                }
                let views = views.lock().unwrap();
                screens.screens.retain(|s| match &self.detached {
                    Some(screen) => s.stream_id == screen.stream,
                    None => !views.contains_key(&s.stream_id),
                });
                drop(views);
                let active = screens
                    .screens
                    .iter()
                    .find(|s| s.available && s.stream_id == screens.active_stream_id)
                    .or_else(|| screens.screens.iter().find(|s| s.available))
                    .map_or(0, |screen| screen.stream_id);
                let route = screens
                    .screens
                    .iter()
                    .find(|s| s.available && s.stream_id == active)
                    .map(|s| ScreenInputTarget {
                        stream_id: active,
                        generation: s.generation,
                        revision: screens.revision,
                    });
                if self.route.map(route_id) != route.map(route_id) {
                    self.release();
                    self.route = route;
                    let mut render = self.render.borrow_mut();
                    render.stream = active;
                    render.viewport = Viewport::default();
                    visibility
                        .lock()
                        .unwrap()
                        .reports
                        .insert(self.label.clone(), active);
                    changed = true;
                }
                if self.screens != screens.screens {
                    self.screens = screens.screens;
                    changed = true;
                }
            }
        }
        if self.buttons != 0 && self.heartbeat.elapsed() >= Duration::from_millis(250) {
            self.send(InputArg::Heartbeat);
            self.heartbeat = Instant::now();
        }
        let minimized = self.native.as_ref().is_some_and(NativeWindow::minimized);
        if self.minimized != minimized {
            self.minimized = minimized;
            VISIBILITY
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(self.label.clone(), minimized);
            changed = true;
        }
        if minimized {
            return changed;
        }
        let mut render = self.render.borrow_mut();
        let latest = render
            .video
            .as_ref()
            .and_then(|video| video.renderer.window_frame(render.stream))
            .map(|frame| frame.stamp);
        changed |= latest != self.latest;
        self.latest = latest;
        let renderer_error = self.telemetry.lock().unwrap().remove("renderer://error");
        if let Some(error) = render.error.take().or_else(|| {
            renderer_error
                .as_ref()
                .and_then(|value| value["reason"].as_str())
                .map(str::to_owned)
        }) {
            self.error = Some(error);
            changed = true;
        }
        let seconds = self.refresh_at.elapsed().as_secs_f64();
        if seconds >= 0.5 {
            let fps =
                ((render.submitted - self.previous_submitted) as f64 / seconds).round() as u64;
            changed |= fps != self.fps;
            self.fps = fps;
            self.previous_submitted = render.submitted;
            self.refresh_at = Instant::now();
            changed |= self.details;
        }
        drop(render);
        #[cfg(target_os = "macos")]
        if self.file_drop.is_some() {
            changed |= self.refresh_file_drop();
        }
        if seconds >= 0.5 {
            let route = self.diagnostics["traffic"]["route"].clone();
            self.sample_diagnostics();
            changed |= self.diagnostics["traffic"]["route"] != route;
        }
        changed
    }

    fn send(&self, event: InputArg) {
        let Some(route) = self.route else { return };
        if self.info.as_ref().is_none_or(|info| info.view_only) {
            return;
        }
        let loss_tolerant = matches!(
            event,
            InputArg::MouseMove { .. } | InputArg::MouseRelative { .. } | InputArg::Heartbeat
        );
        let state = self.app.state.as_ref();
        let clients = state.client.lock().unwrap();
        let Some(handle) = self.connection(&clients).and_then(|c| c.handle.as_ref()) else {
            return;
        };
        if !handle.control_available()
            || !handle
                .screen_input_enabled
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        if let Ok(event) = event.into_message() {
            if let Some(event) =
                client::screens::input(&handle.screens, event, Some(route_id(route)))
            {
                if matches!(
                    handle.control_tx.try_send(event),
                    Err(mpsc::error::TrySendError::Full(_))
                ) && !loss_tolerant
                {
                    handle.request_input_reset();
                }
            }
        }
    }

    fn release(&mut self) {
        let capture = self.keyboard.take();
        if capture.is_some() || self.buttons != 0 {
            self.send(InputArg::Reset);
        }
        drop(capture);
        self.buttons = 0;
        self.relative = false;
        #[cfg(target_os = "linux")]
        {
            self.relative_origin = None;
        }
        #[cfg(target_os = "macos")]
        {
            self.relative_pointer.take();
            self.file_drop = None;
        }
    }

    fn pointer(&mut self, position: Point<Pixels>, allow_capture: bool) -> bool {
        if self.error.is_some() || self.info.as_ref().is_none_or(|info| info.view_only) {
            return false;
        }
        let (viewport, scale) = {
            let render = self.render.borrow();
            (
                render.viewport,
                render.layout.map_or(1., |layout| layout.scale),
            )
        };
        if !viewport.visible {
            return false;
        }
        let x = (f32::from(position.x) * scale - viewport.x as f32) / viewport.width as f32;
        let y = (f32::from(position.y) * scale - viewport.y as f32) / viewport.height as f32;
        if !self.relative
            && self.buttons == 0
            && (!(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y))
        {
            return false;
        }
        if self.relative || self.render.borrow().embedded_cursor {
            platform::hide_cursor();
        }
        if allow_capture {
            self.sync_keyboard();
        }
        if !self.relative {
            self.send(InputArg::MouseMove {
                x: x.clamp(0., 1.),
                y: y.clamp(0., 1.),
            });
        }
        true
    }

    fn sync_keyboard(&mut self) {
        let viewport = self.render.borrow().viewport;
        if !viewport.visible
            || self.minimized
            || self.connecting
            || self.error.is_some()
            || self.info.as_ref().is_none_or(|info| info.view_only)
            || self.route.is_none()
        {
            self.keyboard.take();
            return;
        }
        let area = KeyboardCaptureArea {
            relative: self.relative,
            left: viewport.x as i32,
            top: viewport.y as i32,
            right: (viewport.x + viewport.width) as i32,
            bottom: (viewport.y + viewport.height) as i32,
        };
        #[cfg(windows)]
        if self.keyboard.as_ref().is_some_and(|k| !k.is_active()) {
            self.keyboard = None;
            self.buttons = 0;
        }
        if let Some(keyboard) = &self.keyboard {
            keyboard.set_area(area);
            return;
        }
        let Some(native) = &self.native else { return };
        #[cfg(windows)]
        if !native.pointer_inside(area) || self.details || self.display_open || self.screens_open {
            return;
        }
        let clients = self.app.state.client.lock().unwrap();
        if let Some(handle) = self.connection(&clients).and_then(|c| c.handle.as_ref()) {
            if !handle.control_available()
                || !handle
                    .screen_input_enabled
                    .load(std::sync::atomic::Ordering::Acquire)
                || self
                    .route
                    .is_none_or(|r| r.stream_id != handle.screens.lock().unwrap().active_stream_id)
            {
                return;
            }
            match native.capture_keyboard(handle, area, self.route) {
                Ok(keyboard) => self.keyboard = Some(keyboard),
                Err(error) => self.error = Some(error),
            }
        }
    }

    fn mouse_button(&mut self, position: Point<Pixels>, button: u8, down: bool) {
        let mask = 1 << button;
        if !down && self.buttons & mask == 0 {
            return;
        }
        if down
            && button == 1
            && self
                .info
                .as_ref()
                .is_some_and(|info| info.mouse_mode == "relative")
            && !self.relative
        {
            if self.pointer(position, false) {
                #[cfg(target_os = "macos")]
                match platform::RelativePointer::capture() {
                    Ok(pointer) => self.relative_pointer = Some(pointer),
                    Err(error) => {
                        self.error = Some(error);
                        return;
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    self.relative_origin = Some(position);
                }
                self.relative = true;
                self.pointer(position, true);
            }
            return;
        }
        if self.pointer(position, true) {
            self.buttons = if down {
                self.buttons | mask
            } else {
                self.buttons & !mask
            };
            self.send(InputArg::MouseButton { button, down });
        }
    }

    fn sas(&mut self, cx: &mut Context<Self>) {
        let state = self.app.state.as_ref();
        let clients = state.client.lock().unwrap();
        if let Some(handle) = self.connection(&clients).and_then(|c| c.handle.as_ref()) {
            if let Err(error) = handle.send_sas() {
                self.error = Some(error);
            }
        }
        cx.notify();
    }

    fn configure_display(&mut self, mode: &str, cx: &mut Context<Self>) {
        self.release();
        let mut spec = self.display_spec.clone();
        spec.mode = mode.to_owned();
        let clients = self.app.state.client.lock().unwrap();
        let result = self
            .connection(&clients)
            .and_then(|c| c.handle.as_ref())
            .ok_or_else(|| "连接已断开".to_owned())
            .and_then(|handle| handle.set_virtual_display(spec));
        drop(clients);
        match result {
            Ok(()) => {
                self.display_open = false;
                self.display_message.clear();
            }
            Err(reason) => self.display_message = reason,
        }
        cx.notify();
    }
    fn display_menu(&self, cx: &mut Context<Self>) -> Div {
        let spec = &self.display_spec;
        let mut panel = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .p_2()
            .bg(rgb(0x151922))
            .child(format!("{} × {} · {} Hz", spec.width, spec.height, spec.hz));
        let initial = self
            .params
            .virtual_display
            .as_ref()
            .map_or((1920, 1080), |d| (d.width, d.height));
        for (i, (name, (width, height))) in [
            ("连接设置", initial),
            ("1080p", (1920, 1080)),
            ("2K", (2560, 1440)),
            ("4K", (3840, 2160)),
            ("21:9", (3440, 1440)),
            ("32:9", (5120, 1440)),
        ]
        .into_iter()
        .enumerate()
        {
            panel = panel.child(control(
                ("display-size", i),
                name,
                cx.listener(move |view, _, _, cx| {
                    view.display_spec.width = width;
                    view.display_spec.height = height;
                    cx.notify();
                }),
            ));
        }
        panel = panel.child(control(
            "rotate",
            "旋转",
            cx.listener(|view, _, _, cx| {
                let spec = &mut view.display_spec;
                std::mem::swap(&mut spec.width, &mut spec.height);
                cx.notify();
            }),
        ));
        for hz in [60, 90, 120, 144] {
            panel = panel.child(control(
                ("display-rate", hz as usize),
                format!("{hz} Hz"),
                cx.listener(move |view, _, _, cx| {
                    view.display_spec.hz = hz;
                    cx.notify();
                }),
            ));
        }
        panel = panel.child(control(
            "display-hidpi",
            if spec.hi_dpi {
                "HiDPI 已开启"
            } else {
                "HiDPI 已关闭"
            },
            cx.listener(|view, _, _, cx| {
                view.display_spec.hi_dpi = !view.display_spec.hi_dpi;
                cx.notify();
            }),
        ));
        for (mode, name) in [
            ("extend", "应用扩展"),
            ("exclusive", "应用独占"),
            ("off", "关闭虚拟屏"),
        ] {
            if mode == "exclusive"
                && !self
                    .info
                    .as_ref()
                    .is_some_and(|info| info.capabilities & vnt_proto::CAP_EXCLUSIVE != 0)
            {
                continue;
            }
            panel = panel.child(control(
                mode,
                name,
                cx.listener(move |view, _, _, cx| view.configure_display(mode, cx)),
            ));
        }
        if let Some(display) = self.screens.iter().find_map(|s| s.virtual_display.as_ref()) {
            panel = panel.child(format!(
                "当前 {} × {} · {} Hz{}",
                display.width,
                display.height,
                display.hz,
                if display.hi_dpi { " · HiDPI" } else { "" }
            ));
        }
        panel.child(self.display_message.clone())
    }
    fn screen_command(&mut self, stream: u32, close: bool, cx: &mut Context<Self>) {
        self.release();
        let state = self.app.state.as_ref();
        let clients = state.client.lock().unwrap();
        if let Some(handle) = self.connection(&clients).and_then(|c| c.handle.as_ref()) {
            let screens = handle.screens.lock().unwrap();
            if !close && screens.active_stream_id == stream {
                self.screens_open = false;
                cx.notify();
                return;
            }
            let revision = screens.revision;
            drop(screens);
            let previous = handle
                .screen_input_enabled
                .swap(false, std::sync::atomic::Ordering::AcqRel);
            if let Err(error) =
                handle
                    .control_tx
                    .try_send(ControlMessage::ScreenCommand(pb::ScreenCommand {
                        virtual_display: None,
                        stream_id: stream,
                        revision,
                        action: i32::from(close),
                    }))
            {
                handle
                    .screen_input_enabled
                    .store(previous, std::sync::atomic::Ordering::Release);
                self.error = Some(error.to_string());
            }
        }
        self.screens_open = false;
        cx.notify();
    }

    fn detach_screen(&mut self, stream: u32, cx: &mut Context<Self>) {
        if self.detached.is_some() || self.screens.len() < 2 {
            return;
        }
        self.release();
        let state = self.app.state.as_ref();
        let clients = state.client.lock().unwrap();
        let Some(connection) = self.connection(&clients) else {
            return;
        };
        let Some(handle) = connection
            .handle
            .as_ref()
            .filter(|handle| handle.control_available())
        else {
            return;
        };
        let id = state
            .next_window
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let label = format!("remote-screen-{id}");
        if let Err(error) = handle.bridge.detach(stream, label.clone()) {
            self.error = Some(error);
            cx.notify();
            return;
        }
        handle.bridge.refresh_views();
        let child = Detached {
            owner: self.label.clone(),
            generation: connection.generation(),
            stream,
        };
        drop(clients);
        self.screens_open = false;
        let app = self.app.clone();
        let params = self.params.clone();
        cx.spawn(async move |view, cx| {
            let result = cx
                .update(|cx| create(app.clone(), label, params, Some(child.clone()), cx))
                .await;
            if let Err(error) = result {
                let state = app.state.as_ref();
                let clients = state.client.lock().unwrap();
                if let Some(handle) = clients
                    .get(&child.owner)
                    .filter(|connection| connection.is_current(child.generation))
                    .and_then(|connection| connection.handle.as_ref())
                {
                    handle.bridge.views.lock().unwrap().remove(&stream);
                }
                drop(clients);
                let _ = view.update(cx, |view, cx| {
                    view.error = Some(error.to_string());
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release();
        self.toolbar = false;
        self.screens_open = false;
        self.details = false;
        window.toggle_fullscreen();
        cx.notify();
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.release();
        if let Some(map) = TELEMETRY.get() {
            map.lock().unwrap().remove(&self.label);
        }
        if let Some(map) = DIAGNOSTICS.get() {
            map.lock().unwrap().remove(&self.label);
        }
        if let Some(map) = VISIBILITY.get() {
            map.lock().unwrap().remove(&self.label);
        }
        let video = self.render.borrow_mut().video.take();
        if let Some(screen) = self.detached.take() {
            close_detached(self.app.clone(), &self.label, screen);
            tokio::task::spawn_blocking(move || drop(video));
            return;
        }
        let state = self.app.state.as_ref();
        state.resolution_notices.lock().unwrap().remove(&self.label);
        let connection = state.client.lock().unwrap().remove(&self.label);
        tokio::task::spawn_blocking(move || {
            drop(connection);
            drop(video);
        });
        self.app.post(crate::UiEvent::Refresh);
    }
}

fn close_detached(app: crate::AppHandle, label: &str, screen: Detached) {
    let state = app.state.as_ref();
    let clients = state.client.lock().unwrap();
    let Some(handle) = clients
        .get(&screen.owner)
        .filter(|connection| connection.is_current(screen.generation))
        .and_then(|connection| connection.handle.as_ref())
    else {
        return;
    };
    let owns = handle
        .bridge
        .views
        .lock()
        .unwrap()
        .get(&screen.stream)
        .is_some_and(|view| view.label == label);
    if !owns {
        return;
    }
    handle.bridge.close_view(screen.stream);
    drop(clients);
    tokio::task::spawn(async move {
        loop {
            {
                let state = app.state.as_ref();
                let clients = state.client.lock().unwrap();
                let Some(handle) = clients
                    .get(&screen.owner)
                    .filter(|connection| connection.is_current(screen.generation))
                    .and_then(|connection| connection.handle.as_ref())
                else {
                    break;
                };
                let screens = handle.screens.lock().unwrap();
                if handle.is_closed()
                    || !screens.screens.iter().any(|s| s.stream_id == screen.stream)
                {
                    break;
                }
                if handle.control_available() {
                    let _ = handle.control_tx.try_send(ControlMessage::ScreenCommand(
                        pb::ScreenCommand {
                            virtual_display: None,
                            stream_id: screen.stream,
                            revision: screens.revision,
                            action: 1,
                        },
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

fn route_id(route: ScreenInputTarget) -> (u32, u32, u64) {
    (route.stream_id, route.generation, route.revision)
}

fn control(
    id: impl Into<ElementId>,
    content: impl IntoElement,
    action: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(0x26303e)))
        .child(content)
        .on_click(action)
}

fn maximize_icon(maximized: bool) -> Div {
    let outline = rgb(0xeaf0fa);
    let icon = div().relative().size(px(12.));
    if maximized {
        icon.child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .size(px(9.))
                .border_t_1()
                .border_r_1()
                .border_color(outline),
        )
        .child(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .size(px(9.))
                .border_1()
                .border_color(outline),
        )
    } else {
        icon.flex()
            .items_center()
            .justify_center()
            .child(div().size(px(10.)).border_1().border_color(outline))
    }
}

fn caption(area: Div, fullscreen: bool) -> Div {
    if fullscreen {
        return area;
    }
    #[cfg(windows)]
    let area = area.window_control_area(WindowControlArea::Drag);
    #[cfg(unix)]
    let area = area.on_mouse_down(MouseButton::Left, |event, window, _| {
        if event.click_count == 1 {
            window.start_window_move();
        } else if event.click_count == 2 {
            window.zoom_window();
        }
    });
    area
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fullscreen = window.is_fullscreen();
        let maximized = window.is_maximized();
        let render = self.render.clone();
        let has_frame = self.latest.is_some();
        let toolbar = !fullscreen
            || self.toolbar
            || self.details
            || self.screens_open
            || self.display_open
            || self.error.is_some()
            || self.connecting;
        let selected = self
            .route
            .and_then(|route| self.screens.iter().find(|s| s.stream_id == route.stream_id));
        let screen_name = selected
            .map(|screen| screen.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("屏幕");
        let format = selected
            .map(|screen| {
                format!(
                    "{} · {} · {} · {} fps",
                    vnt_proto::Codec::from_proto(screen.codec())
                        .map(|codec| codec.as_str().to_uppercase())
                        .unwrap_or_default(),
                    if screen.hardware {
                        "硬件编码"
                    } else {
                        "软件编码"
                    },
                    details::video_format(screen.video_format),
                    self.fps
                )
            })
            .unwrap_or_default();
        let stats = self.telemetry.lock().unwrap();
        let rtt = stats
            .get("client://stats")
            .and_then(|value| value["rttMs"].as_u64())
            .map(|ms| format!("RTT {ms} ms"))
            .unwrap_or_default();
        let traffic = stats.get("client://traffic").cloned().unwrap_or_default();
        drop(stats);
        let transport = self
            .info
            .as_ref()
            .map(|info| details::transport_label(info.transport, &traffic));
        let throughput = ["downloadBytesPerSecond", "uploadBytesPerSecond"]
            .map(|key| traffic[key].as_f64().unwrap_or(0.) / 1024.);
        let top = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_2()
            .h(px(36.))
            .bg(rgb(0x151922))
            .child(
                caption(
                    div().h_full().flex().items_center().gap_2().px_1(),
                    fullscreen,
                )
                .child(div().text_color(rgb(0x62bbff)).child("V"))
                .child(self.params.host.clone()),
            )
            .child(control(
                "screens",
                format!("{screen_name} ▾"),
                cx.listener(|view, _, _, cx| {
                    view.screens_open = !view.screens_open;
                    view.display_open = false;
                    view.clipboard_open = false;
                    cx.notify();
                }),
            ))
            .when(
                self.detached.is_none()
                    && self.info.as_ref().is_some_and(|i| {
                        !i.view_only && i.capabilities & vnt_proto::CAP_VIRTUAL != 0
                    }),
                |bar| {
                    bar.child(control(
                        "display",
                        "虚拟屏 ▾",
                        cx.listener(|view, _, _, cx| {
                            view.release();
                            view.screens_open = false;
                            view.clipboard_open = false;
                            view.display_open = !view.display_open;
                            if view.display_open {
                                if let Some(current) =
                                    view.screens.iter().find_map(|s| s.virtual_display.as_ref())
                                {
                                    view.display_spec.clone_from(current);
                                }
                            }
                            cx.notify();
                        }),
                    ))
                },
            )
            .when(self.info.is_some(), |bar| {
                bar.child(control(
                    "clipboard",
                    if self.clipboard_enabled {
                        "剪贴板：开 ▾"
                    } else {
                        "剪贴板：关 ▾"
                    },
                    cx.listener(|view, _, _, cx| {
                        view.release();
                        view.screens_open = false;
                        view.display_open = false;
                        view.clipboard_open = !view.clipboard_open;
                        cx.notify();
                    }),
                ))
            })
            .child(
                caption(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap_2(),
                    fullscreen,
                )
                .text_color(rgb(0xbac5d6))
                .when_some(transport, |bar, label| {
                    bar.child(div().flex_shrink_0().text_color(rgb(0xe1e9f4)).child(label))
                })
                .child(format)
                .when(self.info.is_some(), |metrics| {
                    metrics.child(format!(
                        "↓ {:.0} KB/s   ↑ {:.0} KB/s",
                        throughput[0], throughput[1]
                    ))
                })
                .child(rtt),
            )
            .when(
                self.info
                    .as_ref()
                    .is_some_and(|i| !i.view_only && i.host_edition == "installed"),
                |top| {
                    top.child(control(
                        "sas",
                        "Ctrl+Alt+Del",
                        cx.listener(|view, _, _, cx| view.sas(cx)),
                    ))
                },
            )
            .child(control(
                "details",
                "详情",
                cx.listener(|view, _, _, cx| {
                    view.release();
                    view.details = !view.details;
                    if view.details {
                        view.sample_diagnostics();
                    }
                    cx.notify();
                }),
            ))
            .child(control(
                "fullscreen",
                if fullscreen { "退出全屏" } else { "全屏" },
                cx.listener(|view, _, window, cx| view.toggle_fullscreen(window, cx)),
            ))
            .when(!fullscreen, |top| {
                top.child(control("minimize", "−", |_, window, _| {
                    window.minimize_window()
                }))
                .child(control(
                    "maximize",
                    maximize_icon(maximized),
                    cx.listener(|view, _, window, _| {
                        if let Some(native) = &view.native {
                            native.toggle_maximized(window);
                        }
                    }),
                ))
            })
            .child(control("close", "×", |_, window, _| {
                window.remove_window()
            }));

        let mut screen_list = div().flex().flex_wrap().gap_2().p_2().bg(rgb(0x151922));
        for screen in self.screens.iter().filter(|screen| screen.available) {
            let stream = screen.stream_id;
            screen_list = screen_list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id(("screen", stream as usize))
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .hover(|s| s.bg(rgb(0x26303e)))
                            .child(format!(
                                "{} · {}×{}",
                                screen.name, screen.width, screen.height
                            ))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.screen_command(stream, false, cx)
                            })),
                    )
                    .when(self.detached.is_none() && self.screens.len() > 1, |row| {
                        row.child(control(
                            ("detach", stream as usize),
                            "独立窗口",
                            cx.listener(move |view, _, _, cx| view.detach_screen(stream, cx)),
                        ))
                        .child(control(
                            ("stop-screen", stream as usize),
                            "关闭屏幕",
                            cx.listener(move |view, _, _, cx| {
                                view.screen_command(stream, true, cx)
                            }),
                        ))
                    }),
            );
        }

        let resolution_transition = {
            let render = self.render.borrow();
            render
                .video
                .as_ref()
                .and_then(|video| video.renderer.window_frame(render.stream))
                .is_some_and(|frame| frame.is_resolution_transition())
        };
        let status = self.error.clone().or_else(|| {
            if resolution_transition {
                Some("正在切换分辨率…".to_owned())
            } else if !has_frame {
                Some(if self.connecting {
                    "正在连接…".to_owned()
                } else {
                    "正在等待远程桌面…".to_owned()
                })
            } else {
                None
            }
        });
        let mut stage = div()
            .id("remote-video")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, window, _| {
                        render.borrow_mut().layout = Some(Layout {
                            bounds,
                            scale: window.scale_factor(),
                        });
                    },
                    |_, _, _, _| {},
                )
                .size_full(),
            )
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, _cx| {
                // GPUI synthesizes mouse moves while Finder owns the drag.
                #[cfg(target_os = "macos")]
                if _cx.has_active_drag() {
                    return;
                }
                view.pointer(event.position, true);
                #[cfg(target_os = "linux")]
                if let Some(origin) = view.relative_origin {
                    let scale = view
                        .render
                        .borrow()
                        .layout
                        .map_or(1., |layout| layout.scale);
                    view.send(InputArg::MouseRelative {
                        total_x: (f32::from(event.position.x - origin.x) * scale).round() as i64,
                        total_y: (f32::from(event.position.y - origin.y) * scale).round() as i64,
                    });
                }
                #[cfg(target_os = "macos")]
                if let Some(movement) = view
                    .relative_pointer
                    .as_mut()
                    .map(platform::RelativePointer::moved)
                {
                    view.send(movement);
                }
            }))
            .on_scroll(cx.listener(|view, event: &ScrollEvent, _, _| {
                if view.pointer(event.position, true) {
                    let delta = match event.delta {
                        ScrollDelta::Pixels(delta) => {
                            point(f32::from(delta.x) / 120., f32::from(delta.y) / 120.)
                        }
                        ScrollDelta::Lines(delta) => delta,
                    };
                    view.send(InputArg::Wheel {
                        dx: -delta.x,
                        dy: delta.y,
                    });
                }
            }));
        #[cfg(target_os = "macos")]
        {
            stage = stage.on_drop(cx.listener(Self::drop_files));
            if let Some(status) = &self.file_drop {
                stage = stage.child(
                    div()
                        .absolute()
                        .bottom(px(16.))
                        .left(px(16.))
                        .max_w_full()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(rgba(0x151922eb))
                        .child(status.message().to_owned()),
                );
            }
        }
        for (button, number) in [
            (MouseButton::Left, 1),
            (MouseButton::Right, 2),
            (MouseButton::Middle, 3),
        ] {
            stage = stage
                .on_mouse_down(
                    button,
                    cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                        if let Some(route) = view
                            .route
                            .filter(|route| view.needs_screen_activation(route.stream_id))
                        {
                            view.screen_command(route.stream_id, false, cx);
                        } else {
                            view.mouse_button(event.position, number, true);
                        }
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    button,
                    cx.listener(move |view, event: &MouseUpEvent, _, _| {
                        view.mouse_button(event.position, number, false)
                    }),
                )
                .on_mouse_up_out(
                    button,
                    cx.listener(move |view, event: &MouseUpEvent, _, _| {
                        view.mouse_button(event.position, number, false)
                    }),
                );
        }
        let panel = div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .when(fullscreen, |panel| {
                #[cfg(target_os = "macos")]
                let panel = panel.occlude();
                panel.absolute().top_0().left_0().right_0()
            })
            .when(toolbar, |panel| panel.child(top))
            .when(self.screens_open, |panel| panel.child(screen_list))
            .when(self.display_open, |panel| {
                panel.child(self.display_menu(cx))
            })
            .when(self.clipboard_open, |panel| {
                panel.child(self.clipboard_menu(cx))
            });
        let contents = if fullscreen {
            [stage.into_any_element(), panel.into_any_element()]
        } else {
            [panel.into_any_element(), stage.into_any_element()]
        };
        div()
            .id("vnt-remote")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .text_size(px(13.))
            .text_color(rgb(0xeaf0fa))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "f11" if !event.is_held => view.toggle_fullscreen(window, cx),
                    "escape" if view.relative => {
                        view.release();
                        cx.notify();
                    }
                    "escape" if view.clipboard_open || view.screens_open || view.display_open => {
                        view.clipboard_open = false;
                        view.screens_open = false;
                        view.display_open = false;
                        cx.notify();
                    }
                    _ => {}
                }
            }))
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, window, cx| {
                if window.is_fullscreen() {
                    let y = f32::from(event.position.y);
                    let menu_open = view.screens_open || view.display_open || view.clipboard_open;
                    let show = y < 8. || (view.toolbar && (menu_open || y < 54.));
                    if view.toolbar != show {
                        view.toolbar = show;
                        cx.notify();
                    }
                }
            }))
            .children(contents)
            .when(self.details, |root| {
                root.child(self.details_panel(window, cx))
            })
            .when_some(status, |root, status| {
                root.child(
                    div()
                        .absolute()
                        .top_1_2()
                        .left_0()
                        .right_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(status)
                        .when(
                            self.error.is_some() && !self.connecting && self.detached.is_none(),
                            |message| {
                                message.child(control(
                                    "reconnect",
                                    "重新连接",
                                    cx.listener(|view, _, _, cx| view.reconnect(cx)),
                                ))
                            },
                        ),
                )
            })
    }
}

#[cfg(test)]
mod viewport_tests {
    use super::fitted_viewport;
    use vnt_render::Viewport;

    #[test]
    fn held_lower_resolution_frame_is_centered_at_native_pixel_scale() {
        let viewport =
            fitted_viewport((0., 0.), (1280., 720.), 2., (1280, 720), (2560, 1440), true);

        assert_eq!(
            viewport,
            Viewport {
                x: 640,
                y: 360,
                width: 1280,
                height: 720,
                window_width: 2560,
                window_height: 1440,
                visible: true,
            }
        );
    }

    #[test]
    fn held_higher_resolution_frame_is_reduced_only_to_fit() {
        let viewport = fitted_viewport(
            (0., 0.),
            (1280., 720.),
            2.,
            (3840, 2160),
            (2560, 1440),
            true,
        );

        assert_eq!((viewport.width, viewport.height), (2560, 1440));
        assert_eq!((viewport.x, viewport.y), (0, 0));
    }

    #[test]
    fn active_frame_can_continue_to_fill_the_viewport() {
        let viewport = fitted_viewport(
            (0., 0.),
            (1280., 720.),
            2.,
            (1280, 720),
            (2560, 1440),
            false,
        );

        assert_eq!((viewport.width, viewport.height), (2560, 1440));
        assert!(viewport.visible);
    }
}
