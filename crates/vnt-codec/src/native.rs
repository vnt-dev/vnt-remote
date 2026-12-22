//! Vendor encoding on the capture D3D11 device, with same-codec fallbacks.
use super::*;
use std::{
    ffi::{c_char, c_void, CStr},
    ptr::NonNull,
};

#[repr(C)]
struct Params {
    full_chroma: u32,
    hdr: u32,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    peak_kbps: u32,
    gop: u32,
    quality: u32,
}
unsafe extern "C" {
    fn vnt_encoder_error() -> *const c_char;
    fn vnt_encoder_create(
        device: *mut c_void,
        params: *const Params,
        codec: i32,
        out: *mut *mut c_void,
    ) -> i32;
    fn vnt_encoder_create_adapter(
        index: u32,
        params: *const Params,
        codec: i32,
        out: *mut *mut c_void,
    ) -> i32;
    fn vnt_encoder_adapter_count() -> u32;
    fn vnt_encoder_destroy(encoder: *mut c_void);
    fn vnt_encoder_name(encoder: *mut c_void) -> *const c_char;
    fn vnt_encoder_is_vbr(encoder: *mut c_void) -> i32;
    fn vnt_encoder_identity(encoder: *mut c_void) -> *const c_char;
    fn vnt_encoder_stages(encoder: *mut c_void, stages: *mut EncodeStages);
    fn vnt_encoder_device(encoder: *mut c_void) -> *mut c_void;
    fn vnt_texture_device(texture: *mut c_void) -> *mut c_void;
    fn vnt_encoder_bitrate(encoder: *mut c_void, kbps: u32, peak_kbps: u32) -> i32;
    fn vnt_encoder_encode(
        encoder: *mut c_void,
        texture: *mut c_void,
        capture_handle: *mut c_void,
        crop: *const u32,
        pixels: *const u8,
        size: usize,
        pts: u64,
        key: i32,
        data: *mut *const u8,
        length: *mut usize,
        out_pts: *mut u64,
        out_key: *mut i32,
    ) -> i32;
}
fn error() -> EncodeError {
    EncodeError::Encode(
        unsafe { CStr::from_ptr(vnt_encoder_error()) }
            .to_string_lossy()
            .into_owned(),
    )
}
pub struct NativeEncoder {
    handle: NonNull<c_void>,
    name: String,
    pub identity: String,
    codec: vnt_proto::Codec,
    params: EncodeParams,
    quality: QualityTier,
    keyframe: bool,
    attempted_source: usize,
    stream_restarted: bool,
}
// All calls are serialized by the host encoder worker. The native device
// context uses ID3D11Multithread protection when shared with capture.
unsafe impl Send for NativeEncoder {}
impl Drop for NativeEncoder {
    fn drop(&mut self) {
        unsafe { vnt_encoder_destroy(self.handle.as_ptr()) }
    }
}
impl NativeEncoder {
    fn new(
        codec: vnt_proto::Codec,
        params: &EncodeParams,
        quality: QualityTier,
        device: *mut c_void,
    ) -> Result<Self, EncodeError> {
        Self::open(codec, params, quality, device, None)
    }
    fn open(
        codec: vnt_proto::Codec,
        params: &EncodeParams,
        quality: QualityTier,
        device: *mut c_void,
        adapter: Option<u32>,
    ) -> Result<Self, EncodeError> {
        params.validate()?;
        let p = Params {
            full_chroma: u32::from(params.full_chroma),
            hdr: u32::from(params.hdr),
            width: params.width,
            height: params.height,
            fps: params.fps,
            kbps: params.bitrate_kbps,
            peak_kbps: params.peak_bitrate_kbps,
            gop: params.gop,
            quality: quality as u32,
        };
        let mut raw = std::ptr::null_mut();
        let id = match codec {
            vnt_proto::Codec::H264 => 1,
            vnt_proto::Codec::Hevc => 2,
            vnt_proto::Codec::Av1 => 3,
        };
        if unsafe {
            match adapter {
                Some(index) => vnt_encoder_create_adapter(index, &p, id, &mut raw),
                None => vnt_encoder_create(device, &p, id, &mut raw),
            }
        } != 0
        {
            return Err(error());
        }
        let handle = NonNull::new(raw).ok_or(EncodeError::Unsupported)?;
        Ok(Self {
            handle,
            name: unsafe { CStr::from_ptr(vnt_encoder_name(raw)) }
                .to_string_lossy()
                .into_owned(),
            identity: unsafe { CStr::from_ptr(vnt_encoder_identity(raw)) }
                .to_string_lossy()
                .into_owned(),
            codec,
            params: *params,
            quality,
            keyframe: true,
            attempted_source: device as usize,
            stream_restarted: false,
        })
    }
    fn device(&self) -> *mut c_void {
        unsafe { vnt_encoder_device(self.handle.as_ptr()) }
    }
    fn submit(
        &mut self,
        texture: *mut c_void,
        capture_handle: *mut c_void,
        crop: [u32; 4],
        pixels: &[u8],
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<(), EncodeError> {
        let (mut data, mut length, mut timestamp, mut key) = (std::ptr::null(), 0, 0, 0);
        if unsafe {
            vnt_encoder_encode(
                self.handle.as_ptr(),
                texture,
                capture_handle,
                crop.as_ptr(),
                pixels.as_ptr(),
                pixels.len(),
                pts,
                i32::from(self.keyframe),
                &mut data,
                &mut length,
                &mut timestamp,
                &mut key,
            )
        } != 0
        {
            return Err(error());
        }
        if data.is_null() || length == 0 || length > 8 * 1024 * 1024 {
            return Err(EncodeError::Encode(
                "Native encoder produced no bounded output".into(),
            ));
        }
        if self.params.hdr
            && key != 0
            && !(if self.params.full_chroma {
                crate::dependencies::is_hevc_hdr444
            } else {
                crate::dependencies::is_hevc_hdr10
            })(unsafe { std::slice::from_raw_parts(data, length) })
        {
            return Err(EncodeError::Encode("硬件编码未保持 10-bit HDR".into()));
        }
        if self.params.full_chroma
            && !self.params.hdr
            && key != 0
            && !crate::dependencies::is_hevc_444_8(unsafe {
                std::slice::from_raw_parts(data, length)
            })
        {
            return Err(EncodeError::Encode("NVENC 未保持 8-bit 4:4:4".into()));
        }
        out.push(EncodedPacket {
            encode_end_us: None,
            keyframe: key != 0,
            pts_ms: timestamp,
            data: unsafe { std::slice::from_raw_parts(data, length) }.to_vec(),
        });
        self.keyframe = false;
        Ok(())
    }
}
impl VideoEncoder for NativeEncoder {
    fn last_stages(&self) -> Option<EncodeStages> {
        let mut stages = EncodeStages::default();
        unsafe {
            vnt_encoder_stages(self.handle.as_ptr(), &mut stages);
        }
        Some(stages)
    }
    fn codec(&self) -> vnt_proto::Codec {
        self.codec
    }
    fn is_hardware(&self) -> bool {
        true
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn is_variable_bitrate(&self) -> bool {
        unsafe { vnt_encoder_is_vbr(self.handle.as_ptr()) != 0 }
    }
    fn runtime_capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            gpu_transform: true,
            bitrate_reconfigure: true,
            quality_tiers: true,
        }
    }
    fn take_stream_restart(&mut self) -> bool {
        std::mem::take(&mut self.stream_restarted)
    }
    fn configure(&mut self, params: &EncodeParams) -> Result<(), EncodeError> {
        self.reconfigure(params, self.quality).map(|_| ())
    }
    fn reconfigure(
        &mut self,
        params: &EncodeParams,
        quality: QualityTier,
    ) -> Result<ReconfigureResult, EncodeError> {
        params.validate()?;
        if *params == self.params && quality == self.quality {
            return Ok(ReconfigureResult::Unchanged);
        }
        if params.hdr == self.params.hdr
            && params.full_chroma == self.params.full_chroma
            && params.width == self.params.width
            && params.height == self.params.height
            && params.fps == self.params.fps
            && params.gop == self.params.gop
            && quality == self.quality
        {
            match unsafe {
                vnt_encoder_bitrate(
                    self.handle.as_ptr(),
                    params.bitrate_kbps,
                    params.peak_bitrate_kbps,
                )
            } {
                0 => {
                    self.params = *params;
                    return Ok(ReconfigureResult::Applied);
                }
                1 => log::warn!(
                    "Encoder requires bitrate reconfiguration rebuild: {}x{} {}fps, bitrate {}→{} kbps, peak {}→{} kbps",
                    params.width,
                    params.height,
                    params.fps,
                    self.params.bitrate_kbps,
                    params.bitrate_kbps,
                    self.params.peak_bitrate_kbps,
                    params.peak_bitrate_kbps
                ),
                _ => return Err(error()),
            }
        }
        let mut replacement = Self::new(self.codec, params, quality, self.device())?;
        replacement.attempted_source = self.attempted_source;
        *self = replacement;
        Ok(ReconfigureResult::Rebuilt {
            quality_applied: true,
        })
    }
    fn encode_native(
        &mut self,
        frame: &screencap::NativeFrame,
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<bool, EncodeError> {
        self.encode_native_region(frame, [0, 0, frame.width, frame.height], pts, out)
    }
    fn encode_native_region(
        &mut self,
        frame: &screencap::NativeFrame,
        crop: [u32; 4],
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<bool, EncodeError> {
        let device = unsafe { vnt_texture_device(frame.texture_ptr()) };
        if device != self.device() && self.attempted_source != device as usize {
            self.attempted_source = device as usize;
            match Self::new(self.codec, &self.params, self.quality, device) {
                Ok(mut replacement) => {
                    replacement.stream_restarted = true;
                    *self = replacement;
                }
                Err(error) => log::warn!(
                    "Capture adapter encoder unavailable ({error}); probing synchronized shared D3D11 transfer"
                ),
            }
        }
        self.submit(
            frame.texture_ptr(),
            frame.shared_handle(),
            crop,
            &[],
            pts,
            out,
        )?;
        Ok(true)
    }
    fn encode(
        &mut self,
        pixels: &[u8],
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<(), EncodeError> {
        self.submit(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            [0; 4],
            pixels,
            pts,
            out,
        )
    }
    fn force_keyframe(&mut self) -> Result<(), EncodeError> {
        self.keyframe = true;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Native,
    Mf,
    Software,
}

struct ActiveEncoder {
    backend: Backend,
    encoder: Box<dyn VideoEncoder>,
}

type OpenedEncoder = (Box<dyn VideoEncoder>, bool);

fn prepare_backend(
    hardware_only: bool,
    open: impl FnOnce() -> Result<OpenedEncoder, EncodeError>,
) -> Result<OpenedEncoder, EncodeError> {
    let (mut encoder, quality_applied) = open()?;
    if hardware_only && !encoder.is_hardware() {
        return Err(EncodeError::Create(format!(
            "{} 是软件编码器",
            encoder.name()
        )));
    }
    encoder.force_keyframe()?;
    Ok((encoder, quality_applied))
}

fn open_backend(
    backend: Backend,
    codec: vnt_proto::Codec,
    params: &EncodeParams,
    quality: QualityTier,
) -> Result<OpenedEncoder, EncodeError> {
    open_backend_for_source(backend, codec, params, quality, std::ptr::null_mut())
}

fn open_backend_for_source(
    backend: Backend,
    codec: vnt_proto::Codec,
    params: &EncodeParams,
    quality: QualityTier,
    source: *mut c_void,
) -> Result<OpenedEncoder, EncodeError> {
    let mut encoder: Box<dyn VideoEncoder> = match backend {
        Backend::Native => {
            let encoder = match NativeEncoder::new(codec, params, quality, source) {
                Err(error) if !source.is_null() => {
                    log::warn!(
                        "Capture adapter encoder unavailable ({error}); trying default adapter"
                    );
                    let mut encoder =
                        NativeEncoder::new(codec, params, quality, std::ptr::null_mut())?;
                    encoder.attempted_source = source as usize;
                    encoder
                }
                result => result?,
            };
            log::info!(
                "Native encoder selected: {} ({})",
                encoder.name,
                encoder.identity
            );
            return Ok((Box::new(encoder), true));
        }
        Backend::Mf => Box::new(mf::MfEncoder::new(codec)?),
        Backend::Software => super::create_encoder(codec, false)?,
    };
    let mut effective = *params;
    if backend == Backend::Mf {
        effective.peak_bitrate_kbps = 0;
    }
    encoder.reconfigure(&effective, quality)?;
    Ok((encoder, false))
}

pub struct WindowsEncoder {
    codec: vnt_proto::Codec,
    hardware_only: bool,
    active: Option<ActiveEncoder>,
    params: Option<EncodeParams>,
    quality: QualityTier,
    attempted_capture: usize,
    stream_restarted: bool,
    vbr_failed: bool,
}
impl WindowsEncoder {
    pub fn new(codec: vnt_proto::Codec, hardware_only: bool) -> Self {
        Self {
            codec,
            hardware_only,
            active: None,
            params: None,
            quality: QualityTier::Speed,
            attempted_capture: 0,
            stream_restarted: false,
            vbr_failed: false,
        }
    }

    fn native_active(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.backend == Backend::Native)
    }

    fn encoder_mut(&mut self) -> Result<&mut (dyn VideoEncoder + '_), EncodeError> {
        match self.active.as_mut() {
            Some(active) => Ok(active.encoder.as_mut()),
            None => Err(EncodeError::Encode("编码器尚未配置".into())),
        }
    }

    fn select_with(
        &mut self,
        params: &EncodeParams,
        quality: QualityTier,
        native: bool,
        open: &mut impl FnMut(
            Backend,
            vnt_proto::Codec,
            &EncodeParams,
            QualityTier,
        ) -> Result<OpenedEncoder, EncodeError>,
    ) -> Result<ReconfigureResult, EncodeError> {
        params.validate()?;
        let mut failure = EncodeError::Unsupported;
        for backend in [Backend::Native, Backend::Mf, Backend::Software] {
            if self.hardware_only && backend == Backend::Software {
                break;
            }
            if backend == Backend::Native && !native {
                continue;
            }
            // Only the native path implements the negotiated HDR/4:4:4 formats.
            // Let the host announce a format downgrade instead of changing pixels here.
            if backend != Backend::Native && (params.hdr || params.full_chroma) {
                break;
            }
            match prepare_backend(self.hardware_only, || {
                open(backend, self.codec, params, quality)
            }) {
                Ok((encoder, quality_applied)) => {
                    if backend != Backend::Native {
                        log::warn!("原生硬件编码不可用，使用兼容编码: {}", encoder.name());
                    }
                    // Prepare completely before replacing the last working instance.
                    self.active = Some(ActiveEncoder { backend, encoder });
                    self.params = Some(*params);
                    self.quality = quality;
                    return Ok(ReconfigureResult::Rebuilt { quality_applied });
                }
                Err(error) => {
                    log::warn!("{backend:?} encoder unavailable: {error}");
                    failure = error;
                }
            }
        }
        Err(failure)
    }

    fn reconfigure_with(
        &mut self,
        params: &EncodeParams,
        quality: QualityTier,
        open: &mut impl FnMut(
            Backend,
            vnt_proto::Codec,
            &EncodeParams,
            QualityTier,
        ) -> Result<OpenedEncoder, EncodeError>,
    ) -> Result<ReconfigureResult, EncodeError> {
        let mut requested = *params;
        if self.vbr_failed {
            requested.peak_bitrate_kbps = 0;
        }
        let params = &requested;
        params.validate()?;
        let Some(active) = &mut self.active else {
            return self.select_with(params, quality, true, open);
        };
        let mut effective = *params;
        if active.backend == Backend::Mf {
            effective.peak_bitrate_kbps = 0;
        }
        match active.encoder.reconfigure(&effective, quality) {
            Ok(result) => {
                self.params = Some(*params);
                self.quality = quality;
                Ok(result)
            }
            Err(original_error) => {
                if params.hdr || params.full_chroma {
                    return Err(original_error);
                }
                let current = active.backend;
                let candidates: &[Backend] = match current {
                    Backend::Native => &[Backend::Mf, Backend::Software],
                    Backend::Mf => &[Backend::Software],
                    Backend::Software => &[],
                };
                for &backend in candidates {
                    if self.hardware_only && backend == Backend::Software {
                        break;
                    }
                    let replacement = prepare_backend(self.hardware_only, || {
                        open(backend, self.codec, params, quality)
                    });
                    match replacement {
                        Ok((encoder, quality_applied)) => {
                            log::warn!(
                                "{current:?} encoder reconfiguration failed ({original_error}); using compatibility encoder {}",
                                encoder.name()
                            );
                            self.active = Some(ActiveEncoder { backend, encoder });
                            self.params = Some(*params);
                            self.quality = quality;
                            self.stream_restarted = false;
                            return Ok(ReconfigureResult::Rebuilt { quality_applied });
                        }
                        Err(error) => {
                            log::warn!("{backend:?} encoder unavailable: {error}");
                        }
                    }
                }
                Err(original_error)
            }
        }
    }

    fn recover_with(
        &mut self,
        open: &mut impl FnMut(
            Backend,
            vnt_proto::Codec,
            &EncodeParams,
            QualityTier,
        ) -> Result<OpenedEncoder, EncodeError>,
    ) -> Result<(), EncodeError> {
        let mut params = self.params.ok_or(EncodeError::Unsupported)?;
        let failed_vbr = self.is_variable_bitrate();
        if failed_vbr {
            self.vbr_failed = true;
            params.peak_bitrate_kbps = 0;
        }
        // Failure in VBR first retries the same codec through the native CBR
        // path. A second native failure follows the existing MF/software chain.
        self.select_with(&params, self.quality, failed_vbr, open)?;
        self.stream_restarted = true;
        Ok(())
    }
}
impl VideoEncoder for WindowsEncoder {
    fn last_stages(&self) -> Option<EncodeStages> {
        self.active.as_ref().and_then(|a| a.encoder.last_stages())
    }
    fn codec(&self) -> vnt_proto::Codec {
        self.codec
    }
    fn is_hardware(&self) -> bool {
        self.active.as_ref().is_none_or(|a| a.encoder.is_hardware())
    }
    fn name(&self) -> &str {
        self.active
            .as_ref()
            .map_or("Windows 硬件编码（等待配置）", |a| {
                a.encoder.name()
            })
    }
    fn is_variable_bitrate(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.encoder.is_variable_bitrate())
    }
    fn fallback_reason(&self) -> &str {
        match self.active.as_ref().map(|a| a.backend) {
            Some(Backend::Mf) => "原生硬件编码不可用，正在使用 Media Foundation 兼容编码",
            Some(Backend::Software) => "原生硬件编码和 MF 不可用，已回退同格式软件编码",
            _ => "",
        }
    }
    fn take_stream_restart(&mut self) -> bool {
        let restarted = std::mem::take(&mut self.stream_restarted);
        let inner_restarted = self
            .active
            .as_mut()
            .is_some_and(|active| active.encoder.take_stream_restart());
        restarted || inner_restarted
    }
    fn runtime_capabilities(&self) -> RuntimeCapabilities {
        self.active
            .as_ref()
            .map_or_else(RuntimeCapabilities::default, |a| {
                a.encoder.runtime_capabilities()
            })
    }
    fn input_queue_depth(&self) -> Option<u32> {
        self.active
            .as_ref()
            .and_then(|active| active.encoder.input_queue_depth())
    }
    fn dropped_input_frames(&self) -> Option<u64> {
        self.active
            .as_ref()
            .and_then(|active| active.encoder.dropped_input_frames())
    }
    fn configure(&mut self, params: &EncodeParams) -> Result<(), EncodeError> {
        self.reconfigure(params, self.quality).map(|_| ())
    }
    fn configure_for_source(
        &mut self,
        params: &EncodeParams,
        frame: &screencap::NativeFrame,
    ) -> Result<(), EncodeError> {
        if self.active.is_some() {
            return self.configure(params);
        }
        let source = unsafe { vnt_texture_device(frame.texture_ptr()) };
        self.select_with(
            params,
            self.quality,
            true,
            &mut |backend, codec, params, quality| {
                open_backend_for_source(backend, codec, params, quality, source)
            },
        )?;
        self.attempted_capture = source as usize;
        Ok(())
    }
    fn reconfigure(
        &mut self,
        params: &EncodeParams,
        quality: QualityTier,
    ) -> Result<ReconfigureResult, EncodeError> {
        self.reconfigure_with(params, quality, &mut open_backend)
    }
    fn encode_native(
        &mut self,
        frame: &screencap::NativeFrame,
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<bool, EncodeError> {
        self.encode_native_region(frame, [0, 0, frame.width, frame.height], pts, out)
    }
    fn encode_native_region(
        &mut self,
        frame: &screencap::NativeFrame,
        crop: [u32; 4],
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<bool, EncodeError> {
        let device = unsafe { vnt_texture_device(frame.texture_ptr()) };
        if !self.native_active() && self.attempted_capture != device as usize {
            self.attempted_capture = device as usize;
            if let Some(params) = self.params {
                match NativeEncoder::new(self.codec, &params, self.quality, device) {
                    Ok(encoder) => {
                        log::info!(
                            "Capture adapter encoder selected: {} ({})",
                            encoder.name,
                            encoder.identity
                        );
                        self.active = Some(ActiveEncoder {
                            backend: Backend::Native,
                            encoder: Box::new(encoder),
                        });
                        self.stream_restarted = true;
                    }
                    Err(error) => log::warn!(
                        "Capture adapter GPU encoder unavailable: {error}; using {}",
                        self.name()
                    ),
                }
            }
        }
        let result = if self.native_active() {
            self.encoder_mut()?
                .encode_native_region(frame, crop, pts, out)
        } else if crop == [0, 0, frame.width, frame.height]
            && self
                .params
                .is_some_and(|p| p.width == frame.width && p.height == frame.height)
        {
            self.encoder_mut()?.encode_native(frame, pts, out)
        } else {
            Ok(false)
        };
        match result {
            Err(error)
                if self.native_active() && !self.params.is_some_and(|p| p.full_chroma || p.hdr) =>
            {
                self.attempted_capture = device as usize;
                log::warn!(
                    "Vendor/shared GPU path failed: {error}; explicit CPU readback fallback"
                );
                self.recover_with(&mut |backend, codec, params, quality| {
                    open_backend_for_source(backend, codec, params, quality, device)
                })?;
                Ok(false)
            }
            other => other,
        }
    }
    fn encode(
        &mut self,
        pixels: &[u8],
        pts: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<(), EncodeError> {
        match self.encoder_mut()?.encode(pixels, pts, out) {
            Err(error)
                if self.native_active() && !self.params.is_some_and(|p| p.full_chroma || p.hdr) =>
            {
                log::warn!("Vendor encode failed: {error}");
                self.recover_with(&mut open_backend)?;
                self.encoder_mut()?.encode(pixels, pts, out)
            }
            other => other,
        }
    }
    fn force_keyframe(&mut self) -> Result<(), EncodeError> {
        if let Some(active) = &mut self.active {
            active.encoder.force_keyframe()?;
        }
        Ok(())
    }
}

pub fn probe_caps() -> Vec<EncoderCap> {
    // No persisted positive capability based on enumeration: every process
    // samples the installed driver/runtime. Identity includes GPU, LUID,
    // driver version and pinned backend version for reports/cache consumers.
    let params = EncodeParams::new(640, 360, 60, 2000);
    let pixels = vec![128; params.width as usize * params.height as usize * 4];
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut caps = Vec::new();
    for adapter in 0..unsafe { vnt_encoder_adapter_count() } {
        for codec in [
            vnt_proto::Codec::Av1,
            vnt_proto::Codec::Hevc,
            vnt_proto::Codec::H264,
        ] {
            let Ok(mut encoder) = NativeEncoder::open(
                codec,
                &params,
                QualityTier::Speed,
                std::ptr::null_mut(),
                Some(adapter),
            ) else {
                continue;
            };
            let key = format!("{}:{codec:?}", encoder.identity);
            let previous = cache.lock().unwrap().get(&key).copied();
            let supported = previous.unwrap_or_else(|| {
                let mut packets = Vec::new();
                let supported = encoder.encode(&pixels, 0, &mut packets).is_ok()
                    && packets.iter().any(|p| p.keyframe && !p.data.is_empty());
                let mut entries = cache.lock().unwrap();
                if entries.len() > 128 {
                    entries.clear();
                }
                entries.insert(key, supported);
                supported
            });
            if supported {
                caps.push(EncoderCap {
                    hevc_hdr: false,
                    hevc_hdr444: false,
                    hevc444: false,
                    codec,
                    hardware: true,
                    name: encoder.name.clone(),
                });
            }
        }
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeEncoder {
        backend: Backend,
        fail_reconfigure: bool,
        keyframe: bool,
    }

    impl VideoEncoder for FakeEncoder {
        fn codec(&self) -> vnt_proto::Codec {
            vnt_proto::Codec::Hevc
        }

        fn is_hardware(&self) -> bool {
            self.backend != Backend::Software
        }

        fn name(&self) -> &str {
            match self.backend {
                Backend::Native => "NVENC test",
                Backend::Mf => "MF test",
                Backend::Software => "software test",
            }
        }

        fn configure(&mut self, _params: &EncodeParams) -> Result<(), EncodeError> {
            Ok(())
        }

        fn reconfigure(
            &mut self,
            _params: &EncodeParams,
            _quality: QualityTier,
        ) -> Result<ReconfigureResult, EncodeError> {
            if self.fail_reconfigure {
                Err(EncodeError::Unsupported)
            } else {
                Ok(ReconfigureResult::Applied)
            }
        }

        fn encode(
            &mut self,
            _pixels: &[u8],
            pts_ms: u64,
            out: &mut Vec<EncodedPacket>,
        ) -> Result<(), EncodeError> {
            out.push(EncodedPacket {
                data: vec![1],
                pts_ms,
                keyframe: std::mem::take(&mut self.keyframe),
                encode_end_us: None,
            });
            Ok(())
        }

        fn force_keyframe(&mut self) -> Result<(), EncodeError> {
            self.keyframe = true;
            Ok(())
        }
    }

    fn fake_open(backend: Backend) -> OpenedEncoder {
        (
            Box::new(FakeEncoder {
                backend,
                fail_reconfigure: false,
                keyframe: false,
            }),
            backend == Backend::Native,
        )
    }

    #[test]
    fn native_success_never_constructs_mf() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let params = EncodeParams::new(1280, 720, 30, 8000);
        let mut calls = Vec::new();
        let mut open = |backend: Backend, _: vnt_proto::Codec, _: &EncodeParams, _: QualityTier| {
            calls.push(backend);
            Ok(fake_open(backend))
        };
        encoder
            .select_with(&params, QualityTier::Speed, true, &mut open)
            .unwrap();
        drop(open);
        assert_eq!(calls, [Backend::Native]);
        assert_eq!(encoder.name(), "NVENC test");
        assert!(encoder.fallback_reason().is_empty());
    }

    #[test]
    fn unavailable_native_uses_mf_before_software() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let params = EncodeParams::new(1280, 720, 30, 8000);
        let mut calls = Vec::new();
        let mut open = |backend: Backend, _: vnt_proto::Codec, _: &EncodeParams, _: QualityTier| {
            calls.push(backend);
            if backend == Backend::Native {
                Err(EncodeError::Unsupported)
            } else {
                Ok(fake_open(backend))
            }
        };
        encoder
            .select_with(&params, QualityTier::Speed, true, &mut open)
            .unwrap();
        drop(open);
        assert_eq!(calls, [Backend::Native, Backend::Mf]);
        assert_eq!(encoder.name(), "MF test");
        assert!(!encoder.fallback_reason().is_empty());
    }

    #[test]
    fn failed_mf_fallback_reaches_same_codec_software() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let params = EncodeParams::new(1280, 720, 30, 8000);
        let mut calls = Vec::new();
        let mut open = |backend: Backend, _: vnt_proto::Codec, _: &EncodeParams, _: QualityTier| {
            calls.push(backend);
            if backend == Backend::Native || backend == Backend::Mf {
                Err(EncodeError::Unsupported)
            } else {
                Ok(fake_open(backend))
            }
        };
        encoder
            .select_with(&params, QualityTier::Speed, true, &mut open)
            .unwrap();
        drop(open);
        assert_eq!(calls, [Backend::Native, Backend::Mf, Backend::Software]);
        assert_eq!(encoder.name(), "software test");
        assert!(encoder.fallback_reason().contains("软件编码"));
    }

    #[test]
    fn hardware_only_rejects_software_at_start_and_during_recovery() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::H264, true);
        let params = EncodeParams::new(1280, 720, 30, 8000);
        let mut open = |backend, _, _: &EncodeParams, _| match backend {
            Backend::Native => Err(EncodeError::Unsupported),
            // The H.264 MFT constructor may return a software encoder.
            Backend::Mf => Ok(fake_open(Backend::Software)),
            Backend::Software => panic!("hardware-only selected a software backend"),
        };
        assert!(encoder
            .select_with(&params, QualityTier::Speed, true, &mut open)
            .is_err());
        assert!(encoder.active.is_none());

        encoder.params = Some(params);
        encoder.active = Some(ActiveEncoder {
            backend: Backend::Native,
            encoder: Box::new(FakeEncoder {
                backend: Backend::Native,
                fail_reconfigure: true,
                keyframe: false,
            }),
        });
        assert!(encoder
            .reconfigure_with(&params, QualityTier::Balanced, &mut open)
            .is_err());
        assert!(encoder.recover_with(&mut open).is_err());
        assert!(encoder.native_active());
    }

    #[test]
    fn runtime_native_reconfigure_failure_falls_back_after_compatibility_check() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let mut old_params = EncodeParams::new(1280, 720, 30, 8000);
        encoder.params = Some(old_params);
        encoder.active = Some(ActiveEncoder {
            backend: Backend::Native,
            encoder: Box::new(FakeEncoder {
                backend: Backend::Native,
                fail_reconfigure: true,
                keyframe: false,
            }),
        });
        old_params.bitrate_kbps = 6000;
        let mut calls = Vec::new();
        let mut open = |backend: Backend, _: vnt_proto::Codec, _: &EncodeParams, _: QualityTier| {
            calls.push(backend);
            if backend == Backend::Mf {
                Err(EncodeError::Unsupported)
            } else {
                Ok(fake_open(backend))
            }
        };
        assert_eq!(
            encoder
                .reconfigure_with(&old_params, QualityTier::Speed, &mut open)
                .unwrap(),
            ReconfigureResult::Rebuilt {
                quality_applied: false,
            },
        );
        drop(open);
        assert_eq!(calls, [Backend::Mf, Backend::Software]);
        assert_eq!(encoder.name(), "software test");
        assert_eq!(encoder.params, Some(old_params));
        assert!(!encoder.take_stream_restart());
    }

