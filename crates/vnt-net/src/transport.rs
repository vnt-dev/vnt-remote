//! One bounded wire budget for every media producer of a connection.
use crate::datagram::Datagram;
use std::{
    collections::{BTreeMap, HashMap},
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use vnt_proto::{
    pb,
    transport::{self, Header},
};

const IP_OVERHEAD: usize = 48;
const HISTORY: usize = 8192;
// Reserve one typical Opus datagram plus headers. Video redundancy must not
// consume this tail either, otherwise FEC/RTX can starve the audio lane.
const AUDIO_RESERVE_BYTES: f64 = 512.0;
// The cap belongs to the connection, not the packet currently polling it.
// A small audio/screen packet must not discard credit a larger packet needs.
const MIN_BURST_BYTES: f64 = 2048.0 + AUDIO_RESERVE_BYTES;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Video,
    Audio,
    Fec,
    Rtx,
    /// Frame completion metadata spends wire credit but earns no RTX/FEC credit.
    Signal,
}
impl Class {
    fn redundant(self) -> bool {
        matches!(self, Self::Fec | Self::Rtx)
    }
}
#[derive(Default)]
pub struct RedundancyBudget {
    original: u64,
    fec: u64,
    rtx: u64,
}
impl RedundancyBudget {
    pub fn admit(&mut self, class: Class, bytes: usize) -> bool {
        let b = bytes as u64;
        if class.redundant()
            && ((self.fec + self.rtx + b) * 10 > self.original * 3
                || (class == Class::Rtx && (self.rtx + b) * 10 > self.original))
        {
            return false;
        }
        match class {
            Class::Fec => self.fec += b,
            Class::Rtx => self.rtx += b,
            Class::Video | Class::Audio => self.original += b,
            Class::Signal => {}
        }
        true
    }
}
struct Sent {
    at: Instant,
    us: u64,
    bytes: usize,
}

#[derive(Default)]
struct VideoWireCost {
    payload_bytes: u64,
    wire_bytes: u64,
    overhead_permille: Option<u32>,
    has_unaccounted_video: bool,
}

impl VideoWireCost {
    fn finish_window(&mut self) {
        if self.payload_bytes >= 32 * 1024 {
            let ratio = (self.wire_bytes * 1000).div_ceil(self.payload_bytes);
            // Round up in 2.5% steps so small changes do not churn the encoder.
            self.overhead_permille = Some((ratio.div_ceil(25) * 25).max(1050) as u32);
        }
        self.payload_bytes = 0;
        self.wire_bytes = 0;
    }
}

