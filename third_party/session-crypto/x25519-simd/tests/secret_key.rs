//! A `SecretKey` is on the heap, and is wiped before its memory is given back; and nothing
//! of it is left on the stack or in the registers. The latter in release builds.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use x25519_simd::{AllZero, SecretKey};

/// The allocator of the system, and a look at the blocks of 32 bytes that a thread gives
/// back while it is in [`given_back`].
struct Looking;

/// The last block of 32 bytes that was given back, which the next one is, too. So a key
/// has the same address every time, in every thread: the stack is searched for what
/// changes with the key.
static LAST: AtomicPtr<u8> = AtomicPtr::new(null_mut());

/// Whether a thread is in [`given_back`]. Only then does the allocator look at [`COUNT`]:
/// the first look in a thread takes memory for it on macOS, on the stack that is searched.
static COUNTING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// How many there were, and in how many of them there was something.
    static COUNT: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

// SAFETY: it passes everything on to the allocator of the system, but for one block, which
// it keeps for the next that asks for one of the same layout.
unsafe impl GlobalAlloc for Looking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout == Layout::new::<[u8; 32]>() {
            let last = LAST.swap(null_mut(), Ordering::Relaxed);
            if !last.is_null() {
                return last;
            }
        }
        // SAFETY: the caller keeps to the rules, which are the same.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if layout == Layout::new::<[u8; 32]>() {
            let count = COUNTING.load(Ordering::Relaxed).then(|| COUNT.get());
            if let Some((blocks, not_wiped)) = count.flatten() {
                // SAFETY: the block is still allocated and has 32 bytes, which were
                // written: `given_back` runs nothing that has other blocks of this size.
                let bytes = unsafe { at.cast::<[u8; 32]>().read_volatile() };
                COUNT.set(Some((
                    blocks + 1,
                    not_wiped + usize::from(bytes != [0; 32]),
                )));
            }
            let kept = LAST.compare_exchange(null_mut(), at, Ordering::Relaxed, Ordering::Relaxed);
            if kept.is_ok() {
                return;
            }
        }
        // SAFETY: as in `alloc`.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Looking = Looking;

/// How many blocks of 32 bytes `f` gives back, and how many of them had something in them.
fn given_back(f: impl FnOnce()) -> (usize, usize) {
    COUNT.set(Some((0, 0)));
    COUNTING.store(true, Ordering::Relaxed);
    f();
    COUNTING.store(false, Ordering::Relaxed);
    COUNT.take().expect("set above")
}

/// One test and not three, as they would take the [`LAST`] block from each other.
#[test]
fn nothing_is_left_of_a_secret_key() {
    wiped_when_dropped();
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64"),
        not(miri),
        not(debug_assertions)
    ))]
    {
        left::a_secret_is_not_taken_for_something_public();
        left::nothing_of_a_key_from_bytes();
        left::nothing_of_a_generated_key();
    }
}

fn wiped_when_dropped() {
    let bytes = black_box([0x5b; 32]);
    let mut out = [0; 32];
    let dropped = given_back(|| drop(black_box(SecretKey::from_bytes(&bytes))));
    assert_eq!(dropped, (1, 0), "from_bytes");
    let dropped = given_back(|| drop(black_box(SecretKey::generate().unwrap())));
    assert_eq!(dropped, (1, 0), "generate");
    let dropped = given_back(|| {
        let (key, public) = SecretKey::from_bytes(&bytes);
        key.shared_secret(&public, &mut out).unwrap();
        assert_eq!(key.shared_secret(&[0; 32], &mut out), Err(AllZero));
    });
    assert_eq!(dropped, (1, 0), "after use");
    let dropped = given_back(|| {
        let unwound = std::panic::catch_unwind(|| {
            let _key = black_box(SecretKey::from_bytes(&bytes));
            // Without a message, which would be printed.
            std::panic::resume_unwind(Box::new(0u8));
        });
        assert!(unwound.is_err());
    });
    assert_eq!(dropped, (1, 0), "in a panic");
    // The test finds what it should.
    let dropped = given_back(|| drop(black_box(Box::new(bytes))));
    assert_eq!(dropped, (1, 1), "counter-example");
}

