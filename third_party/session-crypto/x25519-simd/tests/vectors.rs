//! RFC 7748 and Wycheproof, with every kernel that the processor has, for the ladder
//! and for the public key. Where the files come from is in `data/SOURCES.md`.

use test_support::{data, hex, rsp, Json};
use x25519_simd::kernel::{self, shared_secret, Kernel};
use x25519_simd::{public_key, AllZero};

#[test]
fn rfc7748_x25519() {
    let records = rsp::read(data!("rfc7748.rsp"));
    let mut n = 0;
    for r in records.iter().filter(|r| r.get("scalar").is_some()) {
        let (k, u, want) = (
            r.hex_array("scalar"),
            r.hex_array("u"),
            r.hex_array::<32>("output"),
        );
        for kernel in Kernel::available() {
            let mut out = [0; 32];
            shared_secret(kernel, &k, &u, &mut out).unwrap();
            assert_eq!(hex(&out), hex(&want), "{kernel:?}");
        }
        n += 1;
    }
    assert_eq!(n, 2);
}

#[test]
fn rfc7748_diffie_hellman() {
    let records = rsp::read(data!("rfc7748.rsp"));
    let r = records.iter().find(|r| r.get("shared").is_some()).unwrap();
    for side in ["alice", "bob"] {
        let private = r.hex_array(&format!("{side}_private"));
        let mut public = [0; 32];
        public_key(&private, &mut public);
        assert_eq!(hex(&public), r.str(&format!("{side}_public")));
        for kernel in Kernel::available() {
            let mut public = [0; 32];
            kernel::public_key(kernel, &private, &mut public);
            assert_eq!(hex(&public), r.str(&format!("{side}_public")), "{kernel:?}");
        }
    }
    for kernel in Kernel::available() {
        for (private, public) in [
            ("alice_private", "bob_public"),
            ("bob_private", "alice_public"),
        ] {
            let mut out = [0; 32];
            shared_secret(
                kernel,
                &r.hex_array(private),
                &r.hex_array(public),
                &mut out,
            )
            .unwrap();
            assert_eq!(hex(&out), r.str("shared"), "{kernel:?}");
        }
    }
}

/// k = u = 9, then (k, u) = (X25519(k, u), k).
fn iterate(kernel: Kernel, times: usize) -> [u8; 32] {
    let (mut k, mut u) = ([0u8; 32], [0u8; 32]);
    k[0] = 9;
    u[0] = 9;
    for _ in 0..times {
        let mut out = [0; 32];
        shared_secret(kernel, &k, &u, &mut out).unwrap();
        u = k;
        k = out;
    }
    k
}

fn iterated(kernel: Kernel, most: usize) {
    if !Kernel::available().contains(&kernel) {
        eprintln!("SKIPPED: no {kernel:?} here");
        return;
    }
    for r in rsp::read(data!("rfc7748.rsp")) {
        let Some(times) = r.get("iterations") else {
            continue;
        };
        let times = times.parse().unwrap();
        if times > most {
            eprintln!("SKIPPED: {times} iterations in a debug build");
            continue;
        }
        assert_eq!(
            hex(&iterate(kernel, times)),
            r.str("output"),
            "{kernel:?} {times}"
        );
    }
}

/// The million iterations take a minute in a debug build: release builds only.
const MOST: usize = if cfg!(debug_assertions) {
    1000
} else {
    1_000_000
};

#[test]
fn rfc7748_iterated_scalar() {
    iterated(Kernel::Scalar, MOST);
}

#[test]
fn rfc7748_iterated_avx2() {
    iterated(Kernel::Avx2, MOST);
}

#[test]
fn rfc7748_iterated_ifma() {
    iterated(Kernel::Ifma, MOST);
}

/// All of Wycheproof's tests: the result, all zero or not, and the public key of
/// each private key. "acceptable" here means that the result is what X25519 gives
/// but a protocol may refuse it: low order, non-canonical and twist points, which
/// RFC 7748 says to take as they are. Which of them come out all zero is said by
/// the expected value.
#[test]
fn wycheproof() {
    let file = Json::read(data!("wycheproof-x25519_test.json"));
    let (mut n, mut zero) = (0, 0);
    let mut nine = [0; 32];
    nine[0] = 9;
    for (group, test) in file.cases() {
        assert_eq!(group["curve"].str(), "curve25519");
        let id = test["tcId"].number::<u32>();
        let result = test["result"].str();
        assert!(
            result == "valid" || result == "acceptable",
            "{id}: {result}"
        );
        let (private, public) = (test["private"].hex_array(), test["public"].hex_array());
        let want = test["shared"].hex_array::<32>();
        let all_zero = want == [0; 32];
        for kernel in Kernel::available() {
            let mut out = [1; 32];
            let answer = shared_secret(kernel, &private, &public, &mut out);
            assert_eq!(hex(&out), hex(&want), "{id} {kernel:?}");
            assert_eq!(
                answer,
                if all_zero { Err(AllZero) } else { Ok(()) },
                "{id} {kernel:?}"
            );
            let mut by_ladder = [0; 32];
            shared_secret(kernel, &private, &nine, &mut by_ladder).unwrap();
            let mut fixed = [0; 32];
            kernel::public_key(kernel, &private, &mut fixed);
            assert_eq!(fixed, by_ladder, "{id} {kernel:?}");
            public_key(&private, &mut fixed);
            assert_eq!(fixed, by_ladder, "{id}");
        }
        n += 1;
        zero += usize::from(all_zero);
    }
    assert_eq!((n, zero), (518, 31));
}
