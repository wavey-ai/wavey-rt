//! A few seconds of engines on a hostile network: see `support/hostile_engine.rs` for
//! what has to hold, and `tools/hostile-input` for hours of it.
#![cfg(unix)]

#[path = "../../wavey-rt-core/tests/support/hostile.rs"]
mod hostile;
#[path = "support/hostile_engine.rs"]
mod hostile_engine;
#[path = "../../wavey-rt-core/tests/support/hostile_input.rs"]
mod hostile_input;

#[global_allocator]
static ALLOC: hostile::Counting = hostile::Counting;

#[test]
fn engines_recover_from_a_hostile_network() {
    let mut datagrams = 0;
    for seed in 0..24u64 {
        let len = 1_500 * (1 + seed as usize % 6) / 6;
        let data = hostile::noise(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), len);
        let run = std::panic::catch_unwind(|| hostile_engine::engines(&data, &mut None));
        datagrams += run.unwrap_or_else(|_| panic!("input {seed}")).datagrams;
    }
    println!("{datagrams} datagrams");
}