/// Not in a debug build, of which it is not so.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri),
    not(debug_assertions)
))]
mod left {
    use super::{black_box, SecretKey};
    use test_support::registers::left_in_registers;
    use test_support::residue::{assert_none, left_behind, Left};

    /// What was found that is not public. Byte by byte: one of a public key that has been
    /// partly written over, by a `bool` or by one of the numbers that the kernel puts
    /// between the registers, is still public. A byte is if it is the same in both calls,
    /// or if it is zero or in three in a row that are in a public key, in both.
    fn secret_words(left: Vec<Left>, public: &[[u8; 32]]) -> Vec<Left> {
        let known = |word: &[u8; 8], i: usize| {
            let three = |at: usize| {
                let part = &word[at..at + 3];
                public.iter().any(|p| p.windows(3).any(|w| w == part))
            };
            word[i] == 0 || (i.saturating_sub(2)..=i.min(5)).any(three)
        };
        let is_public = |l: &Left| {
            let [a, b] = &l.bytes;
            (0..8).all(|i| a[i] == b[i] || known(a, i) && known(b, i))
        };
        left.into_iter().filter(|l| !is_public(l)).collect()
    }

    /// The filter lets no secret through: 32 random bytes are not public.
    pub(super) fn a_secret_is_not_taken_for_something_public() {
        let publics = [1, 2].map(|b| SecretKey::from_bytes(&[b; 32]).1);
        let other = SecretKey::from_bytes(&[3; 32]).1;
        let word = |k: &[u8; 32], i: usize| *k[i..].first_chunk().unwrap();
        let left = |a, b| Left {
            depth: 0,
            bytes: [a, b],
        };
        for i in 0..=24 {
            let public = left(word(&publics[0], i), word(&publics[1], i));
            assert_none(&secret_words(vec![public], &publics));
            let secret = left(word(&publics[0], i), word(&other, i));
            assert_eq!(secret_words(vec![secret], &publics).len(), 1);
        }
    }

    pub(super) fn nothing_of_a_key_from_bytes() {
        let secrets = [[0x5a; 32], [0xc3; 32]];
        let publics = secrets.map(|s| SecretKey::from_bytes(&s).1);
        // One byte more, or the copies of the test take the block that is for the key.
        let secrets = secrets.map(|s| (s, 0u8));
        // A public key that is taken, and a point of order 1, which is refused.
        for peer in [publics[0], [0; 32]] {
            let (mut out, mut taken) = ([0; 32], false);
            let mut call = |(s, _): &([u8; 32], u8)| {
                let (key, public) = SecretKey::from_bytes(s);
                black_box(public);
                taken = key.shared_secret(&peer, &mut out).is_ok();
            };
            // Once before: what is only done the first time is done then.
            call(&secrets[0]);
            let stack = left_behind(secrets, &mut call);
            let registers = left_in_registers(secrets, &mut call);
            assert_none(&secret_words(stack, &publics));
            assert_none(&secret_words(registers, &publics));
            assert_eq!(taken, peer != [0; 32]);
        }
    }

    /// A new key every time, so whatever is made from one is different.
    pub(super) fn nothing_of_a_generated_key() {
        // The public keys of all calls, the last first. Without a number that counts them:
        // that would be different every time, too.
        let mut made = [[0; 32]; 1 + 8 + 8];
        let mut call = |_: &()| {
            let (key, public) = SecretKey::generate().unwrap();
            made.rotate_right(1);
            made[0] = public;
            black_box(&key);
        };
        call(&());
        let stack = left_behind([(); 2], &mut call);
        let registers = left_in_registers([(); 2], &mut call);
        assert!(made.iter().all(|p| *p != [0; 32]), "seventeen calls");
        assert_none(&secret_words(stack, &made));
        assert_none(&secret_words(registers, &made));
    }
}
