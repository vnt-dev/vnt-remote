//! Explicit real-window smoke tests; never run on an unattended CI desktop.
use crate::{
    decoder::Decoder,
    gpu::{Display, Gpu, Viewport},
};
use std::{sync::Arc, time::Duration};
use windows::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
};

#[path = "../../vnt-capture/tests/support/motion.rs"]
mod motion;

#[test]
#[ignore = "opens a moving desktop stimulus; requires an interactive desktop and MF hardware"]
fn mf_capture_decode_present_at_30fps_across_wire_budget_changes() {
    use std::time::Instant;
    use vnt_codec::{EncodeParams, QualityTier, ReconfigureResult, VideoEncoder};
    let codec = match std::env::var("VNT_MF_BENCH_CODEC").as_deref() {
        Ok("h264") => vnt_proto::Codec::H264,
        Ok("hevc") | Err(_) => vnt_proto::Codec::Hevc,
        other => panic!("unsupported MF test codec: {other:?}"),
    };
    let _timer = motion::Timer::new();
    let mut encoder = vnt_codec::mf::MfEncoder::new(codec).unwrap();
    assert!(
        encoder.is_hardware(),
        "MF test must not silently use software"
    );
    let _motion = motion::Stimulus::new().unwrap();
    let source = vnt_capture::SharedCapture::monitor(0);
    let mut capture = source.subscribe(30).unwrap();
    let first = capture.recv().unwrap();
    let (width, height) = (first.width, first.height);
    let mut params = EncodeParams::new(width, height, 30, 8000);
    encoder.configure(&params).unwrap();
    let gpu = Gpu::new().unwrap();
    let mut decoder = Decoder::new(codec.as_str(), width, height, true, &gpu).unwrap();
    let window = Window::new();
    unsafe {
        let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
    }
    let mut display = unsafe { Display::new(gpu.clone(), window.surface()) }.unwrap();
    let viewport = Viewport {
        x: 0,
        y: 0,
        width: 320,
        height: 240,
        window_width: 320,
        window_height: 240,
        visible: true,
    };
    let mut results = Vec::new();
    let mut pts = 0;
    let mut last_decoded_pts = None;
    let mut previous_present = None;
    let mut timings = std::collections::BTreeMap::new();
    for kbps in [8000, 6006, 8000] {
        params.bitrate_kbps = kbps;
        let reconfigure_started = Instant::now();
        let reconfigured = encoder.reconfigure(&params, QualityTier::Speed).unwrap();
        if matches!(reconfigured, ReconfigureResult::Rebuilt { .. }) {
            decoder = Decoder::new(codec.as_str(), width, height, true, &gpu).unwrap();
            timings.clear();
        }
        let reconfigure_ms = reconfigure_started.elapsed().as_secs_f64() * 1000.;
        let mut first_present_gap = None;
        let mut started = Instant::now();
        let mut samples = Vec::new();
        let mut presented = 0;
        let mut bytes = 0;
        let mut max_gap = Duration::ZERO;
        let mut last_presented = None;
        for index in 0..330 {
            if index == 30 {
                started = Instant::now();
            }
            let frame = capture.recv().expect("capture stopped");
            let native = frame.native.as_ref().expect("capture fell back to CPU");
            let begin = Instant::now();
            timings.insert(pts, (frame.captured_at, begin, 0u64));
            let mut packets = Vec::new();
            assert!(
                encoder.encode_native(native, pts, &mut packets).unwrap(),
                "MF GPU input unavailable on this adapter"
            );
            assert!(!native.has_cpu_pixels(), "MF path read back capture pixels");
            pts += 1000 / 30;
            for packet in packets {
                let timing = timings
                    .get_mut(&packet.pts_ms)
                    .expect("unknown encoder PTS");
                timing.2 = timing.1.elapsed().as_micros() as u64;
                if index >= 30 {
                    bytes += packet.data.len();
                }
                for decoded in decoder.decode(&packet.data, packet.pts_ms as u32).unwrap() {
                    assert_ne!(decoded.info.hardware, 0, "decoder fell back to software");
                    assert!(
                        last_decoded_pts.is_none_or(|last| decoded.info.pts > last),
                        "decoder output was reordered or repeated"
                    );
                    last_decoded_pts = Some(decoded.info.pts);
                    let (captured_at, _, encode_us) = timings
                        .remove(&(decoded.info.pts as u64))
                        .expect("unknown decoder PTS");
                    let decoded = Arc::new(decoded);
                    let deadline = Instant::now() + Duration::from_secs(1);
                    while !display.draw(decoded.clone(), viewport).unwrap() {
                        assert!(Instant::now() < deadline, "presentation stopped");
                        window.pump();
                    }
                    let now = Instant::now();
                    if index == 0 {
                        first_present_gap = previous_present.map(|last| now - last);
                    }
                    previous_present = Some(now);
                    if index >= 30 {
                        if let Some(last) = last_presented {
                            max_gap = max_gap.max(now - last);
                        }
                        last_presented = Some(now);
                        presented += 1;
                        samples.push((encode_us, captured_at.elapsed().as_micros() as u64));
                    }
                }
            }
            window.pump();
        }
        let seconds = started.elapsed().as_secs_f64();
        assert!(
            presented >= 270,
            "MF lost more than 10% of the submitted steady frames: {presented}"
        );
        assert!(
            max_gap < Duration::from_millis(500),
            "MF presentation stalled: {max_gap:?}"
        );
        let p95 = |column: usize| {
            let mut values: Vec<_> = samples
                .iter()
                .map(|&(encode, total)| if column == 0 { encode } else { total })
                .collect();
            values.sort_unstable();
            values[(values.len() * 95).div_ceil(100) - 1] as f64 / 1000.
        };
        results.push(serde_json::json!({"budgetKbps":kbps,"presented":presented,"reconfigure":format!("{reconfigured:?}"),
            "reconfigureMs":reconfigure_ms,"firstPresentGapMs":first_present_gap.map(|gap: Duration|gap.as_secs_f64()*1000.),
            "seconds":seconds,"presentSubmitFps":f64::from(presented)/seconds,
            "actualKbps":bytes as f64 * 8. / 1000. / seconds,
            "encodeP95Ms":p95(0),"captureToSubmitP95Ms":p95(1),
            "maxPresentGapMs":max_gap.as_secs_f64()*1000.}));
    }
    eprintln!(
        "MF_BUDGET_PRESENT {}",
        serde_json::json!({"codec":codec.as_str(),
        "encoder":encoder.name(),"width":width,"height":height,"fps":30,
        "method":"MF GPU input, D3D11VA, GPU present; no network or physical scanout measurement",
        "physicalDisplayTime":null,"results":&results})
    );
    for result in results {
        assert!(
            result["actualKbps"].as_f64().unwrap() <= result["budgetKbps"].as_f64().unwrap() * 1.15,
            "MF acknowledged a rate update but did not honor the payload budget: {result}"
        );
    }
}

