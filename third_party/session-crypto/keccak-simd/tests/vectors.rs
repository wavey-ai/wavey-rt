//! NIST's vectors. Where they come from is in `data/SOURCES.md`.

use keccak_simd::{sha3_256, sha3_512, shake128, shake256};
use test_support::{data, hex, rsp, Json};

type Function = fn(&[&[u8]], &mut [u8]);

fn hash_256(parts: &[&[u8]], out: &mut [u8]) {
    sha3_256(parts, out.try_into().unwrap());
}

fn hash_512(parts: &[&[u8]], out: &mut [u8]) {
    sha3_512(parts, out.try_into().unwrap());
}

fn run(f: Function, message: &[u8], len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    f(&[message], &mut out);
    out
}

/// Files of CAVP with a message and its hash or output in each record: how many.
fn messages(path: &str, f: Function) -> usize {
    let records = rsp::read(path);
    for r in &records {
        let mut message = r.hex("Msg");
        // An empty message is written as 00.
        let len = ["Len", "Input Length"]
            .into_iter()
            .find(|l| r.get(l).is_some());
        message.truncate(r.number(len.expect("a length")) / 8);
        let expected = r.hex(if r.get("MD").is_some() {
            "MD"
        } else {
            "Output"
        });
        assert_eq!(run(f, &message, expected.len()), expected, "{path}: {r:?}");
    }
    records.len()
}

#[test]
fn cavp_messages() {
    let files: [(&str, Function, usize); 6] = [
        (data!("SHA3_256ShortMsg.rsp"), hash_256, 137),
        (data!("SHA3_512ShortMsg.rsp"), hash_512, 73),
        (data!("SHAKE128ShortMsg.rsp"), shake128, 337),
        (data!("SHAKE256ShortMsg.rsp"), shake256, 273),
        (data!("SHAKE128VariableOut.rsp"), shake128, 1126),
        (data!("SHAKE256VariableOut.rsp"), shake256, 1246),
    ];
    for (path, f, n) in files {
        assert_eq!(messages(path, f), n, "{path}");
    }
}

/// Files that are not in the repository, if somebody has put them there.
#[test]
fn cavp_long_messages() {
    let files: [(&str, Function); 4] = [
        (data!("SHA3_256LongMsg.rsp"), hash_256),
        (data!("SHA3_512LongMsg.rsp"), hash_512),
        (data!("SHAKE128LongMsg.rsp"), shake128),
        (data!("SHAKE256LongMsg.rsp"), shake256),
    ];
    for (path, f) in files {
        if std::fs::exists(path).unwrap() {
            println!("{path}: {} passed", messages(path, f));
        } else {
            println!("{path}: not here");
        }
    }
}

/// 100 times 1000 hashes, each of the one before.
#[test]
fn cavp_monte_carlo_sha3() {
    let files: [(&str, Function); 2] = [
        (data!("SHA3_256Monte.rsp"), hash_256),
        (data!("SHA3_512Monte.rsp"), hash_512),
    ];
    for (path, f) in files {
        let records = rsp::read(path);
        let mut hash = records[0].hex("Seed");
        let len = hash.len();
        assert_eq!(records.len(), 101);
        for r in &records[1..] {
            for _ in 0..1000 {
                hash = run(f, &hash, len);
            }
            assert_eq!(hash, r.hex("MD"), "{path}: {}", r.str("COUNT"));
        }
    }
}

/// The same with output of which the last bytes say how long the next one is
/// (The Secure Hash Algorithm-3 Validation System, 6.3.3).
#[test]
fn cavp_monte_carlo_shake() {
    let files: [(&str, Function); 2] = [
        (data!("SHAKE128Monte.rsp"), shake128),
        (data!("SHAKE256Monte.rsp"), shake256),
    ];
    for (path, f) in files {
        let records = rsp::read(path);
        let min = records[0].number("Minimum Output Length (bits)") / 8;
        let max = records[0].number("Maximum Output Length (bits)") / 8;
        let mut out = records[0].hex("Msg");
        let mut len = max;
        assert_eq!(records.len(), 101);
        for r in &records[1..] {
            for _ in 0..1000 {
                // The first 16 bytes, or zeroes after fewer.
                out.resize(16, 0);
                out = run(f, &out, len);
                let last = u16::from_be_bytes(*out.last_chunk().unwrap());
                len = min + usize::from(last) % (max - min + 1);
            }
            assert_eq!(out, r.hex("Output"), "{path}: {}", r.str("COUNT"));
            assert_eq!(8 * out.len(), r.number("Outputlen"));
        }
    }
}

#[test]
fn acvp() {
    let files: [(&str, Function, usize); 4] = [
        (data!("acvp-SHA3-256-2.0.json"), hash_256, 151),
        (data!("acvp-SHA3-512-2.0.json"), hash_512, 86),
        (data!("acvp-SHAKE-128-FIPS202.json"), shake128, 269),
        (data!("acvp-SHAKE-256-FIPS202.json"), shake256, 237),
    ];
    for (path, f, n) in files {
        let file = Json::read(path);
        let mut tested = 0;
        for (_, t) in file.cases() {
            let (mut message, expected) = (t["msg"].hex(), t["md"].hex());
            message.truncate(t["len"].number::<usize>() / 8);
            let mut out = run(f, &message, expected.len());
            // Of output that ends within a byte, the file has the last bits, which are
            // the lowest of that byte, moved to the top.
            if let Some(bits) = t.get("outLen").map(|l| l.number::<usize>()) {
                assert_eq!(bits.div_ceil(8), out.len());
                *out.last_mut().unwrap() <<= (8 - bits % 8) % 8;
            }
            assert_eq!(hex(&out), hex(&expected), "{path}: test {:?}", t["tcId"]);
            tested += 1;
        }
        assert_eq!(tested, n, "{path}");
    }
}
