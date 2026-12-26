//! What the tests against hostile peers share: datagrams with every field
//! the caller's, memory the calling thread holds, and instructions it runs.
//! Used by the test suites of all three crates.
#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use wavey_rt_core::wire::{
    CommonHeader, PacketType, RepairHeader, SourceHeader, COMMON_HDR_LEN, MEDIA_HDR_LEN,
};
use wavey_rt_core::SessionCrypto;

// ----- Datagrams -----

pub fn header(pkt_type: PacketType, flags: u8, conn_id: u32, seq: u32, ts: u32) -> CommonHeader {
    CommonHeader {
        pkt_type,
        flags,
        path_id: 0,
        payload_len: 0,
        conn_id,
        seq,
        timestamp_us: ts,
    }
}

/// Seals everything behind the first `aad` bytes, as the sessions do.
fn seal(d: &mut Vec<u8>, aad: usize, h: &CommonHeader, crypto: Option<&SessionCrypto>) {
    if let Some(c) = crypto {
        let (head, body) = d.split_at_mut(aad);
        let mut a = [0u8; MEDIA_HDR_LEN];
        a[..aad].copy_from_slice(head);
        if h.pkt_type == PacketType::SourceData {
            a[0] &= !1; // The retransmit flag is not authenticated.
        }
        let tag = c.encrypt_in_place(h.conn_id, h.seq, h.pkt_type as u8, &a[..aad], body);
        d.extend_from_slice(&tag);
    }
}

pub fn source(
    mut h: CommonHeader,
    (frame_id, frag_idx, frag_count): (u32, u16, u16),
    payload: &[u8],
    crypto: Option<&SessionCrypto>,
) -> Vec<u8> {
    h.payload_len = payload.len() as u16;
    let mut d = vec![0u8; MEDIA_HDR_LEN];
    SourceHeader {
        common: h,
        frame_id,
        frag_idx,
        frag_count,
    }
    .encode(&mut d)
    .unwrap();
    d.extend_from_slice(payload);
    seal(&mut d, MEDIA_HDR_LEN, &h, crypto);
    d
}

pub fn repair(
    mut h: CommonHeader,
    (win_base, win_len, seed): (u32, u16, u16),
    symbol: &[u8],
    crypto: Option<&SessionCrypto>,
) -> Vec<u8> {
    h.payload_len = symbol.len() as u16;
    let mut d = vec![0u8; MEDIA_HDR_LEN];
    RepairHeader {
        common: h,
        win_base,
        win_len,
        seed,
    }
    .encode(&mut d)
    .unwrap();
    d.extend_from_slice(symbol);
    seal(&mut d, MEDIA_HDR_LEN, &h, crypto);
    d
}

/// A Feedback body with its NAK list exactly as given.
#[derive(Clone, Debug, Default)]
pub struct Fb {
    pub ack: u32,
    pub echo_seq: u32,
    pub echo_delay: u32,
    pub loss_ppm: u32,
    /// Beyond single losses, 256.
    pub burst_beyond: u16,
    pub naks: Vec<(u32, u32)>,
}

pub fn feedback(h: CommonHeader, f: &Fb, crypto: Option<&SessionCrypto>) -> Vec<u8> {
    let mut b = Vec::with_capacity(28 + f.naks.len() * 8);
    b.extend_from_slice(&f.ack.to_be_bytes());
    b.extend_from_slice(&f.echo_seq.to_be_bytes());
    b.extend_from_slice(&f.echo_delay.to_be_bytes());
    b.extend_from_slice(&0u64.to_be_bytes());
    b.extend_from_slice(&f.loss_ppm.to_be_bytes());
    b.extend_from_slice(&f.burst_beyond.wrapping_add(256).to_be_bytes());
    b.extend_from_slice(&u16::MAX.to_be_bytes());
    for &(a, z) in &f.naks {
        b.extend_from_slice(&a.to_be_bytes());
        b.extend_from_slice(&z.to_be_bytes());
    }
    headed(h, &b, crypto)
}

/// `body` behind a header, as in a Feedback.
pub fn headed(mut h: CommonHeader, body: &[u8], crypto: Option<&SessionCrypto>) -> Vec<u8> {
    h.payload_len = body.len() as u16;
    let mut d = vec![0u8; COMMON_HDR_LEN];
    h.encode(&mut d).unwrap();
    d.extend_from_slice(body);
    seal(&mut d, COMMON_HDR_LEN, &h, crypto);
    d
}

/// A header and nothing else, as a PathProbe is.
pub fn bare(h: CommonHeader) -> Vec<u8> {
    let mut d = vec![0u8; COMMON_HDR_LEN];
    h.encode(&mut d).unwrap();
    d
}

/// Bytes that repeat for the same seed.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (x >> 56) as u8
        })
        .collect()
}

// ----- Memory -----

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

/// The system allocator, with a tally of what each thread holds.
pub struct Counting;

fn note(delta: isize) {
    // Not reachable while the thread is being torn down: nothing to count.
    let _ = LIVE.try_with(|l| l.set(l.get() + delta));
    if delta > 0 {
        let _ = CALLS.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every call is passed on to `System` unchanged; the bookkeeping
// touches only thread-local integers and never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(-(l.size() as isize));
        // SAFETY: as above.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        note(new as isize - l.size() as isize);
        // SAFETY: as above.
        unsafe { System.realloc(p, l, new) }
    }
}

/// Bytes this thread holds (allocated minus freed here).
pub fn live() -> isize {
    LIVE.get()
}

/// Allocations (and growing reallocations) this thread has made.
pub fn alloc_calls() -> u64 {
    CALLS.get()
}

// ----- Instructions -----

/// The calling thread's count of user-mode instructions, which repeats on a
/// busy machine where time does not. `None` where there is no such counter:
/// off Linux, in most virtual machines, and where the kernel forbids it.
pub struct Counter(std::fs::File);

impl Counter {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub fn new() -> Option<Self> {
        None
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn new() -> Option<Self> {
        use std::os::fd::FromRawFd;
        extern "C" {
            fn syscall(n: i64, ...) -> i64;
        }
        const PERF_EVENT_OPEN: i64 = 298;
        // perf_event_attr: hardware event 1 (instructions), 128 bytes,
        // neither kernel nor hypervisor.
        let mut attr = [0u64; 16];
        attr[0] = 128 << 32;
        attr[1] = 1;
        attr[5] = 1 << 5 | 1 << 6;
        // SAFETY: `attr` is a whole perf_event_attr of the size it names;
        // the other arguments are plain numbers (this thread, any CPU).
        let fd = unsafe { syscall(PERF_EVENT_OPEN, attr.as_ptr(), 0i32, -1i32, -1i32, 0u64) };
        if fd < 0 {
            eprintln!(
                "no instruction counter: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        // SAFETY: a new descriptor that nothing else owns.
        Some(Self(unsafe { std::fs::File::from_raw_fd(fd as i32) }))
    }

    fn read(&mut self) -> u64 {
        use std::io::Read;
        let mut b = [0u8; 8];
        self.0.read_exact(&mut b).unwrap();
        u64::from_ne_bytes(b)
    }

    /// Instructions `f` takes (and some hundred for reading).
    pub fn of(&mut self, f: impl FnOnce()) -> u64 {
        let a = self.read();
        f();
        self.read() - a
    }
}
