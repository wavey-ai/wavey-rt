//! A dropped session leaves nothing behind in the heap: the whole block that
//! held its keys is zero when it goes back to the allocator, padding included.
//!
//! The unit tests look inside the key structures; this one looks at the block
//! the allocator gets, which also has reference counts and padding around
//! them. A key table that is copied into its block brings along whatever was
//! on the stack next to it, and the key's own wipe does not reach that.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, UnsafeCell};
use wavey_rt_core::crypto::{aead_kernel, EphemeralKeypair, SessionCrypto};

const MAX: usize = 8192;

thread_local! {
    // Per thread, so that tests running in parallel do not see each other.
    static WATCH: Cell<bool> = const { Cell::new(false) };
    /// Number and total size of the blocks freed while watching.
    static FREED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static BYTES: UnsafeCell<[u8; MAX]> = const { UnsafeCell::new([0; MAX]) };
}

struct Snapshot;

// SAFETY: memory comes from and goes back to the system allocator, unchanged
// but for its contents: a fresh block is filled with a pattern (allowed, its
// contents are unspecified) and a block about to be freed is read. The
// thread-locals have no destructor and do not allocate.
unsafe impl GlobalAlloc for Snapshot {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            // Nobody may rely on a fresh block being zero.
            p.write_bytes(0xA5, l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if WATCH.try_with(Cell::get).unwrap_or(false) {
            let (n, at) = FREED.with(Cell::get);
            assert!(at + l.size() <= MAX, "a block of {} B", l.size());
            BYTES.with(|b| {
                let to = b.get().cast::<u8>().add(at);
                for i in 0..l.size() {
                    // Volatile: padding counts too, whatever the optimiser
                    // knows about it.
                    to.add(i).write(p.add(i).read_volatile());
                }
            });
            FREED.with(|f| f.set((n + 1, at + l.size())));
        }
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: Snapshot = Snapshot;

/// Every block that `f` frees, one after the other, as it was when freed.
fn freed_by(f: impl FnOnce()) -> (usize, Vec<u8>) {
    FREED.with(|c| c.set((0, 0)));
    WATCH.with(|w| w.set(true));
    f();
    WATCH.with(|w| w.set(false));
    let (blocks, len) = FREED.with(Cell::get);
    // SAFETY: only this thread touches its buffer, and not during this call.
    let bytes = BYTES.with(|b| unsafe { (&*b.get())[..len].to_vec() });
    (blocks, bytes)
}

/// Overwrites 32 KB of the stack below the caller with a pattern, so that a
/// copy of stale stack bytes shows.
#[inline(never)]
fn dirty_stack() {
    let mut pad = [0u8; 32 * 1024];
    for b in &mut pad {
        // SAFETY: a plain write to a local; volatile so that it happens.
        unsafe { std::ptr::write_volatile(b, 0x5C) };
    }
    std::hint::black_box(&pad);
}

/// Drops the last clone of `session` and checks the block it frees.
#[track_caller]
fn check_drop(session: SessionCrypto) {
    let clone = session.clone();
    let (blocks, _) = freed_by(|| drop(clone));
    assert_eq!(blocks, 0, "a clone still holds the keys");

    let (blocks, bytes) = freed_by(|| drop(session));
    assert_eq!(blocks, 1, "one block holds a session's keys");
    // Two AES-256 encryption schedules, two GHASH keys, two hello keys.
    assert!(bytes.len() >= 2 * (240 + 16 + 32), "{} B", bytes.len());
    let left: Vec<usize> = (0..bytes.len()).filter(|&i| bytes[i] != 0).collect();
    assert!(
        left.is_empty(),
        "kernel {}: {} of {} bytes of the freed block are not zero, at offsets {:?}",
        aead_kernel(),
        left.len(),
        bytes.len(),
        &left[..left.len().min(24)]
    );
}

#[test]
fn a_dropped_session_frees_a_block_of_zeroes() {
    for n in 0..200u32 {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        for i in 0..32u32 {
            a[i as usize] = (n * 193 + i * 71 + 5) as u8 ^ 0x3D;
            b[i as usize] = (n * 89 + i * 151 + 11) as u8 ^ 0xC6;
        }
        dirty_stack();
        let tx = SessionCrypto::from_keys(a, b);
        let rx = SessionCrypto::from_keys(b, a);
        // Used, as a real session's are.
        let mut buf = [n as u8; 300];
        let tag = tx.encrypt_in_place(1, n, 0, &[7; 24], &mut buf);
        assert!(rx.decrypt_in_place(1, n, 0, &[7; 24], &mut buf, &tag));
        assert!(rx.verify_hello(b"hello", &tx.sign_hello(b"hello")));
        check_drop(tx);
        check_drop(rx);
    }
}

#[test]
fn a_dropped_handshake_session_frees_a_block_of_zeroes() {
    let (a, b) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
    dirty_stack();
    check_drop(a.derive_session(&b.public_bytes(), Some(b"psk"), true));
    dirty_stack();
    check_drop(b.derive_session(&a.public_bytes(), None, false));
}
