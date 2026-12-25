//! `crypto_bench`: micro-benchmark of the crypto paths exactly as the session
//! and the engine call them, through the public `wavey_rt_core` API only.
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example crypto_bench
//! crypto_bench aead | hs | all        (default: all)
//! crypto_bench aead 256,384,512       (payload sizes to measure; default 48,188,512,1316,1448)
//! crypto_bench count seal 1316 100000 (exactly that many calls and nothing else, for an
//!                                      instruction counter; also `seal_into`, `open`, `open_into`)
//! crypto_bench count generate 0 10000 (the same for the handshake: also `encapsulate`,
//!                                      `decapsulate`, and `handshake`, which is all three)
//! ```
//!
//! `WAVEY_RT_AEAD=<kernel>` selects the AES-256-GCM kernel (see
//! `wavey_rt_core::crypto::aead_kernel`); the header line prints the one in use.
//!
//! Each line is `name <TAB> min_ns <TAB> median_ns` over `REPS` repetitions, so
//! the output of several interleaved runs of different builds can be reduced
//! with a per-line minimum. The machine clock is the only dependency.
use std::hint::black_box;
use std::time::Instant;
use wavey_rt_core::crypto::{
    hybrid_encapsulate, EphemeralKeypair, HybridKeypair, SessionCrypto, AEAD_TAG_LEN,
};
use wavey_rt_core::CookieKey;

fn bench<F: FnMut(u32)>(name: &str, iters: u32, reps: u32, mut f: F) {
    let mut all = Vec::with_capacity(reps as usize);
    for _ in 0..reps {
        let t = Instant::now();
        for i in 0..iters {
            f(i);
        }
        all.push(t.elapsed().as_nanos() as f64 / f64::from(iters));
    }
    all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("{name}\t{:.1}\t{:.1}", all[0], all[all.len() / 2]);
}

fn aead(plen: usize, iters: u32, reps: u32) {
    let (k1, k2) = ([0x11u8; 32], [0x22u8; 32]);
    let tx = SessionCrypto::from_keys(k1, k2);
    let rx = SessionCrypto::from_keys(k2, k1);
    let mut aad = [0u8; 24];
    for (i, b) in aad.iter_mut().enumerate() {
        *b = i as u8 ^ 0x5a;
    }
    let plain: Vec<u8> = (0..plen).map(|i| (i * 131 + 7) as u8).collect();
    let conn = 0xDEAD_BEEFu32;

    let mut out = vec![0u8; plen + AEAD_TAG_LEN];
    bench(&format!("aead {plen:>4} B seal encrypt_into"), iters, reps, |i| {
        let tag = tx.encrypt_into(conn, i, 0, black_box(&aad), black_box(&plain), &mut out[..plen]);
        out[plen..].copy_from_slice(&tag);
        black_box(&out);
    });
    let mut buf = plain.clone();
    bench(&format!("aead {plen:>4} B seal encrypt_in_place"), iters, reps, |i| {
        black_box(tx.encrypt_in_place(conn, i, 0, black_box(&aad), black_box(&mut buf[..])));
    });

    let mut ct = vec![0u8; plen];
    let tag = tx.encrypt_into(conn, 7, 0, &aad, &plain, &mut ct);
    let mut dst = vec![0u8; plen];
    bench(&format!("aead {plen:>4} B open decrypt_into"), iters, reps, |_| {
        let ok = rx.decrypt_into(conn, 7, 0, black_box(&aad), black_box(&ct), &mut dst, &tag);
        assert!(ok);
        black_box(&dst);
    });
    assert_eq!(dst, plain);
    // In-place open consumes the ciphertext, so each iteration pays one copy
    // to restore it (as the engine pays one copy from the socket buffer).
    let mut work = ct.clone();
    bench(&format!("aead {plen:>4} B open copy+decrypt_in_place"), iters, reps, |_| {
        work.copy_from_slice(black_box(&ct));
        let ok = rx.decrypt_in_place(conn, 7, 0, black_box(&aad), &mut work, &tag);
        assert!(ok);
        black_box(&work);
    });
}

