//! NIST's vectors, with every engine that the processor can run. Where they come from
//! is in `data/SOURCES.md`.

use slh_dsa_simd::internal::{self, Kernel};
use slh_dsa_simd::{PublicKey, SigningKey, SECRET_KEY_LEN, SIGNATURE_LEN};
use test_support::{data, hex, rsp, Json};

/// Does something for each item, on eight threads: a hundred signatures for each
/// engine take a while.
fn for_each<T: Sync>(items: &[T], what: impl Fn(&T) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                while let Some(item) =
                    items.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    what(item);
                }
            });
        }
    });
}

/// What the internal functions sign for a test: M', in parts. The second is the
/// context, the last the message or its digest.
struct Message {
    prefix: Vec<u8>,
    context: Vec<u8>,
    oid: Vec<u8>,
    message: Vec<u8>,
}

impl Message {
    fn new(group: &Json, test: &Json) -> Self {
        let hashed = match group["preHash"].str() {
            "none" => {
                return Self {
                    prefix: vec![],
                    context: vec![],
                    oid: vec![],
                    message: test["message"].hex(),
                }
            }
            "pure" => false,
            "preHash" => true,
            other => panic!("{other}"),
        };
        let context = test["context"].hex();
        let (oid, message) = if hashed {
            (test["oid"].hex(), test["digest"].hex())
        } else {
            (vec![], test["message"].hex())
        };
        Self {
            prefix: vec![hashed.into(), context.len().try_into().unwrap()],
            context,
            oid,
            message,
        }
    }

    fn parts(&self) -> [&[u8]; 4] {
        [&self.prefix, &self.context, &self.oid, &self.message]
    }
}

#[test]
fn acvp_key_generation() {
    for path in [data!("acvp-keyGen.json"), data!("acvp-keyGen-tr1.json")] {
        let file = Json::read(path);
        let mut count = 0;
        for (_, test) in file.cases() {
            let seeds = ["skSeed", "skPrf", "pkSeed"].map(|n| test[n].hex_array::<16>());
            let expected: [u8; SECRET_KEY_LEN] = test["sk"].hex_array();
            for kernel in Kernel::all() {
                let mut root = [0; 16];
                internal::public_root(kernel, expected.first_chunk().unwrap(), &mut root);
                assert_eq!(root, expected[48..], "{kernel:?} {test:?}");
            }
            let key = SigningKey::from_seeds(&seeds[0], &seeds[1], &seeds[2]);
            let mut bytes = [0; SECRET_KEY_LEN];
            key.write_to(&mut bytes);
            assert_eq!(bytes, expected);
            assert_eq!(key.public_key().to_bytes(), test["pk"].hex_array());
            count += 1;
        }
        assert_eq!(count, 10, "{path}");
    }
}

fn signatures(path: &str) {
    let file = Json::read(path);
    let cases: Vec<_> = file.cases().collect();
    assert_eq!(cases.len(), 52, "{path}");
    let kinds = |name: &str, value: &str| {
        cases
            .iter()
            .filter(|(group, _)| group[name].str() == value)
            .count()
    };
    assert_eq!(kinds("preHash", "none"), 14);
    assert_eq!(kinds("preHash", "pure"), 14);
    assert_eq!(kinds("preHash", "preHash"), 24);
    for_each(&cases, |(group, test)| {
        let key: [u8; SECRET_KEY_LEN] = test["sk"].hex_array();
        let expected = test["signature"].hex();
        let message = Message::new(group, test);
        let deterministic = group["deterministic"].bool();
        let randomness = if deterministic {
            key[32..48].try_into().unwrap()
        } else {
            test["additionalRandomness"].hex_array()
        };
        let id = &test["tcId"];
        for kernel in Kernel::all() {
            let mut signature = [0; SIGNATURE_LEN];
            internal::sign(kernel, &key, &message.parts(), &randomness, &mut signature);
            assert!(signature == *expected, "{path} {id:?} {kernel:?}");
            let public = test["pk"].hex_array();
            assert!(internal::verify(
                kernel,
                &public,
                &message.parts(),
                &signature
            ));
        }
        if group["preHash"].str() == "pure" {
            let key = SigningKey::from_bytes(&key).unwrap();
            let mut signature = [0; SIGNATURE_LEN];
            key.sign_deterministic(&message.message, &message.context, &mut signature)
                .unwrap();
            assert_eq!(signature == *expected, deterministic, "{path} {id:?}");
            let public = PublicKey::from_bytes(test["pk"].hex_array());
            assert!(public.verify(&message.message, &message.context, &expected));
        }
    });
}

