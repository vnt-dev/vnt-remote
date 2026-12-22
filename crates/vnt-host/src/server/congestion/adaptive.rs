use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
use vnt_proto::pb;

const FRESH: Duration = Duration::from_secs(3);
const BITRATE_INTERVAL: Duration = Duration::from_secs(1);
const TIER_INTERVAL: Duration = Duration::from_secs(3);
const HEALTHY_WINDOW: Duration = Duration::from_secs(5);
#[cfg(any(windows, test))]
const BUDGET_STALE_AFTER: Duration = Duration::from_secs(5);
#[cfg(any(windows, test))]
const BUDGET_PROBE_INTERVAL: Duration = Duration::from_secs(5);
const SCALES: [u32; 4] = [1000, 833, 667, 500];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub fps: u32,
    pub kbps: u32,
    pub peak_kbps: u32,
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
    pub fn budget(&self) -> Option<pb::TransportEstimate> {
        self.1.lock().unwrap().as_ref().map(|(budget, _)| *budget)
    }
    pub fn budget_age(&self, now: Instant) -> Option<Duration> {
        self.1
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, updated)| now.saturating_duration_since(*updated))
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
    pub fn take(&self) -> Option<(pb::LinkFeedback, Instant)> {
        self.0.lock().unwrap().latest.take()
    }
}

