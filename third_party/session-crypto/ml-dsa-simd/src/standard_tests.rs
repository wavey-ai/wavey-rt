//! The vectors of NIST and C2SP. Where they come from is in
//! `tests/data/SOURCES.md`. Here and not in `tests`, because half of them are for the
//! internal functions of the standard, which this crate does not offer.

mod hashes;

use crate::{
    formatted_message_hash, message_hash, Error, SigningKey, VerifyingKey, EXPANDED_KEY_LEN,
    PUBLIC_KEY_LEN, SEED_LEN,
};
use keccak_simd::{shake256, Shake128};
use test_support::{data, hex, Json};

fn expanded(key: &SigningKey) -> Vec<u8> {
    let mut bytes = [0; EXPANDED_KEY_LEN];
    key.write_expanded(&mut bytes);
    bytes.to_vec()
}

#[test]
fn acvp_key_generation() {
    let file = Json::read(data!("acvp-ML-DSA-keyGen-FIPS204.json"));
    let mut n = 0;
    for (_, t) in file.cases() {
        let key = SigningKey::from_seed(&t["seed"].hex_array());
        assert_eq!(key.verifying_key().as_bytes()[..], t["pk"].hex());
        assert_eq!(expanded(&key), t["sk"].hex());
        n += 1;
    }
    assert_eq!(n, 25);
}

/// `mu`, by whichever interface the group is for. `kinds` collects these, or the hash
/// function for HashML-DSA, so that the tests can say that none is missing.
fn acvp_message_hash(g: &Json, t: &Json, key_hash: &[u8; 64], kinds: &mut Vec<String>) -> [u8; 64] {
    let interface = g["signatureInterface"].str();
    let kind = match (interface, g["preHash"].str(), g["externalMu"].bool()) {
        ("external", "pure", false) => "external",
        ("external", "preHash", false) => t["hashAlg"].str(),
        ("internal", "none", false) => "internal",
        ("internal", "none", true) => "external mu",
        other => panic!("{other:?}"),
    };
    if !kinds.iter().any(|k| k == kind) {
        kinds.push(kind.to_owned());
    }
    let mut mu = [0; 64];
    match kind {
        "external" => {
            let (message, context) = (t["message"].hex(), t["context"].hex());
            message_hash(key_hash, &message, &context, &mut mu)
                .expect("the context is not too long");
        }
        "internal" => formatted_message_hash(key_hash, &[&t["message"].hex()], &mut mu),
        "external mu" => mu = t["mu"].hex_array(),
        algorithm => {
            // HashML-DSA (Algorithm 4), of which only the format of the message is
            // different.
            let context = t["context"].hex();
            let (last, hash) = hashes::hash(algorithm, &t["message"].hex());
            let identifier = [6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, last];
            let parts = [&[1, context.len() as u8], &context[..], &identifier, &hash];
            formatted_message_hash(key_hash, &parts, &mut mu);
        }
    }
    mu
}

fn acvp_signatures(path: &str, kinds: &mut Vec<String>) -> usize {
    let file = Json::read(path);
    let mut n = 0;
    for (g, t) in file.cases() {
        let from_seed = g.get("keyFormat").is_some_and(|f| f.str() == "seed");
        let key = if from_seed {
            SigningKey::from_seed(&t["seed"].hex_array())
        } else {
            SigningKey::from_expanded(&t["sk"].hex_array()).unwrap()
        };
        assert_eq!(key.verifying_key().as_bytes()[..], t["pk"].hex());
        assert_eq!(expanded(&key), t["sk"].hex());
        let randomness = if g["deterministic"].bool() {
            [0; 32]
        } else {
            t["rnd"].hex_array()
        };
        let mu = acvp_message_hash(g, t, key.verifying_key().hash(), kinds);
        let signature = key.sign_hash(&mu, &randomness).unwrap();
        let expected = t["signature"].hex();
        assert_eq!(
            hex(&signature),
            hex(&expected),
            "{}",
            t["tcId"].number::<u32>()
        );
        assert!(key.verifying_key().verify_hash(&mu, &signature));
        n += 1;
    }
    n
}

