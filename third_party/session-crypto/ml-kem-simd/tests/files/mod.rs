//! The files with known answers, for whatever computes ML-KEM-768. Where they come
//! from is in `../data/SOURCES.md`.

use test_support::{data, rsp, Json};

pub type EncapsulationKey = [u8; 1184];
pub type DecapsulationKey = [u8; 2400];
pub type Ciphertext = [u8; 1088];

/// The functions of FIPS 203 with their input checks: `None` if those fail.
pub trait Kem {
    fn generate(&self, seed: &[u8; 64]) -> (EncapsulationKey, DecapsulationKey);
    fn encapsulate(&self, ek: &EncapsulationKey, m: &[u8; 32]) -> Option<(Ciphertext, [u8; 32])>;
    fn decapsulate(&self, dk: &DecapsulationKey, c: &Ciphertext) -> Option<[u8; 32]>;
    /// With the key that belongs to a seed, without writing it down in between.
    fn decapsulate_with_seed(&self, seed: &[u8; 64], c: &Ciphertext) -> [u8; 32];
}

fn seed(t: &Json) -> [u8; 64] {
    let (d, z) = (t["d"].hex_array::<32>(), t["z"].hex_array::<32>());
    [d, z].concat().try_into().expect("64 bytes")
}

/// All groups of NIST's three files that are about this parameter set.
pub fn acvp(kem: &impl Kem) {
    let mut n = 0;
    for (_, t) in Json::read(data!("acvp-ML-KEM-keyGen-FIPS203.json")).cases() {
        let (ek, dk) = kem.generate(&seed(t));
        assert_eq!(ek, t["ek"].hex_array(), "{}", t["tcId"].number::<u32>());
        assert_eq!(dk, t["dk"].hex_array(), "{}", t["tcId"].number::<u32>());
        n += 1;
    }
    assert_eq!(n, 25);
    for (path, expected) in [
        (
            data!("acvp-ML-KEM-encapDecap-FIPS203.json"),
            [25, 10, 10, 10],
        ),
        (
            data!("acvp-ML-KEM-encapDecap-FIPS203-tr1.json"),
            [25, 42, 10, 10],
        ),
    ] {
        let mut n = [0; 4];
        for (g, t) in Json::read(path).cases() {
            let id = t["tcId"].number::<u32>();
            let i = match g["function"].str() {
                "encapsulation" => {
                    let answer = kem.encapsulate(&t["ek"].hex_array(), &t["m"].hex_array());
                    assert_eq!(
                        answer,
                        Some((t["c"].hex_array(), t["k"].hex_array())),
                        "{id}"
                    );
                    0
                }
                "decapsulation" => {
                    let c = t["c"].hex_array();
                    let answer = kem.decapsulate(&t["dk"].hex_array(), &c);
                    assert_eq!(answer, Some(t["k"].hex_array()), "{id}");
                    if g.get("keyFormat").is_some_and(|f| f.str() == "seed") {
                        let answer = kem.decapsulate_with_seed(&seed(t), &c);
                        assert_eq!(answer, t["k"].hex_array(), "{id}");
                    }
                    1
                }
                "encapsulationKeyCheck" => {
                    let answer = kem.encapsulate(&t["ek"].hex_array(), &[0; 32]);
                    assert_eq!(answer.is_some(), t["testPassed"].bool(), "{id}");
                    2
                }
                "decapsulationKeyCheck" => {
                    let answer = kem.decapsulate(&t["dk"].hex_array(), &[0; 1088]);
                    assert_eq!(answer.is_some(), t["testPassed"].bool(), "{id}");
                    3
                }
                other => panic!("{other}"),
            };
            n[i] += 1;
        }
        assert_eq!(n, expected, "{path}");
    }
}

/// Bytes of the right length, or `None`: here, lengths are a matter of types.
fn sized<const LEN: usize>(t: &Json, name: &str) -> Option<[u8; LEN]> {
    t[name].hex().try_into().ok()
}

