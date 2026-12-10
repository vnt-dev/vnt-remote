//! Interactive Windows presentation probe. Observe the process with PresentMon.

#[cfg(windows)]
fn main() {
    use gpui::{prelude::*, *};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    struct Probe {
        tick: u32,
    }
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x2b3647))
                .text_color(rgb(0xffffff))
                .child(
                    div()
                        .p_3()
                        .bg(rgb(0x151922))
                        .child("VNT Remote · GPUI · 30 fps"),
                )
                .child(
                    div()
                        .ml(px((self.tick % 120) as f32 * 4.))
                        .mt_4()
                        .w(px(240.))
                        .h(px(160.))
                        .bg(rgb(0x3d8be0)),
                )
        }
    }

    std::env::set_var("GPUI_DISABLE_DIRECT_COMPOSITION", "1");
    let platform = gpui_platform_windows::WindowsPlatform::new(false).unwrap();
    Application::with_platform(Rc::new(platform)).run(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1000.), px(650.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("VNT GPUI presentation probe".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            ..Default::default()
        };
        let window = cx.open_window(options, |_, cx| cx.new(|_| Probe { tick: 0 }));
        cx.spawn(async move |cx| {
            let window = window.await.unwrap();
            let count = Rc::new(Cell::new(0u32));
            let painter_hits = count.clone();
            let _guard = window
                .update(cx, |_, window, _| {
                    let RawWindowHandle::Win32(handle) =
                        HasWindowHandle::window_handle(window).unwrap().as_raw()
                    else {
                        unreachable!()
                    };
                    gpui_renderer_d3d11::paint_window_background(
                        handle.hwnd.get() as usize,
                        move |target| {
                            assert!(!target.device.is_null() && !target.render_target.is_null());
                            painter_hits.set(painter_hits.get() + 1);
                        },
                    )
                })
                .unwrap();
            let start = Instant::now();
            for tick in 0..600 {
                let due = start + Duration::from_secs_f64(f64::from(tick) / 30.);
                cx.background_executor()
                    .timer(due.saturating_duration_since(Instant::now()))
                    .await;
                window
                    .update(cx, |view, window, cx| {
                        view.tick = tick;
                        if tick == 300 {
                            window.toggle_fullscreen();
                        }
                        cx.notify();
                    })
                    .unwrap();
            }
            println!("GPUI painted {} HWND swapchain frames", count.get());
            assert!(count.get() >= 540);
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        })
        .detach();
    });
}

#[cfg(not(windows))]
fn main() {}