/// Exactly `count` calls of one AEAD operation on a `plen`-byte payload with
/// the wire's 24 bytes of AAD: run it under an instruction counter with two
/// different counts and divide the difference.
fn count_ops(op: &str, plen: usize, count: u64) {
    if ["generate", "encapsulate", "decapsulate", "handshake"].contains(&op) {
        return count_handshakes(op, count);
    }
    let (k1, k2) = ([0x11u8; 32], [0x22u8; 32]);
    let tx = SessionCrypto::from_keys(k1, k2);
    let rx = SessionCrypto::from_keys(k2, k1);
    let aad = [0x5au8; 24];
    let plain: Vec<u8> = (0..plen).map(|i| (i * 131 + 7) as u8).collect();
    let mut ct = vec![0u8; plen];
    let tag = tx.encrypt_into(1, 7, 0, &aad, &plain, &mut ct);
    let mut out = vec![0u8; plen];
    let mut buf = plain.clone();
    let mut tags = 0u64;
    for i in 0..count {
        match op {
            "seal" => {
                tags ^= u64::from(tx.encrypt_in_place(1, i as u32, 0, black_box(&aad), &mut buf)[0]);
            }
            "seal_into" => {
                let t = tx.encrypt_into(1, i as u32, 0, black_box(&aad), black_box(&plain), &mut out);
                tags ^= u64::from(t[0]);
            }
            "open_into" => {
                assert!(rx.decrypt_into(1, 7, 0, black_box(&aad), black_box(&ct), &mut out, &tag));
            }
            "open" => {
                // Decrypting in place consumes the ciphertext; sealing the
                // result with the same sequence number gives it back, so an
                // `open` count includes one seal per call (subtract `seal`).
                assert!(rx.decrypt_in_place(1, 7, 0, black_box(&aad), &mut ct, &tag));
                let t = tx.encrypt_in_place(1, 7, 0, &aad, &mut ct);
                assert_eq!(t, tag);
            }
            other => panic!(
                "unknown operation {other}: seal, seal_into, open, open_into, \
                 generate, encapsulate, decapsulate, handshake"
            ),
        }
    }
    black_box((tags, &out, &buf));
}

/// Exactly `count` calls of one step of the hybrid handshake, or of all three.
/// Keys are random and ML-KEM samples its matrix by rejection, so the count per
/// call is an average: use thousands of calls.
fn count_handshakes(op: &str, count: u64) {
    let kp = HybridKeypair::generate();
    let (cx, ek) = (kp.x25519_public_bytes(), kp.mlkem_ek_bytes());
    let (sx, ct, _) = hybrid_encapsulate(&cx, &ek, None).unwrap();
    for _ in 0..count {
        match op {
            "generate" => drop(black_box(HybridKeypair::generate())),
            "encapsulate" => {
                black_box(hybrid_encapsulate(black_box(&cx), black_box(&ek), None).unwrap());
            }
            "decapsulate" => {
                black_box(kp.decapsulate(black_box(&sx), black_box(&ct), None).unwrap());
            }
            _ => {
                let kp = HybridKeypair::generate();
                let (cx, ek) = (kp.x25519_public_bytes(), kp.mlkem_ek_bytes());
                let (sx, ct, server) = hybrid_encapsulate(&cx, &ek, None).unwrap();
                black_box((server, kp.decapsulate(&sx, &ct, None).unwrap()));
            }
        }
    }
}

