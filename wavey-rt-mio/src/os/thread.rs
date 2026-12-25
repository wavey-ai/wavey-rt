//! The CPUs a thread may run on (Linux and Android).

#[cfg(any(target_os = "linux", target_os = "android"))]
pub use imp::{leave_the_io_core, CpuSet};

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use crate::os::{check, libc};
    use std::io;

    const BITS: usize = std::ffi::c_ulong::BITS as usize;
    /// As many CPUs as the C libraries' `cpu_set_t` has room for.
    const WORDS: usize = 1024 / BITS;

    /// A set of CPUs, by number.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct CpuSet([std::ffi::c_ulong; WORDS]);

    impl CpuSet {
        /// `None` when there can be no such CPU.
        pub fn one(cpu: usize) -> Option<Self> {
            let mut set = [0; WORDS];
            *set.get_mut(cpu / BITS)? = 1 << (cpu % BITS);
            Some(Self(set))
        }

        /// Those that thread `id` of this process may run on (0: the calling
        /// thread; the process id: its first thread).
        pub fn of(id: i32) -> io::Result<Self> {
            let mut set = [0; WORDS];
            // SAFETY: the mask is live and of the size passed.
            check(unsafe { libc::sched_getaffinity(id, size_of_val(&set), set.as_mut_ptr()) })?;
            Ok(Self(set))
        }

        /// Moves the calling thread to these CPUs.
        pub fn apply(&self) -> io::Result<()> {
            // SAFETY: the mask is live and of the size passed; the call
            // changes nothing but the calling thread.
            check(unsafe { libc::sched_setaffinity(0, size_of_val(&self.0), self.0.as_ptr()) })?;
            Ok(())
        }

        /// Lowest first.
        pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
            (0..WORDS * BITS).filter(|cpu| self.0[cpu / BITS] >> (cpu % BITS) & 1 != 0)
        }
    }

    /// A new thread has the core and the priority of the one that started
    /// it, here often an I/O thread with a core of its own. It must not
    /// compete with that one: this moves the calling thread to the CPUs the
    /// process started with (those of its first thread) and to the normal
    /// scheduling class. Where that is refused the thread stays as it is.
    pub fn leave_the_io_core() {
        if let Ok(cpus) = CpuSet::of(std::process::id() as i32) {
            let _ = cpus.apply();
        }
        let normal = libc::sched_param { sched_priority: 0 };
        // SAFETY: the parameter is live; the call changes nothing but the
        // calling thread.
        unsafe {
            libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_OTHER, &raw const normal);
        }
    }
}
