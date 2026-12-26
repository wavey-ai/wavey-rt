//! What a call leaves on the stack that was made from a secret, where nothing
//! would wipe it.
//!
//! The call is made twice, with two secrets and with all else the same: the
//! same public inputs, buffers at the same addresses, the same place on the
//! stack, which is ordinary memory of ours, zeroed before and read afterwards.
//! What differs between the two was made from the secret. That is the method of
//! `wavey-rt-core/tests/residue.rs`, without what it knows about AES-GCM.
//!
//! This is about the compiled code. It holds for the compiler, the target, the
//! optimisation level and the inlining that the test was built with: run it with
//! `--release`, which has this workspace's `lto = "thin"`. (The example is not run:
//! documentation tests are not optimised, and leave what they like.)
//!
//! ```no_run
//! use test_support::residue;
//!
//! let mut out = [0u8; 32];
//! let left = residue::left_behind([[1u8; 32], [2; 32]], |secret| {
//!     for (o, s) in out.iter_mut().zip(secret) {
//!         *o = s.rotate_left(3);
//!     }
//! });
//! residue::assert_none(&left);
//! ```

/// Eight bytes that the two calls did not leave alike.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Left {
    /// How far below the frame that made the call.
    pub depth: usize,
    /// What the first and the second call left there.
    pub bytes: [[u8; 8]; 2],
}

impl Left {
    /// Whether these are a part, at any offset, of something that is no secret,
    /// given for the first call and for the second: a public key or a ciphertext,
    /// say.
    #[must_use]
    pub fn is_part_of(&self, public: [&[u8]; 2]) -> bool {
        let there = |i: usize| public[i].windows(8).any(|w| w == self.bytes[i]);
        there(0) && there(1)
    }

    /// Whether these are a part, at any offset, of a secret, given for the first
    /// call: to find out where they come from.
    #[must_use]
    pub fn first_is_part_of(&self, secret: &[u8]) -> bool {
        secret.windows(8).any(|w| w == self.bytes[0])
    }
}

impl std::fmt::Debug for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b] = self.bytes.map(|b| crate::hex(&b));
        write!(f, "{} down: {a} / {b}", self.depth)
    }
}

/// Makes the call with each of two secrets, at every position of the stack in a
/// cache line, and returns where what they left differs.
///
/// `call` gets the secret by reference, at the same address both times. It must
/// not panic, and must not copy the secret to its own stack: that would be found.
/// What it has to keep goes into a variable outside of it.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub fn left_behind<S: Copy>(secrets: [S; 2], mut call: impl FnMut(&S)) -> Vec<Left> {
    let mut stack = crate::stack::Stack::new();
    let mut now = Box::new(secrets[0]);
    let mut left = Vec::new();
    for position in 0..4 {
        let stacks = [0, 1].map(|i| {
            *now = secrets[i];
            let secret = &*now;
            stack.after(position, || call(secret)).to_vec()
        });
        let [a, b] = stacks.each_ref().map(|s| s.as_chunks::<8>().0);
        assert_eq!(a.len(), b.len());
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            if x != y {
                left.push(Left {
                    depth: 8 * (a.len() - i),
                    bytes: [*x, *y],
                });
            }
        }
    }
    left
}

