//! First use from many threads at once, and level changes while other threads
//! are inside kernels. A single test: it has to own the process.

mod common;
use common::{slow_sum, Rng};
use gf256_simd::*;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Barrier;

/// Ends the workers however the test ends: a failed assertion must not leave
/// them running, as the scope would then wait for them forever.
struct StopOnDrop<'a>(&'a AtomicBool);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

#[test]
fn racing_first_use_and_level_changes() {
    let mut rng = Rng(0xBE54_66CF_34E9_0C6C);
    let bufs: Vec<Vec<u8>> = (0..24).map(|_| rng.bytes(1316)).collect();
    let srcs: Vec<&[u8]> = bufs.iter().map(|b| &b[..]).collect();
    let coeffs = rng.bytes(24);
    let want = slow_sum(&[0; 1316], &srcs, &coeffs);
    let start = Barrier::new(8);
    let stop = AtomicBool::new(false);

    assert!(!level_resolved());
    std::thread::scope(|s| {
        let _stop = StopOnDrop(&stop);
        for _ in 0..8 {
            s.spawn(|| {
                let mut d = [0u8; 1316];
                start.wait();
                mul_sum_copy(&mut d, &srcs, &coeffs);
                assert!(d == *want);
                assert!(level_resolved());
                while !stop.load(SeqCst) {
                    d.fill(0xEE);
                    mul_sum_copy(&mut d, &srcs, &coeffs);
                    assert!(d == *want);
                }
            });
        }
        let rounds = if cfg!(miri) { 2 } else { 2000 };
        for _ in 0..rounds {
            for lv in supported_levels() {
                assert!(set_level(lv), "{lv:?}");
            }
        }
    });
}
