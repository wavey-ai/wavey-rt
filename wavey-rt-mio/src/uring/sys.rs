//! Kernel ABI for `io_uring`: structs, constants, the three raw syscalls and
//! an RAII `mmap` wrapper. Layouts follow `include/uapi/linux/io_uring.h`.
//!
//! Hand-rolled over C's `syscall` (no `liburing`, no `io-uring` crate): the
//! ring in the parent module writes each 64-byte SQE in one store and owns
//! every pointer the kernel sees.

use crate::os::libc;
use std::io;
use std::os::fd::RawFd;

// ---- opcodes -------------------------------------------------------------
pub const OP_POLL_ADD: u8 = 6;
pub const OP_SENDMSG: u8 = 9;
pub const OP_RECVMSG: u8 = 10;
pub const OP_ASYNC_CANCEL: u8 = 14;
pub const OP_SEND: u8 = 26;
pub const OP_RECV: u8 = 27;
pub const OP_PROVIDE_BUFFERS: u8 = 31;

// ---- sqe->flags ----------------------------------------------------------
pub const IOSQE_FIXED_FILE: u8 = 1 << 0;
pub const IOSQE_BUFFER_SELECT: u8 = 1 << 5;
pub const IOSQE_CQE_SKIP_SUCCESS: u8 = 1 << 6;

// ---- sqe->ioprio for send/recv -------------------------------------------
pub const RECV_MULTISHOT: u16 = 1 << 1;

// ---- sqe->len for POLL_ADD ----------------------------------------------
pub const POLL_ADD_MULTI: u32 = 1 << 0;

// ---- sqe->cancel_flags ---------------------------------------------------
pub const ASYNC_CANCEL_ALL: u32 = 1 << 0;
pub const ASYNC_CANCEL_ANY: u32 = 1 << 2;

// ---- cqe->flags ----------------------------------------------------------
pub const CQE_F_BUFFER: u32 = 1 << 0;
pub const CQE_F_MORE: u32 = 1 << 1;
/// More messages follow in the same buffer (`PBUF_RING_INC`).
pub const CQE_F_BUF_MORE: u32 = 1 << 4;
pub const CQE_BUFFER_SHIFT: u32 = 16;

// ---- io_uring_setup flags ------------------------------------------------
pub const SETUP_CQSIZE: u32 = 1 << 3;
pub const SETUP_CLAMP: u32 = 1 << 4;
pub const SETUP_R_DISABLED: u32 = 1 << 6;
pub const SETUP_SUBMIT_ALL: u32 = 1 << 7;
pub const SETUP_COOP_TASKRUN: u32 = 1 << 8;
pub const SETUP_TASKRUN_FLAG: u32 = 1 << 9;
pub const SETUP_SINGLE_ISSUER: u32 = 1 << 12;
pub const SETUP_DEFER_TASKRUN: u32 = 1 << 13;
pub const SETUP_NO_SQARRAY: u32 = 1 << 16;

// ---- io_uring_params.features -------------------------------------------
pub const FEAT_SINGLE_MMAP: u32 = 1 << 0;
pub const FEAT_NODROP: u32 = 1 << 1;
pub const FEAT_EXT_ARG: u32 = 1 << 8;
pub const FEAT_CQE_SKIP: u32 = 1 << 11;
/// Linux 6.12, the release that also brought `ENTER_ABS_TIMER`.
pub const FEAT_MIN_TIMEOUT: u32 = 1 << 15;

// ---- io_uring_enter flags ------------------------------------------------
pub const ENTER_GETEVENTS: u32 = 1 << 0;
pub const ENTER_EXT_ARG: u32 = 1 << 3;
pub const ENTER_REGISTERED_RING: u32 = 1 << 4;
/// The `ENTER_EXT_ARG` timespec is a point on `CLOCK_MONOTONIC` (6.12+).
pub const ENTER_ABS_TIMER: u32 = 1 << 5;

// ---- sq ring flags -------------------------------------------------------
pub const SQ_CQ_OVERFLOW: u32 = 1 << 1;
pub const SQ_TASKRUN: u32 = 1 << 2;