#[test]
fn acvp_signatures() {
    signatures(data!("acvp-sigGen.json"));
}

#[test]
fn acvp_signatures_second_revision() {
    signatures(data!("acvp-sigGen-tr1.json"));
}

#[test]
fn acvp_verification() {
    for path in [data!("acvp-sigVer.json"), data!("acvp-sigVer-tr1.json")] {
        let file = Json::read(path);
        let (mut count, mut good) = (0, 0);
        for (group, test) in file.cases() {
            let signature = test["signature"].hex();
            let message = Message::new(group, test);
            let expected = test["testPassed"].bool();
            let why = &test["reason"];
            if let Ok(signature) = signature.as_slice().try_into() {
                let public = test["pk"].hex_array();
                for kernel in Kernel::all() {
                    let ok = internal::verify(kernel, &public, &message.parts(), signature);
                    assert_eq!(ok, expected, "{path} {kernel:?} {why:?}");
                }
            } else {
                assert!(!expected, "{path} {why:?}");
            }
            // Those of a wrong length too.
            if group["preHash"].str() == "pure" {
                let public = PublicKey::from_bytes(test["pk"].hex_array());
                let ok = public.verify(&message.message, &message.context, &signature);
                assert_eq!(ok, expected, "{path} {why:?}");
            }
            count += 1;
            good += usize::from(expected);
        }
        assert_eq!((count, good), (42, 6), "{path}");
    }
}

#[test]
fn cavp_sha256_messages() {
    let files = [
        (data!("SHA256ShortMsg.rsp"), 65),
        (data!("SHA256LongMsg.rsp"), 64),
    ];
    for (path, count) in files {
        let records = rsp::read(path);
        assert_eq!(records.len(), count, "{path}");
        for r in &records {
            let mut message = r.hex("Msg");
            // An empty message is written as 00.
            message.truncate(r.number("Len") / 8);
            for kernel in Kernel::all() {
                for cut in [0, 1, 63, 64, 65, message.len()] {
                    let (first, second) = message.split_at(cut.min(message.len()));
                    let hash = internal::sha256(kernel, &[first, second]);
                    assert_eq!(hash, r.hex_array("MD"), "{path} {kernel:?} {cut}");
                }
            }
        }
    }
}

/// 512 MiB and a byte, all zero: how many bits that is needs more than 32 of them,
/// which no vector of NIST does. The hash is what both `sha256sum` (GNU coreutils) and
/// OpenSSL 4.1 say. One engine only: they have no part in the length.
#[test]
fn sha256_of_a_very_long_message() {
    let mebibyte = vec![0; 1 << 20];
    let mut message = vec![&mebibyte[..]; 512];
    message.push(&[0]);
    let hash = internal::sha256(Kernel::for_verifying(), &message);
    assert_eq!(
        hex(&hash),
        "7c40fe5ce847740d0f0d0cdde3949d6585804cdec3ae61a15b923165699c8137"
    );
}

/// Of the "Secure Hash Algorithm Validation System", section 6.4: a hundred
/// checkpoints of a thousand hashes, each of the three before it.
#[test]
fn cavp_sha256_monte_carlo() {
    let records = rsp::read(data!("SHA256Monte.rsp"));
    let (first, checkpoints) = match &records[..] {
        // The seed is a record by itself, or in that of the first checkpoint.
        [first, rest @ ..] if first.get("COUNT").is_none() => (first, rest),
        all => (&all[0], all),
    };
    assert_eq!(checkpoints.len(), 100);
    for kernel in Kernel::all() {
        let mut seed: [u8; 32] = first.hex_array("Seed");
        for r in checkpoints {
            let mut last = [seed; 3];
            for _ in 0..1000 {
                let hash = internal::sha256(kernel, &[&last[0], &last[1], &last[2]]);
                last = [last[1], last[2], hash];
            }
            seed = last[2];
            assert_eq!(seed, r.hex_array("MD"), "{kernel:?}");
        }
    }
}
