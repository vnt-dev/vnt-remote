//! Cancellable backpressure for the encoder thread.
use super::VideoOut;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Every creation path (including desktop recovery and format fallback) must
/// retain independent output. A VT encoder without a waker becomes synchronous.
pub(super) fn create_encoder(
    codec: vnt_proto::Codec,
    mode: vnt_proto::pb::EncoderMode,
    wake: &Arc<dyn Fn() + Send + Sync>,
) -> Result<Box<dyn vnt_codec::VideoEncoder>, vnt_codec::EncodeError> {
    let mut encoder = vnt_codec::create_encoder_for_mode(codec, mode)?;
    encoder.set_waker(wake.clone());
    Ok(encoder)
}

pub(super) fn reserve_output(
    runtime: &tokio::runtime::Handle,
    tx: &mpsc::Sender<VideoOut>,
    cancel: &CancellationToken,
) -> Option<(mpsc::OwnedPermit<VideoOut>, Duration)> {
    let started = Instant::now();
    let permit = runtime.block_on(async {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            permit = tx.clone().reserve_owned() => permit.ok(),
        }
    })?;
    Some((permit, started.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use vnt_capture::CapturedFrame;

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires VideoToolbox hardware; synthetic pixels, no screen access"]
    fn recreated_hardware_encoder_wakes_and_delivers_a_static_tail() {
        for codec in [vnt_proto::Codec::H264, vnt_proto::Codec::Hevc] {
            for _generation in 0..2 {
                let (tx, rx) = std::sync::mpsc::channel();
                let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    let _ = tx.send(());
                });
                let mut encoder =
                    create_encoder(codec, vnt_proto::pb::EncoderMode::Auto, &wake).unwrap();
                assert!(encoder.is_hardware() && encoder.independent_output());
                let params = vnt_codec::EncodeParams::new(320, 240, 60, 1000);
                encoder.configure(&params).unwrap();
                assert_eq!(
                    encoder
                        .reconfigure(&params, vnt_codec::QualityTier::Balanced)
                        .unwrap(),
                    vnt_codec::ReconfigureResult::Unchanged,
                );
                let mut packets = Vec::new();
                encoder
                    .encode(&vec![128; 320 * 240 * 4], 17, &mut packets)
                    .unwrap();
                assert!(
                    packets.is_empty(),
                    "submission must not synchronously consume output"
                );
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("static tail lost its completion wake");
                encoder.poll_output(&mut packets).unwrap();
                assert_eq!(packets.len(), 1);
                assert_eq!(packets[0].pts_ms, 17);
                assert!(packets[0].keyframe && packets[0].encode_end_us.is_some());
            }
        }
    }

    fn output(pts_ms: u32) -> VideoOut {
        VideoOut {
            dependencies: None,
            config_revision: 0,
            desktop_generation: 0,
            seq: pts_ms as u16,
            keyframe: pts_ms == 0,
            pts_ms,
            data: vec![pts_ms as u8],
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backpressure_preserves_encoded_order_and_cancellation_wakes_encoder() {
        let runtime = tokio::runtime::Handle::current();
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        tx.send(output(0))
            .await
            .unwrap_or_else(|_| panic!("closed"));
        let stop = cancel.clone();
        let encoder = tokio::task::spawn_blocking(move || {
            let (permit, _) = reserve_output(&runtime, &tx, &stop).unwrap();
            permit.send(output(1));
            reserve_output(&runtime, &tx, &stop).is_none()
        });
        assert_eq!(rx.recv().await.unwrap().pts_ms, 0);
        while rx.is_empty() {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        assert!(tokio::time::timeout(Duration::from_secs(1), encoder)
            .await
            .unwrap()
            .unwrap());
        assert_eq!(rx.recv().await.unwrap().pts_ms, 1);
    }

    #[test]
    fn pipeline_frames_are_released_when_dropped() {
        // 管线不再归还原始帧：帧随 Arc 释放，不设回收/复用步骤
        let frame = Arc::new(CapturedFrame {
            #[cfg(any(windows, target_os = "macos"))]
            native: None,
            source_monitor: None,
            desktop_generation: 0,
            cursor_embedded: false,
            captured_at: Instant::now(),
            width: 2,
            height: 2,
            bgra: vec![0; 16],
            pts_ms: 0,
            capture_ms: 0,
        });
        let weak = Arc::downgrade(&frame);
        drop(frame);
        assert!(weak.upgrade().is_none());
    }
}