/// C2SP's four files. They say of a test whether the inputs are valid, of the right
/// length included.
pub fn wycheproof(kem: &impl Kem) {
    let check = |path: &str, n: [usize; 2], f: &dyn Fn(&Json) -> Option<()>| {
        let mut seen = [0; 2];
        for (_, t) in Json::read(path).cases() {
            let valid = match t["result"].str() {
                "valid" => true,
                "invalid" => false,
                other => panic!("{other}"),
            };
            let id = t["tcId"].number::<u32>();
            assert_eq!(f(t).is_some(), valid, "{path}: {id}");
            seen[usize::from(valid)] += 1;
        }
        assert_eq!(seen, n, "{path}");
    };
    check(
        data!("wycheproof-mlkem_768_keygen_seed_test.json"),
        [0, 100],
        &|t| {
            let (ek, dk) = kem.generate(&sized(t, "seed")?);
            assert!(ek == t["ek"].hex_array() && dk == t["dk"].hex_array());
            Some(())
        },
    );
    check(
        data!("wycheproof-mlkem_768_encaps_test.json"),
        [132, 133],
        &|t| {
            let (c, k) = kem.encapsulate(&sized(t, "ek")?, &t["m"].hex_array())?;
            assert!(c == t["c"].hex_array() && k == t["K"].hex_array());
            Some(())
        },
    );
    check(data!("wycheproof-mlkem_768_test.json"), [40, 161], &|t| {
        let (seed, c) = (sized(t, "seed")?, sized(t, "c")?);
        let (ek, dk) = kem.generate(&seed);
        assert_eq!(ek, t["ek"].hex_array());
        assert_eq!(kem.decapsulate(&dk, &c), Some(t["K"].hex_array()));
        assert_eq!(kem.decapsulate_with_seed(&seed, &c), t["K"].hex_array());
        Some(())
    });
    check(
        data!("wycheproof-mlkem_768_semi_expanded_decaps_test.json"),
        [6, 3],
        &|t| {
            let k = kem.decapsulate(&sized(t, "dk")?, &sized(t, "c")?)?;
            assert_eq!(k, t["K"].hex_array());
            Some(())
        },
    );
}

/// C2SP's keys with one coefficient that is not less than 3329: each value, and each
/// place.
pub fn modulus(kem: &impl Kem) {
    let text = std::fs::read_to_string(data!("cctv-modulus.txt")).expect("the file");
    let mut lines = text.lines();
    let base = lines
        .next()
        .and_then(|l| l.strip_prefix("base = "))
        .expect("a key");
    let base: EncapsulationKey = test_support::unhex(base).try_into().expect("1184 bytes");
    assert!(kem.encapsulate(&base, &[1; 32]).is_some());
    let mut original = String::new();
    let mut n = 0;
    for line in lines {
        let (place, value) = line.split_once(' ').expect("two numbers");
        let (place, value): (usize, u16) = (place.parse().unwrap(), value.parse().unwrap());
        let mut ek = base;
        let bytes = &mut ek[place / 2 * 3..][..3];
        if place % 2 == 0 {
            bytes[0] = value as u8;
            bytes[1] = bytes[1] & 0xF0 | (value >> 8) as u8;
        } else {
            bytes[1] = bytes[1] & 0x0F | (value << 4) as u8;
            bytes[2] = (value >> 4) as u8;
        }
        assert!(kem.encapsulate(&ek, &[1; 32]).is_none(), "{line}");
        original += &test_support::hex(&ek);
        original += "\n";
        n += 1;
    }
    assert_eq!(n, 780);
    // The keys are written shorter here than in the original: its hash.
    let mut hash = [0; 32];
    keccak_simd::sha3_256(&[original.as_bytes()], &mut hash);
    let expected = "932e167df08ca764cb68cb7248c7bd9629f2272b16415502daaf22c7cefa349d";
    assert_eq!(test_support::hex(&hash), expected);
}

/// The one record of a file of CCTV.
#[allow(dead_code)] // the tests of the public interface cannot use those files
pub fn cctv(path: &str) -> rsp::Record {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    rsp::parse(&text.replace("\n\n", "\n")).remove(0)
}
