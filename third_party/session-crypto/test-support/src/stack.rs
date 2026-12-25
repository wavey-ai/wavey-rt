//! A stack that can be read after something has run on it. For Linux and macOS
//! on 64-bit processors. From the tests of wavey-rt (`wavey-rt-core/tests/support/stack.rs`).

use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::ffi::c_void;
use std::hint::black_box;

/// `pthread_attr_t`: 56 bytes in glibc and musl on x86-64, 64 in glibc on
/// AArch64 and on macOS.
#[repr(C, align(16))]
struct Attr([u64; 8]);

type Start = extern "C" fn(*mut c_void) -> *mut c_void;

// SAFETY: as declared in <pthread.h>; a `pthread_t` is a word.
unsafe extern "C" {
    fn pthread_attr_init(attr: *mut Attr) -> i32;
    fn pthread_attr_setstack(attr: *mut Attr, base: *mut c_void, size: usize) -> i32;
    fn pthread_attr_destroy(attr: *mut Attr) -> i32;
    fn pthread_create(id: *mut usize, attr: *const Attr, f: Start, arg: *mut c_void) -> i32;
    fn pthread_join(id: usize, result: *mut *mut c_void) -> i32;
}

/// What the thread runs, and where the frame below was when it did.
struct Job<'a> {
    f: &'a mut dyn FnMut(),
    caller: usize,
    /// Which of the four positions a stack aligned to 16 bytes can have in a
    /// cache line: vectors on the stack may be aligned to as much.
    position: usize,
}

/// Runs the job well below the frames that the thread uses on its way out, so
/// that those do not overwrite what the job leaves.
#[inline(never)]
fn further_down<const PAD: usize>(job: &mut Job<'_>) {
    let mut pad = [0u8; PAD];
    job.caller = black_box(&mut pad).as_ptr() as usize;
    (job.f)();
    black_box(&mut pad);
}

extern "C" fn start(arg: *mut c_void) -> *mut c_void {
    // SAFETY: `arg` is the `Job` of `Stack::after`, which waits for this thread.
    let job = unsafe { &mut *arg.cast::<Job<'_>>() };
    const PAD: usize = 48 * 1024;
    match job.position % 4 {
        0 => further_down::<PAD>(job),
        1 => further_down::<{ PAD + 16 }>(job),
        2 => further_down::<{ PAD + 32 }>(job),
        _ => further_down::<{ PAD + 48 }>(job),
    }
    std::ptr::null_mut()
}

/// Memory that serves as a thread's stack and can be read as plain bytes once
/// the thread has ended.
pub struct Stack {
    base: *mut u8,
}

impl Stack {
    /// A multiple of every page size in use.
    const LAYOUT: Layout = match Layout::from_size_align(1024 * 1024, 64 * 1024) {
        Ok(layout) => layout,
        Err(_) => panic!(),
    };

    pub fn new() -> Self {
        // SAFETY: the size is not zero.
        let base = unsafe { alloc_zeroed(Self::LAYOUT) };
        if base.is_null() {
            handle_alloc_error(Self::LAYOUT);
        }
        Self { base }
    }

    /// The stack below the frame that calls `f`, lowest address first, after `f`
    /// has run on it. `f` must not panic. `position` is where in a cache line
    /// that frame is, modulo four.
    pub fn after(&mut self, position: usize, f: impl FnMut()) -> &[u8] {
        self.after_on(0, position, f)
    }

    /// The same on a stack that is not zeroed before, but filled with `paint`.
    pub fn after_on(&mut self, paint: u8, position: usize, mut f: impl FnMut()) -> &[u8] {
        let size = Self::LAYOUT.size();
        let mut job = Job {
            f: &mut f,
            caller: 0,
            position,
        };
        let (mut attr, mut id) = (Attr([0; 8]), 0usize);
        // SAFETY: the block is `size` bytes, aligned to a page, and has no other
        // user until the thread has been joined; `job` outlives the thread for
        // the same reason.
        unsafe {
            self.base.write_bytes(paint, size);
            assert_eq!(pthread_attr_init(&mut attr), 0);
            assert_eq!(pthread_attr_setstack(&mut attr, self.base.cast(), size), 0);
            let arg = (&raw mut job).cast();
            assert_eq!(pthread_create(&mut id, &attr, start, arg), 0);
            assert_eq!(pthread_join(id, std::ptr::null_mut()), 0);
            assert_eq!(pthread_attr_destroy(&mut attr), 0);
            std::slice::from_raw_parts(self.base, job.caller - self.base as usize)
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.base, Self::LAYOUT) }
    }
}
