use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use vnt_proto::pb;

pub struct CursorImageObserver(Arc<AtomicBool>);
impl Drop for CursorImageObserver {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
impl CursorImageObserver {
    pub fn start(
        name: String,
        region: Option<crate::ScreenRegion>,
        publish: impl Fn(pb::CursorUpdate) -> bool + Send + 'static,
    ) -> Option<Self> {
        #[cfg(windows)]
        {
            let stop = Arc::new(AtomicBool::new(false));
            let done = stop.clone();
            std::thread::Builder::new()
                .name("cursor-shape".into())
                .spawn(move || {
                    unsafe {
                        windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                        );
                    }
                    let mut previous = None;
                    let mut last_shape =
                        std::time::Instant::now() - std::time::Duration::from_secs(3);
                    while !done.load(Ordering::Acquire) {
                        if let Some(mut update) = sample(&name, region.as_ref()) {
                            let state = (
                                update.x,
                                update.y,
                                update.source_width,
                                update.source_height,
                                update.visible,
                                update.shape_id,
                            );
                            let resend =
                                previous.is_none_or(|old: (i32, i32, u32, u32, bool, u64)| {
                                    old.5 != update.shape_id
                                }) || last_shape.elapsed().as_secs() >= 2;
                            if !resend {
                                update.shape = None;
                            }
                            if (previous != Some(state) || resend) && publish(update) {
                                previous = Some(state);
                                if resend {
                                    last_shape = std::time::Instant::now();
                                }
                            }
                        } else if let Some((x, y, source_width, source_height, true, shape_id)) =
                            previous
                        {
                            // Desktop transitions may temporarily make cursor sampling
                            // unavailable. Never leave a stale visible overlay behind.
                            if publish(pb::CursorUpdate {
                                x,
                                y,
                                source_width,
                                source_height,
                                visible: false,
                                shape_id,
                                ..Default::default()
                            }) {
                                previous =
                                    Some((x, y, source_width, source_height, false, shape_id));
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(16));
                    }
                })
                .ok()?;
            Some(Self(stop))
        }
        #[cfg(not(windows))]
        {
            let _ = (name, region, publish);
            None
        }
    }
}

/// Explicit CPU fallback for peers without independent cursor composition.
/// DXGI may expose the pointer as a separate plane even when WGC embeds it.
pub fn embed_cursor(
    frame: &crate::CapturedFrame,
) -> Result<Option<crate::CapturedFrame>, crate::CaptureError> {
    #[cfg(windows)]
    {
        if frame.cursor_embedded {
            return Ok(None);
        }
        let Some(monitor) = frame.source_monitor.as_ref() else {
            return Ok(None);
        };
        let Some(update) = sample(&monitor.name, None).filter(|u| u.visible) else {
            return Ok(None);
        };
        let Some(shape) = update.shape else {
            return Ok(None);
        };
        let mut bgra = frame.pixels()?.to_vec();
        for cy in 0..shape.height {
            for cx in 0..shape.width {
                let x = update.x + i32::try_from(cx).unwrap() - shape.hotspot_x as i32;
                let y = update.y + i32::try_from(cy).unwrap() - shape.hotspot_y as i32;
                if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
                    continue;
                }
                let at = (y as usize * frame.width as usize + x as usize) * 4;
                let pixel = (cy * shape.width + cx) as usize;
                let rgba = &shape.rgba[pixel * 4..pixel * 4 + 4];
                let alpha = u32::from(rgba[3]);
                for channel in 0..3 {
                    let old = bgra[at + channel]
                        ^ shape
                            .invert
                            .get(pixel * 4 + 2 - channel)
                            .copied()
                            .unwrap_or(0);
                    bgra[at + channel] = ((u32::from(old) * (255 - alpha)
                        + u32::from(rgba[2 - channel]) * alpha
                        + 127)
                        / 255) as u8;
                }
            }
        }
        Ok(Some(crate::CapturedFrame {
            native: None,
            cursor_embedded: true,
            source_monitor: frame.source_monitor.clone(),
            desktop_generation: frame.desktop_generation,
            captured_at: frame.captured_at,
            width: frame.width,
            height: frame.height,
            bgra,
            capture_ms: frame.capture_ms,
            pts_ms: frame.pts_ms,
        }))
    }
    #[cfg(not(windows))]
    {
        let _ = frame;
        Ok(None)
    }
}

