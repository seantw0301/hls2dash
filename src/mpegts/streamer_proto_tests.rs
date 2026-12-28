//! AvRelay proto v1 tests for the `/mpegts` streamer (control packets on PID 0x1FFE).

use super::*;
use crate::mpegts::proto::{Resume, CONTROL_PID};

const DATA_PID: u16 = 0x0100;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Ctl { event: u8, gen: u32, seq: u64, dur_ms: u32, reason: String },
    Data,
    Err,
}

fn ts_packet(pid: u16) -> [u8; 188] {
    let mut p = [0xFFu8; 188];
    p[0] = 0x47;
    p[1] = ((pid >> 8) as u8) & 0x1F;
    p[2] = (pid & 0xFF) as u8;
    p[3] = 0x10;
    p
}

fn write_seg(dir: &Path, n: u64) {
    let mut data = Vec::new();
    data.extend_from_slice(&ts_packet(DATA_PID));
    data.extend_from_slice(&ts_packet(DATA_PID));
    std::fs::write(dir.join(format!("seg_{n}.ts")), data).unwrap();
}

fn opts(proto: Option<Option<Resume>>) -> MpegTsStreamOpts {
    MpegTsStreamOpts {
        poll_interval_secs: 1,
        holdback_segments: 1,
        min_buffer_segments: 1,
        max_segment_lag: 10,
        send_queue: 256,
        pace_egress: false,
        egress_chunk_ms: 250,
        default_segment_duration_secs: 0.1,
        proto,
    }
}

fn split(chunk: &[u8], out: &mut Vec<Item>) {
    assert_eq!(chunk.len() % 188, 0);
    for pkt in chunk.chunks(188) {
        let pid = (u16::from(pkt[1] & 0x1F) << 8) | u16::from(pkt[2]);
        if pid != CONTROL_PID {
            out.push(Item::Data);
            continue;
        }
        let p = &pkt[4..];
        assert_eq!(&p[0..4], b"TPRO");
        assert_eq!(p[4], 1);
        let n = p[24] as usize;
        out.push(Item::Ctl {
            event: p[5],
            gen: u32::from_be_bytes(p[6..10].try_into().unwrap()),
            seq: u64::from_be_bytes(p[10..18].try_into().unwrap()),
            dur_ms: u32::from_be_bytes(p[18..22].try_into().unwrap()),
            reason: String::from_utf8_lossy(&p[25..25 + n]).into_owned(),
        });
    }
}

/// Receive until `pred` matches or `secs` elapse; returns everything received.
async fn recv_until(
    rx: &mut mpsc::Receiver<Result<Bytes, std::io::Error>>,
    secs: u64,
    pred: impl Fn(&[Item]) -> bool,
) -> (Vec<Item>, bool) {
    let mut items = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut closed = false;
    while !pred(&items) {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Some(Ok(b))) => split(&b, &mut items),
            Ok(Some(Err(_))) => items.push(Item::Err),
            Ok(None) => {
                closed = true;
                break;
            }
            Err(_) => break,
        }
    }
    (items, closed)
}

fn events(items: &[Item]) -> Vec<u8> {
    items
        .iter()
        .filter_map(|i| match i {
            Item::Ctl { event, .. } => Some(*event),
            _ => None,
        })
        .collect()
}

fn spawn(ch: &str, dir: &Path, proto: Option<Option<Resume>>) -> mpsc::Receiver<Result<Bytes, std::io::Error>> {
    spawn_mpegts_stream(
        ch.to_string(),
        dir.to_path_buf(),
        opts(proto),
        Arc::new(RetentionRegistry::new(0)),
    )
}

#[tokio::test]
async fn legacy_client_gets_no_control_packets() {
    let dir = tempfile::tempdir().unwrap();
    for n in 1..=4 {
        write_seg(dir.path(), n);
    }
    let mut rx = spawn("proto-off", dir.path(), None);
    let (items, _) = recv_until(&mut rx, 3, |i| i.len() >= 4).await;
    assert!(items.len() >= 4);
    assert!(items.iter().all(|i| *i == Item::Data), "{items:?}");
}

#[tokio::test]
async fn negotiated_client_gets_hello_then_segment() {
    let dir = tempfile::tempdir().unwrap();
    for n in 1..=4 {
        write_seg(dir.path(), n);
    }
    let mut rx = spawn("proto-on", dir.path(), Some(None));
    let (items, _) = recv_until(&mut rx, 3, |i| i.len() >= 4).await;
    let Item::Ctl { event: 1, seq: hello_seq, .. } = items[0] else {
        panic!("first item must be HELLO: {items:?}");
    };
    // holdback 1, live edge 4 → safe edge 3.
    assert_eq!(hello_seq, 3);
    assert!(matches!(items[1], Item::Ctl { event: 2, seq: 3, .. }), "{items:?}");
    assert_eq!(items[2], Item::Data);
    assert_eq!(items[3], Item::Data);
}

