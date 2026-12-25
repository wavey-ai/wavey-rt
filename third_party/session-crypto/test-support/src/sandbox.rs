//! Threads for which some system calls fail, as in a sandbox that forbids them or on a
//! kernel that has none: by a seccomp filter of their own. For x86-64 and AArch64 Linux;
//! QEMU's user mode has no such filters.

use std::ffi::{c_int, c_ulong};

/// No permission, which is what most sandboxes say.
pub const EPERM: u32 = 1;
/// An error of the device.
pub const EIO: u32 = 5;
/// May not be opened.
pub const EACCES: u32 = 13;
/// There is no such call.
pub const ENOSYS: u32 = 38;

/// The number of `getrandom`.
pub const GETRANDOM: u32 = if cfg!(target_arch = "x86_64") {
    318
} else {
    278
};
/// The numbers of `openat` and `open`, by which C libraries open files. AArch64 has only the
/// first.
pub const OPEN: [u32; 2] = if cfg!(target_arch = "x86_64") {
    [257, 2]
} else {
    [56, 56]
};

/// `struct sock_filter` and `struct sock_fprog` of <linux/filter.h>.
#[repr(C)]
struct Instruction {
    code: u16,
    if_true: u8,
    if_false: u8,
    k: u32,
}
#[repr(C)]
struct Program {
    len: u16,
    instructions: *const Instruction,
}

// SAFETY: as declared in <sys/prctl.h>.
unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
}

/// Runs `f` in a thread for which each system call in `denied` returns the error next to
/// it. Panics if `f` does.
pub fn with_denied<T: Send + 'static>(
    denied: &[(u32, u32)],
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let one = |code, if_false, k| Instruction {
        code,
        if_true: 0,
        if_false,
        k,
    };
    // Load the number of the call.
    let mut instructions = vec![one(0x20, 0, 0)];
    for &(number, error) in denied {
        // Pass over the next one if it is another call; return the error.
        instructions.push(one(0x15, 1, number));
        instructions.push(one(0x06, 0, 0x0005_0000 | error));
    }
    // Let it pass.
    instructions.push(one(0x06, 0, 0x7fff_0000));
    let thread = std::thread::spawn(move || {
        let program = Program {
            len: instructions.len() as u16,
            instructions: instructions.as_ptr(),
        };
        let zero: c_ulong = 0;
        // SAFETY: PR_SET_NO_NEW_PRIVS, and PR_SET_SECCOMP with a valid program. Both are
        // about this thread alone.
        unsafe {
            assert_eq!(prctl(38, 1 as c_ulong, zero, zero, zero), 0);
            assert_eq!(prctl(22, 2 as c_ulong, &raw const program), 0);
        }
        f()
    });
    match thread.join() {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