#[cfg(windows)]
fn sample(name: &str, region: Option<&crate::ScreenRegion>) -> Option<pb::CursorUpdate> {
    use windows::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
    let _desktop = crate::bind_input_desktop().ok()?;
    let position = super::cursor::sample(name)?;
    let (left, top, width, height) = region
        .map(|r| (r.x as i32, r.y as i32, r.width, r.height))
        .unwrap_or((0, 0, position.monitor_width, position.monitor_height));
    let mut cursor = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetCursorInfo(&mut cursor).ok()?;
    }
    let x = cursor.ptScreenPos.x - position.monitor_x - left;
    let y = cursor.ptScreenPos.y - position.monitor_y - top;
    let visible =
        cursor.flags == CURSOR_SHOWING && x >= 0 && y >= 0 && x < width as i32 && y < height as i32;
    let mut update = pb::CursorUpdate {
        x,
        y,
        source_width: width,
        source_height: height,
        visible,
        ..Default::default()
    };
    if !visible {
        return Some(update);
    }
    unsafe {
        let mut icon = ICONINFO::default();
        GetIconInfo(cursor.hCursor.into(), &mut icon).ok()?;
        struct Icons(ICONINFO);
        impl Drop for Icons {
            fn drop(&mut self) {
                unsafe {
                    let _ = DeleteObject(self.0.hbmColor.into());
                    let _ = DeleteObject(self.0.hbmMask.into());
                }
            }
        }
        let icon = Icons(icon);
        let mut bitmap = BITMAP::default();
        let handle = if icon.0.hbmColor.is_invalid() {
            icon.0.hbmMask
        } else {
            icon.0.hbmColor
        };
        if GetObjectW(
            handle.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut bitmap as *mut BITMAP).cast()),
        ) == 0
        {
            return None;
        }
        let w = bitmap.bmWidth as u32;
        let h = bitmap.bmHeight as u32 / if icon.0.hbmColor.is_invalid() { 2 } else { 1 };
        if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
            return None;
        }
        let black = draw(cursor.hCursor, w, h, 0, false)?;
        let white = draw(cursor.hCursor, w, h, 255, false)?;
        let mask = draw(cursor.hCursor, w, h, 0, true)?;
        let (rgba, invert) = cursor_planes(&black, &white, &mask);
        let mut id = 14695981039346656037u64;
        for b in rgba
            .iter()
            .chain(&invert)
            .copied()
            .chain(w.to_le_bytes())
            .chain(h.to_le_bytes())
            .chain(icon.0.xHotspot.to_le_bytes())
            .chain(icon.0.yHotspot.to_le_bytes())
        {
            id = (id ^ u64::from(b)).wrapping_mul(1099511628211);
        }
        update.shape_id = id.max(1);
        update.shape = Some(pb::CursorShape {
            id: update.shape_id,
            width: w,
            height: h,
            hotspot_x: icon.0.xHotspot.min(w - 1),
            hotspot_y: icon.0.yHotspot.min(h - 1),
            rgba,
            invert,
        });
    }
    Some(update)
}

#[cfg(windows)]
unsafe fn draw(
    cursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR,
    width: u32,
    height: u32,
    background: u8,
    mask: bool,
) -> Option<Vec<u8>> {
    use windows::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
    let dc = CreateCompatibleDC(None);
    if dc.is_invalid() {
        return None;
    }
    struct Dc(HDC);
    impl Drop for Dc {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
    let dc = Dc(dc);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let bitmap = CreateDIBSection(Some(dc.0), &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    struct Bitmap(HBITMAP);
    impl Drop for Bitmap {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteObject(self.0.into());
            }
        }
    }
    let bitmap = Bitmap(bitmap);
    let old = SelectObject(dc.0, bitmap.0.into());
    let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize);
    pixels.fill(background);
    let drawn = DrawIconEx(
        dc.0,
        0,
        0,
        HICON(cursor.0),
        width as i32,
        height as i32,
        0,
        None,
        if mask { DI_MASK } else { DI_NORMAL },
    )
    .is_ok();
    let _ = GdiFlush();
    let out = drawn.then(|| pixels.to_vec());
    SelectObject(dc.0, old);
    out
}

#[cfg(any(windows, test))]
fn cursor_planes(black: &[u8], white: &[u8], mask: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut rgba = Vec::with_capacity(black.len());
    let mut invert = Vec::with_capacity(black.len());
    for ((b, w), m) in black
        .as_chunks::<4>()
        .0
        .iter()
        .zip(white.as_chunks::<4>().0)
        .zip(mask.as_chunks::<4>().0)
    {
        // AND=1 leaves the background for a bitwise XOR, whose black/white
        // renderings are complements. Alpha pointers use ordinary blending.
        let xor = m[0] > 127 && b[..3].iter().zip(&w[..3]).all(|(b, w)| *w == 255 - *b);
        if xor {
            rgba.extend([0; 4]);
            invert.extend([b[2], b[1], b[0], 0]);
        } else {
            let alpha = 255 - (i32::from(w[0]) - i32::from(b[0])).clamp(0, 255) as u8;
            let channel = |n: usize| {
                if alpha == 0 {
                    0
                } else {
                    (u32::from(b[n]) * 255 / u32::from(alpha)).min(255) as u8
                }
            };
            rgba.extend([channel(2), channel(1), channel(0), alpha]);
            invert.extend([0; 4]);
        }
    }
    (rgba, invert)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reconstructs_alpha_opaque_transparent_and_colored_xor_pixels() {
        let black = [
            0, 0, 255, 255, 128, 0, 0, 128, 0, 0, 0, 0, 32, 64, 192, 0, 255, 255, 255, 0,
        ];
        let white = [
            0, 0, 255, 255, 255, 127, 127, 255, 255, 255, 255, 0, 223, 191, 63, 0, 0, 0, 0, 0,
        ];
        let mask = [
            0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 0,
        ];
        let (rgba, xor) = cursor_planes(&black, &white, &mask);
        assert_eq!(
            rgba,
            [255, 0, 0, 255, 0, 0, 255, 128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            xor,
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 192, 64, 32, 0, 255, 255, 255, 0]
        );
    }
}
