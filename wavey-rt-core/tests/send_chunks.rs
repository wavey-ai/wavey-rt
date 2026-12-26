//! The copies of what a session sends go back to the system one chunk at a time,
//! also when thousands of sessions come to rest together, and also when the
//! process has as many memory mappings as Linux allows.
//!
//! A test program of its own, since it looks at the memory of the whole process:
//! one test, so that nothing else runs.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64"
))]

use std::ffi::{c_int, c_long, c_void};
use wavey_rt_core::session::{mapped_chunks, release_spare_chunks};
use wavey_rt_core::{Priority, Session, SessionConfig};

unsafe extern "C" {
    fn mmap(at: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, from: c_long) -> *mut c_void;
    fn munmap(at: *mut c_void, len: usize) -> c_int;
    fn mprotect(at: *mut c_void, len: usize, prot: c_int) -> c_int;
}

const CHUNK: usize = 92 * 1024;

/// Resident memory of this process.
fn resident() -> usize {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    statm.split_whitespace().nth(1).unwrap().parse::<usize>().unwrap() * 4_096
}

/// Sessions that have sent 120 KB of their own each, two chunks. Nobody answers,
/// so the packets are given up by their age.
fn sent(n: usize) -> Vec<Session> {
    let new = || Session::new(SessionConfig { max_bw_bps: 0, ..SessionConfig::default() });
    let mut sessions: Vec<_> = (0..n).map(|_| new()).collect();
    send(&mut sessions, 1);
    sessions
}

fn send(sessions: &mut [Session], at_s: u64) {
    let frame = vec![7u8; 120_000];
    let mut buf = [0u8; 2_048];
    for s in sessions {
        s.send_frame(at_s * 1_000_000, at_s as u32, Priority::Ref, &frame).unwrap();
        for now in (0..200).map(|ms| at_s * 1_000_000 + ms * 1_000) {
            s.on_timer(now);
            while s.poll_transmit(now, &mut buf).is_some() {}
        }
    }
}

/// The most that one call gave back to the system, in bytes and in mappings.
#[derive(Default)]
struct Most(usize, usize);

impl Most {
    fn watch<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let before = (resident(), mapped_chunks());
        let r = f();
        self.0 = self.0.max(before.0.saturating_sub(resident()));
        self.1 = self.1.max(before.1 - mapped_chunks());
        r
    }
}

/// Brings them to rest.
fn rest(sessions: &mut [Session], from_s: u64, most: &mut Most) {
    for s in sessions {
        for now in (from_s..).map(|s| s * 1_000_000) {
            if !most.watch(|| s.release_send_memory(now)).1 {
                break;
            }
            assert!(now < (from_s + 50) * 1_000_000, "it is never done");
        }
    }
}

/// Takes mappings until the kernel gives no more.
struct AllMappings(*mut c_void, usize);

impl AllMappings {
    fn take() -> Self {
        let most: usize = std::fs::read_to_string("/proc/sys/vm/max_map_count").unwrap().trim().parse().unwrap();
        let len = (most + 2) * 2 * 4_096;
        // SAFETY: a new mapping, of which nothing is read or written. Every
        // second page gets other rights, which makes two mappings more.
        unsafe {
            let at = mmap(std::ptr::null_mut(), len, 0, 0x4022, -1, 0);
            assert!(at as usize % 4_096 == 0, "no room for {len} bytes of addresses");
            let refused = (0..most + 2).find(|n| mprotect(at.byte_add((n * 2 + 1) * 4_096), 4_096, 1) != 0);
            assert!(refused.is_some(), "there is no limit here");
            Self(at, len)
        }
    }
}

impl Drop for AllMappings {
    fn drop(&mut self) {
        // SAFETY: the mapping made by `take`.
        assert_eq!(unsafe { munmap(self.0, self.1) }, 0);
    }
}

#[test]
fn chunks_go_back_one_by_one() {
    // On a thread of its own, as an engine: glibc gives it a heap of another
    // kind than the main thread's, whose end it always returns.
    std::thread::spawn(|| {
        const N: usize = 600;
        const SPARE: usize = 512;
        let mut sessions = sent(N);
        rest(&mut sessions, 1_000, &mut Most::default());
        // (Now they have taken all that they keep for good.)
        send(&mut sessions, 2_000);
        assert_eq!(mapped_chunks(), 2 * N);
        let full = resident();
        let mut most = Most::default();
        rest(&mut sessions, 3_000, &mut most);
        // Some stay for the next senders, until nobody has needed them between
        // two looks.
        assert_eq!(mapped_chunks(), SPARE);
        drop(sent(SPARE / 2));
        rest(&mut sent(10), 1_000, &mut most);
        let kept = mapped_chunks();
        assert!(kept <= 20, "{kept}");
        rest(&mut sent(N), 1_000, &mut most);
        assert_eq!(release_spare_chunks(true, 3), (0, SPARE));
        assert_eq!(release_spare_chunks(true, 0), (SPARE, SPARE));
        while most.watch(|| release_spare_chunks(false, 3)).0 > 0 {}
        let Most(bytes, mappings) = most;
        println!("{N} sessions held {} KB, one call gave back at most {} KB, {mappings} mappings", full / 1_024, bytes / 1_024);
        // Four chunks, and what else is free at the end of the heap.
        assert!(mappings <= 4, "{mappings} at once");
        assert!(bytes <= 4 * CHUNK + 4_096 * 1_024, "{bytes} bytes at once");
        assert_eq!(mapped_chunks(), 0);
        assert!(full.saturating_sub(resident()) >= N * 120_000 * 9 / 10, "{} of {full} stay", resident());

        // Chunks that were taken one after the other are one mapping. When there
        // is no other to be had, the kernel does not take one out of the middle.
        let mut sessions = sent(N);
        let all = AllMappings::take();
        // A frame leaves all the same, with memory of the allocator.
        let mut late = sent(50);
        let mapped = mapped_chunks();
        let full = resident();
        for one in sessions.chunks_mut(2) {
            rest(&mut one[..1], 1_000, &mut most);
        }
        release_spare_chunks(false, usize::MAX);
        let left = mapped_chunks();
        println!("at the limit: {} KB, half of it went: {} KB, {mapped} mapped, then {left}", full / 1_024, resident() / 1_024);
        assert!(left > N, "{left}: this is not the limit");
        // Their memory is given back, only the addresses are not.
        assert!(full.saturating_sub(resident()) >= N / 2 * 120_000 * 9 / 10, "{} of {full} stay", resident());
        // They are the first to be used again.
        rest(&mut late, 1_000, &mut most);
        let mut again = sent(20);
        assert!(mapped_chunks() <= left, "{} instead of {left}", mapped_chunks());
        drop(all);
        let mut more = sent(20);
        assert!(mapped_chunks() <= left, "{} instead of {left}", mapped_chunks());
        for s in [&mut sessions[..], &mut again, &mut more] {
            rest(s, 1_000, &mut most);
        }
    })
    .join()
    .unwrap();
    // The spare ones go when the thread ends.
    assert_eq!(mapped_chunks(), 0);
}