// ---- io_uring_register opcodes ------------------------------------------
pub const REGISTER_FILES: u32 = 2;
pub const UNREGISTER_FILES: u32 = 3;
pub const REGISTER_FILES_UPDATE: u32 = 6;
pub const REGISTER_PROBE: u32 = 8;
pub const REGISTER_ENABLE_RINGS: u32 = 12;
pub const REGISTER_FILES2: u32 = 13;
pub const REGISTER_RING_FDS: u32 = 20;
pub const UNREGISTER_RING_FDS: u32 = 21;
pub const REGISTER_PBUF_RING: u32 = 22;

/// `io_uring_buf_reg.flags`: a buffer is used up bit by bit (6.12+).
pub const PBUF_RING_INC: u16 = 1 << 1;

pub const RSRC_REGISTER_SPARSE: u32 = 1 << 0;
pub const PROBE_OP_SUPPORTED: u16 = 1 << 0;

// ---- mmap offsets --------------------------------------------------------
pub const OFF_SQ_RING: i64 = 0;
pub const OFF_SQES: i64 = 0x1000_0000;

// ---- UDP -----------------------------------------------------------------
pub const SOL_UDP: i32 = 17;
pub const UDP_SEGMENT: i32 = 103;
pub const UDP_GRO: i32 = 104;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SqOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub flags: u32,
    pub dropped: u32,
    pub array: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct CqOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub overflow: u32,
    pub cqes: u32,
    pub flags: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

/// `struct io_uring_params` (120 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Params {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: SqOffsets,
    pub cq_off: CqOffsets,
}

/// `struct io_uring_sqe` (64 bytes). Unions are flattened to the widest
/// member; the comments name the members this module uses.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Sqe {
    pub opcode: u8,
    pub flags: u8,
    /// `ioprio`: send/recv flags (`RECV_MULTISHOT`).
    pub ioprio: u16,
    pub fd: i32,
    /// `off` / `addr2` (destination sockaddr for `OP_SEND`, first buffer id
    /// for `OP_PROVIDE_BUFFERS`).
    pub off: u64,
    pub addr: u64,
    pub len: u32,
    /// `msg_flags` / `poll32_events` / `cancel_flags`.
    pub op_flags: u32,
    pub user_data: u64,
    /// `buf_index` / `buf_group`.
    pub buf_group: u16,
    pub personality: u16,
    /// `file_index`, or `{ u16 addr_len; u16 __pad3 }` for `OP_SEND`.
    pub addr_len: u32,
    pub addr3: u64,
    pub pad2: u64,
}

/// `struct io_uring_cqe` (16 bytes; `CQE32` is never enabled).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Cqe {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
}

/// `struct io_uring_getevents_arg` (`IORING_ENTER_EXT_ARG`).
#[repr(C)]
pub struct GetEventsArg {
    pub sigmask: u64,
    pub sigmask_sz: u32,
    /// `min_wait_usec` on 6.12+; always 0 here (see the module docs).
    pub pad: u32,
    pub ts: u64,
}

/// `struct __kernel_timespec`.
#[repr(C)]
pub struct KernelTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// `struct io_uring_buf_reg` (`IORING_REGISTER_PBUF_RING`).
#[repr(C)]
#[derive(Default)]
pub struct BufReg {
    pub ring_addr: u64,
    pub ring_entries: u32,
    pub bgid: u16,
    pub flags: u16,
    pub resv: [u64; 3],
}

/// `struct io_uring_buf`: one entry of a provided-buffer ring. The ring's
/// `tail` (`u16`) overlays `resv` of entry 0, i.e. byte offset 14.
#[repr(C)]
pub struct BufEntry {
    pub addr: u64,
    pub len: u32,
    pub bid: u16,
    pub resv: u16,
}
pub const BUF_RING_TAIL_OFF: usize = 14;

/// `struct io_uring_rsrc_register` (`IORING_REGISTER_FILES2`).
#[repr(C)]
#[derive(Default)]
pub struct RsrcRegister {
    pub nr: u32,
    pub flags: u32,
    pub resv2: u64,
    pub data: u64,
    pub tags: u64,
}

/// `struct io_uring_files_update` / `struct io_uring_rsrc_update`.
#[repr(C)]
#[derive(Default)]
pub struct RsrcUpdate {
    pub offset: u32,
    pub resv: u32,
    pub data: u64,
}

