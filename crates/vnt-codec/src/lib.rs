//! 视频编码：统一 [`VideoEncoder`] 抽象。
//!
//! Windows 后端：
//! - `native`：优先按适配器使用 NVENC / QSV / AMF，失败后才创建兼容后端
//! - `mf`：Media Foundation MFT 兼容回退
//! - `svt_av1`：SVT-AV1 纯软件兜底（无硬件 AV1 时）
//! - `openh264`：纯软件 H264 兜底
//! - `kvazaar`：纯软件 HEVC 兜底
//!
//! 协商入口 [`probe_caps`] 输出本机编码能力，供服务端与客户端解码列表求交集；
//! 被控端关闭硬件编码时由上层过滤掉 `hardware` 能力并用
//! [`create_encoder`] 的 `hardware = false` 走纯软件路径。

pub mod color;
pub mod dependencies;

#[cfg(windows)]
pub mod kvazaar;

#[cfg(windows)]
pub mod mf;
#[cfg(windows)]
pub mod native;

#[cfg(any(windows, target_os = "macos"))]
pub mod openh264_enc;
#[cfg(target_os = "macos")]
mod videotoolbox;

#[cfg(windows)]
pub mod svt_av1;
#[cfg(windows)]
pub mod svt_av1_ffi;

use vnt_proto::negotiate::EncoderCap;

#[cfg(windows)]
pub use screencap::NativeFrame;
#[cfg(target_os = "macos")]
pub use vnt_macos::NativeFrame;

/// 编码参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeParams {
    pub full_chroma: bool,
    pub hdr: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// 目标码率 kbps；具体码控模式由编码后端决定（MF 请求低延迟 CBR）。
    pub bitrate_kbps: u32,
    /// Peak payload budget for a backend that supports low-delay VBR. Zero selects its default.
    pub peak_bitrate_kbps: u32,
    /// 关键帧间隔（帧数），另支持运行中 force_keyframe。
    pub gop: u32,
}

impl EncodeParams {
    pub fn validate(&self) -> Result<(), EncodeError> {
        if !vnt_proto::validation::valid_video_size(self.width, self.height)
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return Err(EncodeError::Reconfigure(
                "视频尺寸须为受支持范围内的正偶数".into(),
            ));
        }
        if !(1..=144).contains(&self.fps)
            || !(100..=500_000).contains(&self.bitrate_kbps)
            || (self.peak_bitrate_kbps != 0
                && !(self.bitrate_kbps..=500_000).contains(&self.peak_bitrate_kbps))
        {
            return Err(EncodeError::Reconfigure("帧率或码率超出支持范围".into()));
        }
        Ok(())
    }

    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Self {
        Self {
            width,
            height,
            fps,
            bitrate_kbps,
            peak_bitrate_kbps: 0,
            gop: fps.saturating_mul(2).max(30),
            full_chroma: false,
            hdr: false,
        }
    }
}

/// 编码输出包（Annex B / OBU 裸流，元数据随包）。
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    /// Host monotonic callback time, when output completes independently.
    pub encode_end_us: Option<u64>,
    pub keyframe: bool,
    pub pts_ms: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QualityTier {
    #[default]
    Speed = 0,
    Balanced = 1,
}
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeCapabilities {
    pub gpu_transform: bool,
    pub bitrate_reconfigure: bool,
    pub quality_tiers: bool,
}
/// CPU-observed stage durations. GPU work may finish during codec synchronization;
/// these boundaries do not claim to be hardware execution timestamps.
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct EncodeStages {
    pub transfer_us: u64,
    pub transform_us: u64,
    pub codec_us: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconfigureResult {
    Unchanged,
    Applied,
    Rebuilt { quality_applied: bool },
}

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("不支持的能力组合")]
    Unsupported,
    #[error("编码器创建失败: {0}")]
    Create(String),
    #[error("编码失败: {0}")]
    Encode(String),
    #[error("重新配置失败: {0}")]
    Reconfigure(String),
    #[cfg(windows)]
    #[error("Media Foundation: {0}")]
    Hr(#[from] windows_core::Error),
}