    #[test]
    fn recovery_during_encode_marks_a_new_stream_and_forces_a_keyframe() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let params = EncodeParams::new(1280, 720, 30, 8000);
        let mut open = |backend: Backend, _, _: &EncodeParams, _| Ok(fake_open(backend));
        encoder
            .reconfigure_with(&params, QualityTier::Speed, &mut open)
            .unwrap();
        assert!(!encoder.take_stream_restart());
        encoder.recover_with(&mut open).unwrap();
        let mut packets = Vec::new();
        encoder.encode(&[], 33, &mut packets).unwrap();
        assert_eq!(encoder.name(), "MF test");
        assert!(encoder.take_stream_restart());
        assert!(!encoder.take_stream_restart());
        assert!(packets[0].keyframe);
    }

    #[test]
    fn hdr_native_failure_never_downgrades_through_mf() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let mut params = EncodeParams::new(1280, 720, 30, 8000);
        params.hdr = true;
        let mut calls = Vec::new();
        let mut open = |backend: Backend, _: vnt_proto::Codec, _: &EncodeParams, _: QualityTier| {
            calls.push(backend);
            Err(EncodeError::Unsupported)
        };
        assert!(encoder
            .select_with(&params, QualityTier::Speed, true, &mut open)
            .is_err());
        drop(open);
        assert_eq!(calls, [Backend::Native]);
        assert!(encoder.active.is_none());
    }

    #[test]
    #[ignore = "requires an installed Windows NVENC, QSV, or AMF driver"]
    fn windows_encoder_initializes_and_encodes_with_native_backend() {
        let mut encoder = WindowsEncoder::new(vnt_proto::Codec::Hevc, false);
        let params = EncodeParams::new(1920, 1080, 30, 8000);
        encoder.configure(&params).unwrap();
        assert_eq!(
            encoder.active.as_ref().map(|a| a.backend),
            Some(Backend::Native)
        );
        eprintln!("hardware backend selected: {}", encoder.name());
        assert!(encoder.fallback_reason().is_empty());

        let pixels = vec![128; params.width as usize * params.height as usize * 4];
        let mut packets = Vec::new();
        encoder.encode(&pixels, 0, &mut packets).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].keyframe);
        assert!(!packets[0].data.is_empty());
    }

    #[test]
    #[ignore = "requires the installed Intel/NVIDIA/AMD driver and GPU"]
    fn native_vendor_samples_and_checked_bitrate_reset() {
        for codec in [vnt_proto::Codec::H264, vnt_proto::Codec::Hevc] {
            let mut p = EncodeParams::new(1920, 1080, 60, 12000);
            let mut encoder =
                NativeEncoder::new(codec, &p, QualityTier::Speed, std::ptr::null_mut()).unwrap();
            let pixels = vec![128; p.width as usize * p.height as usize * 4];
            let mut packets = Vec::new();
            for frame in 0..120 {
                if frame == 60 {
                    p.bitrate_kbps = 6000;
                    let applied = encoder.reconfigure(&p, QualityTier::Speed).unwrap();
                    eprintln!("{} {:?} reconfigure: {:?}", encoder.name, codec, applied);
                }
                encoder
                    .encode(&pixels, frame * 1000 / 60, &mut packets)
                    .unwrap();
            }
            assert_eq!(packets.len(), 120);
            assert!(packets[0].keyframe);
            assert!(packets.iter().all(|p| !p.data.is_empty()));
            eprintln!(
                "{} {:?}: 120 frames, {}",
                encoder.name, codec, encoder.identity
            );
        }
    }

    #[test]
    #[ignore = "requires an Intel QSV adapter; verifies hardware rate changes without replacement"]
    fn qsv_rate_adaptation_preserves_the_encoder_and_emits_valid_in_band_keyframes() {
        for codec in [vnt_proto::Codec::H264, vnt_proto::Codec::Hevc] {
            let mut params = EncodeParams::new(1920, 1080, 60, 30000);
            params.gop = 600;
            let mut encoder =
                NativeEncoder::new(codec, &params, QualityTier::Speed, std::ptr::null_mut())
                    .unwrap();
            assert!(
                encoder.name().starts_with("QSV"),
                "this acceptance test requires Intel QSV"
            );
            let handle = encoder.handle;
            let pixels = vec![128; params.width as usize * params.height as usize * 4];
            let mut tracker = crate::dependencies::FrameTracker::new(codec);
            let mut frame = 0;
            for kbps in [30000, 8000, 14000, 21000, 30000] {
                params.bitrate_kbps = kbps;
                let applied = encoder.reconfigure(&params, QualityTier::Speed).unwrap();
                assert!(
                    !matches!(applied, ReconfigureResult::Rebuilt { .. }),
                    "{codec:?} at {kbps}: {applied:?}"
                );
                assert_eq!(encoder.handle, handle);
                for i in 0..30 {
                    let mut output = Vec::new();
                    let pts = frame * 1000 / 60;
                    encoder.encode(&pixels, pts, &mut output).unwrap();
                    assert_eq!(output.len(), 1);
                    assert_eq!(output[0].pts_ms, pts);
                    let dependency = tracker.frame(&output[0].data, output[0].keyframe);
                    assert!(!dependency.unknown);
                    if i == 0 {
                        assert!(output[0].keyframe && dependency.independent);
                    }
                    assert_eq!(
                        dependency.epoch, 1,
                        "an in-band reset keeps the transport epoch"
                    );
                    frame += 1;
                }
                eprintln!("{codec:?} {kbps} kbps: {applied:?}, encoder retained, independently decodable keyframe");
            }
        }
    }
}