/// How much the call left further down the stack than the `wiped` bytes that it overwrote
/// with zeroes at its end, in bytes: words that are not zero, whatever they are. `None` if
/// there are not as many zeroes in a row. What the call does after that, to free memory
/// say, writes over the upper ones again: for `wiped`, take a few kB less than what the
/// function wipes, or all of it if it does nothing after that.
///
/// A few bytes, up to [`OF_THE_WIPE`], are of the function that does the wiping, and of one
/// that wiped its own part of the stack before, further down. If it is more, something in
/// the call needed more of the stack than was wiped, and if [`left_behind`] found nothing,
/// that is only because what lies there was not made from the secret, in this build.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub fn deeper_than_wiped(wiped: usize, mut call: impl FnMut()) -> Option<usize> {
    const PAINT: u8 = 0xA5;
    // The first call of a function in a shared library goes through the linker, which
    // needs more of the stack than the function.
    call();
    let mut stack = crate::stack::Stack::new();
    let mut deeper = 0;
    for position in 0..4 {
        let after = stack.after_on(PAINT, position, &mut call);
        // Where the highest run of zeroes begins that is long enough. There may be others
        // further down, wiped by a function that was called before, or never written to
        // but as the zeroes of an array: what is between them and this one was not wiped.
        let (mut zeroes, mut begins) = (0, None);
        for (i, b) in after.iter().enumerate() {
            zeroes = if *b == 0 { zeroes + 1 } else { 0 };
            if zeroes == wiped {
                begins = Some(i + 1 - wiped);
            }
        }
        let below = after[..begins?].chunks(8);
        let left = below.filter(|word| word.iter().any(|b| ![0, PAINT].contains(b)));
        deeper = deeper.max(8 * left.count());
    }
    Some(deeper)
}

/// How much of the stack was wiped at the end of `call`, by itself and by what it has called:
/// from the deepest byte that was written up to the highest `least` zeroes in a row. `None`
/// if there are not as many.
///
/// This is for a function that wipes its own part of the stack after another, further down,
/// has wiped what that needed. [`deeper_than_wiped`] finds the zeroes of the other, too, and
/// says nothing about whether those of the function itself are enough. If they are, they
/// reach down to the others, and it is more in all than what the other wipes: by the frames
/// between the two, at least.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub fn wiped_in_all(least: usize, mut call: impl FnMut()) -> Option<usize> {
    const PAINT: u8 = 0xA5;
    // As in `deeper_than_wiped`.
    call();
    let mut stack = crate::stack::Stack::new();
    let mut all = usize::MAX;
    for position in 0..4 {
        let after = stack.after_on(PAINT, position, &mut call);
        let deepest = after.iter().position(|b| *b != PAINT)?;
        let mut zeroes = 0;
        let highest = after.iter().rposition(|b| {
            zeroes = if *b == 0 { zeroes + 1 } else { 0 };
            zeroes == least
        })?;
        all = all.min(highest + least - deepest);
    }
    Some(all)
}

/// Makes `call` as the last thing that a function does which has a table of 16 kB in its frame.
///
/// To be used inside the call for [`left_behind`], with a `call` that ends with the operation
/// that is looked at. The compiler may make that a part of this function; and if a wipe is then
/// the last thing in it, it may give up the frame with the table first and jump to the wipe. The
/// zeroes begin 16 kB too far up in that case, and what was to be overwritten is found.
/// Whether it does so depends on the build: nothing may be found in any.
pub fn after_a_table(call: impl FnOnce()) {
    // No reference to the table goes anywhere, or there would be no jump: whoever has it could
    // still use it.
    #[inline(never)]
    fn with_a_table(numbers: &[u8], sum: &mut u32, call: impl FnOnce()) {
        let mut table = [0u32; 4096];
        for (i, n) in numbers.iter().enumerate() {
            let at = (usize::from(*n) * 31 + i) % table.len();
            table[at] = table[at].wrapping_mul(5).wrapping_add(i as u32 | 1);
        }
        for n in numbers {
            let at = (usize::from(*n) * 17 + 5) % table.len();
            *sum = sum.wrapping_mul(3) ^ table[at];
        }
        call();
    }
    let numbers: [u8; 59] = std::array::from_fn(|i| i as u8 ^ 0x77);
    let mut sum = 0;
    with_a_table(std::hint::black_box(&numbers), &mut sum, call);
    std::hint::black_box(sum);
}

/// What `secret_bytes::wipe_stack` itself uses below the bytes that it wipes, at the most:
/// the address that `memset` returns to, and room to align it.
pub const OF_THE_WIPE: usize = 64;

/// # Panics
///
/// If there is anything in `left`.
#[track_caller]
pub fn assert_none(left: &[Left]) {
    let some = &left[..left.len().min(12)];
    assert!(left.is_empty(), "{} words, first {some:#?}", left.len());
}