/// 视频编码器。实现方保证 `Send`；调用方应固定在单线程使用（COM 线程模型）。
pub trait VideoEncoder: Send {
    /// Enable independently delivered output. Synchronous backends need no wakeup.
    fn independent_output(&self) -> bool {
        false
    }
    fn set_waker(&mut self, _wake: std::sync::Arc<dyn Fn() + Send + Sync>) {}
    fn submission_delay(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::ZERO)
    }
    fn poll_output(&mut self, _out: &mut Vec<EncodedPacket>) -> Result<(), EncodeError> {
        Ok(())
    }

    fn last_stages(&self) -> Option<EncodeStages> {
        None
    }
    fn runtime_capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities::default()
    }
    fn reconfigure(
        &mut self,
        params: &EncodeParams,
        _quality: QualityTier,
    ) -> Result<ReconfigureResult, EncodeError> {
        self.configure(params)?;
        Ok(ReconfigureResult::Rebuilt {
            quality_applied: false,
        })
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn encode_native_region(
        &mut self,
        _frame: &NativeFrame,
        _crop: [u32; 4],
        _pts_ms: u64,
        _out: &mut Vec<EncodedPacket>,
    ) -> Result<bool, EncodeError> {
        Ok(false)
    }
    /// Returns false when this encoder needs the CPU fallback. Native resources
    /// stay inside the desktop pipeline and never enter the wire protocol.
    #[cfg(any(windows, target_os = "macos"))]
    fn encode_native(
        &mut self,
        _frame: &NativeFrame,
        _pts_ms: u64,
        _out: &mut Vec<EncodedPacket>,
    ) -> Result<bool, EncodeError> {
        Ok(false)
    }
    fn codec(&self) -> vnt_proto::Codec;
    fn is_hardware(&self) -> bool;
    fn name(&self) -> &str;
    /// Empty for the requested backend; otherwise describes the active compatibility path.
    fn fallback_reason(&self) -> &str {
        ""
    }
    fn is_variable_bitrate(&self) -> bool {
        false
    }

    /// An in-band encoder replacement invalidates the old reference chain.
    /// Output from the retired instance must be discarded by the encoder.
    fn take_stream_restart(&mut self) -> bool {
        false
    }

    /// 配置/重配（分辨率变化时再次调用，内部重建编码器状态）。
    fn configure(&mut self, params: &EncodeParams) -> Result<(), EncodeError>;

    #[cfg(windows)]
    fn configure_for_source(
        &mut self,
        params: &EncodeParams,
        _frame: &NativeFrame,
    ) -> Result<(), EncodeError> {
        self.configure(params)
    }

    /// 编码一帧 BGRA；输出追加到 `out`（可能 0~N 包，低延迟模式一般恰 1 包）。
    fn encode(
        &mut self,
        bgra: &[u8],
        pts_ms: u64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<(), EncodeError>;

    /// 强制下一帧为关键帧。
    fn force_keyframe(&mut self) -> Result<(), EncodeError>;
}

/// 探测本机可用编码能力（有序：硬件 AV1/HEVC/H264 → 软件 H264/HEVC/AV1）。
///
/// 原生硬编未通过样本验证的格式才探测 MF：枚举到但 ActivateObject 失败的编码器
/// （驱动异常等）不上报，避免协商出一个建不出来的格式。是否采纳硬件
/// 能力由调用方决定（被控端"硬件编码"开关）：关闭时过滤掉
/// `hardware == true` 的条目即可，协商自然落到软件兜底。
pub fn probe_caps() -> Vec<EncoderCap> {
    let mut caps = Vec::new();
    #[cfg(windows)]
    {
        caps.extend(native::probe_caps());
        let missing = [
            vnt_proto::Codec::Av1,
            vnt_proto::Codec::Hevc,
            vnt_proto::Codec::H264,
        ]
        .into_iter()
        .filter(|codec| !caps.iter().any(|cap| cap.hardware && cap.codec == *codec))
        .collect::<Vec<_>>();
        for mut cap in mf::probe_caps_for(&missing) {
            match mf::MfEncoder::new_selected(cap.codec, cap.hardware) {
                Ok(mut encoder) => {
                    if sample_support(&mut encoder) {
                        cap.hardware = encoder.is_hardware();
                        cap.name = encoder.name().to_owned();
                        caps.push(cap)
                    } else {
                        log::warn!("MF 编码器样本验证失败，不上报: {cap:?}")
                    }
                }
                Err(e) => log::warn!("MF 编码器枚举到但创建失败，不上报: {cap:?}（{e}）"),
            }
        }
        // openh264 兜底：确认可用后才上报（会做一次真实构建）
        if openh264_enc::OpenH264Encoder::new().is_ok_and(|mut e| sample_support(&mut e)) {
            caps.push(EncoderCap {
                hevc_hdr: false,
                hevc_hdr444: false,
                hevc444: false,
                codec: vnt_proto::Codec::H264,
                hardware: false,
                name: "openh264".into(),
            });
        }
        if kvazaar::KvazaarEncoder::new().is_ok_and(|mut e| sample_support(&mut e)) {
            caps.push(EncoderCap {
                hevc_hdr: false,
                hevc_hdr444: false,
                hevc444: false,
                codec: vnt_proto::Codec::Hevc,
                hardware: false,
                name: "kvazaar".into(),
            });
        }
        // svt-av1 兜底：无硬件 AV1 时仍可协商 AV1（软编实时档位）
        if svt_av1::SvtAv1Encoder::new().is_ok_and(|mut e| sample_support(&mut e)) {
            caps.push(EncoderCap {
                hevc_hdr: false,
                hevc_hdr444: false,
                hevc444: false,
                codec: vnt_proto::Codec::Av1,
                hardware: false,
                name: "svt-av1".into(),
            });
        }
    }
    #[cfg(target_os = "macos")]
    {
        for codec in [vnt_proto::Codec::Hevc, vnt_proto::Codec::H264] {
            if videotoolbox::VtEncoder::new(codec).is_ok_and(|mut e| sample_support(&mut e)) {
                caps.push(EncoderCap {
                    hevc_hdr: false,
                    hevc_hdr444: false,
                    hevc444: false,
                    codec,
                    hardware: true,
                    name: "VideoToolbox".into(),
                });
            }
        }
        if openh264_enc::OpenH264Encoder::new().is_ok_and(|mut e| sample_support(&mut e)) {
            caps.push(EncoderCap {
                hevc_hdr: false,
                hevc_hdr444: false,
                hevc444: false,
                codec: vnt_proto::Codec::H264,
                hardware: false,
                name: "openh264".into(),
            });
        }
    }
    if caps
        .iter()
        .any(|c| c.codec == vnt_proto::Codec::Hevc && c.hardware)
        && probe_hevc_444()
    {
        if let Some(cap) = caps
            .iter_mut()
            .find(|c| c.codec == vnt_proto::Codec::Hevc && c.hardware)
        {
            cap.hevc444 = true;
        }
    }
    #[cfg(target_os = "macos")]
    let hdr_capture = vnt_macos::hdr_capture_supported();
    #[cfg(not(target_os = "macos"))]
    let hdr_capture = cfg!(windows);
    if hdr_capture && probe_hevc_hdr() {
        if let Some(cap) = caps
            .iter_mut()
            .find(|c| c.codec == vnt_proto::Codec::Hevc && c.hardware)
        {
            cap.hevc_hdr = true;
        }
    }
    if hdr_capture && probe_hevc_hdr444() {
        if let Some(cap) = caps
            .iter_mut()
            .find(|c| c.codec == vnt_proto::Codec::Hevc && c.hardware)
        {
            cap.hevc_hdr444 = true;
        }
    }
    caps
}

fn sample_support(encoder: &mut dyn VideoEncoder) -> bool {
    let p = EncodeParams::new(160, 96, 30, 500);
    if encoder.configure(&p).is_err() {
        return false;
    }
    let pixels = vec![128; p.width as usize * p.height as usize * 4];
    let mut packets = Vec::new();
    for frame in 0..12 {
        if encoder.encode(&pixels, frame * 33, &mut packets).is_err() {
            return false;
        }
        if packets.iter().any(|p| p.keyframe && !p.data.is_empty()) {
            return true;
        }
    }
    false
}

/// 创建编码器：`hardware` 为被控端"硬件编码"开关。
///
/// Windows 开启时在 configure 阶段先创建原生 NVENC/QSV/AMF，失败后才创建 MF，
/// MF 也不可用时回退同格式软件；macOS 使用 VideoToolbox。
/// 关闭时直接使用软件后端（H264 → openh264，AV1 → SVT，HEVC → Kvazaar）。
///
/// **回退不得改变已协商的格式**：openh264 仅用于 H264 请求、svt-av1 仅用于
/// AV1 请求，Kvazaar 仅用于 HEVC 请求；全部后端不可用时由上层结束会话。
pub fn create_encoder(
    codec: vnt_proto::Codec,
    hardware: bool,
) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    #[cfg(windows)]
    {
        if hardware {
            return Ok(Box::new(native::WindowsEncoder::new(codec)));
        }
        match codec {
            vnt_proto::Codec::H264 => {
                if let Ok(e) = openh264_enc::OpenH264Encoder::new() {
                    return Ok(Box::new(e));
                }
            }
            vnt_proto::Codec::Av1 => {
                if let Ok(e) = svt_av1::SvtAv1Encoder::new() {
                    return Ok(Box::new(e));
                }
            }
            vnt_proto::Codec::Hevc => {
                return Ok(Box::new(kvazaar::KvazaarEncoder::new()?));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if hardware {
            if let Ok(e) = videotoolbox::VtEncoder::new(codec) {
                return Ok(Box::new(e));
            }
        }
        if codec == vnt_proto::Codec::H264 {
            return Ok(Box::new(openh264_enc::OpenH264Encoder::new()?));
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (codec, hardware);
    Err(EncodeError::Unsupported)
}

pub fn probe_hevc_hdr() -> bool {
    probe_hdr(false)
}
pub fn probe_hevc_hdr444() -> bool {
    probe_hdr(true)
}
fn probe_hdr(full_chroma: bool) -> bool {
    let Ok(mut encoder) = create_encoder(vnt_proto::Codec::Hevc, true) else {
        return false;
    };
    let mut params = EncodeParams::new(192, 128, 30, 1000);
    params.hdr = true;
    params.full_chroma = full_chroma;
    if encoder.configure(&params).is_err() || !encoder.is_hardware() {
        return false;
    }
    let mut output = Vec::new();
    for i in 0..4 {
        if encoder
            .encode(&vec![128; 192 * 128 * 4], i * 33, &mut output)
            .is_err()
        {
            return false;
        }
        if output.iter().any(|p| {
            p.keyframe
                && (if full_chroma {
                    dependencies::is_hevc_hdr444
                } else {
                    dependencies::is_hevc_hdr10
                })(&p.data)
        }) {
            return true;
        }
    }
    false
}

/// Probe actual Main444 output; no vendor or OS-name assumptions.
pub fn probe_hevc_444() -> bool {
    let Ok(mut encoder) = create_encoder(vnt_proto::Codec::Hevc, true) else {
        return false;
    };
    let mut params = EncodeParams::new(192, 128, 30, 1000);
    params.full_chroma = true;
    if encoder.configure(&params).is_err() || !encoder.is_hardware() {
        return false;
    }
    let pixels = vec![128; 192 * 128 * 4];
    let mut output = Vec::new();
    for i in 0..4 {
        if encoder.encode(&pixels, i * 33, &mut output).is_err() {
            return false;
        }
        if output
            .iter()
            .any(|p| p.keyframe && dependencies::is_hevc_444_8(&p.data))
        {
            return true;
        }
    }
    false
}
#[cfg(all(test, target_os = "macos"))]
mod chroma_tests {
    use super::*;
    #[test]
    #[ignore = "requires a real HEVC 4:4:4 hardware encoder"]
    fn hevc_444_hardware_sample() {
        let mut encoder = create_encoder(vnt_proto::Codec::Hevc, true).unwrap();
        let mut params = EncodeParams::new(192, 128, 30, 1000);
        params.full_chroma = true;
        encoder.configure(&params).unwrap();
        let mut pixels = vec![0; 192 * 128 * 4];
        for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[i as u8, (i / 192) as u8, 200, 255]);
        }
        let mut packets = Vec::new();
        encoder.encode(&pixels, 0, &mut packets).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].keyframe);
        assert!(dependencies::is_hevc_444_8(&packets[0].data));
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod hdr_tests {
    use super::*;
    #[test]
    #[ignore = "requires HEVC Main10 hardware and native GPU color conversion"]
    fn hevc_hdr_hardware_sample_and_144fps() {
        hdr_hardware_sample(false);
    }
    #[test]
    #[ignore = "requires Main44410 hardware encoder"]
    fn hevc_hdr444_hardware_sample_and_144fps() {
        hdr_hardware_sample(true);
    }
    fn hdr_hardware_sample(full: bool) {
        let mut encoder = create_encoder(vnt_proto::Codec::Hevc, true).unwrap();
        let mut params = EncodeParams::new(192, 128, 144, 2000);
        params.hdr = true;
        params.full_chroma = full;
        encoder.configure(&params).unwrap();
        assert!(encoder.is_hardware());
        let mut pixels = vec![0; 192 * 128 * 4];
        for (i, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[i as u8, (i / 192) as u8, 200, 255]);
        }
        let mut packets = Vec::new();
        for i in 0..6 {
            encoder
                .encode(&pixels, i * 1000 / 144, &mut packets)
                .unwrap();
        }
        assert_eq!(packets.len(), 6);
        assert!(packets[0].keyframe);
        assert!((if full {
            dependencies::is_hevc_hdr444
        } else {
            dependencies::is_hevc_hdr10
        })(&packets[0].data));
        if let Ok(path) = std::env::var("VNT_HDR_SAMPLE_OUTPUT") {
            std::fs::write(path, &packets[0].data).unwrap();
        }
    }
}

#[cfg(test)]
mod parameter_tests {
    #[test]
    fn negotiated_limits_reach_encoder_without_clamping() {
        let mut p = super::EncodeParams::new(1920, 1080, 144, 500000);
        assert!(p.validate().is_ok());
        p.fps = 145;
        assert!(p.validate().is_err());
        p.fps = 90;
        p.bitrate_kbps = 500001;
        assert!(p.validate().is_err());
    }
}