#[test]
#[ignore = "requires Intel QSV and hardware D3D11VA; keeps one decoder across rate resets"]
fn qsv_rate_changes_keep_the_existing_hardware_decoder_and_gpu_import_alive() {
    use vnt_codec::{QualityTier, ReconfigureResult};
    let gpu = Gpu::new().unwrap();
    for codec in [vnt_proto::Codec::H264, vnt_proto::Codec::Hevc] {
        let mut encoder = vnt_codec::create_encoder(codec, true).unwrap();
        let mut params = vnt_codec::EncodeParams::new(1920, 1080, 60, 30000);
        params.gop = 600;
        encoder.configure(&params).unwrap();
        assert!(encoder.name().starts_with("QSV"));
        let mut decoder = Decoder::new(codec.as_str(), 1920, 1080, true, &gpu).unwrap();
        let mut pixels = vec![128; 1920 * 1080 * 4];
        let mut frame = 0;
        let mut decoded = 0;
        for kbps in [30000, 8000, 14000, 21000, 30000] {
            params.bitrate_kbps = kbps;
            assert!(!matches!(
                encoder.reconfigure(&params, QualityTier::Speed).unwrap(),
                ReconfigureResult::Rebuilt { .. }
            ));
            for _ in 0..30 {
                pixels[0] = frame as u8;
                let mut output = Vec::new();
                encoder
                    .encode(&pixels, frame * 1000 / 60, &mut output)
                    .unwrap();
                for packet in output {
                    for result in decoder.decode(&packet.data, packet.pts_ms as u32).unwrap() {
                        assert_ne!(result.info.hardware, 0);
                        gpu.probe_import(Arc::new(result)).unwrap();
                        decoded += 1;
                    }
                }
                frame += 1;
            }
        }
        for result in decoder.flush().unwrap() {
            assert_ne!(result.info.hardware, 0);
            gpu.probe_import(Arc::new(result)).unwrap();
            decoded += 1;
        }
        assert_eq!(decoded, 150);
        eprintln!("{codec:?}: {decoded} frames decoded and GPU-imported across four rate changes without a decoder replacement");
    }
}

