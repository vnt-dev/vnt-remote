//! Cancellable backpressure for the encoder thread.
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(any(windows, test))]
pub(super) struct StillSource {
    content: u64,
    embedded: bool,
    since: Instant,
    detail_until: Instant,
    refinements: u8,
}

#[cfg(any(windows, test))]
impl StillSource {
    const WINDOW: Duration = Duration::from_millis(450);

    pub fn new(content: u64, embedded: bool, since: Instant) -> Self {
        Self {
            content,
            embedded,
            since,
            detail_until: since + Self::WINDOW,
            refinements: 0,
        }
    }

    pub fn matches(&self, content: u64, embedded: bool) -> bool {
        self.content == content && self.embedded == embedded
    }

    pub fn idle(&self, now: Instant) -> bool {
        now.duration_since(self.since) >= Duration::from_millis(200)
    }

    // Keep paying down an existing keyframe or page change, but never let a
    // blinking caret renew its entire refinement window.
    pub fn minor_update(&mut self, content: u64, now: Instant) {
        self.content = content;
        self.since = now;
        if now >= self.detail_until {
            self.refinements = 0;
        }
    }

    pub fn take_refinement(&mut self, now: Instant) -> bool {
        let due = if self.since < self.detail_until {
            now < self.detail_until
                && now.duration_since(self.since) >= Duration::from_millis(32)
                && self.refinements < 12
        } else {
            self.idle(now) && now.duration_since(self.since) < Self::WINDOW && self.refinements == 0
        };
        if !due {
            return false;
        }
        self.refinements += 1;
        true
    }
}

// Only use DXGI bounds relative to the last submitted texture. Coalesced
// updates and WGC can still be cheap after the encoder removes CBR padding.
#[cfg(any(windows, test))]
pub(super) fn minor_change(
    bounds: Option<[u32; 4]>,
    crop: [u32; 4],
    bytes: usize,
    kbps: u32,
    fps: u32,
) -> bool {
    let small_area = bounds.is_some_and(|[left, top, right, bottom]| {
        let [x, y, width, height] = crop;
        let w = right.min(x + width).saturating_sub(left.max(x));
        let h = bottom.min(y + height).saturating_sub(top.max(y));
        u64::from(w) * u64::from(h) * 16 <= u64::from(width) * u64::from(height)
    });
    // Less than half a nominal frame's payload at the encoder timebase.
    small_area || bytes as u64 * 8 * u64::from(fps) * 2 < u64::from(kbps) * 1000
}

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

pub(super) fn reserve_output<T>(
    runtime: &tokio::runtime::Handle,
    tx: &mpsc::Sender<T>,
    cancel: &CancellationToken,
) -> Option<(mpsc::OwnedPermit<T>, Duration)> {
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
    use super::super::VideoOut;
    use super::*;
    use std::sync::Arc;
    use vnt_capture::CapturedFrame;

    #[test]
    fn still_refinement_stops_at_the_frame_or_time_limit() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut held = StillSource::new(7, false, start);
        assert!(held.matches(7, false));
        assert!(!held.matches(8, false));
        assert!(!held.matches(7, true));
        assert!(!held.take_refinement(at(16)));
        for i in 0..12 {
            assert!(held.take_refinement(at(32 + i * 7)));
        }
        assert!(!held.take_refinement(at(120)));
        assert!(!held.idle(at(199)));
        assert!(held.idle(at(200)));
        let mut refreshed = StillSource::new(7, false, at(200));
        for tick in 1..=12 {
            assert!(refreshed.take_refinement(at(200 + tick * 33)));
        }
        assert!(!refreshed.take_refinement(at(629)));
        let mut slow = StillSource::new(7, false, at(200));
        assert!(slow.take_refinement(at(649)));
        assert!(!slow.take_refinement(at(650)));
    }

    #[test]
    fn frequent_small_changes_do_not_restart_the_keyframe_burst() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut held = StillSource::new(1, false, start);
        assert!(held.take_refinement(at(32)));
        held.minor_update(2, at(400));
        assert!(held.matches(2, false));
        assert!(held.take_refinement(at(433)));
        assert!(!held.take_refinement(at(466)));

        // A desktop updating at 6 Hz shouldn't turn into a 30 fps stream.
        for tick in 0..60 {
            let now = 500 + tick * 166;
            held.minor_update(3 + tick, at(now));
            for offset in [33, 66, 99, 132, 165] {
                assert!(!held.take_refinement(at(now + offset)));
            }
        }
        let last = 500 + 59 * 166;
        assert!(held.take_refinement(at(last + 200)));
        assert!(!held.take_refinement(at(last + 233)));
        held.minor_update(63, at(last + 500));
        assert!(!held.take_refinement(at(last + 950)));
    }

    #[test]
    fn small_damage_or_low_payload_limits_repeated_encodes() {
        let crop = [100, 200, 800, 400];
        let minor = |bounds, bytes| minor_change(bounds, crop, bytes, 12_000, 60);
        assert!(minor(Some([120, 220, 136, 236]), 25_000));
        assert!(minor(Some([0, 0, 120, 220]), 25_000));
        assert!(minor(None, 12_499));
        assert!(!minor(None, 12_500));
        assert!(!minor(Some([100, 200, 900, 600]), 25_000));
        assert!(minor_change(None, crop, 20_000, 12_000, 30));
    }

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
