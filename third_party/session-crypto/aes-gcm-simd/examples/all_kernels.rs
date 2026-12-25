//! Seals and opens packets of the sizes wavey-rt sends, with every kernel this
//! CPU has, and prints what each kernel computed: a program that has all the
//! kernels in it, for `scripts/stack_moves.sh` to look at, and a quick check by
//! hand.
//!
//! ```text
//! cargo run --release -p aes-gcm-simd --example all_kernels
//! ```
use aes_gcm_simd::{Aes256Gcm, Kernel};

fn main() {
    println!("selected: {}", Kernel::selected());
    let key = [0x42; 32];
    let aad = [0x24; 24];
    for kernel in Kernel::all() {
        let Some(k) = Aes256Gcm::with_kernel(kernel, &key) else {
            println!("{kernel:24} not on this CPU");
            continue;
        };
        let mut digest = 0u64;
        for (n, len) in [0, 1, 48, 188, 512, 1316, 1448, 9000]
            .into_iter()
            .enumerate()
        {
            let mut nonce = [0; 12];
            nonce[11] = n as u8;
            let plain: Vec<u8> = (0..len).map(|i| (i * 131 + 7) as u8).collect();
            let mut sealed = vec![0; len];
            let tag = k.seal(nonce, &aad, &plain, &mut sealed);
            let mut buf = plain.clone();
            assert_eq!(k.seal_in_place(nonce, &aad, &mut buf), tag);
            let mut out = vec![0; len];
            k.open(nonce, &aad, &sealed, &mut out, &tag)
                .expect("genuine");
            k.open_in_place(nonce, &aad, &mut buf, &tag)
                .expect("genuine");
            assert!(out == plain && buf == plain);
            for b in sealed.iter().chain(&tag) {
                digest = (digest ^ u64::from(*b)).wrapping_mul(0x100_0000_01B3);
            }
        }
        println!(
            "{kernel:24} {digest:016x} (self-test {})",
            kernel.self_test()
        );
    }
}
