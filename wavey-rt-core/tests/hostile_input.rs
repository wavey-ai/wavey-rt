//! A few seconds of inputs that break the rules: see `support/hostile_input.rs` for
//! what they are and what has to hold, and `tools/hostile-input` for hours of them.

#[path = "support/hostile.rs"]
mod hostile;
#[path = "support/hostile_input.rs"]
mod hostile_input;

use hostile_input::{Layer, LAYERS};

#[global_allocator]
static ALLOC: hostile::Counting = hostile::Counting;

/// `n` inputs of up to `len` bytes, always the same ones.
fn run(name: &str, n: u64, len: usize) {
    let layer: Layer = LAYERS.iter().find(|l| l.0 == name).unwrap().1;
    let mut packets = 0;
    for seed in 0..n {
        let len = len * (1 + seed as usize % 8) / 8;
        let data = hostile::noise(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), len);
        let run = std::panic::catch_unwind(|| layer(&data, &mut None));
        packets += run.unwrap_or_else(|_| panic!("{name}, input {seed}")).datagrams;
    }
    println!("{name}: {n} inputs, {packets} datagrams");
}

#[test]
fn any_bytes_are_read_as_what_they_are() {
    run("parser", 2_000, 700);
}

#[test]
fn a_session_stands_whatever_its_peer_and_strangers_send() {
    run("session", 300, 1_600);
}

#[test]
fn a_session_recovers_from_a_hostile_network() {
    run("middle", 12, 1_200);
}

#[test]
fn a_session_does_not_notice_what_a_stranger_adds() {
    run("inject", 12, 1_600);
}
