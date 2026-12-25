//! What the ciphers leave on the stack: nothing that was made from a session's
//! key, but for what goes over the network.
//!
//! A key is wiped when its session ends. What a kernel has put on the stack for
//! want of a register is not a part of it: it would stay there until something
//! else happens to need that memory. This is about the compiled code, so it
//! holds for the compiler, the target and the optimisation level the test is
//! built with (`gcm.rs` says for which it was found to hold).
//!
//! Run it with `cargo test --release -p wavey-rt-core --test residue`. In a
//! build with debug assertions, as by a plain `cargo test`, it only demands that
//! no round key, power of the hash key or AES state is there: such a build keeps
//! flags and addresses that differ from key to key, and after a refused open a
//! word of the comparison of the tags.
//!
//! The kernel is chosen once per process, so the test starts itself once for
//! each, with `WAVEY_RT_AEAD` set. If the variable is set already, it looks at
//! that kernel only (`scripts/aarch64_linux.sh` does this: under an emulator a
//! program cannot start itself). Every kernel but `portable`, which is the
//! `aes-gcm` crate and does leave copies of the key.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64"
))]

#[path = "support/scan.rs"]
mod scan;
#[path = "support/stack.rs"]
mod stack;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use wavey_rt_core::crypto::{aead_kernel, SessionCrypto};

const KERNELS: &[&str] = &[
    "vaes-vpclmulqdq-avx512",
    "vaes-vpclmulqdq-avx2",
    "vaes-avx2",
    "aesni-avx",
    "aesni",
    "neon-aes",
    "neon-aes-eor3",
];

thread_local! {
    /// The largest block allocated by this thread since it was last reset.
    static LARGEST: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// The system allocator, which notes the block that a session's keys are in.
struct Noting;

impl Noting {
    fn note(p: *mut u8, size: usize) {
        let _ = LARGEST.try_with(|l| {
            if size > l.get().1 {
                l.set((p as usize, size));
            }
        });
    }
}

// SAFETY: memory comes from and goes back to the system allocator, unchanged.
// The thread-local has no destructor and does not allocate.
unsafe impl GlobalAlloc for Noting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        Self::note(p, l.size());
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(l);
        Self::note(p, l.size());
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: Noting = Noting;

/// A session, and where on the heap its keys are.
fn made(make: &mut dyn FnMut() -> SessionCrypto) -> (SessionCrypto, std::ops::Range<usize>) {
    LARGEST.set((0, 0));
    let session = make();
    let (p, size) = LARGEST.get();
    // Two AES-256 key schedules and two hash keys at the least.
    assert!(
        size >= 2 * (240 + 16),
        "the keys are in a block of {size} bytes"
    );
    (session, p..p + size)
}

/// Lengths that take every way to end a message after none, one and several
/// chunks of each size, and the packet sizes; every length to 300 if
/// `WAVEY_RT_RESIDUE_LONG` is set.
fn lens() -> Vec<usize> {
    let more = [512, 560, 561, 700, 1024, 1072, 1073, 1316, 1448, 4096];
    if std::env::var_os("WAVEY_RT_RESIDUE_LONG").is_some() {
        return (0..=300).chain([384]).chain(more).collect();
    }
    (0..=16)
        .chain((17..=290).step_by(9))
        .chain([64, 128, 188, 208, 209, 256])
        .chain(more)
        .collect()
}

fn check_this_process() {
    let kernel = aead_kernel();
    let (calls, left) = scan::scan(made, &lens(), &[24, 0, 150, 700]);
    println!("{kernel}: {calls} calls, left on the stack: {left}");
    let fine = if cfg!(debug_assertions) {
        left.nothing_known()
    } else {
        left.nothing()
    };
    assert!(fine, "{kernel}: left on the stack: {left}");
}

#[test]
fn nothing_of_a_key_is_left_on_the_stack() {
    if let Ok(name) = std::env::var("WAVEY_RT_AEAD") {
        if aead_kernel() == name {
            check_this_process();
        } else {
            println!("{name}: not on this CPU");
        }
        return;
    }
    let (mut looked_at, mut failed) = (Vec::new(), Vec::new());
    for name in KERNELS {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "nothing_of_a_key_is_left_on_the_stack",
                "--nocapture",
            ])
            .env("WAVEY_RT_AEAD", name)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let after = format!("{name}: ");
        let from = text.find(&after).unwrap_or(0);
        println!(
            "{}",
            text[from..].split("\ntest result").next().unwrap().trim()
        );
        if !text.contains("not on this CPU") {
            looked_at.push(*name);
        }
        if !out.status.success() {
            failed.push(*name);
        }
    }
    assert!(failed.is_empty(), "left something on the stack: {failed:?}");
    if aead_kernel() != "portable" {
        assert!(
            looked_at.contains(&aead_kernel()),
            "{} was not looked at",
            aead_kernel()
        );
    }
}
