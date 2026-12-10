//! macOS system APIs behind a small C ABI. No native pointer crosses the wire.
#![cfg(target_os = "macos")]
use std::ffi::{c_char, c_void, CStr, CString};

unsafe extern "C" {
    fn vnt_json(op: i32, input: *const c_char) -> *mut c_char;
    fn vnt_free(pointer: *mut c_void);
    fn vnt_clipboard_image(
        bytes: *const u8,
        length: usize,
        sequence: u32,
        context: *const c_void,
        valid: extern "C" fn(*const c_void) -> bool,
    ) -> bool;
    fn vnt_clipboard_files(
        board: *const c_char,
        names: *const c_char,
        sequence: u32,
        context: *mut c_void,
        fetch: extern "C" fn(*mut c_void) -> *mut c_char,
        release: extern "C" fn(*mut c_char),
        valid: extern "C" fn(*mut c_void) -> bool,
        destroy: extern "C" fn(*mut c_void),
    ) -> bool;
    fn vnt_choose_folder() -> *mut c_char;
    fn vnt_stream_open(display: u32, audio: bool) -> *mut c_void;
    fn vnt_stream_close(stream: *mut c_void);
    fn vnt_hdr_capture_supported() -> bool;
    fn vnt_stream_config(stream: *mut c_void, full_chroma: bool, hdr: bool, fps: u32) -> bool;
    fn vnt_pixel_format(pixel: *mut c_void) -> u32;
    fn vnt_stream_native(
        stream: *mut c_void,
        pixel: *mut *mut c_void,
        width: *mut u32,
        height: *mut u32,
        age_us: *mut u64,
    ) -> i32;
    fn vnt_pixel_release(pixel: *mut c_void);
    fn vnt_pixel_read(pixel: *mut c_void, output: *mut u8, capacity: usize) -> bool;
    fn vnt_stream_read(
        stream: *mut c_void,
        output: *mut u8,
        capacity: usize,
        width: *mut u32,
        height: *mut u32,
    ) -> isize;
    fn vnt_input(display: u32, kind: i32, a: f64, b: f64, down: bool) -> bool;
    fn vnt_encoder_open(
        hevc: bool,
        full_chroma: bool,
        hdr: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop: u32,
        quality: u32,
    ) -> *mut c_void;
    fn vnt_encoder_error() -> *const c_char;
    fn vnt_encoder_close(encoder: *mut c_void);
    fn vnt_encoder_caps(encoder: *mut c_void) -> u32;
    fn vnt_encoder_bitrate(encoder: *mut c_void, bitrate: u32) -> i32;
    fn vnt_encoder_frame(
        encoder: *mut c_void,
        native: *mut c_void,
        pixels: *const u8,
        crop: *const u32,
        pts: u64,
        key: bool,
        output: *mut u8,
        capacity: usize,
        is_key: *mut bool,
        stages: *mut EncodeStages,
    ) -> isize;
    fn vnt_encoder_submit(
        encoder: *mut c_void,
        native: *mut c_void,
        pixels: *const u8,
        crop: *const u32,
        pts: u64,
        key: bool,
    ) -> i32;
    fn vnt_encoder_receive(
        encoder: *mut c_void,
        output: *mut u8,
        capacity: usize,
        pts: *mut u64,
        key: *mut bool,
        stages: *mut EncodeStages,
    ) -> isize;
    fn vnt_encoder_delay(encoder: *mut c_void) -> u64;
    fn vnt_encoder_wake(
        encoder: *mut c_void,
        context: *mut c_void,
        call: extern "C" fn(*mut c_void),
        destroy: extern "C" fn(*mut c_void),
    );
    fn vnt_render_open(device: *const c_char) -> *mut c_void;
    fn vnt_render_close(render: *mut c_void);
    fn vnt_render_write(render: *mut c_void, samples: *const f32, count: usize) -> bool;
    fn vnt_keyboard_open(window: usize) -> *mut c_void;
    fn vnt_keyboard_close(keyboard: *mut c_void);
    fn vnt_keyboard_read(
        keyboard: *mut c_void,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        relative: bool,
    ) -> *mut c_char;
}
pub trait ClipboardFiles: Send + Sync + 'static {
    fn paths(&self) -> Result<Vec<std::path::PathBuf>, String>;
    fn available(&self) -> bool;
}
pub fn clipboard_files(
    names: &[String],
    sequence: u32,
    provider: std::sync::Arc<dyn ClipboardFiles>,
) -> Result<(), String> {
    type Provider = std::sync::Arc<dyn ClipboardFiles>;
    extern "C" fn fetch(raw: *mut c_void) -> *mut c_char {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let p = unsafe { &*raw.cast::<Provider>() };
            let paths = p.paths().ok()?;
            let bytes = serde_json::to_string(&paths).ok()?;
            Some(CString::new(bytes).ok()?.into_raw())
        }))
        .ok()
        .flatten()
        .unwrap_or(std::ptr::null_mut())
    }
    extern "C" fn release(raw: *mut c_char) {
        if !raw.is_null() {
            unsafe {
                drop(CString::from_raw(raw));
            }
        }
    }
    extern "C" fn valid(raw: *mut c_void) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            unsafe { &*raw.cast::<Provider>() }.available()
        }))
        .unwrap_or(false)
    }
    extern "C" fn destroy(raw: *mut c_void) {
        unsafe {
            drop(Box::from_raw(raw.cast::<Provider>()));
        }
    }
    let names = CString::new(serde_json::to_string(names).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    // Native takes ownership even if publication fails.
    let result = unsafe {
        vnt_clipboard_files(
            std::ptr::null(),
            names.as_ptr(),
            sequence,
            Box::into_raw(Box::new(provider)).cast(),
            fetch,
            release,
            valid,
            destroy,
        )
    };
    if result {
        Ok(())
    } else {
        Err("剪贴板已变化或文件发布失败".into())
    }
}
pub fn choose_folder() -> Option<std::path::PathBuf> {
    unsafe {
        let raw = vnt_choose_folder();
        if raw.is_null() {
            return None;
        }
        let path = std::path::PathBuf::from(CStr::from_ptr(raw).to_string_lossy().as_ref());
        vnt_free(raw.cast());
        Some(path)
    }
}
pub fn json(op: i32, input: &serde_json::Value) -> Result<serde_json::Value, String> {
    let input = CString::new(input.to_string()).map_err(|e| e.to_string())?;
    unsafe {
        let result = vnt_json(op, input.as_ptr());
        if result.is_null() {
            return Err("macOS 原生接口无响应".into());
        }
        let value = serde_json::from_slice::<serde_json::Value>(CStr::from_ptr(result).to_bytes());
        vnt_free(result.cast());
        let value = value.map_err(|e| e.to_string())?;
        if let Some(error) = value.get("error").and_then(|e| e.as_str()) {
            return Err(error.into());
        }
        Ok(value)
    }
}
pub fn query(op: i32) -> Result<serde_json::Value, String> {
    json(op, &serde_json::Value::Null)
}
pub fn clipboard_image(png: &[u8], sequence: u32, valid: impl Fn() -> bool) -> Result<(), String> {
    extern "C" fn check<F: Fn() -> bool>(context: *const c_void) -> bool {
        // The synchronous C call cannot retain the callback or its borrowed context.
        let valid = unsafe { &*context.cast::<F>() };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(valid)).unwrap_or(false)
    }
    fn write<F: Fn() -> bool>(png: &[u8], sequence: u32, valid: &F) -> bool {
        unsafe {
            vnt_clipboard_image(
                png.as_ptr(),
                png.len(),
                sequence,
                (valid as *const F).cast(),
                check::<F>,
            )
        }
    }
    if png.len() > 32 * 1024 * 1024 {
        return Err("图片超过剪贴板上限".into());
    }
    if write(png, sequence, &valid) {
        Ok(())
    } else {
        Err("图片已取消、剪贴板已变化或写入失败".into())
    }
}
#[derive(Debug)]
pub struct NativeFrame {
    raw: std::ptr::NonNull<c_void>,
    pub width: u32,
    pub height: u32,
    pub captured_at: std::time::Instant,
    pixels: std::sync::OnceLock<Result<Vec<u8>, String>>,
}
// Immutable CVPixelBuffer leases may be read on any worker. CPU reads are cached once.
unsafe impl Send for NativeFrame {}
unsafe impl Sync for NativeFrame {}
impl Drop for NativeFrame {
    fn drop(&mut self) {
        unsafe { vnt_pixel_release(self.raw.as_ptr()) }
    }
}
impl NativeFrame {
    pub fn is_hdr(&self) -> bool {
        unsafe { vnt_pixel_format(self.raw.as_ptr()) == u32::from_be_bytes(*b"xf44") }
    }
    pub fn is_subsampled(&self) -> bool {
        unsafe { vnt_pixel_format(self.raw.as_ptr()) == u32::from_be_bytes(*b"420v") }
    }

