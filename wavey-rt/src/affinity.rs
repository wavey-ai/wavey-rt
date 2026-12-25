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
    use wavey_rt_mio::os::thread::CpuSet;

    pub(super) fn pin(core: usize) -> io::Result<bool> {
        let core = CpuSet::one(core).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "core index out of range")
        })?;
        core.apply().map(|()| true)
    }

    pub(super) fn allowed() -> Option<Vec<usize>> {
        Some(CpuSet::of(0).ok()?.iter().collect())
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
