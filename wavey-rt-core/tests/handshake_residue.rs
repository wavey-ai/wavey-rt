//! What a handshake leaves behind: nothing on the stack, in the registers or in freed
//! memory that was made from a secret. `tests/residue.rs` says the same of sealing and
//! opening.
//!
//! Every call is made twice, with other secrets each time: other random numbers of the
//! operating system and another pre-shared key. What differs afterwards was made from
//! those. It may only be a part of what goes over the network, public keys, ciphertexts
//! and hello tags, or the address of a block of memory. (The method is
//! `test_support::residue`'s; the library is used as it is shipped, through its public
//! API.)
//!
//! Like that test, this is about the compiled code, and it only looks and does not demand
//! in a build with debug assertions. Run it with
//! `cargo test --release -p wavey-rt-core --test handshake_residue`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64"
))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::hint::black_box;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use test_support::registers::left_in_registers;
use test_support::residue::{left_behind, Left};
use wavey_rt_core::crypto::{aead_kernel, hybrid_encapsulate, EphemeralKeypair, SessionCrypto};
use wavey_rt_core::{CookieKey, HybridKeypair};

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

const SIZE: usize = 4 * 1024 * 1024;

/// What the calls allocate, one block after the other: in one test never in the same place
/// again.
#[repr(align(64))]
struct Arena(UnsafeCell<[u8; SIZE]>);
// SAFETY: each block is handed out once, to one thread.
unsafe impl Sync for Arena {}
static ARENA: Arena = Arena(UnsafeCell::new([0; SIZE]));
static USED: AtomicUsize = AtomicUsize::new(0);

/// Where on the stack the call was made whose memory is to come from the arena, or 0.
///
/// No thread-local variable: the call runs in a thread of its own on macOS, where the
/// first use of one allocates memory, and that leaves something else on the stack each
/// time.
static INSIDE: AtomicUsize = AtomicUsize::new(0);

/// About where the stack is now.
#[inline(always)]
fn here() -> usize {
    let mark = 0_u8;
    black_box(&raw const mark) as usize
}

/// Whether this is that call, and not another thread, whose stack is elsewhere.
fn inside() -> bool {
    let from = INSIDE.load(Relaxed);
    from != 0 && (from + 4096).wrapping_sub(here()) < 128 * 1024
}

struct Watching;

// SAFETY: memory comes from the system allocator, or it is a part of `ARENA` that nobody
// has had before.
unsafe impl GlobalAlloc for Watching {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if !inside() {
            return System.alloc(l);
        }
        let room = l.size().next_multiple_of(64);
        assert!(l.align() <= 64);
        let at = USED.fetch_add(room, Relaxed);
        assert!(at + room <= SIZE, "the arena is full");
        let p = ARENA.0.get().cast::<u8>().add(at);
        // Nobody may rely on a fresh block being zero.
        p.write_bytes(0xA5, l.size());
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // What is in a freed block stays there to be looked at.
        if !in_arena(p as usize) {
            System.dealloc(p, l);
        }
    }
}

#[global_allocator]
static ALLOC: Watching = Watching;

fn in_arena(address: usize) -> bool {
    let from = ARENA.0.get() as usize;
    (from..=from + SIZE).contains(&address)
}

/// What is in all blocks that were ever handed out. Only when all have been freed.
fn arena<'a>() -> &'a [[u8; 8]] {
    // SAFETY: nobody uses the memory any more.
    let all: &[u8] = unsafe { &*ARENA.0.get() };
    all[..USED.load(Relaxed)].as_chunks().0
}

/// Makes the arena as it was. Only when all blocks have been freed.
fn forget_arena() {
    // SAFETY: as in `arena`.
    unsafe {
        ARENA
            .0
            .get()
            .cast::<u8>()
            .write_bytes(0, USED.swap(0, Relaxed))
    };
}

// ---------------------------------------------------------------------------
// Looking
// ---------------------------------------------------------------------------

