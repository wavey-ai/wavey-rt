//! What is left on the stack and in the registers: nothing that was made from a secret.
//! Run it with `--release`.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]

use keccak_simd::shake256;
use ml_dsa_simd::{SigningKey, EXPANDED_KEY_LEN, SIGNATURE_LEN};
use test_support::registers::left_in_registers;
use test_support::residue::{assert_none, deeper_than_wiped, left_behind, Left, OF_THE_WIPE};

/// Two seeds. The signatures that their keys make in this test begin with the same three
/// bytes: the second seed was searched for that.
///
/// When signing has wiped the registers, the finished signature is still to be moved to
/// where the caller wants it. For AArch64 the compiler moves the first three bytes by
/// themselves, two of them and one, and the third stays in x9 (25 December 2026). It is
/// public, but one byte does not say where it comes from: if [`is_public`] took pieces as
/// short as that, it would take one in twenty secret bytes for a part of the signature.
/// So it does not, and the two signatures do not differ in these bytes instead. Whatever
/// does differ in a register is still found, be it a single bit.
const SEEDS: [[u8; 32]; 2] = [[0x5A; 32], repeated(0xC3B2_E3C5)];

/// Another `K` for the key of the first seed, with which its signature begins with the
/// same three bytes, too.
const OTHER_K: [u8; 32] = repeated(0xC37B_D3DB);

const fn repeated(n: u32) -> [u8; 32] {
    let (n, mut bytes, mut i) = (n.to_le_bytes(), [0; 32], 0);
    while i < 32 {
        bytes[i] = n[i % 4];
        i += 1;
    }
    bytes
}

/// `STACK` in `src/sign.rs`.
const WIPED: usize = 48 * 1024;

/// The values that are public of one secret.
type Public = Vec<Vec<u8>>;

/// Whether the bytes that differ are made of pieces of what is public, each at the same
/// place for the one secret and for the other: one piece, or several, where a value ends
/// in the middle of these eight bytes and something else follows.
///
/// A piece has three bytes or more: a shorter one would be somewhere by chance. (There are
/// some 5,000 places. For three bytes the chance is 2^-35, for both secrets at once.) It
/// may be shorter if a value ends with it that would have begun before these bytes, or
/// begins with it and would go on after them.
fn is_public(left: &Left, public: &[Public; 2]) -> bool {
    let [a, b] = left.bytes;
    let is_piece = |from: usize, to: usize| {
        let (a, b) = (&a[from..to], &b[from..to]);
        public[0].iter().zip(&public[1]).any(|(x, y)| {
            let mut places = x.windows(a.len()).zip(y.windows(a.len()));
            (from == 0 && x.ends_with(a) && y.ends_with(b))
                || (to == 8 && x.starts_with(a) && y.starts_with(b))
                || (a.len() >= 3 && places.any(|(x, y)| x == a && y == b))
        })
    };
    // Whether the first `i` bytes are explained.
    let mut explained = [true; 9];
    for to in 1..=8 {
        let same = a[to - 1] == b[to - 1];
        explained[to] = (same && explained[to - 1])
            || (0..to).any(|from| explained[from] && is_piece(from, to));
    }
    explained[8]
}

/// That a secret is not taken for something public.
fn only_pieces_of_what_is_public_are_public() {
    let value = |key: u8| -> Vec<u8> { (0..200).map(|i| i ^ key).collect() };
    let public = [1, 2].map(|k| vec![value(k), value(k ^ 0x55)]);
    let [x, y] = &public;
    let check = |a: &[&[u8]], b: &[&[u8]], expected| {
        let bytes = [a, b].map(|w| w.concat().try_into().expect("eight bytes"));
        assert_eq!(is_public(&Left { depth: 0, bytes }, &public), expected);
    };
    // All of it from one place; the end of one value, something that is always the same,
    // and the beginning of another; three bytes from inside.
    check(&[&x[0][50..58]], &[&y[0][50..58]], true);
    let [a, b] = [x, y].map(|v| [&v[0][198..], &[0], &v[1][..5]].concat());
    check(&[&a], &[&b], true);
    check(&[&[0; 5], &x[1][20..23]], &[&[0; 5], &y[1][20..23]], true);
    // Not from the same place; too short; with a byte that is something else; the
    // beginning, but not where one can be, or again and again.
    check(&[&x[0][50..58]], &[&y[0][51..59]], false);
    check(&[&[0; 6], &x[1][20..22]], &[&[0; 6], &y[1][20..22]], false);
    check(&[&x[0][50..57], &[9]], &[&y[0][50..57], &[8]], false);
    check(&[&x[0][..2], &[0; 6]], &[&y[0][..2], &[0; 6]], false);
    check(&[&[x[0][0]; 8]], &[&[y[0][0]; 8]], false);
}

