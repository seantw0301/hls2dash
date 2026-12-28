//! AvRelay ↔ trans protocol v1 (myAvRelay client, `/mpegts` server side).
//!
//! Wire format: `p2pmod/docs/avrelay-trans-protocol.md` §9. Only clients that
//! send `X-AvRelay-Proto: 1` get control packets; everyone else is unchanged.
//!
//! Generation (`gen`, u32): one value per channel numbering run, shared by all
//! connections of this process. Starts at the Unix time (seconds, truncated to
//! u32) when the channel is first observed; bumped by 1 whenever the cache
//! live edge moves backwards (segment numbering restarted → new generation).
//! Segment numbers (`seq`) are the cache `seg_N.ts` numbers.

use bytes::Bytes;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROTO_REQUEST_HEADER: &str = "x-avrelay-proto";
pub const PROTO_RESPONSE_HEADER: &str = "x-trans-proto";
pub const GEN_RESPONSE_HEADER: &str = "x-trans-gen";
pub const RESUME_HEADER: &str = "x-resume";

pub const CONTROL_PID: u16 = 0x1FFE;
const TS_PACKET_SIZE: usize = 188;
const MAX_REASON: usize = 64;
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// Control event codes (§9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Event {
    Hello = 1,
    Segment = 2,
    Heartbeat = 3,
    Gap = 4,
    Discont = 5,
    Reset = 6,
    Bye = 7,
}

/// `X-Resume: gen=<u32>;seq=<u64>` — last fully received segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resume {
    pub gen: u32,
    pub seq: u64,
}

/// True when the request header value is exactly `1` (whitespace ignored).
pub fn is_negotiated(value: Option<&str>) -> bool {
    value.map(|v| v.trim() == "1").unwrap_or(false)
}

/// Parse `gen=<u32>;seq=<u64>` (order free, whitespace tolerated).
pub fn parse_resume(value: &str) -> Option<Resume> {
    let mut gen = None;
    let mut seq = None;
    for part in value.split(';') {
        let (k, v) = part.split_once('=')?;
        match k.trim().to_ascii_lowercase().as_str() {
            "gen" => gen = v.trim().parse::<u32>().ok(),
            "seq" => seq = v.trim().parse::<u64>().ok(),
            _ => {}
        }
    }
    Some(Resume { gen: gen?, seq: seq? })
}

/// Encode one 188-byte control packet (PID 0x1FFE, PUSI=1, payload only).
pub fn encode_control_packet(
    cc: u8,
    event: Event,
    gen: u32,
    seq: u64,
    dur_ms: u32,
    buffered: u16,
    reason: &str,
) -> [u8; TS_PACKET_SIZE] {
    let mut pkt = [0xFFu8; TS_PACKET_SIZE];
    pkt[0] = 0x47;
    pkt[1] = 0x40 | ((CONTROL_PID >> 8) as u8 & 0x1F);
    pkt[2] = (CONTROL_PID & 0xFF) as u8;
    pkt[3] = 0x10 | (cc & 0x0F);
    let p = &mut pkt[4..];
    p[0..4].copy_from_slice(b"TPRO");
    p[4] = 1;
    p[5] = event as u8;
    p[6..10].copy_from_slice(&gen.to_be_bytes());
    p[10..18].copy_from_slice(&seq.to_be_bytes());
    p[18..22].copy_from_slice(&dur_ms.to_be_bytes());
    p[22..24].copy_from_slice(&buffered.to_be_bytes());
    let reason: Vec<u8> = reason
        .bytes()
        .take(MAX_REASON)
        .map(|b| if b.is_ascii() && !b.is_ascii_control() { b } else { b'?' })
        .collect();
    p[24] = reason.len() as u8;
    p[25..25 + reason.len()].copy_from_slice(&reason);
    pkt
}

/// Per-connection protocol state (CC counter, gen, pending timeline event).
#[derive(Debug)]
pub struct ProtoSession {
    pub gen: u32,
    /// False until the first tracker observation sets `gen`.
    pub gen_known: bool,
    pub buffered: u16,
    pub resume: Option<Resume>,
    cc: u8,
    pending: Option<(Event, String)>,
    last_heartbeat: Option<Instant>,
}

impl ProtoSession {
    pub fn new(resume: Option<Resume>) -> Self {
        Self {
            gen: 0,
            gen_known: false,
            buffered: 0,
            resume,
            cc: 0,
            pending: None,
            last_heartbeat: None,
        }
    }

    /// Build the next control packet; CC advances per packet (mod 16).
    pub fn packet(&mut self, event: Event, seq: u64, dur_ms: u32, reason: &str) -> Bytes {
        let pkt = encode_control_packet(self.cc, event, self.gen, seq, dur_ms, self.buffered, reason);
        self.cc = (self.cc + 1) & 0x0F;
        if event == Event::Heartbeat {
            self.last_heartbeat = Some(Instant::now());
        }
        Bytes::copy_from_slice(&pkt)
    }

    /// Queue `DISCONT`/`RESET` for the next segment; `RESET` wins over `DISCONT`.
    pub fn set_pending(&mut self, event: Event, reason: &str) {
        if matches!(self.pending, Some((Event::Reset, _))) && event != Event::Reset {
            return;
        }
        self.pending = Some((event, reason.to_string()));
    }

    pub fn take_pending(&mut self) -> Option<(Event, String)> {
        self.pending.take()
    }

    /// Time left until the next HEARTBEAT is due (zero = due now).
    pub fn heartbeat_due_in(&self) -> Duration {
        match self.last_heartbeat {
            Some(t) => HEARTBEAT_INTERVAL.saturating_sub(t.elapsed()),
            None => Duration::ZERO,
        }
    }
}