#[test]
fn acvp_signature_generation() {
    let mut kinds = Vec::new();
    let first = data!("acvp-ML-DSA-sigGen-FIPS204.json");
    let second = data!("acvp-ML-DSA-sigGen-FIPS204-tr1.json");
    assert_eq!(acvp_signatures(first, &mut kinds), 8 * 3);
    assert_eq!(acvp_signatures(second, &mut kinds), 16 * 2);
    for kind in ["external", "internal", "external mu"] {
        assert!(kinds.iter().any(|k| k == kind), "{kind}");
    }
}

/// All of the tests of those groups: files that are not in the repository, if somebody
/// has put them there.
#[test]
fn acvp_signature_generation_all() {
    for (path, expected) in [
        (data!("acvp-ML-DSA-sigGen-FIPS204-all.json"), 8 * 15),
        (data!("acvp-ML-DSA-sigGen-FIPS204-tr1-all.json"), 16 * 15),
    ] {
        if std::path::Path::new(path).exists() {
            let mut kinds = Vec::new();
            assert_eq!(acvp_signatures(path, &mut kinds), expected);
            assert_eq!(kinds.len(), 3 + 12, "{kinds:?}");
        } else {
            println!("{path} is not there");
        }
    }
}

#[test]
fn acvp_signature_verification() {
    let file = Json::read(data!("acvp-ML-DSA-sigVer-FIPS204.json"));
    let (mut n, mut valid, mut kinds) = (0, 0, Vec::new());
    for (g, t) in file.cases() {
        let key = VerifyingKey::from_bytes(&t["pk"].hex_array());
        let mu = acvp_message_hash(g, t, key.hash(), &mut kinds);
        let expected = t["testPassed"].bool();
        let result = key.verify_hash(&mu, &t["signature"].hex());
        assert_eq!(result, expected, "{}", t["reason"].str());
        n += 1;
        valid += usize::from(expected);
    }
    assert_eq!((n, valid), (60, 12));
    assert_eq!(kinds.len(), 3 + 12, "{kinds:?}");
}

fn context(test: &Json) -> Vec<u8> {
    test.get("ctx").map(Json::hex).unwrap_or_default()
}

#[test]
fn wycheproof_verification() {
    let file = Json::read(data!("wycheproof-mldsa_65_verify.json"));
    let (mut n, mut valid) = (0, 0);
    for (g, t) in file.cases() {
        let expected = t["result"].str() == "valid";
        let result = VerifyingKey::try_from(&g["publicKey"].hex()[..])
            .map(|key| key.verify(&t["msg"].hex(), &t["sig"].hex(), &context(t)));
        assert_eq!(result.unwrap_or(false), expected, "{}", t["comment"].str());
        if g["publicKey"].hex().len() != PUBLIC_KEY_LEN {
            assert_eq!(result, Err(Error::InvalidKey));
        }
        n += 1;
        valid += usize::from(expected);
    }
    assert_eq!((n, valid), (file["numberOfTests"].number(), 79));
}

/// A key from a group of tests, or why there is none.
type ReadKey = fn(&Json) -> Result<SigningKey, Error>;

/// How many tests there were for things that are invalid, and valid.
fn wycheproof_signatures(path: &str, read_key: ReadKey) -> [usize; 2] {
    let file = Json::read(path);
    let mut counts = [0; 2];
    for (g, t) in file.cases() {
        let comment = t["comment"].str();
        let valid = t["result"].str() == "valid";
        counts[usize::from(valid)] += 1;
        let key = read_key(g);
        if !valid {
            let flags: Vec<_> = t["flags"].items().iter().map(Json::str).collect();
            let expected = match flags[..] {
                ["InvalidContext"] => Error::ContextTooLong,
                ["IncorrectPrivateKeyLength" | "InvalidPrivateKey"] => Error::InvalidKey,
                _ => panic!("{comment}: {flags:?}"),
            };
            let result = key.and_then(|k| k.sign_deterministic(&t["msg"].hex(), &context(t)));
            assert_eq!(result, Err(expected), "{comment}");
            continue;
        }
        let key = key.unwrap_or_else(|e| panic!("{comment}: {e}"));
        let public = key.verifying_key();
        assert_eq!(public.as_bytes()[..], g["publicKey"].hex(), "{comment}");
        let randomness = t.get("rnd").map_or([0; 32], Json::hex_array);
        // Either a message, or only its hash.
        let mut mu = [0; 64];
        match t.get("msg") {
            Some(message) => {
                message_hash(public.hash(), &message.hex(), &context(t), &mut mu).unwrap();
            }
            None => mu = t["mu"].hex_array(),
        }
        if let Some(expected) = t.get("mu") {
            assert_eq!(mu, expected.hex_array(), "{comment}");
        }
        let signature = key.sign_hash(&mu, &randomness).unwrap();
        assert_eq!(hex(&signature), hex(&t["sig"].hex()), "{comment}");
        assert!(public.verify_hash(&mu, &signature), "{comment}");
        if let Some(message) = t.get("msg") {
            let (message, context) = (message.hex(), context(t));
            let again = key.sign_with_randomness(&message, &context, &randomness);
            assert_eq!(again, Ok(signature));
            assert!(public.verify(&message, &signature, &context));
        }
    }
    counts
}

