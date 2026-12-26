//! Random secret keys and u-coordinates, with what this crate makes of them, for a
//! comparison with another implementation: see `tools/openssl.py`.
//!
//!     cargo run --release --example pairs <count> <seed>
//!
//! One line for each: secret, u, public key, shared secret (or `zero`), in hex. Every
//! kernel that the processor has gives the same, for the public key and for the
//! ladder, or this stops. The u are of three
//! kinds in turn: a public key, 32 random bytes (on the curve or on its twist), and
//! 32 random bytes with the top bit set.

use std::io::Write;
use x25519_simd::kernel::{self, shared_secret, Kernel};
use x25519_simd::public_key;

fn next(state: &mut u64) -> u64 {
    // splitmix64
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn random(state: &mut u64) -> [u8; 32] {
    let mut out = [0; 32];
    for chunk in out.chunks_mut(8) {
        chunk.copy_from_slice(&next(state).to_le_bytes());
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let count: u64 = args.next().expect("count").parse().expect("a number");
    let mut state: u64 = args.next().expect("seed").parse().expect("a number");
    let kernels = Kernel::available();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for i in 0..count {
        let secret = random(&mut state);
        let u = match i % 3 {
            0 => {
                let mut u = [0; 32];
                public_key(&random(&mut state), &mut u);
                u
            }
            1 => random(&mut state),
            _ => {
                let mut u = random(&mut state);
                u[31] |= 0x80;
                u
            }
        };
        let mut public = [0; 32];
        public_key(&secret, &mut public);
        let mut first: Option<([u8; 32], bool)> = None;
        for kernel in &kernels {
            let mut by_kernel = [0; 32];
            kernel::public_key(*kernel, &secret, &mut by_kernel);
            assert_eq!(by_kernel, public, "{kernel:?} {}", hex(&secret));
            let mut shared = [0; 32];
            let zero = shared_secret(*kernel, &secret, &u, &mut shared).is_err();
            match first {
                None => first = Some((shared, zero)),
                Some(f) => assert_eq!(f, (shared, zero), "{kernel:?} {}", hex(&secret)),
            }
        }
        let (shared, zero) = first.expect("a ladder");
        let shared = if zero {
            "zero".to_string()
        } else {
            hex(&shared)
        };
        writeln!(
            out,
            "{} {} {} {shared}",
            hex(&secret),
            hex(&u),
            hex(&public)
        )
        .expect("stdout");
    }
}
