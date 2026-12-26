//! Sessions that have stopped sending give their memory back
//! ([`Session::release_send_memory`](wavey_rt_core::Session::release_send_memory)).
//!
//! Not by a timer of each session: a server's sessions have none between two
//! frames, and one that every frame puts off would cost every session a change
//! of the timer tree a frame. Instead the engine goes round its table of
//! sessions, a few at a time, once in five seconds (more than 16,000 take
//! longer) while there is something to free. All that a send costs is a flag. When a round finds nothing left and
//! nothing was sent since the last, it is the last, and the engine sleeps as
//! long as if there were none of this.

use crate::Engine;

/// Time for one round. A session that has rested for five seconds (the default
/// of `SessionLimits::memory_hold_us`) is seen to within five more.
const ROUND_US: u64 = 5_000_000;
/// Sessions looked at in one step, and the least time between two: each may
/// wake the engine.
const AT_ONCE: usize = 16;
const STEP_US: u64 = 5_000;
/// A step that has freed so much ends early, since other sessions wait for it,
/// and the next one, which goes on there, follows soon.
const MOST_BYTES: usize = 256 * 1024;
const SOON_US: u64 = 2_000;

pub(crate) struct Tidy {
    /// Something was sent since the last round began.
    pub sent: bool,
    /// When the next step is due; `u64::MAX` when there is nothing to do.
    pub at_us: u64,
    /// The first slot of the next step.
    next: usize,
    /// This round has met a session that has something left.
    more: bool,
}

impl Tidy {
    pub const fn new() -> Self {
        Self {
            sent: false,
            at_us: u64::MAX,
            next: 0,
            more: false,
        }
    }
}

impl Engine {
    /// To be called when everything due has left.
    #[inline]
    pub(crate) fn tidy(&mut self, now_us: u64) {
        if self.tidy.at_us == u64::MAX {
            if self.tidy.sent {
                self.tidy.at_us = now_us.saturating_add(ROUND_US);
            }
        } else if now_us >= self.tidy.at_us {
            self.tidy_step(now_us);
        }
    }

    #[cold]
    #[inline(never)]
    fn tidy_step(&mut self, now_us: u64) {
        if self.tidy.next == 0 {
            self.tidy.sent = false;
            self.tidy.more = false;
        }
        let mut freed = 0;
        for _ in 0..AT_ONCE {
            let Some(e) = self.slots.get_mut(self.tidy.next) else {
                break;
            };
            self.tidy.next += 1;
            let Some(s) = e.session.as_deref_mut().filter(|_| e.sends) else {
                continue;
            };
            let (bytes, more) = s.release_send_memory(now_us);
            self.tidy.more |= more;
            freed += bytes;
            if freed >= MOST_BYTES {
                // It may have more of them.
                self.tidy.next -= usize::from(more && bytes >= MOST_BYTES);
                break;
            }
        }
        let steps = self.slots.len().div_ceil(AT_ONCE).max(1) as u64;
        let wait = if freed >= MOST_BYTES {
            SOON_US
        } else {
            (ROUND_US / steps).max(STEP_US)
        };
        self.tidy.at_us = now_us.saturating_add(wait);
        if self.tidy.next >= self.slots.len() {
            self.tidy.next = 0;
            if !self.tidy.more && !self.tidy.sent {
                self.tidy.at_us = u64::MAX;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Engine, EngineConfig};
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};
    use wavey_rt_core::{Priority, SessionConfig};

    /// The rounds begin with a send, go on while a session holds something, and
    /// end; the engine then sleeps as if there were none.
    #[test]
    fn rounds_end_when_nothing_is_left() {
        let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = sink.local_addr().unwrap();
        let any = "127.0.0.1:0".parse().unwrap();
        let mut eng = Engine::open(any, &EngineConfig::default()).unwrap();
        let ids: Vec<u32> = (0..40)
            .map(|_| eng.add_session(to, SessionConfig::default(), None))
            .collect();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        eng.service(at(0)).unwrap();
        assert_eq!(eng.tidy.at_us, u64::MAX, "nothing was ever sent");
        let mut ms = 0;
        for _ in 0..2 {
            for &id in &ids[3..] {
                eng.send_frame(at(ms), id, 1, Priority::Ref, &[1; 9_000]).unwrap();
            }
            // Nobody answers: the packets are given up by their age first.
            let mut steps = 0;
            let ends = ms + 30_000;
            while ms < ends {
                let before = eng.tidy.at_us;
                eng.service(at(ms)).unwrap();
                steps += u32::from(before != eng.tidy.at_us);
                if eng.tidy.at_us != u64::MAX {
                    let due = eng.tidy.at_us.saturating_sub(eng.now_us(at(ms)));
                    assert!(eng.next_timeout(at(ms)).unwrap() <= Duration::from_micros(due));
                }
                ms += 10;
            }
            assert_eq!(eng.tidy.at_us, u64::MAX, "still at it after 30 s");
            assert!((4..=20).contains(&steps), "{steps} steps");
            assert_eq!(eng.next_timeout(at(ms)), None);
        }
    }
}
