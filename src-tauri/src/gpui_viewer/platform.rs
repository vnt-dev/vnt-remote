use super::{receive_windows, Open};
use crate::{
    client::{ClientHandle, ScreenInputTarget},
    commands::KeyboardCaptureArea,
    keyboard::KeyboardCapture,
};
use gpui::{Application, QuitMode, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{ffi::c_void, rc::Rc, sync::Arc};
use tokio::sync::mpsc;
use vnt_render::gpu::{Gpu, WindowTarget};

pub(super) struct PaintTarget {
    pub device: *mut c_void,
    #[cfg(target_os = "macos")]
    pub command_queue: *mut c_void,
    pub target: WindowTarget,
    pub width: u32,
    pub height: u32,
}

#[cfg(windows)]
mod native {
    use super::*;
    use gpui_platform_windows::WindowsPlatform;
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{IsIconic, SetCursor, ShowWindowAsync, SW_RESTORE},
    };

    pub(crate) use gpui_renderer_d3d11::BackgroundPaintGuard as PaintGuard;

    pub(crate) fn start(_: &tauri::AppHandle, rx: mpsc::Receiver<Open>) -> Result<(), String> {
        std::thread::Builder::new()
            .name("vnt-gpui".into())
            .spawn(move || {
                // The remote session uses GPUI's opaque HWND flip swapchain.
                std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1");
                match WindowsPlatform::new(false) {
                    Ok(platform) => Application::with_platform(Rc::new(platform))
                        .with_quit_mode(QuitMode::Explicit)
                        .run(move |cx| receive_windows(rx, cx)),
                    Err(error) => tracing::error!(%error, "GPUI platform initialization failed"),
                }
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub(crate) struct NativeWindow(usize);

    impl NativeWindow {
        pub(crate) fn new(window: &Window) -> Result<Self, String> {
            match HasWindowHandle::window_handle(window)
                .map_err(|error| error.to_string())?
                .as_raw()
            {
                RawWindowHandle::Win32(handle) => Ok(Self(handle.hwnd.get() as usize)),
                _ => Err("获取远控窗口句柄失败".into()),
            }
        }

        pub(crate) fn register_background(
            &self,
            mut paint: impl FnMut(PaintTarget) -> bool + 'static,
        ) -> PaintGuard {
            gpui_renderer_d3d11::paint_window_background(self.0, move |target| {
                paint(PaintTarget {
                    device: target.device,
                    target: WindowTarget {
                        render_target: target.render_target,
                    },
                    width: target.width,
                    height: target.height,
                });
            })
        }

        pub(crate) fn minimized(&self) -> bool {
            unsafe { IsIconic(HWND(self.0 as *mut _)).as_bool() }
        }

        pub(crate) fn toggle_maximized(&self, window: &Window) {
            if window.is_maximized() {
                let _ = unsafe { ShowWindowAsync(HWND(self.0 as *mut _), SW_RESTORE) };
            } else {
                window.zoom_window();
            }
        }

        pub(crate) fn capture_keyboard(
            &self,
            handle: &ClientHandle,
            area: KeyboardCaptureArea,
            route: Option<ScreenInputTarget>,
        ) -> Result<KeyboardCapture, String> {
            handle.capture_keyboard(HWND(self.0 as *mut _), area, route)
        }
    }

    pub(crate) unsafe fn borrow_device(target: &PaintTarget) -> anyhow::Result<Arc<Gpu>> {
        unsafe { Gpu::from_d3d11(target.device) }
    }

    pub(crate) fn hide_cursor() {
        unsafe { SetCursor(None) };
    }
}

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use gpui::ApplicationHandle;
    use gpui_platform_apple::metal_renderer::paint_window_background;
    use gpui_platform_macos::MacPlatform;
    use objc2::{
        class, msg_send,
        runtime::{AnyObject, Bool},
    };
    use std::cell::OnceCell;

    pub(crate) use gpui_platform_apple::metal_renderer::BackgroundPaintGuard as PaintGuard;

    thread_local! {
        static RUNTIME: OnceCell<ApplicationHandle> = const { OnceCell::new() };
    }

    pub(crate) fn start(app: &tauri::AppHandle, rx: mpsc::Receiver<Open>) -> Result<(), String> {
        app.run_on_main_thread(move || {
            let platform = Rc::new(MacPlatform::new_embedded());
            let runtime = Application::with_platform(platform)
                .with_quit_mode(QuitMode::Explicit)
                .run_embedded(move |cx| receive_windows(rx, cx));
            RUNTIME.with(|slot| {
                let _ = slot.set(runtime);
            });
        })
        .map_err(|error| error.to_string())
    }

    pub(crate) struct NativeWindow {
        window: *mut AnyObject,
        layer: usize,
    }

    impl NativeWindow {
        pub(crate) fn new(window: &Window) -> Result<Self, String> {
            let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window)
                .map_err(|error| error.to_string())?
                .as_raw()
            else {
                return Err("获取远控窗口句柄失败".into());
            };
            // GPUI owns the NSView and its Metal backing layer for the window's lifetime.
            let (window, layer): (*mut AnyObject, *mut AnyObject) = unsafe {
                let view = handle.ns_view.as_ptr().cast::<AnyObject>();
                (msg_send![view, window], msg_send![view, layer])
            };
            if window.is_null() || layer.is_null() {
                return Err("获取远控窗口的 Metal 表面失败".into());
            }
            Ok(Self {
                window,
                layer: layer as usize,
            })
        }

        pub(crate) fn register_background(
            &self,
            mut paint: impl FnMut(PaintTarget) -> bool + 'static,
        ) -> PaintGuard {
            paint_window_background(self.layer, move |target| {
                paint(PaintTarget {
                    device: target.device,
                    command_queue: target.command_queue,
                    target: WindowTarget {
                        command_buffer: target.command_buffer,
                        texture: target.texture,
                    },
                    width: target.width,
                    height: target.height,
                })
            })
        }

        pub(crate) fn minimized(&self) -> bool {
            let visible: Bool = unsafe { msg_send![self.window, isVisible] };
            let minimized: Bool = unsafe { msg_send![self.window, isMiniaturized] };
            !visible.as_bool() || minimized.as_bool()
        }

        pub(crate) fn toggle_maximized(&self, window: &Window) {
            window.zoom_window();
        }

        pub(crate) fn capture_keyboard(
            &self,
            handle: &ClientHandle,
            area: KeyboardCaptureArea,
            route: Option<ScreenInputTarget>,
        ) -> Result<KeyboardCapture, String> {
            handle.capture_keyboard(self.window as usize, area, route)
        }
    }

    pub(crate) unsafe fn borrow_device(target: &PaintTarget) -> anyhow::Result<Arc<Gpu>> {
        unsafe { Gpu::from_metal(target.device, target.command_queue) }
    }

    pub(crate) fn hide_cursor() {
        let _: () = unsafe { msg_send![class!(NSCursor), setHiddenUntilMouseMoves: Bool::YES] };
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
        fn CGGetLastMouseDelta(x: *mut i32, y: *mut i32);
    }

    pub(crate) struct RelativePointer(i64, i64);

    impl RelativePointer {
        pub(crate) fn capture() -> Result<Self, String> {
            if unsafe { CGAssociateMouseAndMouseCursorPosition(0) } != 0 {
                return Err("无法锁定鼠标指针".into());
            }
            hide_cursor();
            Ok(Self(0, 0))
        }

        pub(crate) fn moved(&mut self) -> crate::client::InputArg {
            let (mut x, mut y) = (0, 0);
            unsafe { CGGetLastMouseDelta(&mut x, &mut y) };
            self.0 += i64::from(x);
            self.1 += i64::from(y);
            crate::client::InputArg::MouseRelative {
                total_x: self.0,
                total_y: self.1,
            }
        }
    }

    impl Drop for RelativePointer {
        fn drop(&mut self) {
            unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
        }
    }
}

pub(super) use native::*;
