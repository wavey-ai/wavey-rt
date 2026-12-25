//! What is where in a signature: R, the 14 trees of the few-time signature, and the
//! 7 layers of trees above them. All of it nodes of 16 bytes.

use crate::hash::{CHAINS, FORS_TREES};
use crate::tree::{FORS_HEIGHT, HEIGHT};
use crate::SIGNATURE_LEN;

/// Trees on top of each other, `d`.
pub const LAYERS: usize = 7;

/// The part that one tree of FORS makes: a secret, and the neighbours of the way from
/// the leaf to the root.
pub type ForsSignature = [[u8; 16]; 1 + FORS_HEIGHT];
/// The part that one layer makes: how far each chain of the one-time key has been
/// walked, and the neighbours of the way from the leaf to the root.
pub type LayerSignature = [[u8; 16]; CHAINS + HEIGHT];

const FORS_NODES: usize = FORS_TREES * (1 + FORS_HEIGHT);
const _: () = assert!(16 * (1 + FORS_NODES + LAYERS * (CHAINS + HEIGHT)) == SIGNATURE_LEN);

pub fn split(signature: &[u8; SIGNATURE_LEN]) -> (&[u8; 16], &[ForsSignature], &[LayerSignature]) {
    let [r, rest @ ..] = signature.as_chunks::<16>().0 else {
        unreachable!()
    };
    let (fors, layers) = rest.split_at(FORS_NODES);
    (r, fors.as_chunks().0, layers.as_chunks().0)
}

pub fn split_mut(
    signature: &mut [u8; SIGNATURE_LEN],
) -> (&mut [u8; 16], &mut [ForsSignature], &mut [LayerSignature]) {
    let [r, rest @ ..] = signature.as_chunks_mut::<16>().0 else {
        unreachable!()
    };
    let (fors, layers) = rest.split_at_mut(FORS_NODES);
    (r, fors.as_chunks_mut().0, layers.as_chunks_mut().0)
}