/// Pixel count affects degradation order, never a bitrate floor that could
/// override congestion control. The user target remains an upper bound.
pub struct SendCongestion {
    background: bool,
    limits: Target,
    target: Target,
    applied: Target,
    budget: u32,
    budget_peak: u32,
    transport_budget: bool,
    fec_ratio: u32,
    scale: usize,
    speed: bool,
    sequence: u64,
    last_feedback: Option<Instant>,
    latest_feedback: Option<(u32, u32, u32)>,
    last_held_frame: Option<Instant>,
    #[cfg(any(windows, test))]
    last_budget_probe: Option<Instant>,
    loss: Option<u32>,
    rtt_history: VecDeque<(Instant, u32)>,
    bad_streak: u32,
    network_bad_since: Option<Instant>,
    local_full_since: Option<Instant>,
    last_local_pressure: Option<Instant>,
    healthy_since: Option<Instant>,
    last_bitrate_change: Option<Instant>,
    last_tier_change: Option<Instant>,
    last_recovery: Option<Instant>,
    last_attempt: Option<Instant>,
    pub reason: &'static str,
}
impl SendCongestion {
    pub fn new(kbps: u32, fps: u32) -> Self {
        let limits = Target {
            fps: fps.max(1),
            kbps: kbps.max(100),
            peak_kbps: 0,
        };
        Self {
            background: false,
            limits,
            target: limits,
            applied: limits,
            budget: limits.kbps,
            budget_peak: 0,
            transport_budget: false,
            fec_ratio: 0,
            scale: 0,
            speed: false,
            sequence: 0,
            last_feedback: None,
            latest_feedback: None,
            last_held_frame: None,
            #[cfg(any(windows, test))]
            last_budget_probe: None,
            loss: None,
            rtt_history: VecDeque::new(),
            bad_streak: 0,
            network_bad_since: None,
            local_full_since: None,
            last_local_pressure: None,
            healthy_since: None,
            last_bitrate_change: None,
            last_tier_change: None,
            last_recovery: None,
            last_attempt: None,
            reason: "用户上限",
        }
    }
    pub fn quality(&self) -> vnt_codec::QualityTier {
        if self.speed {
            vnt_codec::QualityTier::Speed
        } else {
            vnt_codec::QualityTier::Balanced
        }
    }
    pub fn scale_permille(&self) -> u32 {
        SCALES[self.scale]
    }
    pub fn target(&self) -> Target {
        let mut target = self.target;
        // The connection estimate already reserves FEC+RTX and audio once.
        // Legacy/local feedback reserves FEC here until that estimate arrives.
        let redundancy = if self.transport_budget {
            0
        } else {
            self.fec_ratio
        };
        target.kbps = (u64::from(target.kbps.min(self.budget)) * 1000
            / (1000 + u64::from(redundancy))) as u32;
        target.kbps = target.kbps.max(100).min(self.limits.kbps);
        if self.background {
            target.fps = target.fps.min(5);
            target.kbps = target
                .kbps
                .min((self.limits.kbps * self.limits.fps.min(5) / self.limits.fps).max(100));
        }
        #[cfg(windows)]
        {
            let peak = self.budget_peak.min(target.kbps * 2) / 100 * 100;
            target.peak_kbps = if peak > target.kbps { peak } else { 0 };
        }
        target
    }
    pub fn set_background(&mut self, background: bool) {
        if self.background != background {
            self.background = background;
            self.last_attempt = None;
        }
    }
    pub fn applied(&self) -> Target {
        self.applied
    }
    pub fn transport_budget_kbps(&self) -> Option<u32> {
        self.transport_budget.then_some(self.budget)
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
            self.worsen(now, since, "发送队列持续拥塞");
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
            self.worsen(now, since, "发送等待持续过长");
        }
    }
    /// Encoder payload share after connection-level redundancy reservation. Increasing the budget does
    /// not itself raise encoder targets; recovery still needs healthy feedback.
    pub fn constrain_budget(&mut self, budget: pb::TransportEstimate, now: Instant) {
        self.transport_budget = true;
        self.budget = budget.video_kbps.max(100).min(self.limits.kbps);
        self.budget_peak = budget.video_peak_kbps.min(self.limits.kbps);
        if self.budget < self.target.kbps {
            self.target.kbps = self.budget;
            self.healthy_since = None;
            self.last_bitrate_change = Some(now);
            self.reason = "传输预算收缩";
        }
    }
    #[cfg(any(windows, test))]
    pub fn on_unchanged_frame(&mut self, now: Instant) {
        self.last_held_frame = Some(now);
    }
    #[cfg(any(windows, test))]
    pub fn held_quality_refresh_due(&self, now: Instant) -> bool {
        let target = self.target();
        (target.kbps, target.peak_kbps) != (self.applied.kbps, self.applied.peak_kbps)
            && self.reconfigure_due(now)
    }
    #[cfg(any(windows, test))]
    pub fn held_budget_probe_due(&self, now: Instant, budget_age: Option<Duration>) -> bool {
        self.transport_budget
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
            self.network_bad_since = None;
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
        // Gap feedback can still describe the last idle interval while the
        // first new frame is in flight. Actual packet loss and RTT still apply.
        let intentionally_idle = self
            .last_held_frame
            .is_some_and(|held| now.saturating_duration_since(held) < Duration::from_secs(2));
        let severe = (total >= 10 && self.loss.is_some_and(|l| l >= 100))
            || (!intentionally_idle && report.frame_gap_ms.is_some_and(|gap| gap >= 1000));
        let bad = severe
            || (total >= 10 && self.loss.is_some_and(|l| l >= 30))
            || delta.zip(baseline).is_some_and(|(d, b)| d > 50.max(b / 2));
        let unimpeded_idle = intentionally_idle
            && report.received_frames == 0
            && report.received_bytes == 0
            && report.lost_frames == 0;
        if bad {
            self.healthy_since = None;
            self.bad_streak = self.bad_streak.saturating_add(1);
            let since = *self.network_bad_since.get_or_insert(now);
            if severe || self.bad_streak >= 2 {
                self.worsen(now, since, "接收端丢帧或排队延迟上升");
            }
        } else {
            self.bad_streak = 0;
            self.network_bad_since = None;
            if (unimpeded_idle
                || (report.received_frames > 0 && self.loss.is_some_and(|l| l <= 10)))
                && delta.is_some_and(|d| d < 20)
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
    fn worsen(&mut self, now: Instant, since: Instant, reason: &'static str) {
        if elapsed(self.last_bitrate_change, now, BITRATE_INTERVAL) {
            self.target.kbps = (self.target.kbps * 7 / 10).max(100);
            self.last_bitrate_change = Some(now);
        }
        if !self.speed {
            self.speed = true;
            self.last_tier_change = Some(now);
        } else if now.saturating_duration_since(since) >= TIER_INTERVAL
            && elapsed(self.last_tier_change, now, TIER_INTERVAL)
        {
            if self.scale + 1 < SCALES.len() {
                self.scale += 1;
            } else {
                self.target.fps = (self.target.fps * 8 / 10).max(10.min(self.limits.fps));
            }
            self.last_tier_change = Some(now);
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
            self.network_bad_since = None;
            self.bad_streak = 0;
            return;
        }
        if self
            .healthy_since
            .is_none_or(|since| now.saturating_duration_since(since) < HEALTHY_WINDOW)
            || !elapsed(self.last_recovery, now, BITRATE_INTERVAL)
            || self.target() != self.applied
        {
            return;
        }
        if self.target.fps < self.limits.fps {
            self.target.fps = (self.target.fps + 5).min(self.limits.fps);
        } else if self.target.kbps < self.limits.kbps.min(self.budget) {
            self.target.kbps = self
                .target
                .kbps
                .saturating_add((self.target.kbps / 2).max(500))
                .min(self.limits.kbps)
                .min(self.budget);
        } else if self.target.kbps == self.limits.kbps.min(self.budget) && self.scale > 0 {
            self.scale -= 1;
        } else if self.target.kbps == self.limits.kbps.min(self.budget)
            && self.target.fps < self.limits.fps
        {
            self.target.fps = (self.target.fps + 5).min(self.limits.fps);
        } else if self.target.kbps == self.limits.kbps.min(self.budget) && self.speed {
            self.speed = false;
        } else {
            return;
        }
        self.last_recovery = Some(now);
        self.last_tier_change = Some(now);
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
            video_peak_kbps: 0,
        };
        inbox.set_budget(budget);
        let at = Instant::now() + Duration::from_secs(6);
        assert_eq!(inbox.budget(), Some(budget));
        assert!(inbox.budget_age(at).unwrap() >= Duration::from_secs(6));

        inbox.set_budget(pb::TransportEstimate {
            video_kbps: 2000,
            video_peak_kbps: 0,
        });
        assert!(inbox.budget_age(Instant::now()).unwrap() < Duration::from_secs(1));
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
        assert_eq!(c.quality(), vnt_codec::QualityTier::Balanced);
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
                video_peak_kbps: 0,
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
                video_peak_kbps: 0,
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
                video_peak_kbps: 0,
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
                video_peak_kbps: 0,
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
        c.target.kbps = 100;
        c.applied_successfully(c.target());
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 30_000,
                video_peak_kbps: 0,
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
        assert_eq!(inbox.take().unwrap().0.sequence, 3);
        assert!(inbox.take().is_none());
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
                video_peak_kbps: 0,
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
    fn healthy_tiers_recover_under_the_payload_budget_after_five_seconds() {
        let now = Instant::now();
        let mut c = SendCongestion::new(12000, 60);
        c.constrain_budget(
            pb::TransportEstimate {
                video_kbps: 8000,
                video_peak_kbps: 0,
            },
            now,
        );
        c.scale = 2;
        c.speed = true;
        c.target.kbps = 8000;
        c.applied_successfully(c.target());
        for second in 0..5 {
            c.on_feedback(
                report(second + 1, 0, Some(5)),
                now + Duration::from_secs(second),
            );
            c.tick(now + Duration::from_secs(second));
        }
        assert_eq!(c.scale, 2);
        c.on_feedback(report(6, 0, Some(5)), now + Duration::from_secs(5));
        c.tick(now + Duration::from_secs(5));
        assert_eq!(c.scale, 1);
        for second in 6..=10 {
            c.on_feedback(
                report(second + 1, 0, Some(5)),
                now + Duration::from_secs(second),
            );
            c.tick(now + Duration::from_secs(second));
        }
        assert_eq!(c.scale, 0);
        assert_eq!(c.target().kbps, 8000);
    }
}