struct State {
    external_cc: bool,
    created: Instant,
    last_timeout_cut: Option<Instant>,
    ceiling: u32,
    estimate: u32,
    tokens: f64,
    refilled: Instant,
    last_used: Instant,
    next_id: u64,
    sent: BTreeMap<u64, Sent>,
    feedback_seq: u64,
    last_feedback: Option<Instant>,
    previous_arrival: Option<(u64, u64, u64)>,
    report_us: Option<u64>,
    trend_us: f64,
    overuse: u32,
    rtt_us: u64,
    min_rtt_us: u64,
    redundancy: RedundancyBudget,
    window: Instant,
    wire_bytes: u64,
    video_wire_cost: VideoWireCost,
    dropped_fec: u64,
    dropped_rtx: u64,
}
pub struct Connection {
    session: u32,
    epoch: u32,
    state: Mutex<State>,
    // FIFO admission for competing screen/repair producers. Audio bypasses it
    // and can use its reserved tail even while a video packet waits for credit.
    media_gate: tokio::sync::Mutex<()>,
}
// Reserve redundant bytes while a socket send is pending, then roll them back
// on cancellation/failure. Originals only earn repair credit after acceptance.
struct RedundantSend<'a> {
    connection: &'a Connection,
    class: Class,
    bytes: usize,
    window: Instant,
    committed: bool,
}
impl Drop for RedundantSend<'_> {
    fn drop(&mut self) {
        if self.committed || !self.class.redundant() {
            return;
        }
        let mut s = self.connection.state.lock().unwrap();
        if s.window == self.window {
            let counter = if self.class == Class::Fec {
                &mut s.redundancy.fec
            } else {
                &mut s.redundancy.rtx
            };
            *counter = counter.saturating_sub(self.bytes as u64);
        }
    }
}
#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct Key {
    local: SocketAddr,
    peer: SocketAddr,
    session: u32,
}
fn registry() -> &'static Mutex<HashMap<Key, Arc<Connection>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<Key, Arc<Connection>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}
/// Retire all paths at the authenticated session boundary. Screen senders share
/// this owner's lifetime; they must not each evict the connection's budget.
pub struct SessionBudget {
    local: SocketAddr,
    session: u32,
}
impl SessionBudget {
    pub fn new(socket: &Datagram, session: u32) -> io::Result<Self> {
        Ok(Self {
            local: socket.local_addr()?,
            session,
        })
    }
}
impl Drop for SessionBudget {
    fn drop(&mut self) {
        registry()
            .lock()
            .unwrap()
            .retain(|key, _| key.local != self.local || key.session != self.session);
    }
}
pub fn connection(
    socket: &Datagram,
    peer: SocketAddr,
    session: u32,
    kbps: u32,
) -> io::Result<Arc<Connection>> {
    let key = Key {
        local: socket.local_addr()?,
        peer,
        session,
    };
    let mut map = registry().lock().unwrap();
    if let Some(c) = map.get(&key) {
        let mut s = c.state.lock().unwrap();
        if s.ceiling == 0 && kbps > 0 {
            s.estimate = kbps.clamp(100, 500_000);
        }
        s.ceiling = s.ceiling.max(kbps.min(500_000));
        s.last_used = Instant::now();
        return Ok(c.clone());
    }
    if map.len() >= 128 {
        map.retain(|_, v| {
            Arc::strong_count(v) > 1
                || v.state.lock().unwrap().last_used.elapsed() < Duration::from_secs(30)
        });
    }
    if map.len() >= 256 {
        return Err(io::Error::other("media connection budget registry full"));
    }
    let connection = Arc::new(Connection::new(session, kbps));
    map.insert(key, connection.clone());
    Ok(connection)
}
pub fn feedback(
    socket: &Datagram,
    peer: SocketAddr,
    report: &pb::TransportFeedback,
    single_screen: bool,
) -> Option<pb::TransportEstimate> {
    if !transport::valid_feedback(report) {
        return None;
    }
    let key = Key {
        local: socket.local_addr().ok()?,
        peer,
        session: report.session_id,
    };
    let connection = registry().lock().unwrap().get(&key)?.clone();
    connection.feedback(report, Instant::now(), single_screen)
}
impl Connection {
    fn new(session: u32, kbps: u32) -> Self {
        static EPOCH: AtomicU32 = AtomicU32::new(1);
        let now = tokio::time::Instant::now().into_std();
        let kbps = if kbps == 0 {
            0
        } else {
            kbps.clamp(100, 500_000)
        };
        Self {
            session,
            epoch: EPOCH.fetch_add(1, Ordering::Relaxed).max(1),
            media_gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                external_cc: false,
                created: now,
                last_timeout_cut: None,
                ceiling: kbps,
                estimate: kbps,
                tokens: (kbps as f64 / 2.0).max(256.0),
                refilled: now,
                last_used: now,
                next_id: 1,
                sent: BTreeMap::new(),
                feedback_seq: 0,
                last_feedback: None,
                previous_arrival: None,
                report_us: None,
                trend_us: 0.0,
                overuse: 0,
                rtt_us: 10_000,
                min_rtt_us: u64::MAX,
                redundancy: Default::default(),
                window: now,
                wire_bytes: 0,
                video_wire_cost: VideoWireCost::default(),
                dropped_fec: 0,
                dropped_rtx: 0,
            }),
        }
    }
    pub fn rtt(&self) -> Duration {
        Duration::from_micros(self.state.lock().unwrap().rtt_us)
    }
    pub fn video_budget(&self) -> u32 {
        let s = self.state.lock().unwrap();
        payload_budget(&s, true).video_kbps
    }
    fn feedback(
        &self,
        report: &pb::TransportFeedback,
        now: Instant,
        single_screen: bool,
    ) -> Option<pb::TransportEstimate> {
        if report.session_id != self.session || report.path_epoch != self.epoch {
            return None;
        }
        let mut s = self.state.lock().unwrap();
        if report.sequence <= s.feedback_seq || s.report_us.is_some_and(|t| report.reported_us <= t)
        {
            return None;
        }
        let mut acked = 0usize;
        let mut acked_bytes = 0u64;
        let mut highest = 0;
        let mut arrivals = report.arrivals.clone();
        arrivals.sort_unstable_by_key(|p| p.packet_id);
        for p in arrivals {
            let Some(sent) = s.sent.remove(&p.packet_id) else {
                continue;
            };
            acked += 1;
            acked_bytes += sent.bytes as u64;
            highest = highest.max(p.packet_id);
            let residence = report.reported_us.saturating_sub(p.received_us);
            let rtt = (now.saturating_duration_since(sent.at).as_micros() as u64)
                .saturating_sub(residence)
                .clamp(1000, 2_000_000);
            s.rtt_us = (s.rtt_us * 7 + rtt) / 8;
            s.min_rtt_us = s.min_rtt_us.min(rtt);
            if let Some((id, send, receive)) = s.previous_arrival {
                if p.packet_id > id && p.received_us >= receive && sent.us >= send {
                    let change = (p.received_us - receive) as f64 - (sent.us - send) as f64;
                    s.trend_us = 0.9 * s.trend_us + 0.1 * change.clamp(-50_000.0, 50_000.0);
                }
            }
            if s.previous_arrival.is_none_or(|(id, send, receive)| {
                p.packet_id > id && p.received_us >= receive && sent.us >= send
            }) {
                s.previous_arrival = Some((p.packet_id, sent.us, p.received_us));
            }
        }
        if acked == 0 {
            return None;
        }
        s.feedback_seq = report.sequence;
        let mut lost = 0usize;
        let grace = Duration::from_micros(s.rtt_us + 50_000);
        s.sent.retain(|id, p| {
            let stale = now.saturating_duration_since(p.at) > Duration::from_secs(2);
            let missing =
                !report.truncated && *id < highest && now.saturating_duration_since(p.at) > grace;
            if missing {
                lost += 1;
            }
            !stale && !missing
        });
        let span = report
            .reported_us
            .saturating_sub(
                s.report_us
                    .unwrap_or(report.reported_us.saturating_sub(50_000)),
            )
            .max(1000);
        let delivered = (acked_bytes * 8000 / span).min(500_000) as u32;
        let bad = lost * 100 > (acked + lost) * 3
            || s.trend_us > 2000.0
            || s.rtt_us > s.min_rtt_us.saturating_add(20_000);
        s.overuse = if bad { s.overuse.saturating_add(1) } else { 0 };
        // Transport-controlled paths only use arrivals for visibility/repair;
        // QUIC/VNT's congestion controller is the single rate authority.
        if !s.external_cc {
            if s.overuse >= 3 {
                s.estimate = (s.estimate * 85 / 100)
                    .min(delivered.max(100) * 95 / 100)
                    .max(100);
                s.overuse = 0;
            } else if !bad && !report.truncated {
                s.estimate = (s.estimate + (s.estimate / 50).max(50)).min(s.ceiling);
            }
        }
        s.last_feedback = Some(now);
        s.report_us = Some(report.reported_us);
        Some(payload_budget(&s, single_screen))
    }
    pub async fn send(
        &self,
        socket: &Datagram,
        target: SocketAddr,
        payload: &[u8],
        class: Class,
    ) -> io::Result<usize> {
        self.send_accounted(socket, target, payload, class, None)
            .await
    }

    pub(crate) async fn send_accounted(
        &self,
        socket: &Datagram,
        target: SocketAddr,
        payload: &[u8],
        class: Class,
        video_payload_bytes: Option<usize>,
    ) -> io::Result<usize> {
        let _admission = if class == Class::Audio {
            None
        } else {
            Some(self.media_gate.lock().await)
        };
        let bytes = payload.len() + transport::HEADER + IP_OVERHEAD;
        let cc = socket.congestion_snapshot(target).await;
        let window = loop {
            let (wait, window) = {
                let mut s = self.state.lock().unwrap();
                let now = tokio::time::Instant::now().into_std();
                s.last_used = now;
                s.external_cc = cc.is_some();
                expire_feedback(&mut s, now);
                if now.saturating_duration_since(s.window) >= Duration::from_secs(1) {
                    log::debug!("media wire: bytes={} FEC={} RTX={} dropped_fec={} dropped_rtx={} estimate_kbps={} rtt_us={} trend_us={:.0}",s.wire_bytes,s.redundancy.fec,s.redundancy.rtx,s.dropped_fec,s.dropped_rtx,s.estimate,s.rtt_us,s.trend_us);
                    s.redundancy = Default::default();
                    s.window = now;
                    s.wire_bytes = 0;
                    s.video_wire_cost.finish_window();
                }
                let rate = if s.ceiling == 0 {
                    192
                } else {
                    s.estimate.min(s.ceiling).max(100)
                };
                // Audio may spend the reserved tail while video waits. No
                // state lock is held across a timer or socket await. Non-audio
                // producers only hold their FIFO admission permit.
                let required = bytes as f64
                    + if class == Class::Audio {
                        0.0
                    } else {
                        AUDIO_RESERVE_BYTES
                    };
                let cap = (rate as f64 / 2.0)
                    .clamp(MIN_BURST_BYTES, 128.0 * 1024.0)
                    .max(required);
                s.tokens = (s.tokens
                    + now.saturating_duration_since(s.refilled).as_secs_f64()
                        * rate as f64
                        * 125.0)
                    .min(cap);
                s.refilled = now;
                // QUIC/VNT already pace against congestion windows. No second
                // sleep or rate clock is stacked on their DATAGRAM queue.
                if cc.is_some() || s.tokens >= required {
                    if class.redundant() && !s.redundancy.admit(class, bytes) {
                        if class == Class::Rtx {
                            s.dropped_rtx += 1;
                            log::debug!(
                                "RTX budget denied: bytes={bytes} original={} rtx={} fec={}",
                                s.redundancy.original,
                                s.redundancy.rtx,
                                s.redundancy.fec
                            );
                        } else {
                            s.dropped_fec += 1;
                        }
                        return Ok(0);
                    }
                    s.tokens -= bytes as f64;
                    (None, s.window)
                } else {
                    (
                        Some(Duration::from_secs_f64(
                            (required - s.tokens) / (rate as f64 * 125.0),
                        )),
                        s.window,
                    )
                }
            };
            match wait {
                Some(wait) => tokio::time::sleep(wait.min(Duration::from_millis(20))).await,
                None => break window,
            }
        };
        let mut reservation = RedundantSend {
            connection: self,
            class,
            bytes,
            window,
            committed: false,
        };
        let header = {
            let mut s = self.state.lock().unwrap();
            let id = s.next_id;
            s.next_id = s
                .next_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("packet sequence exhausted"))?;
            let us = transport::now_us();
            if let Some((rtt, cwnd)) = cc {
                s.rtt_us = rtt.as_micros().min(2_000_000) as u64;
                let cc_rate = (cwnd as f64 * 8.0 / rtt.as_secs_f64().max(0.001) / 1000.0) as u32;
                s.estimate = cc_rate.max(100).min(s.ceiling);
            }
            Header {
                session: self.session,
                epoch: self.epoch,
                id,
                sent_us: us,
            }
        };
        let packet = header.wrap(payload);
        let result = socket.send_to(&packet, target).await;
        if result.is_ok() {
            let mut s = self.state.lock().unwrap();
            reservation.committed = true;
            if !class.redundant() {
                s.redundancy.admit(class, bytes);
            }
            s.sent.insert(
                header.id,
                Sent {
                    at: Instant::now(),
                    us: header.sent_us,
                    bytes,
                },
            );
            while s.sent.len() > HISTORY {
                s.sent.pop_first();
            }
            s.wire_bytes += bytes as u64;
            if let Some(payload_bytes) = video_payload_bytes {
                s.video_wire_cost.payload_bytes += payload_bytes as u64;
                s.video_wire_cost.wire_bytes += bytes as u64;
            } else if class == Class::Video {
                s.video_wire_cost.has_unaccounted_video = true;
            }
        }
        result
    }
}

