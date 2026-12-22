//! 独立的 4K QSV 编码基准。
//!
//! 只在开始阶段取少量真实 GPU 捕获纹理，测量阶段反复提交这些纹理，
//! 不计入抓屏等待、网络发送、解码或呈现时间。
//! `cargo run --release -p vnt-codec --example qsv_4k_bench -- [frames=300] [fps=60] [hevc|h264] [kbps=30000]`

#[cfg(windows)]
#[path = "../../vnt-capture/tests/support/motion.rs"]
mod motion;

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use screencap::{CaptureType, Monitor, ScreenGrabber};
    use std::time::Instant;
    use vnt_codec::{create_encoder_for_mode, EncodeParams};
    use vnt_proto::pb::EncoderMode;

    let args: Vec<_> = std::env::args().collect();
    let frame_count = args
        .get(1)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(300)
        .max(60);
    let fps = args
        .get(2)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(60)
        .clamp(1, 144);
    let codec = match args.get(3).map(String::as_str) {
        Some("h264") => vnt_proto::Codec::H264,
        _ => vnt_proto::Codec::Hevc,
    };
    let bitrate_kbps = args
        .get(4)
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(30_000)
        .clamp(1_000, 500_000);

    let _timer = motion::Timer::new();
    let _motion = motion::Stimulus::new()?;
    let monitor = Monitor::primary()?;
    let mut grabber = ScreenGrabber::new(&monitor, CaptureType::Compatible)?;
    let first = loop {
        match grabber.next_native_frame() {
            Ok(Some(frame)) => break frame,
            Ok(None) => return Err("capture backend did not provide a GPU texture".into()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => return Err(error.into()),
        }
    };
    if (first.width, first.height) != (3_840, 2_160) {
        return Err(format!(
            "primary GPU texture is {}x{}; switch the primary display to 3840x2160",
            first.width, first.height
        )
        .into());
    }
    let params = EncodeParams::new(first.width, first.height, fps, bitrate_kbps);
    let mut encoder = create_encoder_for_mode(codec, EncoderMode::Hardware)?;
    encoder.configure(&params)?;
    if !encoder.is_hardware() || !encoder.name().starts_with("QSV / VPL") {
        return Err(format!("unexpected encoder: {}", encoder.name()).into());
    }
    println!(
        "QSV_BENCH_START codec={} size={}x{} fps={} target_kbps={} encoder={}",
        codec.as_str(),
        first.width,
        first.height,
        fps,
        bitrate_kbps,
        encoder.name()
    );

    let warmup = 30usize;
    let mut encode_ms = Vec::with_capacity(frame_count);
    let mut transfer_us = Vec::with_capacity(frame_count);
    let mut transform_us = Vec::with_capacity(frame_count);
    let mut codec_us = Vec::with_capacity(frame_count);
    let mut packet_count = 0usize;
    let mut output_bytes = 0usize;
    let started = Instant::now();
    for index in 0..warmup + frame_count {
        let native = &first;
        let mut packets = Vec::new();
        let tick = Instant::now();
        if !encoder.encode_native(native, index as u64 * 1_000 / fps as u64, &mut packets)? {
            return Err("encoder fell back from the native GPU path".into());
        }
        if index >= warmup {
            encode_ms.push(tick.elapsed().as_secs_f64() * 1_000.0);
            if let Some(stages) = encoder.last_stages() {
                transfer_us.push(stages.transfer_us);
                transform_us.push(stages.transform_us);
                codec_us.push(stages.codec_us);
            }
            packet_count += packets.len();
            output_bytes += packets
                .iter()
                .map(|packet| packet.data.len())
                .sum::<usize>();
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    encode_ms.sort_by(f64::total_cmp);
    let percentile = |values: &[f64], percent: usize| -> f64 {
        values
            .get(values.len() * percent / 100)
            .copied()
            .unwrap_or_default()
    };
    let stage_percentile = |values: &[u64], percent: usize| -> f64 {
        values
            .get(values.len() * percent / 100)
            .map(|value| *value as f64 / 1_000.0)
            .unwrap_or_default()
    };
    transfer_us.sort_unstable();
    transform_us.sort_unstable();
    codec_us.sort_unstable();
    println!(
        "QSV_BENCH_STAGES transfer_ms_p50={:.2} transfer_ms_p95={:.2} transform_submit_ms_p50={:.2} transform_submit_ms_p95={:.2} codec_wait_ms_p50={:.2} codec_wait_ms_p95={:.2}",
        stage_percentile(&transfer_us, 50),
        stage_percentile(&transfer_us, 95),
        stage_percentile(&transform_us, 50),
        stage_percentile(&transform_us, 95),
        stage_percentile(&codec_us, 50),
        stage_percentile(&codec_us, 95),
    );
    println!(
        "QSV_BENCH_RESULT codec={} size={}x{} frames={} seconds={:.3} throughput_fps={:.2} encode_ms_p50={:.2} encode_ms_p95={:.2} encode_ms_max={:.2} packets={} output_mib={:.2}",
        codec.as_str(),
        first.width,
        first.height,
        frame_count,
        elapsed,
        frame_count as f64 / elapsed,
        percentile(&encode_ms, 50),
        percentile(&encode_ms, 95),
        encode_ms.last().copied().unwrap_or_default(),
        packet_count,
        output_bytes as f64 / (1024.0 * 1024.0),
    );
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This QSV benchmark requires Windows.");
}