#[test]
#[ignore = "requires Intel HEVC QSV with VBR and D3D11VA on the local adapter"]
fn qsv_low_delay_vbr_encodes_desktop_motion_within_peak_frame_budget() {
    use vnt_codec::{EncodeParams, QualityTier};
    let codec = vnt_proto::Codec::Hevc;
    let quality = QualityTier::Balanced;
    let gpu = Gpu::new().unwrap();
    let mut params = EncodeParams::new(1920, 1080, 30, 6006);
    params.peak_bitrate_kbps = 7100;
    let mut encoder = vnt_codec::create_encoder(codec, true).unwrap();
    encoder.reconfigure(&params, quality).unwrap();
    assert!(encoder.is_variable_bitrate(), "{}", encoder.name());
    let mut decoder =
        Decoder::new(codec.as_str(), params.width, params.height, true, &gpu).unwrap();
    let stride = params.width as usize * 4;
    let mut background = vec![0; stride * params.height as usize];
    for (index, pixel) in background.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = index % (stride / 4);
        let y = index / (stride / 4);
        pixel.copy_from_slice(&[35 + (y / 17 + x / 31) as u8, 68 + (y / 11) as u8, 55, 255]);
    }
    let mut panel = vec![0; 960 * 540 * 4];
    for (index, pixel) in panel.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = index % 960;
        let y = index / 960;
        let luminance = if y % 19 < 2 || (x % 11 <= 2 && y % 19 < 11) {
            180
        } else {
            32
        };
        pixel.copy_from_slice(&[luminance, luminance, luminance, 255]);
    }
    let mut pixels = background.clone();
    let mut decoded = 0;
    let mut largest = 0;
    let mut keyframes = Vec::new();
    for frame in 0..360 {
        if frame == 90 {
            params.bitrate_kbps = 5600;
            params.peak_bitrate_kbps = 6900;
            let result = encoder.reconfigure(&params, quality).unwrap();
            eprintln!("QSV VBR budget update: {result:?}");
            assert!(encoder.is_variable_bitrate());
        }
        if frame == 330 {
            encoder.force_keyframe().unwrap();
        }
        pixels.copy_from_slice(&background);
        let x = 96 + frame % 60 * 10;
        for (row, source) in panel.as_chunks::<{ 960 * 4 }>().0.iter().enumerate() {
            let start = (row + 120) * stride + x * 4;
            pixels[start..start + source.len()].copy_from_slice(source);
        }
        let mut packets = Vec::new();
        encoder
            .encode(&pixels, frame as u64 * 1000 / 30, &mut packets)
            .unwrap();
        assert!(encoder.is_variable_bitrate(), "{}", encoder.name());
        assert_eq!(packets.len(), 1, "lookahead or dropped input at {frame}");
        let packet = packets.pop().unwrap();
        if packet.keyframe {
            keyframes.push(frame);
        }
        assert!(packet.data.len() * 8 <= params.peak_bitrate_kbps as usize * 100);
        largest = largest.max(packet.data.len());
        for result in decoder.decode(&packet.data, packet.pts_ms as u32).unwrap() {
            assert_ne!(result.info.hardware, 0);
            gpu.probe_import(Arc::new(result)).unwrap();
            decoded += 1;
        }
    }
    for result in decoder.flush().unwrap() {
        assert_ne!(result.info.hardware, 0);
        gpu.probe_import(Arc::new(result)).unwrap();
        decoded += 1;
    }
    assert_eq!(decoded, 360);
    // A driver may require a new sequence at a rate change.
    assert!(matches!(keyframes.as_slice(), [0, 330] | [0, 90, 330]));
    eprintln!("QSV VBR: decoded and imported {decoded} frames, keyframes {keyframes:?}, largest payload {largest} bytes");
}