fn payload_budget(s: &State, single_screen: bool) -> pb::TransportEstimate {
    let video_wire_kbps = s.estimate.min(s.ceiling).saturating_sub(192);
    if !single_screen || s.external_cc || s.video_wire_cost.has_unaccounted_video {
        return pb::TransportEstimate {
            video_kbps: (video_wire_kbps * 1000 / 1300).max(100),
            video_peak_kbps: 0,
        };
    }
    let measured = s.video_wire_cost.overhead_permille;
    let packet_cost = measured.unwrap_or(1150);
    // Until a stable sample, keep the aggregate reservation. After that,
    // reserve 10% of original video wire bytes for RTX.
    let average_cost = measured.map_or(1300, |cost| (cost * 1100).div_ceil(1000));
    pb::TransportEstimate {
        video_kbps: (video_wire_kbps * 1000 / average_cost).max(100),
        video_peak_kbps: (video_wire_kbps * 1000 / packet_cost).max(100),
    }
}

fn expire_feedback(s: &mut State, now: Instant) {
    let fresh = now.saturating_duration_since(s.last_feedback.unwrap_or(s.created))
        < Duration::from_secs(2);
    if !s.external_cc
        && !fresh
        && s.last_timeout_cut
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(1))
    {
        s.estimate = (s.estimate * 85 / 100).max(100);
        s.tokens = 0.;
        s.last_timeout_cut = Some(now);
        s.overuse = 0;
    }
}

