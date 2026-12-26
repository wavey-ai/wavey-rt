//! Overwriting secrets that are no longer needed.

use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};

/// Plain data, which can be wiped: numbers, vectors, arrays of them, and
/// structures that say so.
///
/// # Safety
///
/// All zero bytes must be a valid value of the type, and it must own nothing (no
/// allocation, no reference).
pub unsafe trait Plain: Copy + 'static {}

macro_rules! plain {
    ($($t:ty)*) => {$(
        // SAFETY: zero is a valid number, `false` or vector, and it owns nothing.
        unsafe impl Plain for $t {}
    )*};
}
plain!(u8 u16 u32 u64 u128 usize i8 i16 i32 i64 i128 isize bool);

#[cfg(target_arch = "x86_64")]
plain!(core::arch::x86_64::__m128i core::arch::x86_64::__m256i core::arch::x86_64::__m512i);

#[cfg(target_arch = "aarch64")]
plain!(core::arch::aarch64::uint8x16_t core::arch::aarch64::uint16x8_t
       core::arch::aarch64::uint32x4_t core::arch::aarch64::uint64x2_t
       core::arch::aarch64::int8x16_t core::arch::aarch64::int16x8_t
       core::arch::aarch64::int32x4_t core::arch::aarch64::int64x2_t);

// SAFETY: as for each of its elements.
unsafe impl<T: Plain, const N: usize> Plain for [T; N] {}
// SAFETY: every value is valid.
unsafe impl<T: Plain> Plain for MaybeUninit<T> {}

/// Overwrites `len` bytes with zeroes, and the compiler cannot leave that out.
///
/// # Safety
///
/// `at` must be valid for writes of `len` bytes.
#[inline(always)]
unsafe fn zero(at: *mut u8, len: usize) {
    #[cfg(all(
        not(miri),
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ))]
    {
        // SAFETY: the caller vouches for the memory. There is no instruction in
        // the `asm!` block, but for all the compiler knows it reads the zeroes, so
        // that they have to be there. A plain fill is a few vector stores, or a
        // call of `memset`; volatile writes would be one store for each word.
        unsafe {
            at.write_bytes(0, len);
            core::arch::asm!("/* {0} */", in(reg) at, options(readonly, nostack, preserves_flags));
        }
    }
    #[cfg(any(
        miri,
        not(any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        ))
    ))]
    {
        for i in 0..len {
            // SAFETY: `i < len`, and the caller vouches for that much.
            unsafe { at.add(i).write_volatile(0) };
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
}

/// Overwrites `value` with zeroes, padding included.
#[inline]
pub fn wipe<T: Plain>(value: &mut T) {
    // SAFETY: the reference is valid for writes, and `T: Plain` says that all
    // zeroes are a value.
    unsafe { zero((&raw mut *value).cast(), size_of::<T>()) }
}

/// Overwrites `values` with zeroes, padding included.
#[inline]
pub fn wipe_slice<T: Plain>(values: &mut [T]) {
    // SAFETY: as in `wipe`.
    unsafe { zero(values.as_mut_ptr().cast(), size_of_val(values)) }
}

/// Overwrites the `N` bytes of the stack below the caller's frame: where the
/// functions had theirs that the caller has called, and what they kept there for
/// want of registers.
///
/// Call it from the function that made the calls, once they have returned, with
/// an `N` that is more than they needed. It costs as much as a `memset` of `N`
/// bytes. That it does what it should is for a test to show, on the compiled
/// code: see `test_support::residue`. The compiler may have put the body of a
/// function that was called into the caller, whose own frame is not wiped;
/// [`with_clean_stack`] prevents that.
#[inline(always)]
pub fn wipe_stack<const N: usize>() {
    #[inline(never)]
    fn below<const N: usize>() {
        // On x86-64 the return address is above, so that this much more leaves no gap
        // below it.
        const MORE: usize = cfg!(target_arch = "x86_64") as usize;
        #[repr(C)]
        struct Room<const N: usize>([MaybeUninit<u8>; N], [u64; MORE]);
        let mut room = MaybeUninit::<Room<N>>::uninit();
        // SAFETY: it is a local variable, of that size.
        unsafe { zero(room.as_mut_ptr().cast(), size_of::<Room<N>>()) }
    }
    below::<N>();
    // Without this, a caller that has nothing more to do gives up its frame and then jumps to
    // `below`, which does not come back to it. The zeroes begin where that frame began, and
    // not where it ended. If there is a table of a few kB in it, they never get to what was
    // to be overwritten: a function that ended with `State::permute` of keccak-simd left 25
    // words that depend on the state (26 December 2026). A fence is no instruction, but it has
    // to come after the call.
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Runs `f`, which does its work in a frame of its own, and then overwrites `N`
/// bytes from there down: see [`wipe_stack`].
///
/// What `f` returns, and what it captures by value, goes over the caller's frame:
/// let it write secrets through a reference. The same goes for a `bool` or a short number
/// that was calculated from a secret, even if it is public itself: in a register, it may
/// come with whatever is in the bits above it.
#[inline(always)]
pub fn with_clean_stack<const N: usize, R>(f: impl FnOnce() -> R) -> R {
    #[inline(never)]
    fn further_down<R>(f: impl FnOnce() -> R) -> R {
        f()
    }
    let result = further_down(f);
    wipe_stack::<N>();
    result
}

/// A value that is wiped when it is dropped.
///
/// It says nothing when printed, and cannot be compared or cloned. What is in it
/// can be copied out with `*`; that copy is the caller's to wipe.
#[repr(transparent)]
pub struct Secret<T: Plain>(T);

impl<T: Plain> Secret<T> {
    /// Takes a copy of `value`. The original stays where it is: if it is a
    /// secret already, make a [`Secret::zeroed`] and write to that instead.
    #[inline(always)]
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// All zeroes, to be filled in.
    #[inline(always)]
    #[must_use]
    pub const fn zeroed() -> Self {
        // SAFETY: `T: Plain` says that all zeroes are a value.
        Self(unsafe { core::mem::zeroed() })
    }
}

impl<T: Plain> Deref for Secret<T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Plain> DerefMut for Secret<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Plain> Drop for Secret<T> {
    #[inline]
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Does not say what is in it.
impl<T: Plain> core::fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Somebody else's buffer, wiped when this is dropped: also when a function
/// returns early or panics.
pub struct Wiping<'a, T: Plain>(&'a mut [T]);

impl<'a, T: Plain> Wiping<'a, T> {
    /// Takes charge of `buffer`, whose contents stay.
    #[inline(always)]
    pub fn new(buffer: &'a mut [T]) -> Self {
        Self(buffer)
    }
}

impl<T: Plain> Deref for Wiping<'_, T> {
    type Target = [T];
    #[inline(always)]
    fn deref(&self) -> &[T] {
        self.0
    }
}

impl<T: Plain> DerefMut for Wiping<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        self.0
    }
}

impl<T: Plain> Drop for Wiping<'_, T> {
    #[inline]
    fn drop(&mut self) {
        wipe_slice(self.0);
    }
}

/// Does not say what is in it.
impl<T: Plain> core::fmt::Debug for Wiping<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Wiping(..)")
    }
}
