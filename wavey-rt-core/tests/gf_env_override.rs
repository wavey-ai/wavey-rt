//! `WAVEY_RT_GF256` forces the GF(256) kernels for the whole process.
//!
//! One test in its own binary: the variable has to be set before the first
//! decoder is built, and the choice is made once per process.

use wavey_rt_core::fec::FecDecoder;
use wavey_rt_core::gf256::{level, level_resolved, Level};

#[test]
fn environment_variable_forces_the_portable_level() {
    // Nothing in this process has touched the kernels yet, and no other thread
    // of this binary reads the environment while it is set.
    std::env::set_var("WAVEY_RT_GF256", " scalar ");
    assert!(!level_resolved());
    let _ = FecDecoder::new();
    assert!(level_resolved());
    assert_eq!(level(), Level::Scalar);

    // The choice is made once: changing the variable afterwards does nothing.
    std::env::set_var("WAVEY_RT_GF256", "avx2");
    let _ = FecDecoder::new();
    assert_eq!(level(), Level::Scalar);
}
