//! The hash functions that HashML-DSA may be used with (FIPS 204, 5.4.1), for the
//! vectors: SHA-2 (FIPS 180-4), in as few lines as possible, and SHA-3.

use keccak_simd::{sha3_256, sha3_512, shake128, shake256, State};
use std::ops::{BitAnd, BitXor, Not};
use test_support::hex;

/// The fractional parts of the cube roots of the first 80 primes (4.2.3). Those of
/// SHA-256 are the upper halves of the first 64.
#[rustfmt::skip]
const K: [u64; 80] = [
    0x428a_2f98_d728_ae22, 0x7137_4491_23ef_65cd, 0xb5c0_fbcf_ec4d_3b2f, 0xe9b5_dba5_8189_dbbc,
    0x3956_c25b_f348_b538, 0x59f1_11f1_b605_d019, 0x923f_82a4_af19_4f9b, 0xab1c_5ed5_da6d_8118,
    0xd807_aa98_a303_0242, 0x1283_5b01_4570_6fbe, 0x2431_85be_4ee4_b28c, 0x550c_7dc3_d5ff_b4e2,
    0x72be_5d74_f27b_896f, 0x80de_b1fe_3b16_96b1, 0x9bdc_06a7_25c7_1235, 0xc19b_f174_cf69_2694,
    0xe49b_69c1_9ef1_4ad2, 0xefbe_4786_384f_25e3, 0x0fc1_9dc6_8b8c_d5b5, 0x240c_a1cc_77ac_9c65,
    0x2de9_2c6f_592b_0275, 0x4a74_84aa_6ea6_e483, 0x5cb0_a9dc_bd41_fbd4, 0x76f9_88da_8311_53b5,
    0x983e_5152_ee66_dfab, 0xa831_c66d_2db4_3210, 0xb003_27c8_98fb_213f, 0xbf59_7fc7_beef_0ee4,
    0xc6e0_0bf3_3da8_8fc2, 0xd5a7_9147_930a_a725, 0x06ca_6351_e003_826f, 0x1429_2967_0a0e_6e70,
    0x27b7_0a85_46d2_2ffc, 0x2e1b_2138_5c26_c926, 0x4d2c_6dfc_5ac4_2aed, 0x5338_0d13_9d95_b3df,
    0x650a_7354_8baf_63de, 0x766a_0abb_3c77_b2a8, 0x81c2_c92e_47ed_aee6, 0x9272_2c85_1482_353b,
    0xa2bf_e8a1_4cf1_0364, 0xa81a_664b_bc42_3001, 0xc24b_8b70_d0f8_9791, 0xc76c_51a3_0654_be30,
    0xd192_e819_d6ef_5218, 0xd699_0624_5565_a910, 0xf40e_3585_5771_202a, 0x106a_a070_32bb_d1b8,
    0x19a4_c116_b8d2_d0c8, 0x1e37_6c08_5141_ab53, 0x2748_774c_df8e_eb99, 0x34b0_bcb5_e19b_48a8,
    0x391c_0cb3_c5c9_5a63, 0x4ed8_aa4a_e341_8acb, 0x5b9c_ca4f_7763_e373, 0x682e_6ff3_d6b2_b8a3,
    0x748f_82ee_5def_b2fc, 0x78a5_636f_4317_2f60, 0x84c8_7814_a1f0_ab72, 0x8cc7_0208_1a64_39ec,
    0x90be_fffa_2363_1e28, 0xa450_6ceb_de82_bde9, 0xbef9_a3f7_b2c6_7915, 0xc671_78f2_e372_532b,
    0xca27_3ece_ea26_619c, 0xd186_b8c7_21c0_c207, 0xeada_7dd6_cde0_eb1e, 0xf57d_4f7f_ee6e_d178,
    0x06f0_67aa_7217_6fba, 0x0a63_7dc5_a2c8_98a6, 0x113f_9804_bef9_0dae, 0x1b71_0b35_131c_471b,
    0x28db_77f5_2304_7d84, 0x32ca_ab7b_40c7_2493, 0x3c9e_be0a_15c9_bebc, 0x431d_67c4_9c10_0d4c,
    0x4cc5_d4be_cb3e_42b6, 0x597f_299c_fc65_7e2a, 0x5fcb_6fab_3ad6_faec, 0x6c44_198c_4a47_5817,
];

/// The same of the square roots of the first 16 primes: SHA-512 starts with the first
/// eight, SHA-384 with the others; SHA-256 with the upper halves of the first eight,
/// SHA-224 with the lower halves of the others (5.3).
#[rustfmt::skip]
const START: [u64; 16] = [
    0x6a09_e667_f3bc_c908, 0xbb67_ae85_84ca_a73b, 0x3c6e_f372_fe94_f82b, 0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1, 0x9b05_688c_2b3e_6c1f, 0x1f83_d9ab_fb41_bd6b, 0x5be0_cd19_137e_2179,
    0xcbbb_9d5d_c105_9ed8, 0x629a_292a_367c_d507, 0x9159_015a_3070_dd17, 0x152f_ecd8_f70e_5939,
    0x6733_2667_ffc0_0b31, 0x8eb4_4a87_6858_1511, 0xdb0c_2e0d_64f9_8fa7, 0x47b5_481d_befa_4fa4,
];

