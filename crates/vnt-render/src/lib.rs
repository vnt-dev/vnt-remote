//! Native decoding and GPU presentation. No Tauri or browser objects cross this API.
mod cursor;
mod decoder;
pub mod gpu;
#[cfg(all(test, any(windows, target_os = "macos")))]
mod hdr_test;
pub mod session;
mod telemetry;
pub use gpu::Viewport;
pub use session::Session;
#[cfg(all(test, target_os = "macos"))]
mod metal_test;
#[cfg(all(test, windows))]
mod window_test;

const PROBES: [(&str, &[u8]); 3] = [
    ("h264", include_bytes!("../fixtures/h264.bin")),
    ("hevc", include_bytes!("../fixtures/hevc.bin")),
    ("av1", include_bytes!("../fixtures/av1.bin")),
];

fn probe_codec(gpu: &gpu::Gpu, codec: &str, data: &[u8], hardware: bool) -> anyhow::Result<()> {
    let mut decoder = decoder::Decoder::new(codec, 192, 128, hardware, gpu)?;
    let mut frames = decoder.decode(data, 0)?;
    frames.extend(decoder.flush()?);
    let frame = frames
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Decoder returned no frame"))?;
    anyhow::ensure!(
        (frame.info.hardware != 0) == hardware,
        "Unexpected decoder fallback"
    );
    anyhow::ensure!(
        (frame.info.width, frame.info.height) == (192, 128),
        "Invalid probe frame dimensions"
    );
    gpu.probe_import(std::sync::Arc::new(frame))?;
    Ok(())
}

pub fn probe_hevc444(gpu: &gpu::Gpu) -> anyhow::Result<()> {
    let mut decoder = decoder::Decoder::new("hevc", 192, 128, true, gpu)?;
    let mut frames = decoder.decode(include_bytes!("../fixtures/hevc444.bin"), 0)?;
    frames.extend(decoder.flush()?);
    let frame = frames
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No HEVC 4:4:4 output"))?;
    anyhow::ensure!(
        frame.info.hardware != 0 && matches!(frame.info.format, 4 | 6),
        "HEVC 4:4:4 hardware format was not preserved"
    );
    anyhow::ensure!(
        (frame.info.width, frame.info.height) == (192, 128),
        "Invalid HEVC 4:4:4 dimensions"
    );
    gpu.probe_import(std::sync::Arc::new(frame))?;
    Ok(())
}

/// Verify real Main10 PQ/BT.2020 decoding and P010 GPU import.
pub fn probe_hevc_hdr(gpu: &gpu::Gpu) -> anyhow::Result<()> {
    probe_hdr(gpu, false)
}
pub fn probe_hevc_hdr444(gpu: &gpu::Gpu) -> anyhow::Result<()> {
    probe_hdr(gpu, true)
}
fn probe_hdr(gpu: &gpu::Gpu, full_chroma: bool) -> anyhow::Result<()> {
    let mut decoder = decoder::Decoder::new("hevc", 192, 128, true, gpu)?;
    let mut frames = decoder.decode(
        if full_chroma {
            include_bytes!("../fixtures/hevc-hdr444.bin").as_slice()
        } else {
            include_bytes!("../fixtures/hevc-hdr.bin").as_slice()
        },
        0,
    )?;
    frames.extend(decoder.flush()?);
    let frame = frames
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No HDR output"))?;
    anyhow::ensure!(
        frame.info.matches_format(if full_chroma { 3 } else { 2 })
            && (frame.info.width, frame.info.height) == (192, 128),
        "HDR hardware format or color information was not preserved"
    );
    gpu.probe_import(std::sync::Arc::new(frame))
}

/// Probe a real frame through the selected decoder and GPU plane importer.
/// The result describes 8-bit 4:2:0 support, not every possible codec profile.
pub fn probe(gpu: &gpu::Gpu) -> Vec<serde_json::Value> {
    PROBES.into_iter().map(|(codec,data)| {
        let full_chroma = codec=="hevc" && probe_hevc444(gpu).is_ok();
        let hdr = codec=="hevc" && probe_hevc_hdr(gpu).is_ok();
        let hdr444 = if codec=="hevc" { probe_hevc_hdr444(gpu) } else { Err(anyhow::anyhow!("HDR 4:4:4 requires HEVC")) };
        let software = probe_codec(gpu,codec,data,false);
        let hardware = probe_codec(gpu,codec,data,true);
        serde_json::json!({"codec":codec,"software":software.is_ok(),"hardware":hardware.is_ok(),"hevc444":full_chroma,"hevcHdr":hdr,"hevcHdr444":hdr444.is_ok(),"hevcHdr444Reason":hdr444.err().map(|e| e.to_string()),
            "hardwareReason":hardware.err().map(|e|e.to_string()),"softwareReason":software.err().map(|e|e.to_string())})
    }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires VideoToolbox/D3D11 HEVC 4:4:4 hardware"]
    fn hardware_444_decode_and_import() {
        let gpu = super::gpu::Gpu::new().unwrap();
        super::probe_hevc444(&gpu).unwrap();
    }

    #[test]
    #[ignore = "requires a D3D11/Metal GPU and the native video SDK runtime"]
    fn real_decoder_and_gpu_probe() {
        let gpu = super::gpu::Gpu::new().unwrap();
        for result in super::probe(&gpu) {
            eprintln!("{result}");
            assert_eq!(result["software"], true, "{result}");
        }
    }
}
