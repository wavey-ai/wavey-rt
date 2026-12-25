//! What a call leaves in the registers that was made from a secret. A signal that comes
//! before they are used for something else has the kernel write them to the stack, where
//! nothing would wipe them; a function that is called next may do the same.
//!
//! That is how this looks at them, too: as soon as the call has returned, a page of
//! memory is read that may not be, once. The kernel puts all registers on the stack to
//! run the handler of the signal, which allows the page, and the stack is read afterwards
//! as in [`crate::residue`].

use crate::residue::{left_behind, Left};
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

// SAFETY: as declared in <signal.h> and <sys/mman.h>.
unsafe extern "C" {
    fn signal(number: c_int, handler: usize) -> usize;
    fn mprotect(at: *mut c_void, len: usize, protection: c_int) -> c_int;
}
const SIGSEGV: c_int = 11;
const SIGBUS: c_int = if cfg!(target_os = "macos") { 10 } else { 7 };
const PROT_NONE: c_int = 0;
const PROT_READ_AND_WRITE: c_int = 3;
const SIG_DFL: usize = 0;

/// A multiple of every page size in use.
const PAGE: Layout = match Layout::from_size_align(64 * 1024, 64 * 1024) {
    Ok(layout) => layout,
    Err(_) => panic!(),
};

/// For the handler, which can be given nothing: the page that may not be read, and
/// whether it is closed.
static PAGE_AT: AtomicUsize = AtomicUsize::new(0);
static CLOSED: AtomicBool = AtomicBool::new(false);

fn protect(page: usize, protection: c_int) {
    // SAFETY: the page is a block of its own, which nobody else has the address of.
    let failed = unsafe { mprotect(page as *mut c_void, PAGE.size(), protection) };
    assert_eq!(failed, 0, "mprotect");
}

/// Opens the page, so that the read can go on. If the page was open and it was something
/// else that was not allowed, that happens again, and is the end of the program then.
///
/// (Linux gives every handler on x86-64 all three arguments, also one that `signal` has
/// installed.)
extern "C" fn open(number: c_int, _info: *const c_void, _context: *mut c_void) {
    if CLOSED.swap(false, Ordering::Relaxed) {
        protect(PAGE_AT.load(Ordering::Relaxed), PROT_READ_AND_WRITE);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        // SAFETY: it is what the kernel has given to this handler.
        unsafe {
            all_in_use(_context.cast());
        }
    } else {
        // SAFETY: what the program would do without this handler.
        unsafe { signal(number, SIG_DFL) };
    }
}

/// Next to the registers the kernel writes which kinds of them the processor takes to be in
/// use (`XSTATE_BV`). If the mask registers of AVX-512, say, are all zero, that may be so
/// or not: it depends on whether another program has run in between. So this says that all
/// are, of those that the processor has. Their contents are there in any case.
///
/// # Safety
///
/// `context` must be the third argument of the handler of a signal.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn all_in_use(context: *mut u8) {
    /// x87, SSE, AVX and the three kinds of AVX-512.
    const REGISTERS: u64 = 0xE7;
    // SAFETY: `uc_mcontext.fpregs` of `ucontext_t`; `struct _fpx_sw_bytes` of
    // <asm/sigcontext.h> at 464 of what it points to, and after 512 bytes the header of
    // XSAVE's area, if the first number is the one that says so.
    unsafe {
        let area = context.add(224).cast::<*mut u8>().read();
        if !area.is_null() && area.add(464).cast::<u32>().read() == 0x4650_5853 {
            let supported = area.add(472).cast::<u64>().read();
            let in_use = area.add(512).cast::<u64>();
            in_use.write(in_use.read() | (supported & REGISTERS));
        }
    }
}

/// Makes the call with each of two secrets, as [`left_behind`] does, and returns what
/// it left in the registers and those numbers differ in, along with what it left on the
/// stack where the registers were not written over it.
///
/// On macOS one word is left out: the kernel puts a random number of 32 bits next to the
/// registers. Where that is, is found out without the call; if more than that one number
/// differs then, this panics, as it would hide what the call leaves there.
///
/// The rules for `call` are those of [`left_behind`].
pub fn left_in_registers<S: Copy>(secrets: [S; 2], mut call: impl FnMut(&S)) -> Vec<Left> {
    // One at a time: there is one handler for all threads.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: the size is not zero.
    let page = unsafe { alloc_zeroed(PAGE) };
    if page.is_null() {
        handle_alloc_error(PAGE);
    }
    PAGE_AT.store(page as usize, Ordering::Relaxed);
    for number in [SIGSEGV, SIGBUS] {
        // SAFETY: the handler makes one system call.
        unsafe { signal(number, open as *const () as usize) };
    }
    let random_number = cfg!(target_os = "macos");
    let calling = Cell::new(!random_number);
    let mut look = |s: &S| {
        CLOSED.store(true, Ordering::Relaxed);
        protect(page as usize, PROT_NONE);
        // At hand when the call returns: to fetch the address then would take a register,
        // likely the one that the call returns something in.
        let at = black_box(page);
        if calling.get() {
            call(s);
        }
        // SAFETY: the page is ours. Reading it fails, and succeeds when the handler has
        // returned.
        unsafe { at.read_volatile() };
    };
    let mut without = Vec::new();
    if random_number {
        // The same function both times, so that everything has the same place on the stack.
        without = left_behind(secrets, &mut look);
        let one = without.iter().all(|w| {
            let [a, b] = &w.bytes;
            w.depth == without[0].depth && (a[..4] == b[..4] || a[4..] == b[4..])
        });
        assert!(one, "more than a random number differs without the call");
        calling.set(true);
    }
    let mut left = left_behind(secrets, &mut look);
    left.retain(|l| without.iter().all(|w| w.depth != l.depth));
    for number in [SIGSEGV, SIGBUS] {
        // SAFETY: as it was before, but for what Rust itself has there to say that a stack
        // was too small.
        unsafe { signal(number, SIG_DFL) };
    }
    // SAFETY: allocated above with this layout, and it may be written again.
    unsafe { dealloc(page, PAGE) };
    left
}
