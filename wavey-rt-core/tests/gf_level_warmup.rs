//! The GF(256) kernel level is resolved when a decoder is built, not inside
//! the first repair.
//!
//! This file holds a single test on purpose: it has to be the first code in
//! its process to touch the kernels.

use wavey_rt_core::fec::{encode_repair, FecDecoder, SourceMeta};
use wavey_rt_core::gf256;

#[test]
fn building_a_decoder_resolves_the_kernel_level() {
    assert!(
        !gf256::level_resolved(),
        "nothing in this process has used the kernels yet"
    );
    let dec = FecDecoder::new();
    assert!(
        gf256::level_resolved(),
        "FecDecoder::new must leave no one-time work for the first repair"
    );
    assert_eq!(dec.heap_bytes(), 0, "and it still allocates nothing");

    let lv = gf256::level();
    assert!(lv.is_supported() && gf256::self_test(lv));

    // The first repair after that runs on the resolved level and is correct.
    let pays: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i ^ 0x5A; 100]).collect();
    let get = |s: u32| {
        pays.get(s as usize).map(|p| {
            (
                SourceMeta {
                    payload_len: 100,
                    frame_id: 1,
                    frag_idx: s as u16,
                    frag_count: 3,
                    timestamp_us: 7,
                    flags: 0,
                },
                p.as_slice(),
            )
        })
    };
    let mut out = [0u8; 200];
    let n = encode_repair(0, 3, 9, get, &mut out).expect("window is complete");
    let mut want = [0u8; 100];
    for (i, p) in pays.iter().enumerate() {
        let c = wavey_rt_core::fec::coeff_for(9, i as u16);
        for (w, &b) in want.iter_mut().zip(p) {
            *w ^= gf256::mul(b, c);
        }
    }
    assert_eq!(&out[n - 100..n], &want[..]);
    assert_eq!(gf256::level(), lv);
}