/// Where the memory of a process ends: Linux gives AArch64 48 bits of addresses.
const ADDRESSES: u64 = if cfg!(target_arch = "aarch64") {
    1 << 48
} else {
    1 << 47
};

/// Everything that goes over the network, of all calls so far.
#[derive(Default)]
struct Public(Vec<Vec<u8>>);

impl Public {
    fn add(&mut self, bytes: &[u8]) {
        self.0.push(bytes.to_vec());
    }

    fn has(&self, part: &[u8]) -> bool {
        let mut all = self.0.iter();
        all.any(|p| p.windows(part.len()).any(|w| w == part))
    }

    /// Whether this half of a word says nothing: it is public, or zero, or what Linux puts
    /// after the registers of x86-64 (the usual rights of protection keys, and `EXPF`).
    fn half(&self, half: [u8; 4]) -> bool {
        half == [0; 4]
            || cfg!(target_arch = "x86_64") && [*b"TUUU", *b"EXPF"].contains(&half)
            || self.has(&half)
    }

    /// Whether each of the two words is an address or a number below 2^17, or has halves
    /// that say nothing or that are the same in both. Or the two are less than 2^17 apart:
    /// a loop of this test over its results may count that way, and copying a result
    /// leaves how far it is from one place to the other.
    fn explains(&self, left: &Left) -> bool {
        let halves = left.bytes.map(|w| {
            let [a, b, c, d, e, f, g, h] = w;
            [[a, b, c, d], [e, f, g, h]]
        });
        let [[a0, a1], [b0, b1]] = halves;
        let same = [a0 == b0, a1 == b1];
        let [a, b] = left.bytes.map(u64::from_le_bytes);
        let apart = a.wrapping_sub(b).min(b.wrapping_sub(a));
        apart < 1 << 17
            || halves.iter().zip(left.bytes).all(|(word, bytes)| {
                let number = u64::from_le_bytes(bytes);
                number < 1 << 17
                    || (1 << 32..ADDRESSES).contains(&number)
                    || word.iter().zip(same).all(|(h, same)| same || self.half(*h))
            })
    }

    #[track_caller]
    fn check(&self, what: &str, place: &str, left: Vec<Left>) {
        let secret: Vec<_> = left.iter().filter(|l| !self.explains(l)).collect();
        println!(
            "{what}, {place}: {} words differ, {} of them are not public",
            left.len(),
            secret.len()
        );
        if !cfg!(debug_assertions) {
            assert!(secret.is_empty(), "{what}, {place}: {secret:#?}");
        }
    }
}

/// Two pre-shared keys, no two parts of which are alike.
fn psks() -> [[u8; 40]; 2] {
    [3, 7].map(|n| std::array::from_fn(|i| (i * 151 + n * 89 + i * i * 3 + 1) as u8))
}

/// How often `left_behind` and `left_in_registers` make a call together, at the most.
const CALLS: usize = 24;