#[test]
#[ignore = "opens a moving capture stimulus; requires vendor encoder and D3D11VA"]
fn capture_vendor_encode_decode_present_and_color() {
    use std::time::Instant;
    let _timer = motion::Timer::new();
    let _motion = motion::Stimulus::new().unwrap();
    let source = vnt_capture::SharedCapture::monitor(0);
    let mut capture = source.subscribe(60).unwrap();
    let gpu = Gpu::new().unwrap();
    let window = Window::new();
    let mut results = Vec::new();
    let mut raw_results = Vec::new();
    for codec in [vnt_proto::Codec::H264, vnt_proto::Codec::Hevc] {
        for cropped in [false, true] {
            let first = capture.recv().unwrap();
            assert!(
                first.width >= 1920 && first.height >= 1080,
                "1080p validation requires a suitable source display"
            );
            let crop = if cropped {
                [16, 16, (first.width - 32) & !1, (first.height - 32) & !1]
            } else {
                [0, 0, first.width, first.height]
            };
            let (width, height) = if cropped { (640, 360) } else { (1920, 1080) };
            let mut encoder = vnt_codec::create_encoder(codec, true).unwrap();
            encoder
                .configure(&vnt_codec::EncodeParams::new(width, height, 60, 12000))
                .unwrap();
            let mut decoder = Decoder::new(codec.as_str(), width, height, true, &gpu).unwrap();
            let mut display = unsafe { Display::new(gpu.clone(), window.surface()) }.unwrap();
            let viewport = Viewport {
                x: 0,
                y: 0,
                width,
                height,
                window_width: width,
                window_height: height,
                visible: true,
            };
            let count = if cropped {
                60
            } else {
                std::env::var("VNT_CAPTURE_BENCH_FRAMES")
                    .ok()
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(180)
                    .clamp(180, 3600)
            };
            let mut steady = Instant::now();
            let mut steady_elapsed = Duration::ZERO;
            let mut steady_drops = 0;
            let mut checked = 0;
            let mut raw = Vec::new();
            for i in 0..count {
                if i == 20 {
                    steady = Instant::now();
                    steady_drops = capture.dropped_frames();
                }
                let frame = capture.recv().expect("capture ended");
                let native = frame.native.as_ref().expect("capture fell back to CPU");
                let start = Instant::now();
                let mut packets = Vec::new();
                assert!(encoder
                    .encode_native_region(native, crop, frame.pts_ms, &mut packets)
                    .unwrap());
                assert!(
                    !native.has_cpu_pixels(),
                    "GPU encoding read back capture pixels"
                );
                assert!(encoder.is_hardware());
                assert_eq!(packets.len(), 1, "encoder buffered a low-delay frame");
                let encode_us = start.elapsed().as_micros() as u64;
                let start = Instant::now();
                let mut frames = decoder
                    .decode(&packets[0].data, packets[0].pts_ms as u32)
                    .unwrap();
                assert_eq!(frames.len(), 1);
                let decoded = Arc::new(frames.pop().unwrap());
                assert_ne!(decoded.info.hardware, 0, "D3D11VA fell back to CPU");
                let decode_us = start.elapsed().as_micros() as u64;
                let deadline = Instant::now() + Duration::from_secs(1);
                while !display.draw(decoded.clone(), viewport).unwrap() {
                    assert!(Instant::now() < deadline, "display stopped progressing");
                    window.pump();
                }
                if i >= 20 {
                    let capture_us = frame.captured_at.elapsed().as_micros() as u64;
                    let stages = encoder.last_stages().unwrap_or_default();
                    raw.push(serde_json::json!({"frame":i,"captureToSubmitUs":capture_us,
                        "encodeUs":encode_us,"decodeUs":decode_us,"transferUs":stages.transfer_us,
                        "transformSubmitUs":stages.transform_us,"codecWaitUs":stages.codec_us,
                        "submitElapsedUs":steady.elapsed().as_micros() as u64}));
                }
                if i + 1 == count {
                    steady_elapsed = steady.elapsed();
                    steady_drops = capture.dropped_frames().saturating_sub(steady_drops);
                    // Explicit final-frame validation only. The timed production
                    // path above performed no pixel readback.
                    let actual = gpu.validation_pixels(&decoded, viewport).unwrap();
                    let pixels = frame.pixels().unwrap();
                    for y in (16..height - 16).step_by(32) {
                        for x in (16..width - 16).step_by(32) {
                            let sx = crop[0]
                                + (u64::from(x) * u64::from(crop[2]) / u64::from(width)) as u32;
                            let sy = crop[1]
                                + (u64::from(y) * u64::from(crop[3]) / u64::from(height)) as u32;
                            let at = ((sy * frame.width + sx) * 4) as usize;
                            let expected = &pixels[at..at + 3];
                            // Classify flat regions in output-pixel units. The
                            // old 5x5 source test admitted points beside edges,
                            // especially after scaling; codec filtering affects
                            // that neighborhood even though the center is flat.
                            let rx = (8 * crop[2].div_ceil(width)) as i32;
                            let ry = (8 * crop[3].div_ceil(height)) as i32;
                            let flat = (-ry..=ry).all(|dy| {
                                (-rx..=rx).all(|dx| {
                                    let xx = sx as i32 + dx;
                                    let yy = sy as i32 + dy;
                                    if xx < 0
                                        || yy < 0
                                        || xx >= frame.width as i32
                                        || yy >= frame.height as i32
                                    {
                                        return false;
                                    }
                                    let at = (((sy as i32 + dy) as u32 * frame.width
                                        + (sx as i32 + dx) as u32)
                                        * 4) as usize;
                                    (0..3).all(|c| pixels[at + c].abs_diff(expected[c]) <= 2)
                                })
                            });
                            if !flat {
                                continue;
                            }
                            let target = ((y * width + x) * 4) as usize;
                            for c in 0..3 {
                                if actual[target + c].abs_diff(expected[2 - c]) > 24 {
                                    let mut nearby = 0u8;
                                    for dy in -8i32..=8 {
                                        for dx in -8i32..=8 {
                                            let at = (((sy as i32 + dy) as u32 * frame.width
                                                + (sx as i32 + dx) as u32)
                                                * 4)
                                                as usize;
                                            nearby = nearby.max(
                                                (0..3)
                                                    .map(|c| pixels[at + c].abs_diff(expected[c]))
                                                    .max()
                                                    .unwrap(),
                                            );
                                        }
                                    }
                                    panic!("{} cropped={cropped} at {x},{y}: decoded={:?}, source BGRA={expected:?}, 17x17 source deviation={nearby}",codec.as_str(),&actual[target..target+3]);
                                }
                            }
                            checked += 1;
                        }
                    }
                }
            }
            assert!(checked >= 20, "insufficient flat color validation samples");
            let all = |key: &str| {
                let mut values: Vec<_> = raw.iter().map(|v| v[key].as_u64().unwrap()).collect();
                values.sort_unstable();
                let q = |p: usize| {
                    values[(values.len() * p).div_ceil(100).saturating_sub(1)] as f64 / 1000.
                };
                serde_json::json!({"samples":values.len(),"p50_ms":q(50),"p90_ms":q(90),"p95_ms":q(95),"p99_ms":q(99)})
            };
            results.push(serde_json::json!({"codec":codec.as_str(),"encoder":encoder.name(),"crop":crop,"width":width,"height":height,
                "frames":count,"warmupFrames":20,"presentSubmitFps":f64::from(count-20)/steady_elapsed.as_secs_f64(),
                "captureToSubmit":all("captureToSubmitUs"),"encode":all("encodeUs"),"decode":all("decodeUs"),"colorSamples":checked,
                "transfer":all("transferUs"),"transformSubmit":all("transformSubmitUs"),"codecWait":all("codecWaitUs"),
                "steadyCaptureSubscriptionDrops":steady_drops,"physicalDisplayTime":null}));
            raw_results.push(serde_json::json!({"codec":codec.as_str(),"crop":crop,"width":width,"height":height,"samples":raw}));
        }
    }
    let report = serde_json::json!({"method":"same-process DXGI-first capture, GPU crop/scale/NV12, vendor encode, D3D11VA and flip-model present; final-frame readback only for color validation; no network/scanout acceptance","results":results});
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let stem = format!(
        "capture-vendor-d3d11-{profile}-{run}-{}",
        std::process::id()
    );
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../.cache/uu-low-latency/{stem}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    let raw_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../.cache/uu-low-latency/{stem}-frames.json"));
    std::fs::write(raw_path, serde_json::to_vec(&raw_results).unwrap()).unwrap();
    eprintln!("CAPTURE_VENDOR_D3D11 {report}");
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

struct Window(HWND);
impl Window {
    fn new() -> Self {
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            RegisterClassW(&WNDCLASSW {
                hInstance: instance.into(),
                lpfnWndProc: Some(window_proc),
                lpszClassName: w!("VntNativeVideoValidation"),
                ..Default::default()
            });
            Self(
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("VntNativeVideoValidation"),
                    w!("VNT native video validation"),
                    WS_OVERLAPPEDWINDOW,
                    32,
                    32,
                    336,
                    278,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .unwrap(),
            )
        }
    }
    fn pump(&self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, Some(self.0), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    unsafe fn surface(&self) -> usize {
        self.0 .0 as usize
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[test]
#[ignore = "opens a temporary native window; requires an interactive Windows desktop and D3D11 GPU"]
fn windows_present_resize_pause_and_release() {
    let window = Window::new();
    unsafe {
        let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
    }
    let gpu = Gpu::new().unwrap();
    eprintln!("native window GPU: D3D11");
    let mut display = unsafe { Display::new(gpu.clone(), window.surface()) }.unwrap();
    let mut submitted = 0;
    for (codec, data) in crate::PROBES.into_iter().chain([
        (
            "hevc",
            include_bytes!("../fixtures/hevc-hdr.bin").as_slice(),
        ),
        (
            "hevc",
            include_bytes!("../fixtures/hevc-hdr444.bin").as_slice(),
        ),
        crate::PROBES[0],
    ]) {
        for hardware in [false, true] {
            if hardware && crate::probe_codec(&gpu, codec, data, true).is_err() {
                continue;
            }
            let mut decoder = Decoder::new(codec, 192, 128, hardware, &gpu).unwrap();
            for frame_number in 0..12 {
                let frames = decoder.decode(data, frame_number * 16).unwrap();
                let viewport = Viewport {
                    x: 8,
                    y: 8,
                    width: if frame_number < 6 { 192 } else { 256 },
                    height: 128,
                    window_width: 320,
                    window_height: 240,
                    visible: true,
                };
                for frame in frames {
                    window.pump();
                    let frame = Arc::new(frame);
                    let mut success = false;
                    for _ in 0..5 {
                        if display.draw(frame.clone(), viewport).unwrap() {
                            success = true;
                            break;
                        }
                        window.pump();
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    assert!(
                        success,
                        "{codec} hardware={hardware}: swapchain never became ready"
                    );
                    submitted += 1;
                    gpu.wait().unwrap();
                }
                if frame_number == 5 {
                    unsafe {
                        SetWindowPos(
                            window.0,
                            None,
                            0,
                            0,
                            416,
                            318,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        )
                        .unwrap();
                    }
                    window.pump();
                    assert!(!display
                        .draw(
                            Arc::new(decoder.decode(data, 99).unwrap().remove(0)),
                            Viewport {
                                visible: false,
                                ..viewport
                            }
                        )
                        .unwrap());
                    assert!(display
                        .clear(Viewport {
                            window_width: 400,
                            window_height: 280,
                            ..viewport
                        })
                        .unwrap());
                }
            }
        }
    }
    {
        assert!(display
            .gpu_ms()
            .is_some_and(|elapsed| elapsed.is_finite() && elapsed >= 0.0));
    }
    eprintln!(
        "submitted={submitted}, GPU conversion/scale={:?} ms",
        display.gpu_ms()
    );
    assert!(submitted >= 36);
    // Destroy swapchain while the HWND is still alive, then recreate it repeatedly.
    drop(display);
    for _ in 0..5 {
        drop(unsafe { Display::new(gpu.clone(), window.surface()) }.unwrap());
    }
    let devices = crate::gpu::Devices::new(gpu.clone());
    gpu.invalidate();
    assert!(gpu.is_lost());
    let replacement = devices.recover().unwrap();
    assert!(!Arc::ptr_eq(&gpu, &replacement));
    let mut display = unsafe { Display::new(replacement.clone(), window.surface()) }.unwrap();
    let mut decoder = Decoder::new("h264", 192, 128, true, &replacement).unwrap();
    let frame = Arc::new(decoder.decode(crate::PROBES[0].1, 0).unwrap().remove(0));
    assert!(display
        .draw(
            frame,
            Viewport {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
                window_width: 320,
                window_height: 240,
                visible: true
            }
        )
        .unwrap());
    replacement.wait().unwrap();
}

#[test]
#[ignore = "requires the generated interframe H264 clip and a D3D11 adapter"]
fn hardware_copy_pool_survives_blocked_display_and_repeated_close() {
    let bytes = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.cache/native-video/validation/h264-1920x1080-60.packets"),
    )
    .expect("run scripts/generate-video-benchmark.py first");
    let mut packets = Vec::new();
    let mut remaining = bytes.as_slice();
    while !remaining.is_empty() {
        let size = u32::from_le_bytes(remaining[..4].try_into().unwrap()) as usize;
        packets.push(&remaining[4..4 + size]);
        remaining = &remaining[4 + size..];
    }
    assert!(packets.len() > 40);
    let gpu = Gpu::new().unwrap();
    for _ in 0..20 {
        let mut decoder = Decoder::new("h264", 1920, 1080, true, &gpu).unwrap();
        let mut held = Vec::new();
        // No display/GPU-completion wait: retain every available copy slot.
        // Subsequent reference pictures still decode while presentations drop.
        for (i, packet) in packets[..32].iter().enumerate() {
            held.extend(decoder.decode(packet, i as u32 * 17).unwrap());
        }
        assert_eq!(held.len(), 4, "presentation pool must remain bounded");
        gpu.wait().unwrap();
        held.clear();
        let frames = decoder.decode(packets[32], 32 * 17).unwrap();
        assert_eq!(
            frames.len(),
            1,
            "reference chain survives presentation loss"
        );
        // Decoder destruction must not free the newly submitted copy's source.
        drop(decoder);
        drop(frames);
    }
}

#[test]
#[ignore = "run scripts/generate-video-benchmark.py first; requires an interactive D3D11 desktop"]
fn windows_full_size_interframe_benchmark() {
    use std::time::Instant;
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.cache/native-video/validation");
    let clips: Vec<serde_json::Value> = serde_json::from_slice(
        &std::fs::read(directory.join(
            std::env::var("VNT_VIDEO_BENCH_MANIFEST").unwrap_or_else(|_| "clips.json".into()),
        ))
        .expect("run python scripts/generate-video-benchmark.py first"),
    )
    .unwrap();
    let window = Window::new();
    unsafe {
        let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
    }
    let gpu = Gpu::new().unwrap();
    let mut results = Vec::new();
    fn distribution(mut values: Vec<f64>) -> serde_json::Value {
        values.sort_by(f64::total_cmp);
        let percentile = |percent| values[(values.len() - 1) * percent / 100];
        serde_json::json!({"p50":percentile(50),"p95":percentile(95),"p99":percentile(99),"max":values.last()})
    }
    for clip in clips {
        let codec = clip["codec"].as_str().unwrap_or("h264");
        let (width, height, fps) = (
            clip["width"].as_u64().unwrap() as u32,
            clip["height"].as_u64().unwrap() as u32,
            clip["fps"].as_u64().unwrap() as u32,
        );
        let bytes = std::fs::read(directory.join(clip["file"].as_str().unwrap())).unwrap();
        let mut packets = Vec::new();
        let mut remaining = bytes.as_slice();
        while !remaining.is_empty() {
            let size = u32::from_le_bytes(remaining[..4].try_into().unwrap()) as usize;
            packets.push(&remaining[4..4 + size]);
            remaining = &remaining[4 + size..];
        }
        for hardware in [true, false] {
            let mut decoder = Decoder::new(codec, width, height, hardware, &gpu).unwrap();
            let mut display = unsafe { Display::new(gpu.clone(), window.surface()) }.unwrap();
            let viewport = Viewport {
                x: 0,
                y: 0,
                width,
                height,
                window_width: width,
                window_height: height,
                visible: true,
            };
            let mut decode = Vec::new();
            let mut submit = Vec::new();
            let mut gpu_times = Vec::new();
            let mut frame_work = Vec::new();
            let mut decoded = 0;
            let started = Instant::now();
            for (index, packet) in packets.iter().enumerate() {
                window.pump();
                let frame_start = Instant::now();
                let frames = decoder.decode(packet, index as u32 * 1000 / fps).unwrap();
                let decode_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(
                    frames.len(),
                    1,
                    "low-delay stream must produce one frame per access unit"
                );
                for frame in frames {
                    assert_eq!((frame.info.width, frame.info.height), (width, height));
                    assert_eq!(frame.info.hardware != 0, hardware);
                    decoded += 1;
                    let frame = Arc::new(frame);
                    let draw_start = Instant::now();
                    let mut submitted = false;
                    for _ in 0..10 {
                        if display.draw(frame.clone(), viewport).unwrap() {
                            submitted = true;
                            break;
                        }
                        window.pump();
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(submitted);
                    let submit_ms = draw_start.elapsed().as_secs_f64() * 1000.0;
                    gpu.wait().unwrap();
                    // Exclude setup/first shader compilation; keep the full-resolution
                    // render target even if the OS scales the visible test window.
                    if index >= 10 {
                        decode.push(decode_ms);
                        submit.push(submit_ms);
                        frame_work.push(frame_start.elapsed().as_secs_f64() * 1000.0);
                        if let Some(value) = display.gpu_ms() {
                            gpu_times.push(value);
                        }
                    }
                }
            }
            assert_eq!(decoded, clip["frames"].as_u64().unwrap());
            assert!(decoder.flush().unwrap().is_empty());
            let result = serde_json::json!({
                "codec":codec,
                "width":width,"height":height,"sourceFps":fps,"hardware":hardware,"frames":decoded,
                "wallSeconds":started.elapsed().as_secs_f64(),"decodeMs":distribution(decode),
                "submitMs":distribution(submit),"frameWorkMs":distribution(frame_work),
                "gpuMs":if gpu_times.is_empty(){serde_json::Value::Null}else{distribution(gpu_times)},
            });
            eprintln!("{result}");
            results.push(result);
        }
    }
    let report = serde_json::json!({
        "adapter":"D3D11 (see run hardware inventory)",
        "method":"unpaced sequential decode/draw/GPU-complete; first 10 frames excluded; no network, input, or scanout timing; no previous-renderer baseline",
        "results":results,
    });
    std::fs::write(
        directory.join(
            std::env::var("VNT_VIDEO_BENCH_REPORT").unwrap_or_else(|_| "windows-video.json".into()),
        ),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
}