/// Makes the call with one secret and with the other, and looks for what is left that
/// is not a part of what is public.
///
/// And that the call needs no more of the stack than it wipes, wherever its secrets are.
fn check<S: Copy>(what: &str, secrets: [S; 2], public: &[Public; 2], mut call: impl FnMut(&S)) {
    let stack = left(secrets, public, |s| left_behind(s, &mut call));
    let registers = left(secrets, public, |s| left_in_registers(s, &mut call));
    let deeper = deeper_than_wiped(WIPED - 4096, || call(&secrets[0]));
    println!(
        "{what}: {} words, {} in registers, {deeper:?} deeper",
        stack.len(),
        registers.len()
    );
    if !cfg!(debug_assertions) {
        assert_none(&stack);
        assert_none(&registers);
        assert!(
            deeper.is_some_and(|n| n <= OF_THE_WIPE),
            "{what} goes deeper than it wipes: {deeper:?}"
        );
    }
}

/// What `look` finds with two secrets that was made from them and is not public.
///
/// The allocator leaves its addresses and sizes, too, and these depend on what it did
/// before. What was made from a secret does not: with the same secret it is the same, and
/// the other way round it is there the other way round, every time.
fn left<S: Copy>(
    [a, b]: [S; 2],
    public: &[Public; 2],
    mut look: impl FnMut([S; 2]) -> Vec<Left>,
) -> Vec<Left> {
    let mut left = look([a, b]);
    for _ in 0..5 {
        let same = look([a, a]);
        let swapped = look([b, a]);
        left.retain(|l| {
            let [x, y] = l.bytes;
            let depth = l.depth;
            let bytes = [y, x];
            swapped.contains(&Left { depth, bytes }) && same.iter().all(|s| s.depth != depth)
        });
    }
    left.retain(|l| !is_public(l, public));
    left
}

/// One test and not three, so that no other thread allocates.
#[test]
fn nothing_is_left_behind() {
    only_pieces_of_what_is_public_are_public();
    of_the_key();
    of_the_mask();
}

fn expanded(seed: &[u8; 32]) -> [u8; EXPANDED_KEY_LEN] {
    let mut bytes = [0; EXPANDED_KEY_LEN];
    SigningKey::from_seed(seed).write_expanded(&mut bytes);
    bytes
}

/// What is public of a key and a signature, or made from only that: the public key, its
/// hash, the hash of the message with it, and the signature.
fn public(key: &[u8; EXPANDED_KEY_LEN]) -> Public {
    let key = SigningKey::from_expanded(key).expect("a key");
    let (mut hash, mut mu) = ([0; 64], [0; 64]);
    shake256(&[key.verifying_key().as_bytes()], &mut hash);
    shake256(&[&hash, &[0, 0], b"message"], &mut mu);
    let signature = key.sign_deterministic(b"message", b"").unwrap();
    let key = key.verifying_key().as_bytes();
    [&key[..], &hash, &mu, &signature]
        .map(<[u8]>::to_vec)
        .to_vec()
}

/// The two keys differ in everything, so that what is public differs too, and is
/// looked for among what is left.
fn of_the_key() {
    let keys = SEEDS.map(|s| expanded(&s));
    let public = keys.each_ref().map(public);
    let mut out = Box::new([0; EXPANDED_KEY_LEN]);
    check("from_seed", SEEDS, &public, |seed| {
        drop(SigningKey::from_seed(seed));
    });
    check("from_seed, write_expanded", SEEDS, &public, |seed| {
        SigningKey::from_seed(seed).write_expanded(&mut out);
    });
    check("from_expanded", keys, &public, |bytes| {
        drop(SigningKey::from_expanded(bytes).expect("a key"));
    });
    signing("signing, with two keys", keys);
}

/// Two keys with the same public key: only `K` differs, from which come the masks, so
/// that everything that differs is secret, but for the signature.
fn of_the_mask() {
    let mut keys = [expanded(&SEEDS[0]); 2];
    keys[1][32..64].copy_from_slice(&OTHER_K);
    signing("signing, with two masks", keys);
}

/// With the key made in the call, so that it is at the same address each time.
fn signing(what: &str, keys: [[u8; EXPANDED_KEY_LEN]; 2]) {
    let public = keys.each_ref().map(public);
    let [a, b] = public.each_ref().map(|p| &p[3]);
    assert!(a[..3] == b[..3] && a != b, "see `SEEDS`");
    let mut signature = Box::new([0; SIGNATURE_LEN]);
    check(what, keys, &public, |bytes| {
        let key = SigningKey::from_expanded(bytes).expect("a key");
        *signature = key.sign_deterministic(b"message", b"").unwrap();
    });
    assert!(public.iter().any(|p| p[3] == *signature));
}