#[tokio::test]
async fn negotiated_heartbeat_while_underrun_and_gap_then_discont() {
    let dir = tempfile::tempdir().unwrap();
    write_seg(dir.path(), 1);
    std::fs::write(dir.path().join("seg_2.dur"), "1.5").unwrap();
    write_seg(dir.path(), 3);
    let mut rx = spawn("proto-gap", dir.path(), Some(None));
    let (items, _) = recv_until(&mut rx, 5, |i| events(i).contains(&3)).await;
    let ev = events(&items);
    // Safe edge = 2 (the gap): HELLO, GAP 2, DISCONT(gap) 3, SEGMENT 3, then HEARTBEAT.
    assert_eq!(&ev[..5], &[1, 4, 5, 2, 3], "{items:?}");
    let ctl: Vec<_> = items.iter().filter(|i| matches!(i, Item::Ctl { .. })).collect();
    assert!(matches!(ctl[1], Item::Ctl { event: 4, seq: 2, dur_ms: 1500, .. }));
    assert!(matches!(ctl[2], Item::Ctl { event: 5, seq: 3, reason, .. } if reason == "gap"));
}

/// Fill the cache with seg_100..=103, drain it, then wipe and restart numbering at 1.
async fn run_generation_reset(ch: &str, proto: Option<Option<Resume>>) -> (Vec<Item>, bool) {
    let dir = tempfile::tempdir().unwrap();
    for n in 100..=103 {
        write_seg(dir.path(), n);
    }
    let mut rx = spawn(ch, dir.path(), proto);
    let (first, _) = recv_until(&mut rx, 3, |i| i.iter().filter(|x| **x == Item::Data).count() >= 4).await;
    assert!(first.iter().filter(|x| **x == Item::Data).count() >= 4);
    for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
        std::fs::remove_file(entry.path()).unwrap();
    }
    for n in 1..=3 {
        write_seg(dir.path(), n);
    }
    let (items, closed) = recv_until(&mut rx, 6, |i| {
        i.contains(&Item::Err) || (events(i).contains(&6) && i.last() == Some(&Item::Data))
    })
    .await;
    let _ = first;
    (items, closed)
}

#[tokio::test]
async fn legacy_generation_reset_ends_stream() {
    let (items, _) = run_generation_reset("reset-off", None).await;
    assert!(items.contains(&Item::Err), "{items:?}");
    assert!(events(&items).is_empty());
}

#[tokio::test]
async fn negotiated_generation_reset_keeps_stream_open() {
    let (items, closed) = run_generation_reset("reset-on", Some(None)).await;
    assert!(!closed, "stream must stay open: {items:?}");
    assert!(!items.contains(&Item::Err), "{items:?}");
    let pos = items
        .iter()
        .position(|i| matches!(i, Item::Ctl { event: 6, .. }))
        .expect("RESET");
    let Item::Ctl { gen: reset_gen, reason, .. } = &items[pos] else { unreachable!() };
    assert_eq!(reason, "upstream generation reset");
    // New generation starts at its safe edge (live 3, holdback 1 → 2).
    assert!(matches!(&items[pos + 1], Item::Ctl { event: 2, seq: 2, gen, .. } if gen == reset_gen));
    assert_eq!(items[pos + 2], Item::Data);
    assert_eq!(gen_tracker().observe("reset-on", 3), *reset_gen);
}

#[tokio::test]
async fn negotiated_resume_starts_after_last_segment() {
    let dir = tempfile::tempdir().unwrap();
    for n in 10..=20 {
        write_seg(dir.path(), n);
    }
    let gen = mpegts_channel_gen("resume-on", dir.path());
    let mut rx = spawn("resume-on", dir.path(), Some(Some(Resume { gen, seq: 12 })));
    let (items, _) = recv_until(&mut rx, 3, |i| events(i).len() >= 3).await;
    assert!(matches!(&items[0], Item::Ctl { event: 1, seq: 13, .. }), "{items:?}");
    assert!(matches!(&items[1], Item::Ctl { event: 5, seq: 13, reason, .. } if reason == "resume"));
    assert!(matches!(&items[2], Item::Ctl { event: 2, seq: 13, .. }));

    // Wrong gen → normal safe-edge start (live 20, holdback 1 → 19), no DISCONT.
    let mut rx = spawn(
        "resume-on",
        dir.path(),
        Some(Some(Resume { gen: gen.wrapping_add(9), seq: 12 })),
    );
    let (items, _) = recv_until(&mut rx, 3, |i| events(i).len() >= 2).await;
    assert!(matches!(&items[0], Item::Ctl { event: 1, seq: 19, .. }), "{items:?}");
    assert!(matches!(&items[1], Item::Ctl { event: 2, seq: 19, .. }));
}
