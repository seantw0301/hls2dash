//! Keeps a pull on one upstream encoder.
//!
//! Some upstream URLs are answered in turn by several encoders whose playlists
//! share neither numbering nor segments. Following whichever one answered last
//! restarts the output every few seconds, so the current line is kept until it
//! has been silent for a while.

use super::playlist::MediaPlaylist;
use std::collections::HashSet;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct LineGuard {
    uris: HashSet<String>,
    tail: u64,
    last_seen: Option<Instant>,
}

impl LineGuard {
    /// True when `pl` belongs to the followed line, or that line is gone and
    /// `pl` becomes the new one.
    pub fn accept(&mut self, pl: &MediaPlaylist, now: Instant) -> bool {
        let (Some(first), Some(last)) = (pl.segments.first(), pl.segments.last()) else {
            return true;
        };
        let known = pl.segments.iter().any(|s| self.uris.contains(&s.uri));
        let continues = first.seq <= self.tail.saturating_add(1) && last.seq > self.tail;
        if !known && !continues {
            if let Some(seen) = self.last_seen {
                let hold = Duration::from_secs_f64((pl.target_duration * 2.0).clamp(10.0, 30.0));
                if now.duration_since(seen) < hold {
                    return false;
                }
            }
        }
        self.uris = pl.segments.iter().map(|s| s.uri.clone()).collect();
        self.tail = last.seq;
        self.last_seen = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::playlist::parse_media_playlist;
    use super::*;

    fn pl(first: u64, dur: f64, base: u64) -> MediaPlaylist {
        let mut s = format!("#EXTM3U\n#EXT-X-TARGETDURATION:12\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for n in first..first + 6 {
            s += &format!("#EXTINF:{dur},\n{}.ts\n", base + n);
        }
        parse_media_playlist(&s).unwrap()
    }

    #[test]
    fn alternating_encoders_stay_on_one_line() {
        let (mut g, t) = (LineGuard::default(), Instant::now());
        assert!(g.accept(&pl(100, 11.0, 5000), t));
        for i in 1..20u64 {
            let now = t + Duration::from_secs(i * 11);
            assert!(!g.accept(&pl(900 + i, 8.0, 90_000), now - Duration::from_secs(5)));
            assert!(g.accept(&pl(100 + i, 11.0, 5000), now));
        }
    }

    #[test]
    fn switches_when_the_line_is_gone() {
        let (mut g, t) = (LineGuard::default(), Instant::now());
        assert!(g.accept(&pl(100, 11.0, 5000), t));
        assert!(!g.accept(&pl(1, 8.0, 90_000), t + Duration::from_secs(10)));
        assert!(g.accept(&pl(3, 8.0, 90_000), t + Duration::from_secs(25)));
        assert!(!g.accept(&pl(103, 11.0, 5000), t + Duration::from_secs(27)));
    }

    #[test]
    fn slow_poll_of_the_same_line_is_not_a_switch() {
        let (mut g, t) = (LineGuard::default(), Instant::now());
        assert!(g.accept(&pl(100, 11.0, 5000), t));
        assert!(g.accept(&pl(106, 11.0, 5000), t + Duration::from_secs(5)));
    }
}