fn handshake(iters: u32, reps: u32) {
    bench("hs client HybridKeypair::generate", iters, reps, |_| {
        black_box(HybridKeypair::generate());
    });
    let kp = HybridKeypair::generate();
    let cx = kp.x25519_public_bytes();
    let cek = kp.mlkem_ek_bytes();
    bench("hs client mlkem_ek_bytes (per hello send)", iters * 16, reps, |_| {
        black_box(black_box(&kp).mlkem_ek_bytes());
    });
    bench("hs server hybrid_encapsulate (per ClientHello)", iters, reps, |_| {
        black_box(hybrid_encapsulate(black_box(&cx), black_box(&cek), None).unwrap());
    });
    let (sx, ct, _sc) = hybrid_encapsulate(&cx, &cek, None).unwrap();
    bench(
        "hs client decapsulate (per ServerHello)",
        iters,
        reps,
        |_| {
            black_box(
                kp.decapsulate(black_box(&sx), black_box(&ct), None)
                    .unwrap(),
            );
        },
    );
    bench(
        "hs full 1-RTT (generate + encapsulate + decapsulate)",
        iters,
        reps,
        |_| {
            let kp = HybridKeypair::generate();
            let (sx, ct, s) =
                hybrid_encapsulate(&kp.x25519_public_bytes(), &kp.mlkem_ek_bytes(), None).unwrap();
            let c = kp.decapsulate(&sx, &ct, None).unwrap();
            black_box((s, c));
        },
    );
    let key = CookieKey::from_bytes([0x33; 32]);
    let peer = "192.0.2.1:4433".parse().unwrap();
    bench("hs server CookieKey::compute", iters * 16, reps, |_| {
        black_box(key.compute(black_box(peer), black_box(&cx), 77));
    });
    let cookie = key.compute(peer, &cx, 77);
    bench("hs server CookieKey::verify", iters * 16, reps, |_| {
        assert!(key.verify(black_box(peer), black_box(&cx), 77, &cookie));
    });
    let (tx, rx) = (
        SessionCrypto::from_keys([1; 32], [2; 32]),
        SessionCrypto::from_keys([2; 32], [1; 32]),
    );
    let hello = [0x5A; 1200];
    bench(
        "hs SessionCrypto::sign_hello (1200 B)",
        iters * 16,
        reps,
        |_| {
            black_box(tx.sign_hello(black_box(&hello)));
        },
    );
    let tag = tx.sign_hello(&hello);
    bench(
        "hs SessionCrypto::verify_hello (1200 B)",
        iters * 16,
        reps,
        |_| {
            assert!(rx.verify_hello(black_box(&hello), &tag));
        },
    );
    bench("hs EphemeralKeypair::generate", iters, reps, |_| {
        black_box(EphemeralKeypair::generate());
    });
    let (a, b) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
    let bp = b.public_bytes();
    bench("hs EphemeralKeypair::derive_session", iters, reps, |_| {
        black_box(a.derive_session(black_box(&bp), None, true));
    });
    bench("hs SessionCrypto::from_keys", iters * 16, reps, |i| {
        let mut k = [0x33u8; 32];
        k[0] = i as u8;
        black_box(SessionCrypto::from_keys(black_box(k), black_box([0x44u8; 32])));
    });
    let sc = SessionCrypto::from_keys([1; 32], [2; 32]);
    bench("hs SessionCrypto::clone + drop", iters * 64, reps, |_| {
        black_box(black_box(&sc).clone());
    });
    // What the engine does per accepted connection: clone the listener's
    // config (crypto included), build the session, later drop it.
    let cfg = wavey_rt_core::SessionConfig {
        crypto: Some(sc.clone()),
        ..Default::default()
    };
    bench("hs SessionConfig::clone + drop (with crypto)", iters * 64, reps, |_| {
        black_box(black_box(&cfg).clone());
    });
}

fn main() {
    let what = std::env::args().nth(1).unwrap_or_else(|| "all".into());
    if what == "count" {
        let arg = |n: usize| std::env::args().nth(n).expect("count <op> <payload bytes> <calls>");
        count_ops(&arg(2), arg(3).parse().expect("payload bytes"), arg(4).parse().expect("calls"));
        return;
    }
    println!(
        "# arch={} aead={} kernel={} size_of: SessionCrypto {} B, HybridKeypair {} B, EphemeralKeypair {} B, Session {} B, SessionConfig {} B",
        std::env::consts::ARCH,
        wavey_rt_core::crypto::AEAD_BACKEND,
        wavey_rt_core::crypto::aead_kernel(),
        std::mem::size_of::<SessionCrypto>(),
        std::mem::size_of::<HybridKeypair>(),
        std::mem::size_of::<EphemeralKeypair>(),
        std::mem::size_of::<wavey_rt_core::Session>(),
        std::mem::size_of::<wavey_rt_core::SessionConfig>(),
    );
    #[cfg(target_arch = "x86_64")]
    println!(
        "# x86_64 cpu: aes={} pclmulqdq={} avx2={} vaes={} vpclmulqdq={} bmi2={} adx={} avx512f={}",
        std::is_x86_feature_detected!("aes"),
        std::is_x86_feature_detected!("pclmulqdq"),
        std::is_x86_feature_detected!("avx2"),
        std::is_x86_feature_detected!("vaes"),
        std::is_x86_feature_detected!("vpclmulqdq"),
        std::is_x86_feature_detected!("bmi2"),
        std::is_x86_feature_detected!("adx"),
        std::is_x86_feature_detected!("avx512f"),
    );
    if what == "aead" || what == "all" {
        let sizes: Vec<usize> = std::env::args()
            .nth(2)
            .map(|s| s.split(',').map(|v| v.parse().expect("payload size")).collect())
            .unwrap_or_else(|| vec![48, 188, 512, 1316, 1448]);
        for plen in sizes {
            // About 30 ms per repetition at any size.
            let iters = (120_000_000 / (plen as u32 + 250)).clamp(20_000, 400_000);
            aead(plen, iters, 15);
        }
    }
    if what == "hs" || what == "all" {
        // Short repetitions (about 0.1 s each at most) so that some of them
        // land in a quiet moment on a shared machine.
        handshake(300, 21);
    }
}
