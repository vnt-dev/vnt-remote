//! A published texture is immutable for the life of its window/preview lease.
//! Only successfully composed frames become bases.
use crate::{
    decoder::{Decoder, Frame, FrameInfo},
    gpu::Gpu,
    session::StreamConfig,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::VecDeque,
    ffi::{c_char, c_void, CStr},
    ptr::NonNull,
    sync::Arc,
};
use vnt_proto::timing::FrameTrace;
use vnt_regions::{Move, Route, Update};

#[repr(C)]
struct CopyRect {
    sx: u32,
    sy: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}
impl From<&Move> for CopyRect {
    fn from(m: &Move) -> Self {
        Self {
            sx: m.src_x.into(),
            sy: m.src_y.into(),
            x: m.dst.x.into(),
            y: m.dst.y.into(),
            w: m.dst.w.into(),
            h: m.dst.h.into(),
        }
    }
}
#[repr(C)]
struct Patch {
    source: *const FrameInfo,
    rects: *const CopyRect,
    count: u32,
    packed: u32,
}

unsafe extern "C" {
    fn vnt_canvas_create(device: *mut c_void, error: *mut c_char, capacity: usize) -> *mut c_void;
    fn vnt_canvas_destroy(canvas: *mut c_void);
    fn vnt_canvas_apply(
        canvas: *mut c_void,
        previous: *const FrameInfo,
        moves: *const CopyRect,
        count: u32,
        patches: *const Patch,
        parts: u32,
        out: *mut FrameInfo,
        error: *mut c_char,
        capacity: usize,
    ) -> *mut c_void;
}
struct Compositor(NonNull<c_void>);
impl Drop for Compositor {
    fn drop(&mut self) {
        unsafe { vnt_canvas_destroy(self.0.as_ptr()) }
    }
}
fn checked(raw: *mut c_void, error: &[c_char]) -> Result<NonNull<c_void>> {
    NonNull::new(raw).with_context(|| {
        unsafe { CStr::from_ptr(error.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    })
}
impl Compositor {
    fn new(gpu: &Gpu) -> Result<Self> {
        let mut error = [0; 512];
        let raw =
            unsafe { vnt_canvas_create(gpu.native_device(), error.as_mut_ptr(), error.len()) };
        Ok(Self(checked(raw, &error)?))
    }
    fn apply(
        &mut self,
        previous: &Frame,
        update: &Update<'_>,
        sources: &[FrameInfo],
        pts: u32,
    ) -> Result<Frame> {
        let moves: Vec<_> = update.plan.moves.iter().map(CopyRect::from).collect();
        let copies: Vec<_> = update.plan.copies.iter().map(CopyRect::from).collect();
        let split = update
            .second
            .as_ref()
            .map_or(copies.len(), |s| s.first_copies);
        let groups = [&copies[..split], &copies[split..]];
        ensure!(
            sources.len() == groups.iter().filter(|g| !g.is_empty()).count(),
            "区域图集不完整"
        );
        let patches: Vec<_> = sources
            .iter()
            .zip(groups)
            .map(|(source, rects)| Patch {
                source,
                rects: rects.as_ptr(),
                count: rects.len() as u32,
                packed: update.plan.packed_444.into(),
            })
            .collect();
        let base = &previous.info;
        let mut info = FrameInfo {
            width: base.width,
            height: base.height,
            texture_width: base.width,
            texture_height: base.height,
            hardware: 1,
            pts: i64::from(pts),
            full_range: base.full_range,
            matrix: base.matrix,
            transfer: base.transfer,
            primaries: base.primaries,
            ..Default::default()
        };
        let mut error = [0; 512];
        // All descriptors and source leases live until the native code has submitted
        // the copies. It returns a separate texture, never a decoder DPB surface.
        let raw = unsafe {
            vnt_canvas_apply(
                self.0.as_ptr(),
                base,
                moves.as_ptr(),
                moves.len() as u32,
                patches.as_ptr(),
                patches.len() as u32,
                &mut info,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        Ok(Frame {
            handle: checked(raw, &error)?,
            canvas: true,
            info,
        })
    }
}

fn decode_one(
    decoder: &mut Decoder,
    data: &[u8],
    pts: u32,
    size: (u32, u32),
    format: i32,
) -> Result<Frame> {
    let mut frames = decoder.decode_for_canvas(data, pts, true)?;
    ensure!(
        frames.len() == 1,
        "区域解码输出异常，尺寸 {size:?}，时间戳 {pts}，帧数 {}，输入 {} 字节",
        frames.len(),
        data.len()
    );
    let frame = frames.pop().unwrap();
    let info = &frame.info;
    ensure!(
        info.pts == i64::from(pts) && (info.width, info.height) == size,
        "区域解码时间戳或尺寸错误"
    );
    ensure!(
        if format == 0 {
            info.format <= 1
        } else {
            info.matches_format(format)
        },
        "区域像素格式错误"
    );
    Ok(frame)
}

struct AtlasDecoder {
    size: (u16, u16),
    decoder: Decoder,
    ready: bool,
}

impl AtlasDecoder {
    fn retire(&mut self) {
        if self.ready {
            self.decoder.reset_references();
            self.ready = false;
        }
    }
}

#[derive(Default)]
pub(crate) struct RegionCanvas {
    hardware: bool,
    previous: Option<(u64, u64, Arc<Frame>)>,
    // While a refinement is incomplete, live updates also need the last
    // displayed pixels, without any of the scattered background patches.
    visible: Option<Arc<Frame>>,
    atlases: VecDeque<AtlasDecoder>,
    compositor: Option<Compositor>,
}
impl RegionCanvas {
    pub fn refining(&self) -> bool {
        self.visible.is_some()
    }

    pub fn replace(&mut self, frame: Arc<Frame>, trace: &FrameTrace, key: bool) {
        if !frame.canvas && self.hardware != (frame.info.hardware != 0) {
            self.hardware = frame.info.hardware != 0;
            self.atlases.clear();
        }
        if key {
            for atlas in &mut self.atlases {
                atlas.retire();
            }
        }
        self.visible = None;
        self.previous = Some((trace.epoch, trace.frame_id, frame));
    }
    fn atlas(
        &mut self,
        cfg: &StreamConfig,
        gpu: &Gpu,
        size: (u16, u16),
        intra: bool,
        data: &[u8],
        pts: u32,
    ) -> Result<Frame> {
        let dimensions = (u32::from(size.0), u32::from(size.1));
        // Only the seven validated wire sizes reach this cache. A retired
        // decoder keeps its driver allocation but cannot accept a P frame.
        let mut atlas = match self.atlases.iter().position(|a| a.size == size) {
            Some(i) => self.atlases.remove(i).unwrap(),
            None => {
                ensure!(intra, "缺少图集参考帧");
                AtlasDecoder {
                    size,
                    decoder: Decoder::new(
                        &cfg.codec,
                        dimensions.0,
                        dimensions.1,
                        self.hardware,
                        gpu,
                    )?,
                    ready: false,
                }
            }
        };
        ensure!(intra || atlas.ready, "图集参考帧已过期");
        let frame = decode_one(
            &mut atlas.decoder,
            data,
            pts,
            dimensions,
            if cfg.video_format >= 2 { 2 } else { 0 },
        )?;
        atlas.ready = true;
        self.atlases.push_back(atlas);
        for old in self
            .atlases
            .iter_mut()
            .rev()
            .skip(vnt_regions::coder::MAX_ATLAS)
        {
            old.retire();
        }
        Ok(frame)
    }
    pub fn apply(
        &mut self,
        cfg: &StreamConfig,
        gpu: &Gpu,
        full: &mut Decoder,
        trace: &FrameTrace,
        data: &[u8],
        pts: u32,
    ) -> Result<Arc<Frame>> {
        let (epoch, id, previous) = self.previous.clone().context("缺少整帧画布")?;
        ensure!(
            cfg.video_capabilities & vnt_proto::VIDEO_CAP_REGIONS != 0,
            "未协商区域更新"
        );
        ensure!(
            epoch == cfg.epoch
                && epoch == trace.epoch
                && Some(id) == trace.region_base
                && id.checked_add(1) == Some(trace.frame_id),
            "区域画布基准不匹配"
        );
        let size = (cfg.width, cfg.height);
        ensure!(
            (previous.info.width, previous.info.height) == size,
            "画布尺寸已改变"
        );
        let update = Update::decode(data, size, trace.frame_id as u32).context("区域包校验失败")?;
        ensure!(
            update.base == id as u32 && update.plan.tier.is_some(),
            "区域帧号或版本错误"
        );
        ensure!(
            update.second.is_none()
                || cfg.video_capabilities & vnt_proto::VIDEO_CAP_DUAL_ATLAS != 0,
            "未协商双图集"
        );
        ensure!(
            !update.plan.packed_444 || matches!(cfg.video_format, 1 | 3),
            "未协商完整色度"
        );
        let mut decoded = Vec::with_capacity(2);
        let mut sources = Vec::with_capacity(2);
        let inline;
        match update.plan.route {
            Route::Moves => {}
            Route::Masked => {
                decoded.push(decode_one(full, update.data, pts, size, cfg.video_format)?)
            }
            Route::Atlas => {
                let dims = update
                    .plan
                    .dimensions(cfg.width as u16, cfg.height as u16)
                    .context("图集档位错误")?;
                decoded.push(self.atlas(cfg, gpu, dims, update.intra, update.data, pts)?);
                if let Some(s) = &update.second {
                    decoded.push(self.atlas(cfg, gpu, s.size, s.intra, s.data, pts)?);
                }
            }
            Route::Inline => {
                let hdr = cfg.video_format >= 2;
                let (bytes, (width, height)) = vnt_regions::unpack_inline_depth(
                    update.data,
                    cfg.width as u16,
                    cfg.height as u16,
                    update.plan.packed_444,
                    hdr,
                )
                .context("内联区域长度或位深错误")?;
                inline = bytes;
                let pitch = usize::from(width) * if hdr { 2 } else { 1 };
                let (y, uv) = inline.split_at(pitch * usize::from(height));
                sources.push(FrameInfo {
                    width: width.into(),
                    height: height.into(),
                    texture_width: width.into(),
                    texture_height: height.into(),
                    format: if hdr { 2 } else { 1 },
                    planes: [y.as_ptr(), uv.as_ptr(), std::ptr::null()],
                    strides: [pitch as i32, pitch as i32, 0],
                    ..Default::default()
                });
            }
            _ => anyhow::bail!("无效区域路由"),
        }
        sources.extend(decoded.iter().map(|f| f.info));
        if self.compositor.is_none() {
            self.compositor = Some(Compositor::new(gpu)?);
        }
        let compositor = self.compositor.as_mut().unwrap();
        let reference = Arc::new(compositor.apply(&previous, &update, &sources, pts)?);

        // Refinements reuse the committed capture and contain only one atlas
        // or inline pixels. A new capture, move or masked picture can arrive
        // between two batches. Decode it once, then apply it to both bases.
        let live = trace.host.is_some()
            || !update.plan.moves.is_empty()
            || update.plan.route == Route::Masked
            || update.second.is_some();
        let output = if trace.refinement_continues {
            self.visible.get_or_insert(previous);
            reference.clone()
        } else if let Some(visible) = self.visible.as_mut().filter(|_| live) {
            *visible = Arc::new(compositor.apply(visible, &update, &sources, pts)?);
            visible.clone()
        } else {
            self.visible = None;
            reference.clone()
        };
        self.previous = Some((trace.epoch, trace.frame_id, reference));
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vnt_regions::{BiPlanar, Plan, Rect};

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    #[ignore = "requires hardware H.264/HEVC, D3D11 or Metal; synthetic pixels only"]
    fn hardware_atlas_restarts_after_full_keyframe() {
        use vnt_codec::{create_encoder_for_mode, EncodeParams};
        use vnt_proto::{pb::EncoderMode, Codec};

        let gpu = Gpu::new().unwrap();
        let (width, height) = (640, 384);
        let viewport = crate::Viewport {
            x: 0,
            y: 0,
            width,
            height,
            window_width: width,
            window_height: height,
            visible: true,
        };
        let plan = Plan {
            route: Route::Atlas,
            tier: Some(1),
            moves: vec![],
            copies: vec![Move {
                src_x: 0,
                src_y: 0,
                dst: Rect {
                    x: 32,
                    y: 32,
                    w: 64,
                    h: 64,
                },
            }],
            near: false,
            packed_444: false,
        };
        let (aw, ah) = plan.dimensions(width as u16, height as u16).unwrap();
        let mut atlas = EncodeParams::new(aw.into(), ah.into(), 60, 4000);
        atlas.atlas_qp = vnt_regions::coder::ATLAS_QP;
        atlas.gop = u16::MAX.into();
        let mut white = vec![128; aw as usize * ah as usize * 3 / 2];
        white[..aw as usize * ah as usize].fill(235);
        let black = vec![0; (width * height * 4) as usize];

        for (codec, name) in [(Codec::H264, "h264"), (Codec::Hevc, "hevc")] {
            let cfg = StreamConfig {
                stream_id: 1,
                generation: 1,
                epoch: 1,
                width,
                height,
                codec: name.into(),
                fps: 60,
                video_format: 0,
                video_capabilities: vnt_proto::VIDEO_CAP_ALL_SDR,
            };
            let encode_idr = |params, pixels: &[u8]| {
                let mut encoder = create_encoder_for_mode(codec, EncoderMode::Hardware).unwrap();
                encoder.configure(&params).unwrap();
                assert!(encoder.is_hardware());
                encoder.force_keyframe().unwrap();
                let mut output = Vec::new();
                encoder.encode(pixels, 0, &mut output).unwrap();
                assert_eq!(output.len(), 1);
                assert!(output[0].keyframe);
                output.pop().unwrap().data
            };
            let full = encode_idr(EncodeParams::new(width, height, 60, 4000), &black);
            let patch = encode_idr(atlas, &white);
            let mut decoder = Decoder::new(name, width, height, true, &gpu).unwrap();
            let mut canvas = RegionCanvas::default();
            for id in [1, 3] {
                let mut trace = FrameTrace {
                    epoch: cfg.epoch,
                    frame_id: id,
                    ..Default::default()
                };
                let base = Arc::new(
                    decode_one(&mut decoder, &full, id as u32, (width, height), 0).unwrap(),
                );
                assert_ne!(base.info.hardware, 0);
                canvas.replace(base.clone(), &trace, true);
                trace.frame_id += 1;
                trace.region_base = Some(id);
                let pts = trace.frame_id as u32;
                let mut wire = plan.header(id as u32, width as u16, height as u16);
                wire.extend_from_slice(&patch);
                // Even a cached decoder needs a new atlas IDR after a full reset.
                assert!(canvas
                    .apply(&cfg, &gpu, &mut decoder, &trace, &wire, pts)
                    .is_err());
                wire[17] |= 1;
                let frame = canvas
                    .apply(&cfg, &gpu, &mut decoder, &trace, &wire, pts)
                    .unwrap();
                let pixels = gpu.validation_pixels(&frame, viewport).unwrap();
                let offset = (48 * width as usize + 48) * 4;
                assert!(pixels[offset..offset + 3].iter().all(|c| *c >= 245));
                assert!(pixels[..3].iter().all(|c| *c <= 10));
                let original = gpu.validation_pixels(&base, viewport).unwrap();
                assert!(original[offset..offset + 3].iter().all(|c| *c <= 10));
            }
        }
    }

    #[test]
    #[ignore = "requires D3D11/Metal and the native video SDK"]
    fn immutable_canvas_applies_moves_and_inline_only_after_validation() {
        #[cfg(not(windows))]
        let gpu = Gpu::new().unwrap();
        let cfg = StreamConfig {
            stream_id: 1,
            generation: 1,
            epoch: 3,
            width: 192,
            height: 128,
            codec: "h264".into(),
            fps: 60,
            video_format: 0,
            video_capabilities: vnt_proto::VIDEO_CAP_ALL_SDR,
        };
        let viewport = crate::Viewport {
            x: 0,
            y: 0,
            width: 192,
            height: 128,
            window_width: 192,
            window_height: 128,
            visible: true,
        };
        for hw in [false, true] {
            if !hw && !crate::SOFTWARE_DECODE_SUPPORTED {
                continue;
            }
            #[cfg(windows)]
            let (gpu, context) = crate::gpu::tests::gpui_text_device();
            let mut decoder = Decoder::new("h264", 192, 128, hw, &gpu).unwrap();
            let base =
                Arc::new(decode_one(&mut decoder, crate::PROBES[0].1, 1, (192, 128), 0).unwrap());
            let original = gpu.validation_pixels(&base, viewport).unwrap();
            let mut canvas = RegionCanvas::default();
            canvas.replace(
                base.clone(),
                &FrameTrace {
                    epoch: 3,
                    frame_id: 10,
                    ..Default::default()
                },
                true,
            );
            let mut trace = FrameTrace {
                epoch: 3,
                frame_id: 11,
                region_base: Some(10),
                ..Default::default()
            };
            let block = |x| Move {
                src_x: 0,
                src_y: 0,
                dst: Rect {
                    x,
                    y: 0,
                    w: 32,
                    h: 32,
                },
            };
            let plan = Plan {
                route: Route::Atlas,
                tier: Some(1),
                moves: vec![block(32)],
                copies: vec![block(0)],
                near: false,
                packed_444: false,
            };
            let y = vec![235; 192 * 128];
            let uv = vec![128; 192 * 64];
            let wire = vnt_regions::inline(
                &plan,
                BiPlanar::new(&y, 192, &uv, 192, 192, 128, false).unwrap(),
                10,
            )
            .unwrap();
            assert!(canvas
                .apply(&cfg, &gpu, &mut decoder, &trace, &wire[..43], 2)
                .is_err());
            trace.epoch += 1;
            assert!(canvas
                .apply(&cfg, &gpu, &mut decoder, &trace, &wire, 2)
                .is_err());
            trace.epoch -= 1;
            let frame = canvas
                .apply(&cfg, &gpu, &mut decoder, &trace, &wire, 2)
                .unwrap();
            // The window starts its own opaque draw after the worker composed the canvas.
            #[cfg(windows)]
            unsafe {
                context.ClearState()
            };
            let result = gpu.validation_pixels(&frame, viewport).unwrap();
            assert!(
                result[..3].iter().all(|c| *c >= 250),
                "white patch: {:?}",
                &result[..4]
            );
            assert_eq!(&result[48 * 4..48 * 4 + 4], &original[16 * 4..16 * 4 + 4]);
            assert_eq!(gpu.validation_pixels(&base, viewport).unwrap(), original);
            // The SDK must read the composited canvas, including moved and unmodified pixels.
            let picture = frame.output_pixels(&gpu, false, Vec::new()).unwrap();
            let before = base.output_pixels(&gpu, false, Vec::new()).unwrap();
            assert_eq!(
                (picture.width, picture.height, picture.pts_us),
                (192, 128, 2000)
            );
            let mut pixels = vec![0; picture.byte_len()];
            let mut previous = vec![0; before.byte_len()];
            picture.copy_to(&mut pixels).unwrap();
            before.copy_to(&mut previous).unwrap();
            assert_eq!(pixels[0], 235);
            assert_eq!(pixels[48], previous[16]);
            assert_eq!(pixels[96 * 192..128 * 192], previous[96 * 192..128 * 192]);
            assert!(canvas
                .apply(&cfg, &gpu, &mut decoder, &trace, &wire, 3)
                .is_err());
        }
    }
}
