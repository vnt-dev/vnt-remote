//! Remote desktop windows backed by the platform GPUI renderer.
mod details;
mod platform;

use crate::{
    client::{self, ClientSessionInfo, ConnectParams, InputArg, ScreenInputTarget},
    commands::KeyboardCaptureArea,
    keyboard::KeyboardCapture,
    video::VideoSession,
    AppState,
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
use tauri::{Emitter, Manager};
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
    app: tauri::AppHandle,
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
    app: tauri::AppHandle,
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
    app: tauri::AppHandle,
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

fn viewport(layout: Layout, source: (u32, u32), output: (u32, u32)) -> Viewport {
    let bounds = layout.bounds;
    let scale = (f32::from(bounds.size.width) / source.0 as f32)
        .min(f32::from(bounds.size.height) / source.1 as f32)
        * layout.scale;
    let width = (source.0 as f32 * scale).round();
    let height = (source.1 as f32 * scale).round();
    let x = (f32::from(bounds.origin.x) * layout.scale
        + (f32::from(bounds.size.width) * layout.scale - width) / 2.)
        .round();
    let y = (f32::from(bounds.origin.y) * layout.scale
        + (f32::from(bounds.size.height) * layout.scale - height) / 2.)
        .round();
    Viewport {
        x: x as u32,
        y: y as u32,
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
        let viewport = viewport(layout, frame.size(), (target.width, target.height));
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
    app: tauri::AppHandle,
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
    toolbar: bool,
    screens: Vec<pb::ScreenInfo>,
    route: Option<ScreenInputTarget>,
    keyboard: Option<KeyboardCapture>,
    buttons: u8,
    relative: bool,
    #[cfg(target_os = "macos")]
    relative_pointer: Option<platform::RelativePointer>,
    refresh_at: Instant,
    heartbeat: Instant,
    latest: Option<[u64; 5]>,
    fps: u64,
    previous_submitted: u64,
    minimized: bool,
}

impl Viewer {
    fn new(
        app: tauri::AppHandle,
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
        tauri::async_runtime::spawn(async move {
            let result = match first_paint.await {
                Ok(Ok(device)) => {
                    let state = connect_app.state::<AppState>();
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
                            connect_app.clone(),
                            &state,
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
                if view.update_video() {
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
        Self {
            app,
            label,
            params,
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
            buttons: 0,
            relative: false,
            #[cfg(target_os = "macos")]
            relative_pointer: None,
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
        let state = self.app.state::<AppState>();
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
        let state = self.app.state::<AppState>();
        let clients = state.client.lock().unwrap();
        self.connection(&clients)
            .and_then(|connection| connection.handle.as_ref())
            .is_some_and(|handle| handle.screens.lock().unwrap().active_stream_id != stream)
    }

    fn connected(&mut self, result: Result<ClientSessionInfo, String>, cx: &mut Context<Self>) {
        self.connecting = false;
        match result {
            Ok(info) => {
                let state = self.app.state::<AppState>();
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
                let state = self.app.state::<AppState>();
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
        self.telemetry.lock().unwrap().clear();
        self.latest = None;
        self.connecting = true;
        self.error = None;
        let app = self.app.clone();
        let label = self.label.clone();
        let params = self.params.clone();
        let (send, receive) = oneshot::channel();
        tauri::async_runtime::spawn(async move {
            let result = crate::commands::connect_control(
                app.clone(),
                &app.state::<AppState>(),
                &label,
                params,
                device,
            )
            .await;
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
            let state = self.app.state::<AppState>();
            let clients = state.client.lock().unwrap();
            self.connection(&clients)
                .and_then(|c| c.handle.as_ref())
                .map(|handle| {
                    (
                        handle.screens.clone(),
                        handle.visibility.clone(),
                        handle.bridge.views.clone(),
                        handle.is_closed(),
                    )
                })
        };
        if let Some((screens, visibility, views, closed)) = screen_state {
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
                if self.route.map(route_id) != route.map(route_id)
                    || self.screens != screens.screens
                {
                    self.release();
                    self.screens.clone_from(&screens.screens);
                    self.route = route;
                    self.render.borrow_mut().stream = active;
                    visibility
                        .lock()
                        .unwrap()
                        .reports
                        .insert(self.label.clone(), active);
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
        if seconds >= 0.5 {
            self.sample_diagnostics();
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
        let state = self.app.state::<AppState>();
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
                if handle.control_tx.try_send(event).is_err() && !loss_tolerant {
                    handle.end("输入通道已断开");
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
        #[cfg(target_os = "macos")]
        self.relative_pointer.take();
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
            let area = KeyboardCaptureArea {
                relative: self.relative,
                left: viewport.x as i32,
                top: viewport.y as i32,
                right: (viewport.x + viewport.width) as i32,
                bottom: (viewport.y + viewport.height) as i32,
            };
            if let Some(keyboard) = self.keyboard.as_ref() {
                keyboard.set_area(area);
            } else {
                let state = self.app.state::<AppState>();
                let clients = state.client.lock().unwrap();
                if let Some((native, handle)) = self.native.as_ref().zip(
                    self.connection(&clients)
                        .and_then(|c| c.handle.as_ref())
                        .filter(|h| h.control_available()),
                ) {
                    match native.capture_keyboard(handle, area, self.route) {
                        Ok(keyboard) => self.keyboard = Some(keyboard),
                        Err(error) => self.error = Some(error),
                    }
                }
            }
        }
        if !self.relative {
            self.send(InputArg::MouseMove {
                x: x.clamp(0., 1.),
                y: y.clamp(0., 1.),
            });
        }
        true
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
        let state = self.app.state::<AppState>();
        let clients = state.client.lock().unwrap();
        if let Some(handle) = self.connection(&clients).and_then(|c| c.handle.as_ref()) {
            if let Err(error) = handle.send_sas() {
                self.error = Some(error);
            }
        }
        cx.notify();
    }

    fn screen_command(&mut self, stream: u32, close: bool, cx: &mut Context<Self>) {
        self.release();
        let state = self.app.state::<AppState>();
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
        let state = self.app.state::<AppState>();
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
                let state = app.state::<AppState>();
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
            tauri::async_runtime::spawn_blocking(move || drop(video));
            return;
        }
        let state = self.app.state::<AppState>();
        state.resolution_notices.lock().unwrap().remove(&self.label);
        let connection = state.client.lock().unwrap().remove(&self.label);
        tauri::async_runtime::spawn_blocking(move || {
            drop(connection);
            drop(video);
        });
        let _ = self.app.emit("remote://closed", &self.label);
    }
}

fn close_detached(app: tauri::AppHandle, label: &str, screen: Detached) {
    let state = app.state::<AppState>();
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
    tauri::async_runtime::spawn(async move {
        loop {
            {
                let state = app.state::<AppState>();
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
    #[cfg(target_os = "macos")]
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
                    cx.notify();
                }),
            ))
            .child(
                caption(
                    div().flex_1().h_full().flex().items_center().gap_2(),
                    fullscreen,
                )
                .text_color(rgb(0xbac5d6))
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

        let status = self.error.clone().or_else(|| {
            (!has_frame).then(|| {
                if self.connecting {
                    "正在连接…".to_owned()
                } else {
                    "正在等待远程桌面…".to_owned()
                }
            })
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
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, _, _| {
                view.pointer(event.position, true);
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
                panel.absolute().top_0().left_0().right_0()
            })
            .when(toolbar, |panel| panel.child(top))
            .when(self.screens_open, |panel| panel.child(screen_list));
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
                    _ => {}
                }
            }))
            .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, window, cx| {
                if window.is_fullscreen() {
                    let y = f32::from(event.position.y);
                    let show = y < 8. || (view.toolbar && y < 54.);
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