/// `struct io_uring_probe` with room for every opcode.
#[repr(C)]
pub struct Probe {
    pub last_op: u8,
    pub ops_len: u8,
    pub resv: u16,
    pub resv2: [u32; 3],
    pub ops: [ProbeOp; 256],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProbeOp {
    pub op: u8,
    pub resv: u8,
    pub flags: u16,
    pub resv2: u32,
}

const _: () = {
    assert!(std::mem::size_of::<Params>() == 120);
    assert!(std::mem::size_of::<Sqe>() == 64);
    assert!(std::mem::size_of::<Cqe>() == 16);
    assert!(std::mem::size_of::<GetEventsArg>() == 24);
    assert!(std::mem::size_of::<BufReg>() == 40);
    assert!(std::mem::size_of::<BufEntry>() == 16);
    assert!(std::mem::size_of::<RsrcRegister>() == 32);
    assert!(std::mem::size_of::<RsrcUpdate>() == 16);
    assert!(std::mem::size_of::<Probe>() == 16 + 256 * 8);
};

#[inline]
fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// `io_uring_setup(2)`. Returns the ring fd or `-errno`.
pub fn setup(entries: u32, p: &mut Params) -> i32 {
    // SAFETY: `p` is a valid, writable `io_uring_params` for the call.
    let rc = unsafe { libc::syscall(libc::SYS_io_uring_setup, entries, p as *mut Params) };
    if rc < 0 {
        -errno()
    } else {
        rc as i32
    }
}

/// `io_uring_enter(2)`. Returns the syscall result or `-errno`.
///
/// # Safety
/// `arg` must be null (with `argsz == 0`) or point to a `GetEventsArg` whose
/// `ts` is null or a live `KernelTimespec`, both valid for the whole call.
/// Every SQE the kernel will consume must reference memory that stays valid
/// for as long as the operation it describes can run.
#[inline]
pub unsafe fn enter(
    fd: u32,
    to_submit: u32,
    min_complete: u32,
    flags: u32,
    arg: *const GetEventsArg,
    argsz: usize,
) -> i32 {
    let rc = libc::syscall(
        libc::SYS_io_uring_enter,
        fd,
        to_submit,
        min_complete,
        flags,
        arg,
        argsz,
    );
    if rc < 0 {
        -errno()
    } else {
        rc as i32
    }
}

/// `io_uring_register(2)`. Returns the syscall result or `-errno`.
///
/// # Safety
/// `arg` must satisfy the contract of `opcode` (a valid pointer to
/// `nr_args` items of the opcode's argument type, or null where allowed).
pub unsafe fn register(fd: RawFd, opcode: u32, arg: *const libc::c_void, nr_args: u32) -> i32 {
    let rc = libc::syscall(libc::SYS_io_uring_register, fd, opcode, arg, nr_args);
    if rc < 0 {
        -errno()
    } else {
        rc as i32
    }
}

/// An owned `mmap` region, unmapped on drop.
pub struct Mmap {
    ptr: *mut u8,
    len: usize,
}

impl Mmap {
    /// Private, zero-filled, page-aligned anonymous memory. Pages become
    /// resident only when first touched.
    pub fn anon(len: usize) -> io::Result<Mmap> {
        let len = len.max(1);
        // SAFETY: a fresh anonymous mapping; no existing memory is affected.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap {
            ptr: p.cast(),
            len,
        })
    }

    /// Maps one of the ring regions (`OFF_SQ_RING`, `OFF_CQ_RING`, `OFF_SQES`).
    pub fn ring(fd: RawFd, len: usize, offset: i64) -> io::Result<Mmap> {
        // SAFETY: a fresh shared mapping of kernel-owned ring memory; the
        // kernel validates `fd`, `len` and `offset`.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap {
            ptr: p.cast(),
            len,
        })
    }

    /// No huge pages here: the first byte used would make 2 MiB resident.
    pub fn small_pages(&self) {
        // SAFETY: advice about a mapping this value owns. (A kernel without
        // huge pages refuses it, which is as good.)
        unsafe { libc::madvise(self.ptr.cast(), self.len, libc::MADV_NOHUGEPAGE) };
    }

    #[inline]
    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// Gives the mapping up without unmapping it (used when the kernel may
    /// still write into it after the ring is closed).
    pub fn leak(self) {
        std::mem::forget(self);
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: `ptr..ptr+len` is a mapping this value owns exclusively.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}
