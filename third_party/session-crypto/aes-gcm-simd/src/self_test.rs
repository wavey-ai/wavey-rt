//! Known-answer tests of one kernel on this machine, run once per process
//! before the kernel is first used. No allocation.

use crate::kernel::Kernel;
use crate::key::RawKey;
use core::mem::MaybeUninit;

/// McGrew & Viega, "The Galois/Counter Mode of Operation", test case 16: a
/// 96-bit IV, 20 bytes of associated data and 60 bytes of plaintext.
pub(crate) mod spec {
    pub(crate) const KEY: [u8; 32] = [
        0xfe, 0xff, 0xe9, 0x92, 0x86, 0x65, 0x73, 0x1c, 0x6d, 0x6a, 0x8f, 0x94, 0x67, 0x30, 0x83,
        0x08, 0xfe, 0xff, 0xe9, 0x92, 0x86, 0x65, 0x73, 0x1c, 0x6d, 0x6a, 0x8f, 0x94, 0x67, 0x30,
        0x83, 0x08,
    ];
    pub(crate) const NONCE: [u8; 12] = [
        0xca, 0xfe, 0xba, 0xbe, 0xfa, 0xce, 0xdb, 0xad, 0xde, 0xca, 0xf8, 0x88,
    ];
    pub(crate) const AAD: [u8; 20] = [
        0xfe, 0xed, 0xfa, 0xce, 0xde, 0xad, 0xbe, 0xef, 0xfe, 0xed, 0xfa, 0xce, 0xde, 0xad, 0xbe,
        0xef, 0xab, 0xad, 0xda, 0xd2,
    ];
    pub(crate) const PLAIN: [u8; 60] = [
        0xd9, 0x31, 0x32, 0x25, 0xf8, 0x84, 0x06, 0xe5, 0xa5, 0x59, 0x09, 0xc5, 0xaf, 0xf5, 0x26,
        0x9a, 0x86, 0xa7, 0xa9, 0x53, 0x15, 0x34, 0xf7, 0xda, 0x2e, 0x4c, 0x30, 0x3d, 0x8a, 0x31,
        0x8a, 0x72, 0x1c, 0x3c, 0x0c, 0x95, 0x95, 0x68, 0x09, 0x53, 0x2f, 0xcf, 0x0e, 0x24, 0x49,
        0xa6, 0xb5, 0x25, 0xb1, 0x6a, 0xed, 0xf5, 0xaa, 0x0d, 0xe6, 0x57, 0xba, 0x63, 0x7b, 0x39,
    ];
    /// Ciphertext and tag.
    pub(crate) const SEALED: ([u8; 60], [u8; 16]) = (
        [
            0x52, 0x2d, 0xc1, 0xf0, 0x99, 0x56, 0x7d, 0x07, 0xf4, 0x7f, 0x37, 0xa3, 0x2a, 0x84,
            0x42, 0x7d, 0x64, 0x3a, 0x8c, 0xdc, 0xbf, 0xe5, 0xc0, 0xc9, 0x75, 0x98, 0xa2, 0xbd,
            0x25, 0x55, 0xd1, 0xaa, 0x8c, 0xb0, 0x8e, 0x48, 0x59, 0x0d, 0xbb, 0x3d, 0xa7, 0xb0,
            0x8b, 0x10, 0x56, 0x82, 0x88, 0x38, 0xc5, 0xf6, 0x1e, 0x63, 0x93, 0xba, 0x7a, 0x0a,
            0xbc, 0xc9, 0xf6, 0x62,
        ],
        [
            0x76, 0xfc, 0x6e, 0xce, 0x0f, 0x4e, 0x17, 0x68, 0xcd, 0xdf, 0x88, 0x53, 0xbb, 0x2d,
            0x55, 0x1b,
        ],
    );
}

/// Payload and AAD lengths of the second part. Between them they take every
/// route through a kernel: empty, a single partial block, exact blocks, final
/// batches of zero to four blocks, the four-block step, the 128-byte step, one
/// and several full chunks of either size, and AAD that is empty, partial, a
/// block and a half, and longer than two chunks of either size. A partial block
/// is loaded, stored and masked in one of several ways by its length, so the
/// last blocks of the payloads (and of the AAD) are 1, 2, 3, 4 to 7 and 8 to 15
/// bytes long as well as whole. The 512-bit kernel divides a message in its own
/// way, by 64 bytes. The kernels without AES instructions encrypt 8 or 16 blocks at
/// a time and hash up to 8: the last batch and the last group are of every size that
/// they can have. The test suite checks the list for all of that.
pub(crate) const CASES: [(usize, usize); 26] = [
    (0, 24),
    (1, 0),
    (2, 3),
    (3, 2),
    (18, 13),
    (30, 70),
    (35, 24),
    (48, 16),
    (64, 24),
    (69, 150),
    (127, 24),
    (128, 1),
    (139, 7),
    (188, 24),
    (240, 24),
    (255, 16),
    (263, 24),
    (357, 24),
    (448, 0),
    (560, 24),
    (561, 24),
    (636, 515),
    (1316, 24),
    (1448, 24),
    (96, 24),
    (112, 24),
];
const MAX_LEN: usize = 1448;
const MAX_AAD: usize = 515;

/// Case `n`: nonce, associated data and plaintext.
pub(crate) fn case(n: usize, aad: &mut [u8], plain: &mut [u8]) -> [u8; 12] {
    for (i, b) in aad.iter_mut().enumerate() {
        *b = (i * 7 + n) as u8;
    }
    for (i, b) in plain.iter_mut().enumerate() {
        *b = (i * 131 + 7 * n + 3) as u8;
    }
    let mut nonce = [0x5a; 12];
    nonce[0] = n as u8;
    nonce[11] = plain.len() as u8;
    nonce
}