#[test]
fn wycheproof_signing_with_a_seed() {
    let counts = wycheproof_signatures(data!("wycheproof-mldsa_65_sign_seed.json"), |g| {
        let seed = <[u8; SEED_LEN]>::try_from(g["privateSeed"].hex());
        Ok(SigningKey::from_seed(&seed.map_err(|_| Error::InvalidKey)?))
    });
    assert_eq!(counts, [4, 101]);
}

#[test]
fn wycheproof_signing_with_an_expanded_key() {
    let counts = wycheproof_signatures(data!("wycheproof-mldsa_65_sign_noseed.json"), |g| {
        let bytes = <[u8; EXPANDED_KEY_LEN]>::try_from(g["privateKey"].hex());
        SigningKey::from_expanded(&bytes.map_err(|_| Error::InvalidKey)?)
    });
    assert_eq!(counts, [5, 73]);
}

/// CCTV's ML-DSA/accumulated: one hash of many keys and signatures.
fn accumulated(rounds: usize) -> String {
    let (mut seeds, mut all) = (Shake128::new(), Shake128::new());
    for _ in 0..rounds {
        let mut seed = [0; SEED_LEN];
        seeds.squeeze(&mut seed);
        let key = SigningKey::from_seed(&seed);
        let signature = key.sign_deterministic(b"", b"").unwrap();
        assert!(key.verifying_key().verify(b"", &signature, b""));
        all.absorb(key.verifying_key().as_bytes());
        all.absorb(&signature);
    }
    let mut hash = [0; 32];
    all.squeeze(&mut hash);
    hex(&hash)
}

/// All the same with the code for processors without AVX2; the other tests here have
/// the other, if this one has it.
#[test]
fn without_avx2() {
    crate::ring::WITHOUT_AVX2.set(true);
    acvp_key_generation();
    acvp_signature_generation();
    acvp_signature_verification();
    wycheproof_verification();
    wycheproof_signing_with_a_seed();
    wycheproof_signing_with_an_expanded_key();
    cctv_100_keys_and_signatures();
}