/// Looks at what `call` leaves on the stack and in the registers, and then at what
/// dropping its result does. `public` says what of a result is no secret.
#[track_caller]
fn check<T>(what: &str, mut call: impl FnMut(&[u8; 40]) -> T, public: impl Fn(&T, &mut Public)) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // Another test may have failed before it got to this.
    forget_arena();

    // Some things are only done the first time, as finding out what this processor can do.
    drop(call(&psks()[0]));

    let mut made: Vec<T> = Vec::with_capacity(CALLS);
    let mut one = |psk: &[u8; 40]| {
        INSIDE.store(here(), Relaxed);
        let result = call(psk);
        INSIDE.store(0, Relaxed);
        assert!(made.len() < CALLS);
        made.push(result);
    };
    let stack = left_behind(psks(), &mut one);
    let registers = left_in_registers(psks(), &mut one);
    let mut known = Public::default();
    for result in &made {
        public(result, &mut known);
    }
    known.check(what, "stack", stack);
    known.check(what, "registers", registers);

    let dropped = format!("dropping what came of {what}");
    while made.len() < CALLS {
        INSIDE.store(here(), Relaxed);
        let result = call(&psks()[0]);
        INSIDE.store(0, Relaxed);
        public(&result, &mut known);
        made.push(result);
    }
    let mut one = |_: &[u8; 40]| {
        // Dropping may do nothing at all. Then this test's own registers are looked at.
        let result = made.pop().expect("one for each call");
        secret_bytes::wipe_registers();
        drop(result);
    };
    let stack = left_behind(psks(), &mut one);
    let registers = left_in_registers(psks(), &mut one);
    drop(made);
    known.check(&dropped, "stack", stack);
    known.check(&dropped, "registers", registers);

    // What is in the memory now that all of it has been freed.
    let not_zero = arena().iter().filter(|w| **w != [0; 8] && **w != [0xA5; 8]);
    let secret = not_zero.clone().filter(|w| !known.has(&w[..])).count();
    println!(
        "{what}, {} bytes of memory: {} words are not zero, {secret} of them are not public",
        8 * arena().len(),
        not_zero.count(),
    );
    if secret > 0 {
        let show = arena().iter().enumerate();
        let show = show.filter(|(_, w)| **w != [0; 8] && **w != [0xA5; 8] && !known.has(&w[..]));
        for (at, word) in show.take(12) {
            println!("  at {}: {}", 8 * at, test_support::hex(word));
        }
    }
    forget_arena();
    if !cfg!(debug_assertions) {
        assert_eq!(secret, 0, "{what}: words left in freed memory");
    }
}

// ---------------------------------------------------------------------------
// The calls
// ---------------------------------------------------------------------------

fn session(session: &SessionCrypto, public: &mut Public) {
    public.add(&session.sign_hello(b"hello"));
}

fn hybrid_keys(keys: &HybridKeypair, public: &mut Public) {
    public.add(&keys.x25519_public_bytes());
    let ek = keys.mlkem_ek_bytes();
    public.add(&ek);
    // What the key's matrix and its other part look like when they are kept: that is
    // calculated from the encapsulation key, and is not wiped.
    let expanded = ml_kem_simd::EncapsulationKey::new(&ek).unwrap().expand();
    // SAFETY: numbers of 16 bits and bytes, without padding, for as long as the box lives.
    public.add(unsafe {
        std::slice::from_raw_parts((&raw const *expanded).cast(), size_of_val(&*expanded))
    });
}

#[test]
fn the_client_keys() {
    check(
        "HybridKeypair::generate",
        |_| HybridKeypair::generate(),
        hybrid_keys,
    );
}

#[test]
fn the_servers_answer() {
    let client = HybridKeypair::generate();
    let (x, ek) = (client.x25519_public_bytes(), client.mlkem_ek_bytes());
    check(
        "hybrid_encapsulate",
        |psk| hybrid_encapsulate(&x, &ek, Some(psk)).unwrap(),
        |(server_x, ct, crypto), public| {
            public.add(server_x);
            public.add(ct);
            session(crypto, public);
        },
    );
    // A key that is refused at the end of the check, and one that X25519 refuses.
    let mut bad = ek;
    bad[1151] = 0xFF;
    bad[1150] |= 0xF0;
    // Only whether it was refused: the rest of the result would be whatever was in that
    // place before, and copying it would leave this on the stack.
    let refused = |r: &bool, _: &mut Public| assert!(r);
    check(
        "a refused ML-KEM key",
        |psk| hybrid_encapsulate(&x, &bad, Some(psk)).is_none(),
        refused,
    );
    check(
        "a refused X25519 key",
        |psk| hybrid_encapsulate(&[0; 32], &ek, Some(psk)).is_none(),
        refused,
    );
}