/// The last byte of the object identifier, and the hash.
pub fn hash(algorithm: &str, message: &[u8]) -> (u8, Vec<u8>) {
    let (first, second) = START.split_at(8);
    let upper = |x: &u64| (x >> 32) as u32;
    let lower = |x: &u64| *x as u32;
    let (last, len, mut hash) = match algorithm {
        "SHA2-256" => (1, 32, sha2::<Word32>(first.iter().map(upper), message)),
        "SHA2-384" => (2, 48, sha2::<Word64>(second.iter().copied(), message)),
        "SHA2-512" => (3, 64, sha2::<Word64>(first.iter().copied(), message)),
        "SHA2-224" => (4, 28, sha2::<Word32>(second.iter().map(lower), message)),
        "SHA2-512/224" => (5, 28, sha2::<Word64>(other_start("SHA-512/224"), message)),
        "SHA2-512/256" => (6, 32, sha2::<Word64>(other_start("SHA-512/256"), message)),
        "SHA3-224" => (7, 28, sha3::<144>(message)),
        "SHA3-256" => (8, 32, whole(|out| sha3_256(&[message], out))),
        "SHA3-384" => (9, 48, sha3::<104>(message)),
        "SHA3-512" => (10, 64, whole(|out| sha3_512(&[message], out))),
        "SHAKE-128" => (11, 32, whole::<32>(|out| shake128(&[message], out))),
        "SHAKE-256" => (12, 64, whole::<64>(|out| shake256(&[message], out))),
        _ => panic!("{algorithm}"),
    };
    hash.truncate(len);
    (last, hash)
}

fn whole<const LEN: usize>(f: impl FnOnce(&mut [u8; LEN])) -> Vec<u8> {
    let mut out = [0; LEN];
    f(&mut out);
    out.to_vec()
}

fn sha3<const RATE: usize>(message: &[u8]) -> Vec<u8> {
    let (blocks, last) = message.as_chunks::<RATE>();
    let mut state = State::<1>::new();
    for block in blocks {
        state.xor(0, 0, block);
        state.permute();
    }
    state.xor_last::<RATE>(0, last, 6);
    state.permute();
    whole::<64>(|out| state.read(0, 0, out))
}

/// Where SHA-512/t starts (5.3.6).
fn other_start(name: &str) -> impl Iterator<Item = u64> {
    let start = START[..8].iter().map(|x| x ^ 0xa5a5_a5a5_a5a5_a5a5);
    let hash = sha2::<Word64>(start, name.as_bytes());
    let words: Vec<_> = hash.chunks(8).map(<u64 as Word<_>>::read).collect();
    words.into_iter()
}

struct Word32;
struct Word64;

/// What differs between the two families: the words, the rounds, and the rotations of
/// 4.1.2 and 4.1.3.
trait Word<Family>: Copy + BitAnd<Output = Self> + BitXor<Output = Self> + Not<Output = Self> {
    const ROUNDS: usize;
    const BYTES: usize;
    /// Of the functions in upper case, of a and of e.
    const ROTATIONS: [[u32; 3]; 2];
    /// Of the functions in lower case; the last one is a shift.
    const SCHEDULE: [[u32; 3]; 2];
    fn read(bytes: &[u8]) -> Self;
    fn write(self) -> Vec<u8>;
    fn constant(k: u64) -> Self;
    fn turned(self, by: u32) -> Self;
    fn shifted(self, by: u32) -> Self;
    fn plus(self, other: Self) -> Self;
}

macro_rules! word {
    ($family:ty, $word:ty, $rounds:literal, $constant:expr, $rotations:expr, $schedule:expr) => {
        impl Word<$family> for $word {
            const ROUNDS: usize = $rounds;
            const BYTES: usize = size_of::<$word>();
            const ROTATIONS: [[u32; 3]; 2] = $rotations;
            const SCHEDULE: [[u32; 3]; 2] = $schedule;
            fn read(bytes: &[u8]) -> Self {
                Self::from_be_bytes(bytes.try_into().unwrap())
            }
            fn write(self) -> Vec<u8> {
                self.to_be_bytes().to_vec()
            }
            fn constant(k: u64) -> Self {
                $constant(k)
            }
            fn turned(self, by: u32) -> Self {
                self.rotate_right(by)
            }
            fn shifted(self, by: u32) -> Self {
                self >> by
            }
            fn plus(self, other: Self) -> Self {
                self.wrapping_add(other)
            }
        }
        impl Family for $family {
            type Word = $word;
        }
    };
}
trait Family: Sized {
    type Word: Word<Self>;
}
#[rustfmt::skip]
word!(Word32, u32, 64, |k| (k >> 32) as u32,
    [[2, 13, 22], [6, 11, 25]], [[7, 18, 3], [17, 19, 10]]);
