use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
use vnt_proto::pb;

const FRESH: Duration = Duration::from_secs(3);
const BITRATE_INTERVAL: Duration = Duration::from_secs(1);
const HEALTHY_WINDOW: Duration = Duration::from_secs(5);
// Even a very small budget must leave room for interaction and frame-gap feedback.
const MIN_ACTIVE_FPS: u32 = 3;
const SCROLL_HOLD: Duration = Duration::from_secs(1);
const SMOOTH_SCROLL_FPS: u32 = 20;
const SCROLL_FPS: u32 = 24;
// At 2 Mbps this leaves room for 20 pictures/s. Below that, preserve detail
// by reducing cadence again instead of demanding a fixed minimum frame rate.
const SCROLL_PICTURE_KBITS: u32 = 100;
#[cfg(any(windows, test))]
const BUDGET_STALE_AFTER: Duration = Duration::from_secs(5);
#[cfg(any(windows, test))]
const BUDGET_PROBE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub fps: u32,
    /// Payload per wall-clock second, including the effect of skipped captures.
    pub kbps: u32,
    /// Encoder rates use the negotiated timebase, even when we submit fewer frames.
    pub encoder_kbps: u32,
    pub peak_kbps: u32,
}
impl Target {
    pub fn encoder_rate(self) -> (u32, u32) {
        (self.encoder_kbps, self.peak_kbps)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeedbackSample {
    pub received_frames: u32,
    pub lost_frames: u32,
    pub interval_ms: u32,
    pub age_ms: u32,
}
#[derive(Default)]
struct InboxState {
    sequence: u64,
    received_at: Option<Instant>,
    latest: Option<(pb::LinkFeedback, Instant)>,
    last_scroll: Option<Instant>,
}
#[derive(Default)]
pub struct FeedbackInbox(
    Mutex<InboxState>,
    Mutex<Option<(pb::TransportEstimate, Instant)>>,
);
impl FeedbackInbox {
    pub fn set_budget(&self, budget: pb::TransportEstimate) {
        *self.1.lock().unwrap() = Some((budget, Instant::now()));
    }
    pub fn budget(&self) -> Option<(pb::TransportEstimate, Instant)> {
        *self.1.lock().unwrap()
    }
    pub fn publish(&self, report: pb::LinkFeedback, now: Instant) -> bool {
        if !vnt_proto::validation::valid_link_feedback(&report) {
            return false;
        }
        let mut state = self.0.lock().unwrap();
        if report.sequence <= state.sequence
            || state.received_at.is_some_and(|last| {
                now.saturating_duration_since(last) < Duration::from_millis(500)
            })
        {
            return false;
        }
        state.sequence = report.sequence;
        state.received_at = Some(now);
        state.latest = Some((report, now));
        true
    }
    pub fn on_scroll(&self, now: Instant) {
        self.0.lock().unwrap().last_scroll = Some(now);
    }
    pub fn update(&self, controller: &mut SendCongestion, now: Instant) {
        let mut state = self.0.lock().unwrap();
        let last_scroll = state.last_scroll;
        let report = state.latest.take();
        drop(state);
        controller.update_scroll(last_scroll, now);
        if let Some((report, received_at)) = report {
            controller.on_feedback(report, received_at);
        }
    }
}

/// A path estimate is a live ceiling. Only receiver or sender pressure creates
/// a persistent restriction that needs a healthy window to lift.
pub struct SendCongestion {
    background: bool,
    scrolling: bool,
    limits: Target,
    pressure_limit: u32,
    applied: Target,
    budget: u32,
    budget_peak: u32,
    budget_at: Option<Instant>,
    fec_ratio: u32,
    sequence: u64,
    last_feedback: Option<Instant>,
    latest_feedback: Option<(u32, u32, u32)>,
    last_capture_tick: Option<Instant>,
    last_held_frame: Option<Instant>,
    #[cfg(any(windows, test))]
    last_budget_probe: Option<Instant>,
    loss: Option<u32>,
    rtt_history: VecDeque<(Instant, u32)>,
    bad_streak: u32,
    local_full_since: Option<Instant>,
    last_local_pressure: Option<Instant>,
    healthy_since: Option<Instant>,
    last_bitrate_change: Option<Instant>,
    last_recovery: Option<Instant>,
    last_attempt: Option<Instant>,
    pub reason: &'static str,
}
impl SendCongestion {
    pub fn new(kbps: u32, fps: u32) -> Self {
        let limits = Target {
            fps: fps.max(1),
            kbps: kbps.max(100),
            encoder_kbps: kbps.max(100),
            peak_kbps: 0,
        };
        Self {
            background: false,
            scrolling: false,
            limits,
            pressure_limit: limits.kbps,
            applied: limits,
            budget: limits.kbps,
            budget_peak: 0,
            budget_at: None,
            fec_ratio: 0,
            sequence: 0,
            last_feedback: None,
            latest_feedback: None,
            last_capture_tick: None,
            last_held_frame: None,
            #[cfg(any(windows, test))]
            last_budget_probe: None,
            loss: None,
            rtt_history: VecDeque::new(),
            bad_streak: 0,
            local_full_since: None,
            last_local_pressure: None,
            healthy_since: None,
            last_bitrate_change: None,
            last_recovery: None,
            last_attempt: None,
            reason: "用户上限",
        }
    }
    pub fn quality(&self) -> vnt_codec::QualityTier {
        // Keep the hardware preset and reference chain stable across pacing changes.
        vnt_codec::QualityTier::Speed
    }
    pub fn target(&self) -> Target {
        let mut target = self.limits;
        target.kbps = self.pressure_limit.min(self.budget);
        // The connection estimate already reserves FEC+RTX and audio once.
        // Legacy/local feedback reserves FEC here until that estimate arrives.
        if self.budget_at.is_none() {
            target.kbps = (target.kbps * 1000 / (1000 + self.fec_ratio)).max(100);
        }
        if self.background {
            target.fps = target.fps.min(5);
            target.kbps = target
                .kbps
                .min((self.limits.kbps * self.limits.fps.min(5) / self.limits.fps).max(100));
        } else {
            let scaled = target.kbps * self.limits.fps;
            if self.scrolling {
                // Reuse the current encoder rate while its picture size can
                // sustain smooth scrolling. Small QUIC fluctuations otherwise
                // force repeated CBR resets (and large IDRs on QSV HEVC).
                let sustainable = scaled / self.applied.encoder_kbps;
                let rate = if (SMOOTH_SCROLL_FPS..=36).contains(&sustainable) {
                    self.applied.encoder_kbps
                } else {
                    scaled / SCROLL_FPS
                };
                target.encoder_kbps = target.encoder_kbps.min(
                    rate.max(SCROLL_PICTURE_KBITS * self.limits.fps)
                        .max(target.kbps),
                );
            }
            // CBR allocates bits per frame using the original fps. Lowering its
            // target as well as skipping captures would pay for congestion twice.
            target.fps = (scaled / target.encoder_kbps).max(MIN_ACTIVE_FPS.min(self.limits.fps));
        }
        target.encoder_kbps = target
            .encoder_kbps
            .min(target.kbps * self.limits.fps / target.fps);
        #[cfg(windows)]
        {
            let peak = self.budget_peak.min(target.kbps * 2) / 100 * 100;
            target.peak_kbps = if peak > target.encoder_kbps { peak } else { 0 };
        }
        target
    }
    pub fn set_background(&mut self, background: bool) {
        if self.background != background {
            self.background = background;
            self.last_attempt = None;
        }
    }
    fn update_scroll(&mut self, last_scroll: Option<Instant>, now: Instant) {
        let previous = self.last_capture_tick.replace(now);
        self.scrolling = last_scroll.is_some_and(|wheel| {
            if now.saturating_duration_since(wheel) < SCROLL_HOLD {
                return true;
            }
            // Kinetic scrolling can outlast the last wheel event. A sudden
            // return to full picture size mid-motion can cost a whole IDR.
            // Keep the cheaper rate only while captures keep changing and
            // the normal picture size would force the cadence back down.
            let normal_fps =
                self.budget.min(self.pressure_limit) * self.limits.fps / self.limits.encoder_kbps;
            self.scrolling
                && !self.background
                && previous.is_some_and(|at| now.saturating_duration_since(at) < SCROLL_HOLD)
                && self.last_held_frame.is_none_or(|held| held < wheel)
                && self.applied.encoder_kbps < self.limits.encoder_kbps
                && normal_fps < SMOOTH_SCROLL_FPS.min(self.limits.fps)
        });
    }
    fn smooth_scroll(&self) -> bool {
        self.scrolling && self.applied.fps >= SMOOTH_SCROLL_FPS
    }
    pub fn applied(&self) -> Target {
        self.applied
    }
    pub fn transport_budget_kbps(&self) -> Option<u32> {
        self.budget_at.map(|_| self.budget)
    }
    pub fn budget_age(&self, now: Instant) -> Option<Duration> {
        self.budget_at.map(|at| now.saturating_duration_since(at))
    }
    pub fn loss_permille(&self, now: Instant) -> Option<u32> {
        self.last_feedback
            .filter(|t| now.saturating_duration_since(*t) <= FRESH)
            .and(self.loss)
    }
    pub fn feedback_sample(&self, now: Instant) -> Option<FeedbackSample> {
        let received_at = self.last_feedback?;
        let (received_frames, lost_frames, interval_ms) = self.latest_feedback?;
        let age = now.saturating_duration_since(received_at);
        (age <= FRESH).then_some(FeedbackSample {
            received_frames,
            lost_frames,
            interval_ms,
            age_ms: age.as_millis().min(u32::MAX as u128) as u32,
        })
    }
    pub fn reconfigure_due(&self, now: Instant) -> bool {
        self.applied != self.target() && elapsed(self.last_attempt, now, BITRATE_INTERVAL)
    }
    pub fn retry_ready(&self, now: Instant) -> bool {
        elapsed(self.last_attempt, now, BITRATE_INTERVAL)
    }
    pub fn attempted(&mut self, now: Instant) {
        self.last_attempt = Some(now);
    }
    pub fn applied_successfully(&mut self, target: Target) {
        self.applied = target;
    }
    /// The submission clock can follow a growing first congestion window without
    /// waiting for the encoder's one-second reconfiguration retry interval.
    pub fn apply_pacing(&mut self) {
        let target = self.target();
        if target.encoder_rate() == self.applied.encoder_rate() {
            self.applied = target;
        } else if self.scrolling && !self.background && target.kbps < self.applied.kbps {
            // A rate cut can arrive during the encoder retry interval. Only
            // submit pictures that fit at the still-active encoder rate.
            let affordable = target.kbps * self.limits.fps / self.applied.encoder_kbps;
            self.applied.kbps = target.kbps;
            self.applied.fps = self.applied.fps.min(affordable.max(1));
        }
    }
    pub fn on_pressure(&mut self, now: Instant) {
        self.healthy_since = None;
        if self
            .last_local_pressure
            .is_some_and(|last| now.saturating_duration_since(last) > Duration::from_millis(500))
        {
            self.local_full_since = None;
        }
        self.last_local_pressure = Some(now);
        let since = *self.local_full_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= Duration::from_millis(300) {
            self.worsen(now, "发送队列持续拥塞");
        }
    }
    pub fn on_sent(&mut self) {
        self.local_full_since = None;
    }
    pub fn on_send_wait(&mut self, now: Instant, waited: Duration) {
        if waited < Duration::from_millis(10) {
            self.on_sent();
            return;
        }
        if self.last_local_pressure.is_none_or(|last| {
            now.saturating_duration_since(last) > waited + Duration::from_millis(500)
        }) {
            self.local_full_since = Some(now - waited);
        }
        self.local_full_since.get_or_insert(now - waited);
        self.last_local_pressure = Some(now);
        self.healthy_since = None;
        let since = self.local_full_since.unwrap();
        if now.saturating_duration_since(since) >= Duration::from_millis(300) {
            self.worsen(now, "发送等待持续过长");
        }
    }
    pub fn constrain_budget(&mut self, budget: pb::TransportEstimate, received_at: Instant) {
        self.budget_at = Some(received_at);
        let previous = self.budget;
        self.budget = budget.video_kbps.max(100).min(self.limits.kbps);
        // The router splits both rates. A healthy second screen shares capacity
        // with the first one without automatically halving its frame rate.
        let full_rate = if budget.video_full_rate_kbps == 0 {
            vnt_net::transport::reserved_video_kbps(self.limits.kbps)
        } else {
            budget.video_full_rate_kbps
        };
        self.limits.encoder_kbps = full_rate.clamp(self.budget, self.limits.kbps);
        self.budget_peak = budget.video_peak_kbps.min(self.limits.kbps);
        if self.budget != previous && self.budget.min(previous) < self.pressure_limit {
            self.reason = if self.budget < previous {
                "传输预算收缩"
            } else {
                "传输预算回升"
            };
        }
    }
    pub fn on_unchanged_frame(&mut self, now: Instant) {
        self.last_held_frame = Some(now);
    }
    #[cfg(any(windows, test))]
    pub fn can_refine_still(&self, now: Instant) -> bool {
        !self.background
            && self.bad_streak == 0
            && self.loss_permille(now).unwrap_or_default() == 0
            && self.applied.kbps <= self.target().kbps
            && self
                .last_local_pressure
                .is_none_or(|last| now.saturating_duration_since(last) > BITRATE_INTERVAL)
    }
    #[cfg(any(windows, test))]
    pub fn held_quality_refresh_due(&self, now: Instant) -> bool {
        self.target().encoder_rate() != self.applied.encoder_rate() && self.reconfigure_due(now)
    }
    #[cfg(any(windows, test))]
    pub fn held_budget_probe_due(&self, now: Instant, budget_age: Option<Duration>) -> bool {
        self.budget_at.is_some()
            && self.budget < self.limits.kbps
            && budget_age.is_some_and(|age| age >= BUDGET_STALE_AFTER)
            && self.target() == self.applied
            && self
                .healthy_since
                .is_some_and(|since| now.saturating_duration_since(since) >= HEALTHY_WINDOW)
            && self
                .last_feedback
                .is_some_and(|last| now.saturating_duration_since(last) <= FRESH)
            && self
                .last_held_frame
                .is_some_and(|held| now.saturating_duration_since(held) < Duration::from_secs(2))
            && self
                .last_local_pressure
                .is_none_or(|last| now.saturating_duration_since(last) > BITRATE_INTERVAL)
            && elapsed(self.last_budget_probe, now, BUDGET_PROBE_INTERVAL)
    }
    #[cfg(any(windows, test))]
    pub fn attempted_held_budget_probe(&mut self, now: Instant) {
        self.last_budget_probe = Some(now);
    }
    pub fn on_feedback(&mut self, report: pb::LinkFeedback, now: Instant) {
        if report.sequence <= self.sequence || !vnt_proto::validation::valid_link_feedback(&report)
        {
            return;
        }
        if self
            .last_feedback
            .is_some_and(|last| now.saturating_duration_since(last) > Duration::from_millis(1500))
        {
            self.healthy_since = None;
            self.bad_streak = 0;
        }
        self.sequence = report.sequence;
        self.last_feedback = Some(now);
        self.latest_feedback = Some((
            report.received_frames,
            report.lost_frames,
            report.interval_ms,
        ));
        if let Some(ratio) = report
            .fec
            .iter()
            .filter(|f| !f.audio)
            .map(|f| f.ratio_permille)
            .max()
        {
            self.fec_ratio = ratio.min(300);
        }
        let total = u64::from(report.received_frames) + u64::from(report.lost_frames);
        self.loss = (total > 0).then(|| (u64::from(report.lost_frames) * 1000 / total) as u32);
        while self
            .rtt_history
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > Duration::from_secs(60))
        {
            self.rtt_history.pop_front();
        }
        if let Some(rtt) = report.rtt_ms {
            self.rtt_history.push_back((now, rtt));
        }
        let baseline = self.rtt_history.iter().map(|(_, r)| *r).min();
        let delta = report
            .rtt_ms
            .zip(baseline)
            .map(|(r, b)| r.saturating_sub(b));
        // Gap feedback may include the previous idle interval during resume.
        let intentionally_idle = self
            .last_held_frame
            .is_some_and(|held| now.saturating_duration_since(held) < Duration::from_secs(2));
        let stalled = !intentionally_idle && report.frame_gap_ms.is_some_and(|gap| gap >= 1000);
        let loss = self.loss.unwrap_or_default();
        let severe = (total >= 10 && loss >= 100) || stalled;
        // The path estimate already accounts for QUIC RTT and cwnd. A delayed
        // control Pong must not repeatedly cut a healthy, acknowledged stream.
        let unimpeded_idle = intentionally_idle
            && report.received_frames == 0
            && report.received_bytes == 0
            && report.lost_frames == 0;
        let delivered = report.received_frames > 0 && loss <= 10 && !stalled;
        let media_healthy = delivered && self.budget_age(now).is_some_and(|age| age <= FRESH);
        let queued = !media_healthy
            && !unimpeded_idle
            && delta.zip(baseline).is_some_and(|(d, b)| d > 50.max(b / 2));
        let bad = severe || (total >= 10 && loss >= 30) || queued;
        if bad {
            self.healthy_since = None;
            self.bad_streak = self.bad_streak.saturating_add(1);
            if severe || self.bad_streak >= 2 {
                let reason = if stalled {
                    "接收端长时间无可解码画面"
                } else if total >= 10 && loss >= 30 {
                    "接收端持续丢帧"
                } else {
                    "控制往返延迟持续上升"
                };
                self.worsen(now, reason);
            }
        } else {
            self.bad_streak = 0;
            // Once scrolling is smooth, extra queueing is a reason to pause
            // upward probes, never a reason to cut a healthy media stream.
            let probing_into_delay = self.smooth_scroll() && delta.is_some_and(|d| d >= 20);
            if (unimpeded_idle || delivered)
                && !probing_into_delay
                && (media_healthy || delta.is_some_and(|d| d < 20))
                && self
                    .last_local_pressure
                    .is_none_or(|last| now.saturating_duration_since(last) > BITRATE_INTERVAL)
            {
                self.healthy_since.get_or_insert(now);
            } else {
                self.healthy_since = None;
            }
        }
    }
    fn worsen(&mut self, now: Instant, reason: &'static str) {
        if elapsed(self.last_bitrate_change, now, BITRATE_INTERVAL) {
            self.pressure_limit = (self.pressure_limit.min(self.budget) * 7 / 10).max(100);
            self.last_bitrate_change = Some(now);
        }
        self.reason = reason;
        self.last_recovery = None;
    }
    pub fn tick(&mut self, now: Instant) {
        if self
            .last_feedback
            .is_none_or(|last| now.saturating_duration_since(last) > FRESH)
        {
            self.healthy_since = None;
            self.bad_streak = 0;
            return;
        }
        if self
            .healthy_since
            .is_none_or(|since| now.saturating_duration_since(since) < HEALTHY_WINDOW)
            || !elapsed(self.last_recovery, now, BITRATE_INTERVAL)
            || self.background
            || self.pressure_limit >= self.budget
            || self.target() != self.applied
        {
            return;
        }
        // A 50% jump can reset the encoder just as the queue starts filling
        // again. Probe one more picture per second during a smooth scroll.
        let increment = if self.smooth_scroll() {
            self.pressure_limit.div_ceil(self.applied.fps)
        } else {
            (self.pressure_limit / 2).max(500)
        };
        self.pressure_limit = self
            .pressure_limit
            .saturating_add(increment)
            .min(self.limits.kbps);
        self.last_recovery = Some(now);
        self.reason = "链路持续稳定，逐级恢复";
    }
}
fn elapsed(last: Option<Instant>, now: Instant, duration: Duration) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= duration)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report(sequence: u64, lost: u32, rtt: Option<u32>) -> pb::LinkFeedback {
        pb::LinkFeedback {
            sequence,
            interval_ms: 1000,
            received_frames: 30 - lost,
            lost_frames: lost,
            received_bytes: 100_000,
            frame_gap_ms: Some(10),
            rtt_ms: rtt,
            fec: vec![],
        }
    }
    #[test]
    fn transport_budget_age_tracks_the_latest_estimate() {
        let inbox = FeedbackInbox::default();
        let budget = pb::TransportEstimate {
            video_kbps: 100,
            ..Default::default()
        };
        inbox.set_budget(budget);
        let at = Instant::now() + Duration::from_secs(6);
        let mut controller = SendCongestion::new(8000, 60);
        let (sample, received_at) = inbox.budget().unwrap();
        assert_eq!(sample, budget);
        controller.constrain_budget(sample, received_at);
        assert!(controller.budget_age(at).unwrap() >= Duration::from_secs(6));

        inbox.set_budget(pb::TransportEstimate {
            video_kbps: 2000,
            ..Default::default()
        });
        let (sample, received_at) = inbox.budget().unwrap();
        controller.constrain_budget(sample, received_at);
        assert!(controller.budget_age(Instant::now()).unwrap() < Duration::from_secs(1));
    }
    #[test]
    fn feedback_sample_reports_counts_and_expires_with_feedback() {
        let start = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        let mut sample = report(1, 2, Some(20));
        sample.received_frames = 4;
        sample.lost_frames = 2;
        sample.interval_ms = 1200;
        c.on_feedback(sample, start);

        assert_eq!(
            c.feedback_sample(start + Duration::from_millis(750)),
            Some(FeedbackSample {
                received_frames: 4,
                lost_frames: 2,
                interval_ms: 1200,
                age_ms: 750,
            })
        );
        assert_eq!(
            c.feedback_sample(start + FRESH + Duration::from_millis(1)),
            None
        );
    }
    #[test]
    fn a_high_loss_ratio_from_a_tiny_window_does_not_reduce_quality() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        let mut small_sample = report(1, 0, Some(20));
        small_sample.received_frames = 1;
        small_sample.lost_frames = 2;
        small_sample.received_bytes = 10_000;
        small_sample.frame_gap_ms = Some(350);

        c.on_feedback(small_sample, now);

        assert_eq!(c.loss_permille(now), Some(666));
        assert_eq!(c.target().kbps, 8000);
        assert_eq!(c.quality(), vnt_codec::QualityTier::Speed);
    }
    #[test]
    fn sustained_loss_with_enough_samples_and_no_frame_gap_still_degrades() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        let mut sample = report(1, 0, Some(20));
        sample.received_frames = 3;
        sample.lost_frames = 7;
        sample.received_bytes = 30_000;
        sample.frame_gap_ms = Some(350);

        c.on_feedback(sample, now);

        assert_eq!(c.target().kbps, 5600);
        assert_eq!(c.quality(), vnt_codec::QualityTier::Speed);
    }
    #[test]
    fn a_long_frame_gap_still_degrades_without_a_loss_sample() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        let mut stalled = report(1, 0, Some(20));
        stalled.received_frames = 0;
        stalled.lost_frames = 0;
        stalled.received_bytes = 0;
        stalled.frame_gap_ms = Some(1000);

        c.on_feedback(stalled, now);

        assert_eq!(c.target().kbps, 5600);
        assert_eq!(c.quality(), vnt_codec::QualityTier::Speed);
    }
    #[test]
    fn bitrate_target_and_pressure_control_quality_without_a_mode() {
        let now = Instant::now();
        let mut c = SendCongestion::new(12000, 144);
        assert_eq!(c.target().fps, 144);
        for second in 0..60 {
            c.on_feedback(
                report(second + 1, 3, Some(150)),
                now + Duration::from_secs(second),
            );
        }
        assert_eq!(c.target().kbps, 100);
        assert!(c.target().fps < 144);
    }
    #[test]
    fn a_deliberately_held_desktop_does_not_look_like_a_stalled_stream() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        let mut idle = report(1, 0, Some(5));
        idle.received_frames = 0;
        idle.received_bytes = 0;
        idle.frame_gap_ms = Some(5000);
        c.on_unchanged_frame(now);
        c.on_feedback(idle.clone(), now + Duration::from_secs(1));
        assert_eq!(c.target().kbps, 8000);

        idle.sequence = 2;
        c.on_unchanged_frame(now + Duration::from_secs(3));
        c.on_feedback(idle, now + Duration::from_secs(3));
        assert_eq!(c.target().kbps, 8000);
    }
    #[test]
    fn held_idle_feedback_recovers_within_budget_and_requests_one_quality_refresh() {
        let start = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 1000,
                ..Default::default()
            },
            start,
        );

        let mut now = start;
        let mut sequence = 0;
        while c.target().kbps > 100 {
            sequence += 1;
            c.on_feedback(report(sequence, 3, Some(20)), now);
            now += Duration::from_secs(1);
        }
        c.applied_successfully(c.target());
        assert!(!c.held_quality_refresh_due(now));

        let mut idle = report(sequence + 1, 0, Some(20));
        idle.received_frames = 0;
        idle.received_bytes = 0;
        idle.frame_gap_ms = Some(60_000);
        for elapsed in 0..=10 {
            let at = now + Duration::from_secs(elapsed);
            if elapsed > 0 {
                idle.sequence += 1;
            }
            c.on_unchanged_frame(at);
            c.on_feedback(idle.clone(), at);
            c.tick(at);
        }

        assert!(c.target().kbps > 100);
        assert!(c.target().kbps <= 1000);
        assert!(c.held_quality_refresh_due(now + Duration::from_secs(10)));
        c.applied_successfully(c.target());
        assert!(!c.held_quality_refresh_due(now + Duration::from_secs(10)));
    }
    #[test]
    fn still_refinements_yield_to_network_and_local_pressure() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 60);
        assert!(c.can_refine_still(now));
        c.set_background(true);
        assert!(!c.can_refine_still(now));
        c.set_background(false);
        c.on_pressure(now);
        assert!(!c.can_refine_still(now));
        let later = now + Duration::from_secs(2);
        assert!(c.can_refine_still(later));
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 4000,
                ..Default::default()
            },
            later,
        );
        assert!(!c.can_refine_still(later));
        c.applied_successfully(c.target());
        assert!(c.can_refine_still(later));
        c.on_feedback(report(1, 3, Some(20)), later);
        assert!(!c.can_refine_still(later));
    }
    #[test]
    fn held_idle_feedback_with_loss_still_reduces_target() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        c.on_unchanged_frame(now);
        let before = c.target().kbps;
        c.on_feedback(report(1, 3, Some(20)), now);
        assert!(c.target().kbps < before);
    }
    #[test]
    fn held_idle_budget_probe_refreshes_stale_estimates_without_exceeding_them() {
        let start = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 100,
                ..Default::default()
            },
            start,
        );
        c.applied_successfully(c.target());

        let mut idle = report(1, 0, Some(16));
        idle.received_frames = 0;
        idle.received_bytes = 0;
        idle.frame_gap_ms = Some(60_000);
        for elapsed in 0..=5 {
            let at = start + Duration::from_secs(elapsed);
            idle.sequence = elapsed + 1;
            c.on_unchanged_frame(at);
            c.on_feedback(idle.clone(), at);
            c.tick(at);
        }

        let due = start + Duration::from_secs(5);
        assert!(c.held_budget_probe_due(due, Some(BUDGET_STALE_AFTER)));
        assert_eq!(c.target().kbps, 100);
        c.attempted_held_budget_probe(due);
        for elapsed in 6..=10 {
            let at = start + Duration::from_secs(elapsed);
            idle.sequence = elapsed + 1;
            c.on_unchanged_frame(at);
            c.on_feedback(idle.clone(), at);
            if elapsed == 6 {
                assert!(!c.held_budget_probe_due(at, Some(Duration::from_secs(6))));
            }
        }
        let next_probe = start + Duration::from_secs(10);
        assert!(c.held_budget_probe_due(next_probe, Some(Duration::from_secs(10))));

        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 1000,
                ..Default::default()
            },
            next_probe,
        );
        assert!(c.target().kbps <= 1000);
    }
    #[test]
    fn healthy_recovery_rises_quickly_only_after_successful_reconfiguration() {
        let start = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 30_000,
                ..Default::default()
            },
            start,
        );

        for second in 0..=15 {
            let at = start + Duration::from_secs(second);
            c.on_feedback(report(second + 1, 0, Some(16)), at);
            c.tick(at);
            if c.reconfigure_due(at) {
                c.attempted(at);
                c.applied_successfully(c.target());
            }
        }

        assert_eq!(c.target().kbps, 30_000);
    }
    #[test]
    fn healthy_recovery_does_not_stack_while_encoder_reconfiguration_is_pending() {
        let start = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        c.pressure_limit = 100;
        c.applied_successfully(c.target());
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 30_000,
                ..Default::default()
            },
            start,
        );

        for second in 0..=5 {
            let at = start + Duration::from_secs(second);
            c.on_feedback(report(second + 1, 0, Some(16)), at);
            c.tick(at);
        }
        let first_probe = c.target().kbps;
        assert_eq!(first_probe, 600);
        c.on_feedback(report(7, 0, Some(16)), start + Duration::from_secs(6));
        c.tick(start + Duration::from_secs(6));
        assert_eq!(c.target().kbps, first_probe);
    }
    #[test]
    fn no_recovery_before_five_healthy_seconds_or_from_stale_feedback() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        c.on_feedback(report(1, 3, Some(20)), now);
        let reduced = c.target();
        c.applied_successfully(reduced);
        for second in 1..=5 {
            c.on_feedback(
                report(second + 1, 0, Some(20)),
                now + Duration::from_secs(second),
            );
            c.tick(now + Duration::from_secs(second));
            assert_eq!(c.target(), reduced);
        }
        c.on_feedback(report(7, 0, Some(20)), now + Duration::from_secs(6));
        c.tick(now + Duration::from_secs(6));
        assert!(c.target().kbps > reduced.kbps);
        let current = c.target();
        c.tick(now + Duration::from_secs(15));
        assert_eq!(c.target(), current);
        assert_eq!(c.loss_permille(now + Duration::from_secs(15)), None);
    }
    #[test]
    fn healthy_low_rate_recovers_and_empty_reports_do_not() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        c.on_feedback(report(1, 3, Some(20)), now);
        c.applied_successfully(c.target());
        for second in 1..=10 {
            let mut r = report(second + 1, 0, Some(20));
            r.received_frames = 0;
            r.received_bytes = 0;
            c.on_feedback(r, now + Duration::from_secs(second));
            c.tick(now + Duration::from_secs(second));
        }
        assert_eq!(c.target().kbps, 5600);
        for second in 11..=20 {
            let mut r = report(second + 1, 0, Some(20));
            r.received_frames = 2;
            c.on_feedback(r, now + Duration::from_secs(second));
            c.tick(now + Duration::from_secs(second));
        }
        assert!(c.target().kbps > 5600);
    }
    #[test]
    fn stable_high_rtt_is_not_congestion() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        for s in 0..5 {
            c.on_feedback(report(s + 1, 0, Some(400)), now + Duration::from_secs(s));
        }
        assert_eq!(c.target().kbps, 8000);
        c.on_feedback(report(6, 0, Some(650)), now + Duration::from_secs(5));
        assert_eq!(c.target().kbps, 8000);
        c.on_feedback(report(7, 0, Some(650)), now + Duration::from_secs(6));
        assert_eq!(c.target().kbps, 5600);
    }
    #[test]
    fn brief_local_waits_are_harmless_and_sustained_waits_reduce_budget() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 60);
        c.on_send_wait(now + Duration::from_millis(100), Duration::from_millis(100));
        assert_eq!(c.target().kbps, 8000);
        c.on_sent();
        c.on_send_wait(
            now + Duration::from_millis(1100),
            Duration::from_millis(900),
        );
        assert_eq!(c.target().kbps, 5600);
    }
    #[test]
    fn retries_preserve_applied_values_and_back_off() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        c.on_feedback(report(1, 3, Some(20)), now);
        assert!(c.reconfigure_due(now));
        c.attempted(now);
        assert_eq!(c.applied().kbps, 8000);
        assert!(!c.reconfigure_due(now + Duration::from_millis(999)));
        assert!(c.reconfigure_due(now + Duration::from_secs(1)));
        c.applied_successfully(c.target());
        assert!(!c.reconfigure_due(now + Duration::from_secs(1)));
    }
    #[test]
    fn feedback_inbox_is_bounded_and_validates_sequences() {
        let now = Instant::now();
        let inbox = FeedbackInbox::default();
        assert!(inbox.publish(report(1, 0, None), now));
        assert!(!inbox.publish(report(1, 0, None), now + Duration::from_secs(1)));
        assert!(!inbox.publish(report(2, 0, None), now + Duration::from_millis(100)));
        let mut invalid = report(2, 0, None);
        invalid.interval_ms = 0;
        assert!(!inbox.publish(invalid, now + Duration::from_secs(1)));
        assert!(inbox.publish(report(3, 0, None), now + Duration::from_secs(1)));
        let mut controller = SendCongestion::new(8000, 60);
        inbox.update(&mut controller, now + Duration::from_secs(1));
        assert_eq!(controller.sequence, 3);
        assert!(inbox.0.lock().unwrap().latest.is_none());
    }
    #[test]
    fn fec_reservation_is_not_compounded_and_visibility_never_increases_budget() {
        let now = Instant::now();
        let mut c = SendCongestion::new(8000, 30);
        for sequence in 1..=3 {
            let mut f = report(sequence, 0, Some(10));
            f.fec = vec![pb::FecFeedback {
                ratio_permille: 250,
                ..Default::default()
            }];
            c.on_feedback(f, now + Duration::from_secs(sequence));
            assert_eq!(c.target().kbps, 6400);
        }
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 1000,
                ..Default::default()
            },
            now + Duration::from_secs(4),
        );
        assert_eq!(
            c.target().kbps,
            1000,
            "connection redundancy reservation must not be charged again"
        );
        c.set_background(true);
        assert_eq!(c.target().fps, 5);
        assert!(c.target().kbps <= 1000);
        c.set_background(false);
        assert!(c.target().kbps <= 1000);
    }
    #[test]
    fn an_opening_path_changes_cadence_before_the_next_encoder_retry() {
        let now = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        let mut share = pb::TransportEstimate {
            video_kbps: 2_000,
            video_full_rate_kbps: 11_464,
            video_peak_kbps: 0,
        };
        c.constrain_budget(share, now);
        c.attempted(now);
        c.applied_successfully(c.target());
        assert_eq!(c.applied().fps, 10);
        share.video_kbps = 11_464;
        c.constrain_budget(share, now + Duration::from_millis(100));
        c.apply_pacing();
        assert_eq!(c.applied().fps, 60);
        assert_eq!(c.applied().encoder_kbps, 11_464);
        assert!(!c.retry_ready(now + Duration::from_millis(100)));
    }

    #[test]
    fn startup_estimates_and_control_jitter_do_not_pin_the_session_to_a_low_rate() {
        let start = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        for second in 0..=40 {
            let now = start + Duration::from_secs(second);
            let video_kbps = match second {
                0 => 358,
                1 => 3163,
                _ => 22_929,
            };
            c.constrain_budget(
                pb::TransportEstimate {
                    video_kbps,
                    ..Default::default()
                },
                now,
            );
            let rtt = if second % 4 < 2 { 65 } else { 147 };
            let mut sample = report(second + 1, 0, Some(rtt));
            sample.received_frames = 9;
            c.on_feedback(sample, now);
            c.tick(now);
            let target = c.target();
            assert_eq!(target.kbps, video_kbps);
            assert!(target.encoder_kbps * target.fps <= video_kbps * 60);
            c.applied_successfully(target);
        }
        assert_eq!(c.applied().fps, 60);
    }

    #[test]
    fn loss_reduces_submissions_before_per_picture_quality_and_recovers_with_jitter() {
        let start = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        let budget = pb::TransportEstimate {
            video_kbps: 22_929,
            ..Default::default()
        };
        c.constrain_budget(budget, start);
        let clear = c.target();
        c.applied_successfully(clear);
        c.on_feedback(report(1, 3, Some(65)), start);
        let reduced = c.target();
        assert!(reduced.fps < clear.fps);
        assert_eq!(reduced.encoder_rate(), clear.encoder_rate());
        assert!(!c.held_quality_refresh_due(start));
        c.applied_successfully(reduced);
        for second in 1..=8 {
            let now = start + Duration::from_secs(second);
            c.constrain_budget(budget, now);
            let rtt = (second % 3 != 0).then_some(145);
            c.on_feedback(report(second + 1, 0, rtt), now);
            c.tick(now);
            if second < 6 {
                assert_eq!(c.target(), reduced);
            }
            c.applied_successfully(c.target());
        }
        assert_eq!(c.applied(), clear);
    }

    #[test]
    fn scrolling_trades_picture_size_for_cadence_only_in_the_foreground() {
        let now = Instant::now();
        let inbox = FeedbackInbox::default();
        let mut c = SendCongestion::new(30_000, 60);
        let mut budget = pb::TransportEstimate {
            video_kbps: 3163,
            video_full_rate_kbps: 22_929,
            ..Default::default()
        };
        c.constrain_budget(budget, now);
        let normal = c.target();
        assert_eq!(normal.fps, 8);
        c.applied_successfully(normal);

        inbox.on_scroll(now);
        inbox.update(&mut c, now);
        let moving = c.target();
        assert_eq!(moving.fps, 24);
        assert_eq!(moving.kbps, normal.kbps);
        assert!(moving.encoder_kbps * moving.fps <= moving.kbps * 60);
        c.attempted(now);
        c.applied_successfully(moving);

        budget.video_kbps = 3000;
        c.constrain_budget(budget, now);
        c.apply_pacing();
        assert_eq!(c.applied().encoder_rate(), moving.encoder_rate());
        assert_eq!(c.applied().fps, 22);
        assert!(!c.reconfigure_due(now + BITRATE_INTERVAL));

        budget.video_kbps = 1200;
        c.constrain_budget(budget, now);
        c.apply_pacing();
        assert_eq!(c.target().fps, 12);
        assert!(c.applied().encoder_kbps * c.applied().fps <= 1200 * 60);
        c.set_background(true);
        assert_eq!(c.target().fps, 5);
        c.set_background(false);

        budget.video_kbps = normal.kbps;
        c.constrain_budget(budget, now);
        inbox.update(&mut c, now + SCROLL_HOLD);
        assert_eq!(c.target(), normal);
    }

    #[test]
    fn moving_scroll_tail_keeps_its_rate_until_idle_or_full_quality_is_affordable() {
        let start = Instant::now();
        let inbox = FeedbackInbox::default();
        let mut c = SendCongestion::new(30_000, 60);
        let mut budget = pb::TransportEstimate {
            video_kbps: 3163,
            video_full_rate_kbps: 22_929,
            ..Default::default()
        };
        c.constrain_budget(budget, start);
        let normal = c.target();
        let scroll = |c: &mut SendCongestion, wheel: Instant| {
            inbox.on_scroll(wheel);
            inbox.update(c, wheel);
            let moving = c.target();
            assert_eq!(moving.fps, 24);
            c.applied_successfully(moving);
            for step in 1..=6 {
                inbox.update(c, wheel + Duration::from_millis(250 * step));
                assert_eq!(c.target(), moving);
            }
            wheel + Duration::from_millis(1600)
        };

        let idle = scroll(&mut c, start);
        c.on_unchanged_frame(idle);
        inbox.update(&mut c, idle);
        assert_eq!(c.target(), normal);
        c.applied_successfully(normal);

        let recovered = scroll(&mut c, start + Duration::from_secs(2));
        budget.video_kbps = 9000;
        c.constrain_budget(budget, recovered);
        inbox.update(&mut c, recovered);
        assert_eq!(c.target().encoder_kbps, normal.encoder_kbps);
    }

    #[test]
    fn smooth_scroll_probes_one_picture_at_a_time_and_waits_out_queueing() {
        let start = Instant::now();
        let mut c = SendCongestion::new(30_000, 60);
        c.scrolling = true;
        c.pressure_limit = 2640;
        let budget = pb::TransportEstimate {
            video_kbps: 8000,
            video_full_rate_kbps: 22_929,
            ..Default::default()
        };
        c.constrain_budget(budget, start);
        c.applied_successfully(c.target());
        let rate = c.applied().encoder_rate();
        for second in 0..=12 {
            let now = start + Duration::from_secs(second);
            c.constrain_budget(budget, now);
            let rtt = if second <= 5 { 65 } else { 130 };
            c.on_feedback(report(second + 1, 0, Some(rtt)), now);
            c.tick(now);
            c.apply_pacing();
            assert_eq!(c.applied().fps, if second < 5 { 24 } else { 25 });
            assert_eq!(c.target().encoder_rate(), rate);
        }
    }

    #[test]
    fn reduced_cadence_preserves_the_payload_ceiling_even_at_minimum_fps() {
        for fps in [1, 2, 3, 24, 30, 60, 144] {
            let mut c = SendCongestion::new(30_000, fps);
            for video_kbps in [100, 358, 1200, 8000, 22_929, 500_000] {
                c.constrain_budget(
                    pb::TransportEstimate {
                        video_kbps,
                        ..Default::default()
                    },
                    Instant::now(),
                );
                for (background, scrolling) in [(false, false), (false, true), (true, true)] {
                    c.scrolling = scrolling;
                    c.set_background(background);
                    let t = c.target();
                    assert!((1..=fps).contains(&t.fps));
                    assert!(t.kbps <= video_kbps.min(30_000));
                    assert!(t.encoder_kbps * t.fps <= t.kbps * fps);
                }
            }
        }
    }
}