/// Shared per-channel generation tracker (see module docs).
#[derive(Debug, Default)]
pub struct GenTracker {
    channels: Mutex<HashMap<String, GenEntry>>,
}

#[derive(Debug, Clone, Copy)]
struct GenEntry {
    gen: u32,
    max_edge: u64,
}

impl GenTracker {
    /// Record the current live edge and return the channel generation.
    pub fn observe(&self, channel: &str, live_edge: u64) -> u32 {
        let mut map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(channel.to_string()).or_insert_with(|| GenEntry {
            gen: unix_secs_u32(),
            max_edge: live_edge,
        });
        if live_edge < entry.max_edge {
            entry.gen = entry.gen.wrapping_add(1);
            entry.max_edge = live_edge;
        } else {
            entry.max_edge = live_edge;
        }
        entry.gen
    }

    /// A connection saw a reset the tracker missed: bump once if still at `seen`.
    pub fn force_reset(&self, channel: &str, seen: u32, live_edge: u64) -> u32 {
        let mut map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(channel.to_string()).or_insert_with(|| GenEntry {
            gen: seen,
            max_edge: live_edge,
        });
        if entry.gen == seen {
            entry.gen = entry.gen.wrapping_add(1);
        }
        entry.max_edge = live_edge;
        entry.gen
    }
}

/// Process-wide tracker used by `/mpegts`.
pub fn gen_tracker() -> &'static GenTracker {
    static TRACKER: OnceLock<GenTracker> = OnceLock::new();
    TRACKER.get_or_init(GenTracker::default)
}

fn unix_secs_u32() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(1)
}

/// Resume start point: `seq+1` when gen matches and that segment is cached.
pub fn resume_start<V>(
    resume: Option<Resume>,
    gen: u32,
    segments: &std::collections::BTreeMap<u64, V>,
) -> Option<u64> {
    let r = resume?;
    let next = r.seq.checked_add(1)?;
    (r.gen == gen && segments.contains_key(&next)).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn control_packet_exact_bytes() {
        let pkt = encode_control_packet(3, Event::Gap, 0x0102_0304, 0x1122_3344_5566_7788, 2000, 7, "gap");
        let mut want = [0xFFu8; 188];
        want[..4].copy_from_slice(&[0x47, 0x5F, 0xFE, 0x13]);
        let body: [u8; 28] = [
            b'T', b'P', b'R', b'O', 1, 4, // magic, version, event
            0x01, 0x02, 0x03, 0x04, // gen
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // seq
            0x00, 0x00, 0x07, 0xD0, // dur_ms
            0x00, 0x07, // buffered
            3, b'g', b'a', b'p',
        ];
        want[4..32].copy_from_slice(&body);
        assert_eq!(pkt, want);
    }

    #[test]
    fn control_packet_reason_capped_and_ascii() {
        let long = "x".repeat(100);
        let pkt = encode_control_packet(0, Event::Bye, 1, 0, 0, 0, &long);
        assert_eq!(pkt[4 + 24], 64);
        assert_eq!(pkt[4 + 25 + 64], 0xFF);
        let pkt = encode_control_packet(0, Event::Bye, 1, 0, 0, 0, "é");
        assert_eq!(&pkt[28..31], &[2, b'?', b'?']);
    }

    #[test]
    fn session_cc_wraps_mod_16() {
        let mut s = ProtoSession::new(None);
        for i in 0..18u8 {
            let p = s.packet(Event::Heartbeat, 0, 0, "");
            assert_eq!(p[3], 0x10 | (i % 16));
        }
    }

    #[test]
    fn reset_pending_not_overridden_by_discont() {
        let mut s = ProtoSession::new(None);
        s.set_pending(Event::Reset, "r");
        s.set_pending(Event::Discont, "lag jump");
        assert_eq!(s.take_pending().map(|p| p.0), Some(Event::Reset));
        assert!(s.take_pending().is_none());
    }

    #[test]
    fn negotiation_header() {
        assert!(is_negotiated(Some("1")));
        assert!(is_negotiated(Some(" 1 ")));
        assert!(!is_negotiated(Some("0")));
        assert!(!is_negotiated(Some("2")));
        assert!(!is_negotiated(None));
    }

    #[test]
    fn parse_resume_header() {
        assert_eq!(parse_resume("gen=7;seq=42"), Some(Resume { gen: 7, seq: 42 }));
        assert_eq!(parse_resume(" seq=42 ; gen=7 "), Some(Resume { gen: 7, seq: 42 }));
        assert_eq!(parse_resume("gen=7"), None);
        assert_eq!(parse_resume("garbage"), None);
    }

    #[test]
    fn resume_start_point() {
        let segs: BTreeMap<u64, ()> = (10..=20).map(|n| (n, ())).collect();
        let r = |gen, seq| Some(Resume { gen, seq });
        assert_eq!(resume_start(r(5, 14), 5, &segs), Some(15));
        assert_eq!(resume_start(r(4, 14), 5, &segs), None); // gen mismatch
        assert_eq!(resume_start(r(5, 20), 5, &segs), None); // seq+1 not cached yet
        assert_eq!(resume_start(r(5, 3), 5, &segs), None); // pruned
        assert_eq!(resume_start(None, 5, &segs), None);
    }

    #[test]
    fn gen_tracker_bumps_on_edge_rewind() {
        let t = GenTracker::default();
        let g0 = t.observe("c", 100);
        assert_eq!(t.observe("c", 105), g0);
        let g1 = t.observe("c", 3);
        assert_eq!(g1, g0.wrapping_add(1));
        assert_eq!(t.observe("c", 4), g1);
        assert_eq!(t.force_reset("c", g1, 4), g1.wrapping_add(1));
        assert_eq!(t.force_reset("c", g1, 4), g1.wrapping_add(1));
    }
}