#[test]
fn the_client_after_the_answer() {
    // The client's keys are the secret, two of them in turn, and the same buffers.
    let clients = [HybridKeypair::generate(), HybridKeypair::generate()];
    let answers = clients.each_ref().map(|c| {
        let (x, ek) = (c.x25519_public_bytes(), c.mlkem_ek_bytes());
        let (server_x, ct, _) = hybrid_encapsulate(&x, &ek, None).unwrap();
        (x, ek, server_x, ct)
    });
    for tampered in [false, true] {
        let mut answers = answers;
        if tampered {
            for (_, _, _, ct) in &mut answers {
                ct[700] ^= 1;
            }
        }
        check(
            if tampered {
                "decapsulate, another ciphertext"
            } else {
                "decapsulate"
            },
            |psk| {
                let which = usize::from(*psk != psks()[0]);
                let (_, _, server_x, ct) = &answers[which];
                clients[which].decapsulate(server_x, ct, Some(psk)).unwrap()
            },
            |crypto, public| {
                for (x, ek, server_x, ct) in &answers {
                    public.add(x);
                    public.add(ek);
                    public.add(server_x);
                    public.add(ct);
                }
                session(crypto, public);
            },
        );
    }
}

#[test]
fn the_classical_handshake() {
    check(
        "EphemeralKeypair::generate",
        |_| EphemeralKeypair::generate(),
        |keys, public| public.add(&keys.public_bytes()),
    );
    let (one, other) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
    let peer = other.public_bytes();
    check(
        "derive_session",
        |psk| one.derive_session(&peer, Some(psk), true),
        session,
    );
}

/// Building the two keys is another function for every kernel, and which one it is, is
/// decided once for the process. An emulator runs one kernel at a time.
#[test]
fn sessions_from_keys_on_every_kernel() {
    if std::env::var_os("WAVEY_RT_AEAD").is_some() {
        println!("kernel: {}", aead_kernel());
        return sessions_from_keys_and_hello_tags();
    }
    for kernel in aes_gcm_simd::Kernel::all().filter(|k| k.is_supported()) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sessions_from_keys_on_every_kernel",
                "--nocapture",
            ])
            .env("WAVEY_RT_AEAD", kernel.name())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        assert!(text.contains(&format!("kernel: {kernel}\n")), "{text}");
        assert!(out.status.success(), "{text}");
        println!("{text}");
    }
}

#[test]
fn sessions_from_keys_and_hello_tags() {
    check(
        "from_keys",
        |psk| {
            let (tx, rx) = (psk.first_chunk().unwrap(), psk.last_chunk().unwrap());
            SessionCrypto::from_keys(*tx, *rx)
        },
        session,
    );
    // The session is the secret: one for each pre-shared key.
    let sessions = psks().map(|k| {
        let (tx, rx) = (k.first_chunk().unwrap(), k.last_chunk().unwrap());
        SessionCrypto::from_keys(*tx, *rx)
    });
    let which = |psk: &[u8; 40]| &sessions[usize::from(*psk != psks()[0])];
    let message = [0x5A; 1300];
    check(
        "sign_hello",
        |psk| which(psk).sign_hello(black_box(&message)),
        |tag, public| public.add(tag),
    );
    check(
        "verify_hello",
        |psk| which(psk).verify_hello(black_box(&message), &[0x77; 32]),
        |ok, _| assert!(!ok),
    );
}

#[test]
fn cookies() {
    // The key itself is in the structure: that is wiped when it is dropped.
    let keys = [CookieKey::random(), CookieKey::random()];
    let which = |psk: &[u8; 40]| &keys[usize::from(*psk != psks()[0])];
    let peer: SocketAddr = "[2001:db8::a1]:65535".parse().unwrap();
    check(
        "CookieKey::compute",
        |psk| which(psk).compute(black_box(peer), &[9; 32], 77),
        |cookie, public| public.add(cookie),
    );
    check(
        "CookieKey::verify",
        |psk| which(psk).verify(black_box(peer), &[9; 32], 77, &[1; 32]),
        |ok, _| assert!(!ok),
    );
}
