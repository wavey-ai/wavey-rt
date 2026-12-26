//! What a session occupies: at rest, while it sends or receives, and when its
//! stream has stopped. A server with tens of thousands of quiet viewers pays
//! for the first and the last. (What an engine adds: `idle_memory.rs` of
//! `wavey-rt-mio`.)
//!
//! `cargo test --release -p wavey-rt-core --test session_memory -- --nocapture`
//! prints the table, with the sizes of the allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::BTreeMap;
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{
    DeliveryMode, FeedbackMode, Priority, Session, SessionConfig, SessionCrypto, SharedPayload,
};

thread_local! {
    /// How many of each size are live; `None` while nobody wants to know.
    static SIZES: RefCell<Option<BTreeMap<usize, isize>>> = const { RefCell::new(None) };
}

struct Counting;

fn note(size: usize, sign: isize) {
    let _ = SIZES.try_with(|sizes| {
        // (The table's own memory finds it borrowed.)
        if let Ok(mut sizes) = sizes.try_borrow_mut() {
            if let Some(sizes) = sizes.as_mut() {
                *sizes.entry(size).or_default() += sign;
            }
        }
    });
}

// SAFETY: every call is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size(), 1);
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size(), 1);
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(l.size(), -1);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(l.size(), -1);
        note(n, 1);
        System.realloc(p, l, n)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// What `f` leaves allocated: the bytes, printed with the sizes of the
/// allocations. Negative if it frees more.
fn kept<R>(what: &str, f: impl FnOnce() -> R) -> (R, isize) {
    SIZES.with(|s| *s.borrow_mut() = Some(BTreeMap::new()));
    let r = f();
    let sizes = SIZES.with(|s| s.borrow_mut().take()).unwrap();
    let mut sizes: Vec<_> = sizes.into_iter().filter(|s| s.1 != 0).collect();
    sizes.sort_by_key(|&(size, n)| std::cmp::Reverse((size as isize * n).abs()));
    let bytes = sizes.iter().map(|&(size, n)| size as isize * n).sum();
    let sizes: Vec<_> = sizes.iter().take(14).map(|(s, n)| format!("{n}x{s}")).collect();
    println!("{what:44} {bytes:>8}  {}", sizes.join(" "));
    (r, bytes)
}

fn config() -> SessionConfig {
    SessionConfig {
        latency_us: 200_000,
        delivery_mode: DeliveryMode::Immediate,
        max_bw_bps: 0,
        ..SessionConfig::default()
    }
}

/// A server's session with a viewer, and the viewer's, as engines make them.
fn pair() -> [Box<Session>; 2] {
    let (a, b) = ([1; 32], [2; 32]);
    let one = |tx, rx, feedback| {
        let mut s = Box::new(Session::new(SessionConfig {
            crypto: Some(SessionCrypto::from_keys(tx, rx)),
            feedback,
            ..config()
        }));
        s.seed_rtt_us(10_000);
        s
    };
    [
        one(a, b, FeedbackMode::Steady),
        one(b, a, FeedbackMode::OnChange),
    ]
}

struct Link {
    now: u64,
    frame: u32,
    sent: u32,
    /// One datagram in so many of the server's is lost.
    lose: u32,
}

impl Link {
    fn step(&mut self, [server, viewer]: &mut [Box<Session>; 2], us: u64) {
        self.now += us;
        let (now, mut buf) = (self.now, [0; MAX_DATAGRAM_LEN]);
        for _ in 0..2 {
            server.on_timer(now);
            while let Some((_, n)) = server.poll_transmit(now, &mut buf) {
                self.sent += 1;
                if self.lose == 0 || self.sent % self.lose != 0 {
                    assert!(viewer.on_datagram(now, &mut buf[..n]));
                }
            }
            while viewer.recv_packet_with(now, |_, _| ()).is_some() {}
            viewer.on_timer(now);
            while let Some((_, n)) = viewer.poll_transmit(now, &mut buf) {
                assert!(server.on_datagram(now, &mut buf[..n]));
            }
        }
    }

    /// Three seconds of 50 frames a second, one in ten of them large, and a
    /// key frame of 300 KB.
    fn stream(&mut self, pair: &mut [Box<Session>; 2], shared: bool) {
        for n in 0..150 {
            let len = [160, 12_000, 300_000][usize::from(n % 10 == 0) + usize::from(n == 100)];
            let frame = vec![7; len];
            self.frame += 1;
            let queued = if shared {
                let frame = SharedPayload::from_vec(frame);
                pair[0].send_frame_shared(self.now, self.frame, Priority::Ref, &frame)
            } else {
                pair[0].send_frame(self.now, self.frame, Priority::Ref, &frame)
            };
            assert!(queued.is_some());
            for _ in 0..20 {
                self.step(pair, 1_000);
            }
        }
    }

    fn quiet(&mut self, pair: &mut [Box<Session>; 2]) {
        for _ in 0..400 {
            self.step(pair, 100_000);
            pair[0].release_send_memory(self.now);
        }
    }
}

/// Of a session: its own, and the keys.
const SESSION: isize = 2_560;
const KEYS: isize = 4_480;

/// The ceilings are a little above what it takes today. Whoever passes one has
/// made every quiet session of a server larger, and should mean it.
#[test]
fn a_session_at_rest_is_itself_and_its_keys() {
    let key = || SessionCrypto::from_keys([1; 32], [2; 32]);
    // (The choice of a kernel, once.)
    drop(key());
    let (_k, bytes) = kept("key block", key);
    assert!(bytes <= KEYS, "{bytes}");
    let (_s, bytes) = kept("Session::new, boxed", || Box::new(Session::new(config())));
    assert!(bytes <= SESSION, "{bytes}");

    for (shared, lose) in [(true, 0), (true, 50), (false, 0), (false, 50)] {
        let what = format!("{}, 1 lost in {lose}", if shared { "shared" } else { "copied" });
        let mut link = Link { now: 1_000_000, frame: 0, sent: 0, lose };
        let (mut p, both) = kept(&format!("{what}: two sessions"), pair);
        assert!(both <= 2 * (SESSION + KEYS), "{both}");
        let (_, bytes) = kept("  + 40 s without media", || link.quiet(&mut p));
        assert_eq!(bytes, 0, "a session that waits takes nothing");
        let (_, stream) = kept("  + 3 s of media", || link.stream(&mut p, shared));
        assert!(stream > 200_000, "this test measures nothing: {stream}");
        let (_, _) = kept("  + 40 s without media", || link.quiet(&mut p));
        let [server, viewer] = p;
        // Whatever it had is still its own, so it goes with it.
        let (_, bytes) = kept("  - the server's", || drop(server));
        assert!(-bytes <= SESSION + KEYS + 512, "sent, and keeps {bytes}");
        // The slots of the last packets, and the tables for them. (Not the
        // packets: their pages go to the thread's pool. `idle_memory.rs` of
        // `wavey-rt-mio` counts them.)
        let (_, bytes) = kept("  - the viewer's", || drop(viewer));
        assert!(-bytes <= SESSION + KEYS + 5_000, "received, and keeps {bytes}");
    }
}