/// A signature with everything as it should be but for the largest coefficient of `z`,
/// which nothing else notices: a verifier that forgets to look, or looks at another
/// bound, takes it (RUSTSEC-2026-0077, RUSTSEC-2026-0586, RUSTSEC-2026-0593). Both
/// sides of the bound come from the same signer, which does not look either.
#[test]
fn only_z_is_too_large() {
    use crate::encode::{pack, pack_hint, pack_simply};
    use crate::ring::{
        add, add_product, any_reaches, canonical, high_bits, low_bits, make_hint, ntt, ntt_back,
        subtract, Poly, GAMMA2, N,
    };
    use crate::sample::{expand_mask, expand_s, sample_in_ball};
    use crate::{BETA, CHALLENGE_LEN, GAMMA1, K, L, OMEGA, SIGNATURE_LEN};

    let product = |a: &Poly, b: &Poly| {
        let (mut a, mut b, mut c) = (*a, *b, [0; N]);
        ntt(&mut a);
        ntt(&mut b);
        add_product(&mut c, &a, &b);
        ntt_back(&mut c);
        c
    };
    // The key again, with what it does not give away.
    let seed = [77; 32];
    let key = SigningKey::from_seed(&seed);
    let mut bytes = [0; 128];
    shake256(&[&seed[..], &[K as u8, L as u8]], &mut bytes);
    let (mut s1, mut s2) = ([[0; N]; L], [[0; N]; K]);
    expand_s(bytes[32..96].try_into().unwrap(), &mut s1, &mut s2);
    let mut t0 = [[0; N]; K];
    for (t0, bytes) in t0
        .iter_mut()
        .zip(expanded(&key)[128 + (L + K) * 128..].as_chunks::<416>().0)
    {
        crate::encode::unpack::<13>(bytes, 1 << 12, t0);
    }

    let mu = [5; 64];
    let bound = GAMMA1 - BETA;
    // How many signatures have a largest coefficient of so much below or above.
    let (mut below, mut above, mut last, mut first) = (0, 0, 0, 0);
    let mut attempt = 0u32;
    while last < 3 || first < 3 {
        attempt += 1;
        assert!(attempt < 100_000, "{below} {above} {last} {first}");
        let mut rho = [0; 64];
        shake256(&[&attempt.to_le_bytes()], &mut rho);
        let mut y = [[0; N]; L];
        expand_mask(&rho, 0, &mut y);
        let mut transforms = y;
        transforms.iter_mut().for_each(ntt);
        let (mut w, mut high) = ([[0; N]; K], [0; K * 128]);
        let rows = key.verifying_key().matrix().iter().zip(&mut w);
        for ((row, w), out) in rows.zip(high.as_chunks_mut::<128>().0) {
            for (a, y) in row.iter().zip(&transforms) {
                add_product(w, y, a);
            }
            ntt_back(w);
            canonical(w);
            let mut w1 = [0; N];
            high_bits(w, &mut w1);
            pack_simply::<4>(&w1, out);
        }
        let (mut challenge, mut c) = ([0; CHALLENGE_LEN], [0; N]);
        shake256(&[&mu[..], &high], &mut challenge);
        sample_in_ball(&challenge, &mut c);

        for (y, s1) in y.iter_mut().zip(&s1) {
            add(y, &product(&c, s1));
        }
        let largest = y.as_flattened().iter().map(|z| z.abs()).max().unwrap();
        // More than that has no encoding, or not for both signs.
        let mut fine = largest < GAMMA1;
        let (mut hint, mut ones) = ([[0; N]; K], 0);
        for (((w, s2), t0), hint) in w.iter_mut().zip(&s2).zip(&t0).zip(&mut hint) {
            subtract(w, &product(&c, s2));
            canonical(w);
            let mut r0 = [0; N];
            low_bits(w, &mut r0);
            fine &= !any_reaches(&r0, GAMMA2 - BETA).declassify();
            let mut other = product(&c, t0);
            add(&mut other, w);
            canonical(&mut other);
            ones += make_hint(&other, w, hint);
        }
        if !fine || ones > OMEGA as i32 {
            continue;
        }
        let mut signature = [0; SIGNATURE_LEN];
        signature[..CHALLENGE_LEN].copy_from_slice(&challenge);
        let (response, hints) = signature[CHALLENGE_LEN..].split_at_mut(L * 640);
        for (z, out) in y.iter().zip(response.as_chunks_mut::<640>().0) {
            pack::<20>(z, GAMMA1, out);
        }
        pack_hint(&hint, hints.try_into().unwrap());
        assert_eq!(
            key.verifying_key().verify_hash(&mu, &signature),
            largest < bound,
            "{largest}"
        );
        below += u32::from(largest < bound);
        above += u32::from(largest >= bound);
        last += u32::from(largest == bound - 1);
        first += u32::from(largest == bound);
    }
    println!("{below} below, {last} of them the last; {above} not, {first} the first");
}

#[test]
fn cctv_100_keys_and_signatures() {
    let expected = "8358a1843220194417cadbc2651295cd8fc65125b5a5c1a239a16dc8b57ca199";
    assert_eq!(accumulated(100), expected);
}

/// Some seconds, in a release build, and only there.
#[test]
fn cctv_10_000_keys_and_signatures() {
    if !cfg!(debug_assertions) {
        let expected = "5ff5e196f0b830c3b10a9eb5358e7c98a3a20136cb677f3ae3b90175c3ace329";
        assert_eq!(accumulated(10_000), expected);
    }
}
