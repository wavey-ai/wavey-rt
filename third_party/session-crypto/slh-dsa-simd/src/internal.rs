//! `slh_keygen_internal`, `slh_sign_internal` and `slh_verify_internal` (FIPS 205
//! section 9), with a choice of engine: for the tests of this crate, which is why the
//! module is public, and hidden from the documentation.
//!
//! **Not for anything else.** FIPS 205 says that applications must not have these.
//! They sign whatever they are given, without the prefix that keeps a message with
//! one context from being taken for one with another. They may change at any time.

pub use crate::sha256::Kernel;

use crate::hash::{bytes, h_msg, node, prf_msg, Seed};
use crate::sha256::{with_engine, Engine, Sha256};
use crate::signature::{split_mut, LAYERS};
use crate::tree::{fors_sign, xmss, Signer, HEIGHT};
use crate::{verify, PUBLIC_KEY_LEN, SECRET_KEY_LEN, SIGNATURE_LEN};
use secret_bytes::{memcheck, wipe_registers, with_clean_stack};

/// More of the stack than anything here needs, which is 26 kB with sixteen lanes:
/// `tests/residue.rs` says if it is not. That is in optimised builds. In others it is
/// far from enough, but so much more is needed there, 1.3 MB, that wiping it would be
/// too much for many a thread. See the limits in the documentation of the crate.
///
/// Below, `run` is never inlined, nor are the two functions of `tree.rs` that it calls. For
/// what is in one function the compiler may take a place of its own on the stack each time,
/// for every engine and for things that are never there at once: 57 kB with Rust 1.92 and
/// `lto = "fat"`.
pub(crate) const STACK: usize = 40 * 1024;

/// Writes `PK.root` for the first 48 bytes of a secret key: `SK.seed`, `SK.prf` and
/// `PK.seed`.
pub fn public_root(kernel: Kernel, seeds: &[u8; 48], root: &mut [u8; 16]) {
    #[inline(never)]
    fn run<E: Engine<L>, const L: usize>(engine: E, seeds: &[u8; 48], root: &mut [u8; 16]) {
        let [sk_seed, _, pk_seed] = seeds.as_chunks::<16>().0 else {
            unreachable!()
        };
        let signer = Signer {
            engine,
            seed: &Seed::new(engine, pk_seed),
            secret: &node(sk_seed),
        };
        *root = bytes(xmss(signer, LAYERS as u8 - 1, 0, None));
    }
    with_clean_stack::<STACK, _>(|| with_engine!(kernel, e => run(e, seeds, root)));
    wipe_registers();
}

/// Signs a message in parts. `randomness` is `addrnd`, or `PK.seed` for the
/// deterministic variant.
pub fn sign(
    kernel: Kernel,
    key: &[u8; SECRET_KEY_LEN],
    message: &[&[u8]],
    randomness: &[u8; 16],
    signature: &mut [u8; SIGNATURE_LEN],
) {
    #[inline(never)]
    fn run<E: Engine<L>, const L: usize>(
        engine: E,
        key: &[u8; SECRET_KEY_LEN],
        message: &[&[u8]],
        randomness: &[u8; 16],
        signature: &mut [u8; SIGNATURE_LEN],
    ) {
        let [sk_seed, sk_prf, pk_seed, _] = key.as_chunks::<16>().0 else {
            unreachable!()
        };
        let public_key = key.last_chunk().expect("64 bytes have 32");
        let signer = Signer {
            engine,
            seed: &Seed::new(engine, pk_seed),
            secret: &node(sk_seed),
        };
        let (r, fors, layers) = split_mut(signature);
        *r = prf_msg(engine, sk_prf, randomness, message);
        // It is in the signature. What is made from it and from public things says
        // which leaves are used, and that is to be seen in the signature too.
        memcheck::mark_public(r);
        let place = h_msg(engine, r, public_key, message);
        let (mut tree, mut leaf) = (place.tree, place.leaf);
        let mut root = fors_sign(signer, tree, leaf, &place.fors, fors);
        for (layer, signature) in layers.iter_mut().enumerate() {
            let sign = Some((&root, leaf, signature));
            root = xmss(signer, layer as u8, tree, sign);
            leaf = tree as u32 & ((1 << HEIGHT) - 1);
            tree >>= HEIGHT;
        }
    }
    with_clean_stack::<STACK, _>(|| {
        with_engine!(kernel, e => run(e, key, message, randomness, signature));
    });
    wipe_registers();
    memcheck::mark_public(signature);
}

/// Whether this is a signature of the message, which is in parts.
#[must_use]
pub fn verify(
    kernel: Kernel,
    public_key: &[u8; PUBLIC_KEY_LEN],
    message: &[&[u8]],
    signature: &[u8; SIGNATURE_LEN],
) -> bool {
    with_engine!(kernel, e => verify::verify(e, public_key, message, signature))
}

/// SHA-256 of a message in parts.
#[must_use]
pub fn sha256(kernel: Kernel, message: &[&[u8]]) -> [u8; 32] {
    with_engine!(kernel, e => {
        let mut hash = Sha256::new();
        for part in message {
            hash.update(e, part);
        }
        hash.finish(e)
    })
}
