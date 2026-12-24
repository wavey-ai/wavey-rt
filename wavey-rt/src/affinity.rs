//! Optional CPU placement of I/O threads.

use std::io;

/// Pins the calling thread to CPU `core`.
///
/// Returns `Ok(true)` when the thread is pinned, `Ok(false)` where this
/// platform has no such call (everything but Linux and Android: macOS only
/// offers affinity hints), and an error when the kernel refuses (a core
/// outside the process's allowed set, for example in a container with a
/// cpuset).
pub fn pin_current_thread(core: usize) -> io::Result<bool> {
    imp::pin(core)
}

/// The CPUs the calling thread may run on, lowest first (`None` where the
/// platform does not say).
pub fn current_thread_cores() -> Option<Vec<usize>> {
    imp::allowed()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::io;

    /// glibc and musl `cpu_set_t`: 1,024 bits as an array of `unsigned
    /// long`, bit `cpu % BITS` of word `cpu / BITS`.
    const WORDS: usize = 1024 / usize::BITS as usize;

    extern "C" {
        // int sched_setaffinity(pid_t pid, size_t cpusetsize, const cpu_set_t *mask);
        fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const usize) -> i32;
        // int sched_getaffinity(pid_t pid, size_t cpusetsize, cpu_set_t *mask);
        fn sched_getaffinity(pid: i32, cpusetsize: usize, mask: *mut usize) -> i32;
    }

    pub(super) fn pin(core: usize) -> io::Result<bool> {
        if core >= WORDS * usize::BITS as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "core index out of range",
            ));
        }
        let mut set = [0usize; WORDS];
        set[core / usize::BITS as usize] |= 1 << (core % usize::BITS as usize);
        // SAFETY: `set` is a live, initialised buffer of the size passed,
        // laid out as the C library's cpu_set_t (an array of unsigned long,
        // which is `usize` on every Linux target); pid 0 names the calling
        // thread; the kernel only reads the mask.
        let rc = unsafe { sched_setaffinity(0, std::mem::size_of_val(&set), set.as_ptr()) };
        if rc == 0 {
            Ok(true)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn allowed() -> Option<Vec<usize>> {
        let mut set = [0usize; WORDS];
        // SAFETY: `set` is a live, writable buffer of the size passed; the
        // kernel writes at most that many bytes; pid 0 names the calling
        // thread.
        let rc = unsafe { sched_getaffinity(0, std::mem::size_of_val(&set), set.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        let bits = usize::BITS as usize;
        Some(
            (0..WORDS * bits)
                .filter(|&cpu| set[cpu / bits] & (1 << (cpu % bits)) != 0)
                .collect(),
        )
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod imp {
    use std::io;

    pub(super) fn pin(_core: usize) -> io::Result<bool> {
        Ok(false)
    }

    pub(super) fn allowed() -> Option<Vec<usize>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinning_moves_the_thread_to_the_core_asked_for() {
        // On its own thread: the pin must not leak into the test harness.
        std::thread::spawn(|| {
            let Some(allowed) = current_thread_cores() else {
                // No affinity call on this platform: a no-op that says so.
                assert!(!pin_current_thread(0).unwrap());
                return;
            };
            let target = *allowed.last().expect("at least one CPU");
            assert!(pin_current_thread(target).unwrap());
            assert_eq!(current_thread_cores().unwrap(), vec![target]);
            assert!(pin_current_thread(1 << 20).is_err());
        })
        .join()
        .unwrap();
    }
}
