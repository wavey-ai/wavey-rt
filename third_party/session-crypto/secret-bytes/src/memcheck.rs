//! Marks memory as secret for valgrind's memcheck, so that it reports a branch
//! or an address made from it.
//!
//! memcheck follows every bit that has not been initialised, through registers
//! and memory, and reports when a jump or an address depends on one. A secret
//! that is marked as not initialised is followed in the same way. The idea is
//! Adam Langley's (ctgrind, 2010).
//!
//! In a normal build all of this is empty functions. It is there if the compiler
//! is given `--cfg secret_bytes_memcheck`: a flag of the whole build, which no
//! dependency can switch on, unlike a Cargo feature. `tools/memcheck.sh` does it.
//! In such a build the functions are requests to valgrind, a sequence of
//! instructions that does nothing on a processor. x86-64 and AArch64 on Linux.
//!
//! **What it does not find**: an instruction whose time depends on its operands,
//! which is a division on most processors. What valgrind has not run. And
//! anything in kernels with instructions that valgrind does not have: 3.25 has
//! neither AVX-512 nor SHA-NI, VAES or GFNI, and tells the program so, which then
//! takes another kernel. Nothing fails if that happens: let a test say which kernels
//! it expects.
//!
//! In a library, [`mark_public`] and [`public`] belong where a value that was
//! made from a secret is made public on purpose, as a public key or the answer
//! to "is this signature short enough", with a comment that says why it may be.
//! Tests mark the inputs with [`mark_secret`] and call [`findings`].

/// Whether this build talks to valgrind.
pub const ACTIVE: bool = cfg!(secret_bytes_memcheck);

/// From here on, a branch or an address made from `value` is reported.
#[inline(always)]
pub fn mark_secret<T: ?Sized>(value: &mut T) {
    #[cfg(secret_bytes_memcheck)]
    request::on(value, request::MAKE_MEM_UNDEFINED);
    let _ = value;
}

/// From here on, `value` is public.
#[inline(always)]
pub fn mark_public<T: ?Sized>(value: &mut T) {
    #[cfg(secret_bytes_memcheck)]
    request::on(value, request::MAKE_MEM_DEFINED);
    let _ = value;
}

/// The same value, public.
#[inline(always)]
#[must_use]
pub fn public<T: Copy>(value: T) -> T {
    let mut value = value;
    mark_public(&mut value);
    value
}

/// Whether anything in `value` is secret. Only in a build that is
/// [`ACTIVE`] and under valgrind, else no.
#[must_use]
pub fn is_secret<T: ?Sized>(value: &T) -> bool {
    #[cfg(secret_bytes_memcheck)]
    return request::any_undefined(value);
    #[cfg(not(secret_bytes_memcheck))]
    {
        let _ = value;
        false
    }
}

/// How many times memcheck reports something while `f` runs.
///
/// Its count is one for all threads: run tests with `--test-threads=1`.
///
/// # Panics
///
/// If this build is not [`ACTIVE`], or not run by valgrind: a test that finds
/// nothing should have looked.
pub fn findings<R>(f: impl FnOnce() -> R) -> usize {
    #[cfg(secret_bytes_memcheck)]
    {
        assert!(request::running(), "this has to be run by valgrind");
        let before = request::errors();
        let result = f();
        let after = request::errors();
        drop(result);
        after - before
    }
    #[cfg(not(secret_bytes_memcheck))]
    {
        drop(f);
        panic!("built without --cfg secret_bytes_memcheck, see tools/memcheck.sh");
    }
}

#[cfg(secret_bytes_memcheck)]
mod request {
    use core::arch::asm;

    // <valgrind/valgrind.h> and <valgrind/memcheck.h>.
    const RUNNING_ON_VALGRIND: usize = 0x1001;
    const COUNT_ERRORS: usize = 0x1201;
    const MEMCHECK: usize = (b'M' as usize) << 24 | (b'C' as usize) << 16;
    pub const MAKE_MEM_UNDEFINED: usize = MEMCHECK + 1;
    pub const MAKE_MEM_DEFINED: usize = MEMCHECK + 2;
    const GET_VBITS: usize = MEMCHECK + 8;

    /// The answer of valgrind, or 0 if there is none.
    #[inline(always)]
    fn ask(request: usize, a: usize, b: usize, c: usize) -> usize {
        let args = [request, a, b, c, 0, 0];
        let mut answer = 0usize;
        // SAFETY: on a processor, four rotations by 128 bits in all and an
        // exchange of a register with itself. Valgrind takes them for a request,
        // for which it reads `args` and changes nothing but its own records and
        // the register of the answer; with GET_VBITS also `a`, see there.
        unsafe {
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            asm!(
                "rol rdi, 3", "rol rdi, 13", "rol rdi, 61", "rol rdi, 51",
                "xchg rbx, rbx",
                in("rax") args.as_ptr(), inout("rdx") answer, options(nostack),
            );
            #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
            asm!(
                "ror x12, x12, #3", "ror x12, x12, #13", "ror x12, x12, #51", "ror x12, x12, #61",
                "orr x10, x10, x10",
                in("x4") args.as_ptr(), inout("x3") answer, options(nostack),
            );
            #[cfg(not(all(
                any(target_arch = "x86_64", target_arch = "aarch64"),
                target_os = "linux"
            )))]
            compile_error!("secret_bytes_memcheck is for Linux on x86-64 and AArch64");
        }
        answer
    }

    /// The exclusive reference, and the address that is given away, are what makes
    /// the compiler load the value again instead of using a register that
    /// still has the old mark.
    #[inline(always)]
    pub fn on<T: ?Sized>(value: &mut T, request: usize) {
        let len = size_of_val(value);
        let at = (&raw mut *value).cast::<u8>().expose_provenance();
        ask(request, at, len, 0);
    }

    pub fn running() -> bool {
        ask(RUNNING_ON_VALGRIND, 0, 0, 0) != 0
    }

    pub fn errors() -> usize {
        ask(COUNT_ERRORS, 0, 0, 0)
    }

    pub fn any_undefined<T: ?Sized>(value: &T) -> bool {
        let len = size_of_val(value);
        let mut marks = vec![0u8; len];
        let at = (&raw const *value).cast::<u8>().expose_provenance();
        // Valgrind writes one bit to `marks` for each bit of the value.
        let to = marks.as_mut_ptr().expose_provenance();
        ask(GET_VBITS, at, to, len) == 1 && marks.iter().any(|m| *m != 0)
    }
}
