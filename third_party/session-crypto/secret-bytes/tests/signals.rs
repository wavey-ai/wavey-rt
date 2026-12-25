//! A read of many megabytes, while signals arrive all the time: the kernel
//! returns early, or with EINTR, and every byte has to be there all the same.
#![cfg(all(target_os = "linux", target_pointer_width = "64", not(miri)))]

use secret_bytes::fill_random;
use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// SAFETY: as declared in <signal.h> and <pthread.h>; a `pthread_t` is a word.
unsafe extern "C" {
    fn signal(number: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn siginterrupt(number: c_int, on: c_int) -> c_int;
    fn pthread_self() -> usize;
    fn pthread_kill(thread: usize, number: c_int) -> c_int;
}
const SIGUSR1: c_int = 10;

static SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count(_: c_int) {
    SIGNALS.fetch_add(1, Ordering::Relaxed);
}

#[test]
fn signals_do_not_matter() {
    // SAFETY: the handler only adds to an atomic. System calls are interrupted
    // and not started again.
    let reader = unsafe {
        signal(SIGUSR1, count);
        assert_eq!(siginterrupt(SIGUSR1, 1), 0);
        pthread_self()
    };
    let mut bytes = vec![0u8; 80 << 20];
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                // SAFETY: the thread that reads waits for this one to end.
                assert_eq!(unsafe { pthread_kill(reader, SIGUSR1) }, 0);
                std::thread::sleep(std::time::Duration::from_micros(20));
            }
        });
        let result = fill_random(&mut bytes);
        done.store(true, Ordering::Relaxed);
        assert_eq!(result, Ok(()));
    });
    let signals = SIGNALS.load(Ordering::Relaxed);
    assert!(signals > 100, "only {signals} signals");
    // 64 zeroes in a row would be bytes that were left out.
    for (i, part) in bytes.chunks(64).enumerate() {
        assert!(part.iter().any(|b| *b != 0), "zeroes at {}", 64 * i);
    }
}