#[rustfmt::skip]
word!(Word64, u64, 80, |k| k,
    [[28, 34, 39], [14, 18, 41]], [[1, 8, 7], [19, 61, 6]]);

fn sha2<F: Family>(start: impl Iterator<Item = F::Word>, message: &[u8]) -> Vec<u8> {
    let block = 16 * F::Word::BYTES;
    // The padding (5.1): a one, zeroes, and the length in bits, in two words.
    let mut padded = message.to_vec();
    padded.push(0x80);
    while !(padded.len() + 8).is_multiple_of(block) {
        padded.push(0);
    }
    // Zeroes enough for a length of two words, too, or one more block of them.
    if (padded.len() + 8 - message.len()) <= 2 * F::Word::BYTES {
        padded.resize(padded.len() + block, 0);
    }
    padded.extend_from_slice(&(8 * message.len() as u64).to_be_bytes());

    let turned = |x: F::Word, [a, b, c]: [u32; 3]| x.turned(a) ^ x.turned(b) ^ x.turned(c);
    let mixed = |x: F::Word, [a, b, c]: [u32; 3]| x.turned(a) ^ x.turned(b) ^ x.shifted(c);
    let mut h: Vec<_> = start.collect();
    for block in padded.chunks(block) {
        let mut w: Vec<_> = block.chunks(F::Word::BYTES).map(F::Word::read).collect();
        for t in 16..F::Word::ROUNDS {
            let next = mixed(w[t - 2], F::Word::SCHEDULE[1]).plus(w[t - 7]);
            w.push(
                next.plus(mixed(w[t - 15], F::Word::SCHEDULE[0]))
                    .plus(w[t - 16]),
            );
        }
        let mut s = h.clone();
        for (w, k) in w.iter().zip(K) {
            let [a, b, c, _, e, f, g, last] = s[..] else {
                unreachable!()
            };
            let one = last
                .plus(turned(e, F::Word::ROTATIONS[1]))
                .plus((e & f) ^ (!e & g))
                .plus(F::Word::constant(k))
                .plus(*w);
            let two = turned(a, F::Word::ROTATIONS[0]).plus((a & b) ^ (a & c) ^ (b & c));
            s.rotate_right(1);
            s[4] = s[4].plus(one);
            s[0] = one.plus(two);
        }
        for (h, s) in h.iter_mut().zip(s) {
            *h = h.plus(s);
        }
    }
    h.into_iter().flat_map(Word::write).collect()
}

/// The hashes of "abc", by Python's hashlib; the ACVP vectors are the other test.
#[test]
fn of_abc() {
    for (name, expected) in [
        ("SHA2-224", "23097d223405d822"),
        ("SHA2-256", "ba7816bf8f01cfea"),
        ("SHA2-384", "cb00753f45a35e8b"),
        ("SHA2-512", "ddaf35a193617aba"),
        ("SHA2-512/224", "4634270f707b6a54"),
        ("SHA2-512/256", "53048e2681941ef9"),
        ("SHA3-224", "e642824c3f8cf24a"),
        ("SHA3-256", "3a985da74fe225b2"),
        ("SHA3-384", "ec01498288516fc9"),
        ("SHA3-512", "b751850b1a57168a"),
    ] {
        assert_eq!(hex(&hash(name, b"abc").1)[..16], *expected, "{name}");
    }
    // Lengths around the end of a block.
    let long = [b'a'; 300];
    for (name, len, expected) in [
        ("SHA2-256", 55, "9f4390f8d30c2dd9"),
        ("SHA2-256", 56, "b35439a4ac6f0948"),
        ("SHA2-256", 63, "7d3e74a05d7db15b"),
        ("SHA2-256", 64, "ffe054fe7ae0cb6d"),
        ("SHA2-256", 120, "2f3d335432c70b58"),
        ("SHA2-512", 111, "fa9121c7b32b9e01"),
        ("SHA2-512", 112, "c01d080efd492776"),
        ("SHA2-512", 119, "130396a75cb483f2"),
        ("SHA2-512", 120, "f241de612b01aa2f"),
        ("SHA2-512", 128, "b73d1929aa615934"),
        ("SHA2-512", 240, "4c296d90c61052a6"),
        ("SHA3-384", 103, "af61fb4fd1c6afe8"),
        ("SHA3-384", 104, "3a4f3b6284e57123"),
        ("SHA3-384", 208, "05480f3d469c7859"),
    ] {
        assert_eq!(
            hex(&hash(name, &long[..len]).1)[..16],
            *expected,
            "{name} {len}"
        );
    }
}
