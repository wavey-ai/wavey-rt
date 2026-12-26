//! The official test vectors: see `data/SOURCES.md`.

use blake3_simd::{hash, keyed_hash, DeriveKey, Hasher};
use test_support::hex;
use test_support::json::Json;

/// The context of the vectors, hashed by the compiler.
const CONTEXT: DeriveKey = DeriveKey::new("BLAKE3 2019-12-27 16:29:52 test vectors context");

/// The input of a case: 0, 1, .., 250, 0, 1, ..
fn input(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// The 32 bytes that a function writes.
fn short(f: impl FnOnce(&mut [u8; 32])) -> Vec<u8> {
    let mut out = [0; 32];
    f(&mut out);
    out.to_vec()
}

#[test]
fn official_vectors() {
    let file = Json::read(test_support::data!("test_vectors.json"));
    let key: [u8; 32] = file
        .get("key")
        .unwrap()
        .str()
        .as_bytes()
        .try_into()
        .unwrap();
    let context = file.get("context_string").unwrap().str();
    let mut cases = 0;
    for case in file.get("cases").unwrap().items() {
        let input = input(case.get("input_len").unwrap().number());
        let long = |start: &dyn Fn() -> Hasher, expected: &[u8]| {
            for piece in [1, 63, 64, 1000, 1024, 5000, usize::MAX] {
                let mut hasher = start();
                for piece in input.chunks(piece) {
                    hasher.update(piece);
                }
                let mut out = vec![0; expected.len()];
                hasher.finalize(&mut out);
                assert_eq!(hex(&out), hex(expected), "{} by {piece}", input.len());
            }
        };

        let expected = case.get("hash").unwrap().hex();
        assert_eq!(expected.len(), 131);
        assert_eq!(
            short(|out| hash(&input, out)),
            expected[..32],
            "{}",
            input.len()
        );
        long(&Hasher::new, &expected);

        let expected = case.get("keyed_hash").unwrap().hex();
        assert_eq!(short(|out| keyed_hash(&key, &input, out)), expected[..32]);
        long(&|| Hasher::keyed(&key), &expected);

        let expected = case.get("derive_key").unwrap().hex();
        assert_eq!(short(|out| CONTEXT.derive(&input, out)), expected[..32]);
        assert_eq!(
            short(|out| DeriveKey::new(context).derive(&input, out)),
            expected[..32]
        );
        long(&|| CONTEXT.hasher(), &expected);
        for len in 0..=expected.len() {
            let mut keys = vec![0; len];
            let (a, b) = input.split_at(input.len() / 3);
            CONTEXT.derive_parts(&[a, &[], b], &mut keys);
            assert_eq!(keys, expected[..len]);
        }
        cases += 1;
    }
    println!("{cases} cases");
    assert_eq!(cases, 35);
}
