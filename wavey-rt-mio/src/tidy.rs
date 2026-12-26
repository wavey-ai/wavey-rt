//! Sessions that have stopped sending give their memory back
//! ([`Session::release_send_memory`](wavey_rt_core::Session::release_send_memory)).
//!
//! Not by a timer of each session: a server's sessions have none between two
//! frames, and one that every frame puts off would cost every session a change
//! of the timer tree a frame. Instead the engine goes round its table of
//! sessions, a few at a time, once in five seconds (more than 16,000 take
//! longer) while there is something to free. All that a send costs is a flag.
//! When a round finds nothing left and nothing was sent since the last, it is
//! the last, and the engine sleeps as long as if there were none of this.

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
    /// Steps taken while a session waited for its turn.
    #[cfg(test)]
    ahead: u32,
}

impl Tidy {
    pub const fn new() -> Self {
        Self {
            sent: false,
            at_us: u64::MAX,
            next: 0,
            more: false,
            #[cfg(test)]
            ahead: 0,
        }
    }
}

impl Engine {
    /// A session waits for its turn.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn something_due(&self, now_us: u64) -> bool {
        self.due_now_live != 0 || self.deadlines.first().is_some_and(|&(due, _)| due <= now_us)
    }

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
        #[cfg(test)]
        if self.something_due(now_us) {
            self.tidy.ahead += 1;
        }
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
    use crate::{Engine, EngineConfig, IoBackend};
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};
    use wavey_rt_core::{Priority, SessionConfig};

    /// [`Engine::turn`] does it too, and wakes for it, with either back end.
    #[test]
    fn a_turn_gives_memory_back() {
        for io in [IoBackend::Epoll, IoBackend::Uring] {
            let mut config = EngineConfig::default();
            config.io = io;
            let any = "127.0.0.1:0".parse().unwrap();
            let (Ok(mut eng), Ok(mut peer)) = (Engine::open(any, &config), Engine::open(any, &config))
            else {
                continue;
            };
            let mut cfg = SessionConfig { peer_conn_id: 7, ..SessionConfig::default() };
            cfg.limits.memory_hold_us = 1_000;
            peer.add_session(eng.local_addr(), cfg.clone(), Some(7));
            let id = eng.add_session(peer.local_addr(), cfg, Some(7));
            eng.send_frame(Instant::now(), id, 1, Priority::Ref, &[1; 9_000]).unwrap();
            let start = Instant::now();
            while eng.tidy.at_us != u64::MAX || eng.tidy.sent {
                assert!(start.elapsed() < Duration::from_secs(30), "{io:?}: still at it");
                let now = Instant::now();
                // (The next step soon, not in five seconds.)
                eng.tidy.at_us = eng.tidy.at_us.min(eng.now_us(now) + 20_000);
                let next = eng.next_timeout(now).unwrap();
                assert!(next <= Duration::from_micros(20_000), "{io:?}: {next:?}");
                eng.turn(now, Some(now + Duration::from_millis(50))).unwrap();
                let now = Instant::now();
                peer.turn(now, Some(now + Duration::from_millis(1))).unwrap();
            }
            let idx = eng.slot_of(id).unwrap();
            let s = eng.slots[idx].session.as_mut().unwrap();
            assert_eq!(s.release_send_memory(u64::MAX), (0, false), "{io:?}");
        }
    }

    /// What has come due while the engine slept leaves before a step begins.
    #[test]
    fn sends_that_are_due_go_first() {
        for io in [IoBackend::Epoll, IoBackend::Uring] {
            let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut config = EngineConfig::default();
            config.io = io;
            let Ok(mut eng) = Engine::open("127.0.0.1:0".parse().unwrap(), &config) else {
                continue;
            };
            // A packet every 5 ms.
            let cfg = SessionConfig { max_bw_bps: 250_000, ..SessionConfig::default() };
            let id = eng.add_session(sink.local_addr().unwrap(), cfg, None);
            let (start, mut steps) = (Instant::now(), 0);
            while steps < 5 {
                assert!(start.elapsed() < Duration::from_secs(20), "{io:?}: {steps}");
                let now = Instant::now();
                eng.turn(now, Some(now)).unwrap();
                let Some(&(due, _)) = eng.deadlines.first() else {
                    eng.send_frame(now, id, 1, Priority::Ref, &[1; 40_000]).unwrap();
                    continue;
                };
                eng.tidy.at_us = due;
                eng.turn(now, Some(now + Duration::from_millis(8))).unwrap();
                steps += u32::from(eng.tidy.at_us != due);
            }
            assert_eq!(eng.tidy.ahead, 0, "{io:?}");
        }
    }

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