    pub fn has_cpu_pixels(&self) -> bool {
        self.pixels.get().is_some()
    }

    pub fn cpu_pixels(&self) -> Result<&[u8], String> {
        self.pixels
            .get_or_init(|| {
                let mut pixels = vec![0; self.width as usize * self.height as usize * 4];
                if unsafe { vnt_pixel_read(self.raw.as_ptr(), pixels.as_mut_ptr(), pixels.len()) } {
                    Ok(pixels)
                } else {
                    Err("无法回读原生采集帧".into())
                }
            })
            .as_deref()
            .map_err(Clone::clone)
    }
}
pub struct Stream(*mut c_void, bool);
impl Stream {
    pub fn configure(&mut self, full_chroma: bool, hdr: bool, fps: u32) -> Result<(), String> {
        if unsafe { vnt_stream_config(self.0, full_chroma, hdr, fps) } {
            Ok(())
        } else {
            Err("无法更新采集格式或帧率".into())
        }
    }

    pub fn open(display: u32, audio: bool) -> Result<Self, String> {
        let p = unsafe { vnt_stream_open(display, audio) };
        if p.is_null() {
            Err("无法启动屏幕/系统音频采集，请检查屏幕录制权限和显示器状态".into())
        } else {
            Ok(Self(p, audio))
        }
    }
    pub fn read(&mut self, output: &mut [u8]) -> Result<(usize, u32, u32), String> {
        if !self.1 {
            let Some(frame) = self.native_frame()? else {
                return Ok((0, 0, 0));
            };
            let pixels = frame.cpu_pixels()?;
            if pixels.len() > output.len() {
                return Err("采集尺寸变化或缓冲区不足".into());
            }
            output[..pixels.len()].copy_from_slice(pixels);
            return Ok((pixels.len(), frame.width, frame.height));
        }
        let (mut w, mut h) = (0, 0);
        let n =
            unsafe { vnt_stream_read(self.0, output.as_mut_ptr(), output.len(), &mut w, &mut h) };
        match n {
            -2 => Err("采集尺寸变化或缓冲区不足".into()),
            n if n < 0 => Err("采集已停止或设备不可用".into()),
            n => Ok((n as usize, w, h)),
        }
    }
    pub fn native_frame(&mut self) -> Result<Option<NativeFrame>, String> {
        let (mut raw, mut width, mut height) = (std::ptr::null_mut(), 0, 0);
        let mut age_us = 0;
        match unsafe { vnt_stream_native(self.0, &mut raw, &mut width, &mut height, &mut age_us) } {
            0 => Ok(None),
            1 => Ok(Some(NativeFrame {
                raw: std::ptr::NonNull::new(raw).ok_or("原生帧为空")?,
                width,
                height,
                captured_at: std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_micros(age_us))
                    .unwrap_or_else(std::time::Instant::now),
                pixels: Default::default(),
            })),
            _ => Err("采集已停止或设备不可用".into()),
        }
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { vnt_stream_close(self.0) }
    }
}
pub fn input(display: u32, kind: i32, a: f64, b: f64, down: bool) -> Result<(), String> {
    if unsafe { vnt_input(display, kind, a, b, down) } {
        Ok(())
    } else {
        Err("无法注入输入，请检查辅助功能权限和显示器状态".into())
    }
}
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct EncodeStages {
    pub transfer_us: u64,
    pub transform_us: u64,
    pub codec_us: u64,
    pub output_delay_us: u64,
}
pub struct Encoder(*mut c_void, u32, u32);
// The owning pipeline accesses the session serially; callbacks retain independent native state.
unsafe impl Send for Encoder {}
impl Encoder {
    pub fn open(
        hevc: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        Self::configured(
            hevc,
            width,
            height,
            fps,
            bitrate,
            fps.saturating_mul(2).max(30),
            0,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn configured(
        hevc: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop: u32,
        quality: u32,
    ) -> Result<Self, String> {
        Self::configured_format(
            hevc, false, false, width, height, fps, bitrate, gop, quality,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn configured_format(
        hevc: bool,
        full_chroma: bool,
        hdr: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        gop: u32,
        quality: u32,
    ) -> Result<Self, String> {
        let p = unsafe {
            vnt_encoder_open(
                hevc,
                full_chroma,
                hdr,
                width,
                height,
                fps,
                bitrate,
                gop,
                quality,
            )
        };
        if p.is_null() {
            Err(format!(
                "VideoToolbox: {}",
                unsafe { CStr::from_ptr(vnt_encoder_error()) }.to_string_lossy()
            ))
        } else {
            Ok(Self(p, width, height))
        }
    }
    pub fn capabilities(&self) -> u32 {
        unsafe { vnt_encoder_caps(self.0) }
    }
    pub fn set_bitrate(&mut self, bitrate: u32) -> bool {
        unsafe { vnt_encoder_bitrate(self.0, bitrate) == 1 }
    }
    pub fn frame(
        &mut self,
        pixels: &[u8],
        pts: u64,
        key: bool,
        out: &mut [u8],
    ) -> Result<(usize, bool), String> {
        if pixels.len() != self.1 as usize * self.2 as usize * 4 {
            return Err("BGRA 帧大小不匹配".into());
        }
        self.encode(None, pixels, [0, 0, self.1, self.2], pts, key, out)
            .map(|(n, k, _)| (n, k))
    }
    pub fn set_waker(&mut self, wake: std::sync::Arc<dyn Fn() + Send + Sync>) {
        type Callback = std::sync::Arc<dyn Fn() + Send + Sync>;
        extern "C" fn call(raw: *mut c_void) {
            let callback = unsafe { &*raw.cast::<Callback>() };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback()));
        }
        extern "C" fn destroy(raw: *mut c_void) {
            unsafe {
                drop(Box::from_raw(raw.cast::<Callback>()));
            }
        }
        unsafe {
            vnt_encoder_wake(self.0, Box::into_raw(Box::new(wake)).cast(), call, destroy);
        }
    }
    pub fn submission_delay(&self) -> Option<std::time::Duration> {
        let delay = unsafe { vnt_encoder_delay(self.0) };
        (delay != u64::MAX).then(|| std::time::Duration::from_micros(delay))
    }
    pub fn submit(
        &mut self,
        native: Option<&NativeFrame>,
        pixels: &[u8],
        crop: [u32; 4],
        pts: u64,
        key: bool,
    ) -> Result<(), String> {
        if native.is_none() && pixels.len() != self.1 as usize * self.2 as usize * 4 {
            return Err("BGRA 帧大小不匹配".into());
        }
        let result = unsafe {
            vnt_encoder_submit(
                self.0,
                native.map_or(std::ptr::null_mut(), |f| f.raw.as_ptr()),
                pixels.as_ptr(),
                crop.as_ptr(),
                pts,
                key,
            )
        };
        if result == 1 {
            Ok(())
        } else {
            Err("VideoToolbox 提交失败".into())
        }
    }
    pub fn receive(
        &mut self,
        output: &mut [u8],
    ) -> Result<Option<(usize, u64, bool, EncodeStages)>, String> {
        let (mut pts, mut key, mut stages) = (0, false, EncodeStages::default());
        let count = unsafe {
            vnt_encoder_receive(
                self.0,
                output.as_mut_ptr(),
                output.len(),
                &mut pts,
                &mut key,
                &mut stages,
            )
        };
        match count {
            n if n < 0 => Err("VideoToolbox 异步输出失败".into()),
            0 => Ok(None),
            n => Ok(Some((n as usize, pts, key, stages))),
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        native: Option<&NativeFrame>,
        pixels: &[u8],
        crop: [u32; 4],
        pts: u64,
        key: bool,
        out: &mut [u8],
    ) -> Result<(usize, bool, EncodeStages), String> {
        if native.is_none() && pixels.len() != self.1 as usize * self.2 as usize * 4 {
            return Err("BGRA 帧大小不匹配".into());
        }
        let mut is_key = false;
        let mut stages = EncodeStages::default();
        let n = unsafe {
            vnt_encoder_frame(
                self.0,
                native.map_or(std::ptr::null_mut(), |f| f.raw.as_ptr()),
                pixels.as_ptr(),
                crop.as_ptr(),
                pts,
                key,
                out.as_mut_ptr(),
                out.len(),
                &mut is_key,
                &mut stages,
            )
        };
        if n < 0 {
            Err("VideoToolbox 编码失败或帧超过上限".into())
        } else {
            Ok((n as usize, is_key, stages))
        }
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { vnt_encoder_close(self.0) }
    }
}
pub struct Render(*mut c_void);
impl Render {
    pub fn open(device: Option<&str>) -> Result<Self, String> {
        let device = CString::new(device.unwrap_or("")).map_err(|e| e.to_string())?;
        let p = unsafe { vnt_render_open(device.as_ptr()) };
        if p.is_null() {
            Err("无法打开音频播放设备".into())
        } else {
            Ok(Self(p))
        }
    }
    pub fn write(&mut self, samples: &[[f32; 2]]) -> Result<(), String> {
        if unsafe { vnt_render_write(self.0, samples.as_ptr().cast(), samples.len() * 2) } {
            Ok(())
        } else {
            Err("音频设备已断开".into())
        }
    }
}
impl Drop for Render {
    fn drop(&mut self) {
        unsafe { vnt_render_close(self.0) }
    }
}
pub struct Keyboard(*mut c_void);
// Native event delivery is marshalled to the main queue; reads are serialized by one worker.
unsafe impl Send for Keyboard {}
impl Keyboard {
    /// `window` must be a live NSWindow obtained from Tauri. The native object retains it.
    ///
    /// # Safety
    /// The address must point to an NSWindow in this process.
    pub unsafe fn open(window: usize) -> Result<Self, String> {
        let p = unsafe { vnt_keyboard_open(window) };
        if p.is_null() {
            Err("无法接管当前窗口键盘".into())
        } else {
            Ok(Self(p))
        }
    }
    pub fn read(&mut self, area: [i32; 4], relative: bool) -> Result<serde_json::Value, String> {
        unsafe {
            let p = vnt_keyboard_read(self.0, area[0], area[1], area[2], area[3], relative);
            if p.is_null() {
                return Err("键盘接管已停止".into());
            }
            let result =
                serde_json::from_slice(CStr::from_ptr(p).to_bytes()).map_err(|e| e.to_string());
            vnt_free(p.cast());
            result
        }
    }
}
impl Drop for Keyboard {
    fn drop(&mut self) {
        unsafe { vnt_keyboard_close(self.0) }
    }
}

pub fn hdr_capture_supported() -> bool {
    unsafe { vnt_hdr_capture_supported() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_queries_preserve_json_boolean_types() {
        let permissions = query(1).unwrap();
        assert!(permissions["screenRecording"].is_boolean());
        assert!(permissions["accessibility"].is_boolean());
        for monitor in query(0).unwrap().as_array().unwrap() {
            assert!(monitor["primary"].is_boolean());
            assert!(monitor["width"].as_u64().unwrap() > 0);
            assert!(monitor["logicalWidth"].as_f64().unwrap() > 0.0);
        }
        for device in query(7).unwrap().as_array().unwrap() {
            assert!(device["isDefault"].is_boolean());
        }
    }

    #[test]
    #[ignore = "requires VideoToolbox hardware; synthetic pixels only"]
    fn asynchronous_tail_and_replacement() {
        for hevc in [false, true] {
            let mut encoder = Encoder::open(hevc, 640, 360, 60, 1000).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            encoder.set_waker(std::sync::Arc::new(move || {
                let _ = tx.send(());
            }));
            let pixels = vec![128; 640 * 360 * 4];
            let mut output = vec![0; 8 * 1024 * 1024];
            for pts in [1, 18, 35] {
                encoder
                    .submit(None, &pixels, [0, 0, 640, 360], pts, true)
                    .unwrap();
                rx.recv_timeout(std::time::Duration::from_secs(5))
                    .expect("static tail must complete without another submission");
                let (count, actual, key, _) = encoder.receive(&mut output).unwrap().unwrap();
                assert!(count > 4 && key);
                assert_eq!(actual, pts);
                assert!(encoder.receive(&mut output).unwrap().is_none());
            }
            // Two submitted results are retained in order, including an immediate teardown.
            encoder
                .submit(None, &pixels, [0, 0, 640, 360], 52, true)
                .unwrap();
            encoder
                .submit(None, &pixels, [0, 0, 640, 360], 69, false)
                .unwrap();
            assert!(encoder.submission_delay().is_none());
            let mut pts = Vec::new();
            while pts.len() < 2 {
                rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                while let Some((_, p, _, _)) = encoder.receive(&mut output).unwrap() {
                    pts.push(p);
                }
            }
            assert_eq!(pts, [52, 69]);
            encoder
                .submit(None, &pixels, [0, 0, 640, 360], 86, false)
                .unwrap();
            drop(encoder);
        }
    }

    #[test]
    #[ignore = "requires screen recording permission; captures real pixels in memory"]
    fn native_capture_and_encoding() {
        let monitors = query(0).unwrap();
        let monitor = monitors.as_array().unwrap().first().expect("display");
        let display = monitor["index"].as_u64().unwrap() as u32;
        let mut capture = Stream::open(display, false).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let frame = loop {
            if let Some(frame) = capture.native_frame().unwrap() {
                break frame;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "first frame timed out"
            );
        };
        assert!(frame.pixels.get().is_none());
        let crop = [16, 16, (frame.width - 32) & !1, (frame.height - 32) & !1];
        let mut encoder = Encoder::open(false, 640, 360, 60, 4000).unwrap();
        let mut packet = vec![0; 8 * 1024 * 1024];
        let (n, key, _) = encoder
            .encode(Some(&frame), &[], crop, 0, true, &mut packet)
            .unwrap();
        assert!(key && n > 4);
        assert_eq!(&packet[..4], &[0, 0, 0, 1]);
        assert!(
            frame.pixels.get().is_none(),
            "native encoding performed CPU readback"
        );
        drop(capture);
        // A consumer lease survives stream teardown and can still be read explicitly.
        assert_eq!(
            frame.cpu_pixels().unwrap().len(),
            frame.width as usize * frame.height as usize * 4
        );
    }
}