/// The two keys that take turns from case to case. Key setup multiplies the hash
/// key `H = AES_K(0)` by the field's generator, which is a shift, and a reduction
/// if the top bit of `H` was set: it is set for the first key and clear for the
/// second.
pub(crate) const CASE_KEYS: [[u8; 32]; 2] = [case_key(0x00), case_key(0x0a)];

const fn case_key(seed: u8) -> [u8; 32] {
    let mut key = [0; 32];
    let mut i = 0;
    while i < 32 {
        key[i] = (i as u8).wrapping_mul(0x1d) ^ seed;
        i += 1;
    }
    key
}

/// A checksum over all ciphertexts and tags, so that they need not all be
/// stored. It is there to notice a kernel that computes something else, by a
/// compiler's or an emulator's mistake; it is no cryptographic hash. Each step
/// is a bijection of the state for a given word and of the word for a given
/// state: a difference in one word cannot get lost again.
pub(crate) struct Checksum(pub(crate) u64);

impl Checksum {
    pub(crate) fn new() -> Self {
        Self(0x9E37_79B9_7F4A_7C15)
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.word(bytes.len() as u64);
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.word(u64::from_le_bytes(word));
        }
    }

    fn word(&mut self, word: u64) {
        let x = (self.0 ^ word).wrapping_mul(0xD6E8_FEB8_6659_FD93);
        self.0 = x ^ (x >> 32);
    }
}

/// [`Checksum`] of every ciphertext and tag of [`CASES`], as the plain
/// implementation of the standards in `tests/support/reference.rs` computes them,
/// which shares no code with any kernel; the test suite compares the two. (Before the
/// last two cases it is 0xc754_1418_ba65_e037, the AES-256 value of the crate 24ecc18,
/// which was also checked against RustCrypto `aes-gcm`.)
pub(crate) const CHECKSUM: u64 = 0x560b_635d_09ed_75b8;

/// Seals the cases, opens each result again and checks that forgeries are
/// refused with the output taken back. Returns the checksum, or `None` if any
/// open misbehaved.
pub(crate) fn checksum(keys: [&RawKey; 2]) -> Option<u64> {
    let mut sum = Checksum::new();
    let (mut aad, mut plain) = ([0; MAX_AAD], [0; MAX_LEN]);
    let (mut cipher, mut buf) = ([0; MAX_LEN], [0; MAX_LEN]);
    for (n, &(len, aad_len)) in CASES.iter().enumerate() {
        let (aad, plain) = (&mut aad[..aad_len], &mut plain[..len]);
        let (cipher, buf) = (&mut cipher[..len], &mut buf[..len]);
        let nonce = case(n, aad, plain);
        let key = keys[n % 2];

        let tag = key.seal(nonce, aad, plain, cipher);
        buf.copy_from_slice(plain);
        if key.seal_in_place(nonce, aad, buf) != tag || buf != cipher {
            return None;
        }
        sum.update(cipher);
        sum.update(&tag);

        if !key.open_in_place(nonce, aad, buf, &tag) || buf != plain {
            return None;
        }
        buf.fill(0xa5);
        if !key.open(nonce, aad, cipher, buf, &tag) || buf != plain {
            return None;
        }

        // A wrong tag, and a wrong ciphertext bit, must be refused; a separate
        // destination must come back zeroed and an in-place one unchanged.
        let refused = |cipher: &[u8], buf: &mut [u8], tag: &[u8; 16]| {
            buf.fill(0xa5);
            let into = !key.open(nonce, aad, cipher, buf, tag) && buf.iter().all(|&b| b == 0);
            buf.copy_from_slice(cipher);
            into && !key.open_in_place(nonce, aad, buf, tag) && buf == cipher
        };
        let mut bad_tag = tag;
        bad_tag[n % 16] ^= 1 << (n % 8);
        if !refused(cipher, buf, &bad_tag) {
            return None;
        }
        if len > 0 {
            cipher[len / 2] ^= 0x40;
            if !refused(cipher, buf, &tag) {
                return None;
            }
        }
    }
    Some(sum.0)
}

/// Runs `f` on a key made for the test; `false` if there is none.
fn with_key(kernel: Kernel, key: &[u8; 32], f: impl FnOnce(&RawKey) -> bool) -> bool {
    let mut slot = MaybeUninit::uninit();
    if !RawKey::init(&mut slot, kernel, key) {
        return false;
    }
    // SAFETY: `init` returned `true`, so `slot` holds a key.
    f(&unsafe { slot.assume_init() })
}

/// The specification's test case byte for byte, then the checksum over
/// [`CASES`].
pub(crate) fn passes(kernel: Kernel) -> bool {
    with_key(kernel, &spec::KEY, |key| {
        let mut buf = [0; 60];
        let tag = key.seal(spec::NONCE, &spec::AAD, &spec::PLAIN, &mut buf);
        (buf, tag) == spec::SEALED
            && key.open_in_place(spec::NONCE, &spec::AAD, &mut buf, &spec::SEALED.1)
            && buf == spec::PLAIN
    }) && with_key(kernel, &CASE_KEYS[0], |set| {
        with_key(kernel, &CASE_KEYS[1], |clear| {
            checksum([set, clear]) == Some(CHECKSUM)
        })
    })
}