pub fn packet_class(packet: &[u8], audio: bool) -> Class {
    if packet
        .get(10)
        .is_some_and(|f| f & vnt_proto::recovery::FLAG_FRAME_END != 0)
    {
        return Class::Signal;
    }

    if packet
        .get(10)
        .is_some_and(|f| f & vnt_proto::recovery::FLAG_REPAIR != 0)
    {
        Class::Rtx
    } else if packet.len() >= crate::fec::HEADER
        && packet[10] & crate::fec::FLAG != 0
        && packet[33] >= packet[34]
    {
        Class::Fec
    } else if audio {
        Class::Audio
    } else {
        Class::Video
    }
}
#[derive(Default)]
pub struct Arrivals {
    session: u32,
    epoch: u32,
    sequence: u64,
    last_report: Option<Instant>,
    samples: Vec<pb::PacketArrival>,
    truncated: bool,
}
impl Arrivals {
    pub fn reset(&mut self, session: u32) {
        *self = Self {
            session,
            ..Default::default()
        };
    }
    pub fn observe(&mut self, header: Header) -> bool {
        if header.session != self.session || header.epoch < self.epoch {
            return false;
        }
        if header.epoch != self.epoch {
            self.epoch = header.epoch;
            self.samples.clear();
            self.sequence = 0;
            self.truncated = false;
        }
        if self.samples.len() < transport::MAX_ARRIVALS {
            self.samples.push(pb::PacketArrival {
                packet_id: header.id,
                received_us: transport::now_us(),
            });
        } else {
            self.truncated = true;
        }
        true
    }
    pub fn report(&mut self, now: Instant) -> Option<pb::TransportFeedback> {
        if self.epoch == 0
            || self.last_report.is_some_and(|t| {
                now.saturating_duration_since(t) < Duration::from_millis(transport::FEEDBACK_MS)
            })
        {
            return None;
        }
        self.last_report = Some(now);
        self.sequence += 1;
        Some(pb::TransportFeedback {
            session_id: self.session,
            path_epoch: self.epoch,
            sequence: self.sequence,
            reported_us: transport::now_us(),
            arrivals: std::mem::take(&mut self.samples),
            truncated: std::mem::take(&mut self.truncated),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sampled_packet_cost_reserves_repair_once_and_keeps_peak_within_wire_budget() {
        let connection = super::Connection::new(7, 8000);
        let mut state = connection.state.lock().unwrap();
        let initial = super::payload_budget(&state, true);
        assert_eq!((initial.video_kbps, initial.video_peak_kbps), (6006, 6789));

        state.video_wire_cost.payload_bytes = 100_000;
        state.video_wire_cost.wire_bytes = 112_000;
        state.video_wire_cost.finish_window();
        let measured = super::payload_budget(&state, true);
        assert_eq!(
            (measured.video_kbps, measured.video_peak_kbps),
            (6306, 6940)
        );
        assert_eq!(state.video_wire_cost.payload_bytes, 0);
        assert_eq!(state.video_wire_cost.wire_bytes, 0);

        assert_eq!(
            super::payload_budget(&state, false),
            pb::TransportEstimate {
                video_kbps: 6006,
                video_peak_kbps: 0,
            }
        );
        state.video_wire_cost.has_unaccounted_video = true;
        assert_eq!(super::payload_budget(&state, true).video_peak_kbps, 0);
        assert_eq!(super::payload_budget(&state, true).video_kbps, 6006);
        state.video_wire_cost.has_unaccounted_video = false;
        state.external_cc = true;
        assert_eq!(super::payload_budget(&state, true).video_peak_kbps, 0);
        assert_eq!(super::payload_budget(&state, true).video_kbps, 6006);
    }
    use super::*;
    #[test]
    fn completion_metadata_never_funds_redundancy() {
        let mut budget = RedundancyBudget::default();
        assert!(budget.admit(Class::Signal, 100_000));
        assert!(!budget.admit(Class::Rtx, 1));
        assert!(!budget.admit(Class::Fec, 1));
        assert!(budget.admit(Class::Video, 1000));
        assert!(budget.admit(Class::Signal, 100_000));
        assert!(budget.admit(Class::Rtx, 100));
        assert!(!budget.admit(Class::Rtx, 1));
    }
    #[test]
    fn rtx_has_independent_ten_percent_gate_and_combined_thirty_percent_limit() {
        let mut b = RedundancyBudget::default();
        assert!(!b.admit(Class::Rtx, 100));
        assert!(b.admit(Class::Video, 10_000));
        assert!(b.admit(Class::Fec, 2000));
        assert!(b.admit(Class::Rtx, 1000));
        assert!(!b.admit(Class::Rtx, 1));
        assert!(!b.admit(Class::Fec, 1));
    }
    #[test]
    fn arrival_feedback_is_bounded_scoped_and_uses_fifty_ms_interval() {
        let mut a = Arrivals::default();
        a.reset(7);
        let h = Header {
            session: 7,
            epoch: 2,
            id: 1,
            sent_us: 0,
        };
        assert!(a.observe(h));
        let now = Instant::now();
        let r = a.report(now).unwrap();
        assert_eq!(r.arrivals.len(), 1);
        assert!(a.report(now + Duration::from_millis(49)).is_none());
        assert!(!a.observe(Header { session: 8, ..h }));
        assert!(!a.observe(Header { epoch: 1, ..h }));
        for id in 1..=2000 {
            a.observe(Header { id, ..h });
        }
        let r = a.report(now + Duration::from_millis(50)).unwrap();
        assert_eq!(r.arrivals.len(), transport::MAX_ARRIVALS);
        assert!(r.truncated);
    }
    #[test]
    fn feedback_cannot_ack_unsent_packets_or_wrong_path() {
        let c = Connection::new(7, 12000);
        let r = pb::TransportFeedback {
            session_id: 7,
            path_epoch: c.epoch,
            sequence: 1,
            reported_us: 10,
            arrivals: vec![pb::PacketArrival {
                packet_id: 1000,
                received_us: 5,
            }],
            truncated: false,
        };
        assert!(c.feedback(&r, Instant::now(), true).is_none());
        assert_eq!(c.state.lock().unwrap().estimate, 12000);
        assert_eq!(c.state.lock().unwrap().feedback_seq, 0);
        let now = Instant::now();
        c.state.lock().unwrap().sent.insert(
            1,
            Sent {
                at: now,
                us: 1,
                bytes: 1200,
            },
        );
        let mut valid = r.clone();
        valid.arrivals[0].packet_id = 1;
        valid.path_epoch = c.epoch.wrapping_add(1);
        assert!(c.feedback(&valid, now, true).is_none());
        valid.path_epoch = c.epoch;
        assert!(
            c.feedback(&valid, now, true).is_some(),
            "unknown ACKs must not consume a sequence"
        );
        assert!(
            c.feedback(&valid, now, true).is_none(),
            "duplicate feedback"
        );
    }

    #[tokio::test]
    async fn session_budget_is_shared_across_screens_and_retired_for_all_paths() {
        let socket = Datagram::bind("127.0.0.1:0").await.unwrap();
        let peer = "127.0.0.1:41001".parse().unwrap();
        let moved = "127.0.0.1:41002".parse().unwrap();
        let owner = SessionBudget::new(&socket, 71).unwrap();
        let primary = connection(&socket, peer, 71, 12000).unwrap();
        let screen = connection(&socket, peer, 71, 12000).unwrap();
        assert!(Arc::ptr_eq(&primary, &screen));
        let path = connection(&socket, moved, 71, 12000).unwrap();
        assert_ne!(primary.epoch, path.epoch);
        let other_owner = SessionBudget::new(&socket, 72).unwrap();
        let other = connection(&socket, peer, 72, 8000).unwrap();
        drop(owner);
        let map = registry().lock().unwrap();
        assert!(!map
            .keys()
            .any(|k| k.local == socket.local_addr().unwrap() && k.session == 71));
        assert!(Arc::ptr_eq(
            map.get(&Key {
                local: socket.local_addr().unwrap(),
                peer,
                session: 72
            })
            .unwrap(),
            &other
        ));
        drop(map);
        drop(other_owner);
    }

    #[test]
    fn burst_loss_cuts_the_wire_budget_and_healthy_feedback_recovers_with_a_bounded_probe() {
        let c = Connection::new(7, 12000);
        let start = Instant::now();
        let mut last = 12000;
        for sequence in 1..=160u64 {
            let congested = sequence <= 12;
            let base = sequence * 100_000;
            let mut arrivals = Vec::new();
            for i in 0..100u64 {
                let id = sequence * 100 + i;
                let us = base + i * 400;
                c.state.lock().unwrap().sent.insert(
                    id,
                    Sent {
                        at: start + Duration::from_micros(us),
                        us,
                        bytes: 400,
                    },
                );
                // A contiguous 20-packet hole represents burst loss after a
                // bandwidth collapse. Later healthy reports resume probing.
                if !congested || !(30..50).contains(&i) {
                    arrivals.push(pb::PacketArrival {
                        packet_id: id,
                        received_us: us + 5_010_000,
                    });
                }
            }
            let report = pb::TransportFeedback {
                session_id: 7,
                path_epoch: c.epoch,
                sequence,
                reported_us: base + 5_100_000,
                arrivals,
                truncated: false,
            };
            c.feedback(&report, start + Duration::from_micros(base + 110_000), true)
                .unwrap();
            let estimate = c.state.lock().unwrap().estimate;
            if sequence == 12 {
                assert!(estimate < 6000, "budget={estimate}");
            }
            if !congested {
                assert!(estimate >= last);
                assert!(
                    estimate <= last + (last / 50).max(50),
                    "probe must be bounded"
                );
            }
            last = estimate;
        }
        assert_eq!(last, 12000);
    }

    #[tokio::test]
    async fn audio_can_send_while_video_waits_and_cancelling_video_does_not_charge_it() {
        let socket = Datagram::bind("127.0.0.1:0").await.unwrap();
        let receiver = Datagram::bind("127.0.0.1:0").await.unwrap();
        let target = receiver.local_addr().unwrap();
        let c = Connection::new(7, 100);
        {
            let mut s = c.state.lock().unwrap();
            s.tokens = AUDIO_RESERVE_BYTES;
        }
        let video = c.send(&socket, target, &[0; 1200], Class::Video);
        tokio::pin!(video);
        tokio::select! {
            biased;
            result = &mut video => panic!("video consumed audio reserve: {result:?}"),
            result = c.send(&socket, target, &[0; 64], Class::Audio) => { assert!(result.unwrap() > 0); }
        }
        let s = c.state.lock().unwrap();
        assert_eq!(s.next_id, 2);
        assert_eq!(
            s.redundancy.original,
            (64 + transport::HEADER + IP_OVERHEAD) as u64
        );
    }

    #[tokio::test]
    async fn smaller_packets_do_not_erase_a_waiting_screens_credit() {
        let socket = Datagram::bind("127.0.0.1:0").await.unwrap();
        let receiver = Datagram::bind("127.0.0.1:0").await.unwrap();
        let target = receiver.local_addr().unwrap();
        let c = Connection::new(7, 2000);
        c.state.lock().unwrap().tokens = 0.;
        let large = c.send(&socket, target, &[0; 1300], Class::Video);
        let small = async {
            for _ in 0..30 {
                c.send(&socket, target, &[0; 500], Class::Video)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        };
        let (large, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_millis(100), large),
            small
        );
        assert!(
            large
                .expect("another screen starved a larger packet")
                .unwrap()
                > 0
        );
    }

    #[tokio::test]
    async fn failed_socket_sends_do_not_create_repair_credit_or_spend_redundancy() {
        let socket = Datagram::bind("127.0.0.1:0").await.unwrap();
        let target = "[::1]:41001".parse().unwrap();
        let c = Connection::new(7, 12000);
        assert!(c
            .send(&socket, target, &[0; 64], Class::Video)
            .await
            .is_err());
        assert_eq!(c.state.lock().unwrap().redundancy.original, 0);
        c.state.lock().unwrap().redundancy.original = 10_000;
        assert!(c.send(&socket, target, &[0; 64], Class::Rtx).await.is_err());
        let s = c.state.lock().unwrap();
        assert_eq!(s.redundancy.rtx, 0);
        assert_eq!(s.wire_bytes, 0);
        assert!(s.sent.is_empty());
    }
    #[test]
    fn loss_rtt_and_reordering_do_not_create_unbounded_budget_or_duplicate_cc() {
        for rtt in [20_000, 80_000, 150_000] {
            for loss in [1, 3, 5] {
                for external in [false, true] {
                    let c = Connection::new(7, 12000);
                    let start = Instant::now();
                    c.state.lock().unwrap().external_cc = external;
                    let mut next = 1;
                    for report in 1..=30u64 {
                        let sent_us = report * 50_000;
                        let mut arrivals = Vec::new();
                        for i in 0..100u64 {
                            let id = next;
                            next += 1;
                            let us = sent_us + i * 400;
                            c.state.lock().unwrap().sent.insert(
                                id,
                                Sent {
                                    at: start + Duration::from_micros(us),
                                    us,
                                    bytes: 600,
                                },
                            );
                            if i >= loss {
                                arrivals.push(pb::PacketArrival {
                                    packet_id: id,
                                    received_us: us + rtt / 2 + 5_000_000,
                                });
                            }
                        }
                        arrivals.reverse(); // Feedback and packet reordering is allowed.
                        let feedback = pb::TransportFeedback {
                            session_id: 7,
                            path_epoch: c.epoch,
                            sequence: report,
                            reported_us: sent_us + 50_000 + rtt / 2 + 5_000_000,
                            arrivals,
                            truncated: false,
                        };
                        c.feedback(
                            &feedback,
                            start + Duration::from_micros(sent_us + 50_000 + rtt),
                            true,
                        );
                        assert!((100..=12000).contains(&c.state.lock().unwrap().estimate));
                    }
                    let estimate = c.state.lock().unwrap().estimate;
                    if external {
                        assert_eq!(estimate, 12000);
                    } else if loss == 5 {
                        assert!(estimate < 12000, "loss={loss} rtt={rtt}");
                    }
                }
            }
        }
    }
    #[test]
    fn missing_feedback_reduces_native_rate_once_per_second_but_not_quic() {
        let c = Connection::new(1, 12000);
        let mut s = c.state.lock().unwrap();
        let start = s.created;
        expire_feedback(&mut s, start + Duration::from_millis(1999));
        assert_eq!(s.estimate, 12000);
        expire_feedback(&mut s, start + Duration::from_secs(2));
        assert_eq!(s.estimate, 10200);
        expire_feedback(&mut s, start + Duration::from_millis(2500));
        assert_eq!(s.estimate, 10200);
        s.external_cc = true;
        expire_feedback(&mut s, start + Duration::from_secs(9));
        assert_eq!(s.estimate, 10200);
    }
}
