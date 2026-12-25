//! Numbers to bytes and back (FIPS 204, 7.1 and 7.2).

use crate::ring::{Poly, N};
use crate::{K, OMEGA};
use secret_bytes::Mask;

/// `BitPack` (Algorithm 17) of numbers from `top - 2^BITS + 1` to `top`: each is
/// taken from `top`, and has `BITS` bits.
///
/// # Panics
///
/// If `out` has not `32 * BITS` bytes. Its length, like all lengths, is public.
pub fn pack<const BITS: usize>(a: &Poly, top: i32, out: &mut [u8]) {
    pack_with::<BITS>(a, out, |a| top - a);
}

/// `SimpleBitPack` (Algorithm 16) of numbers from 0 to `2^BITS - 1`.
///
/// # Panics
///
/// As [`pack`].
pub fn pack_simply<const BITS: usize>(a: &Poly, out: &mut [u8]) {
    pack_with::<BITS>(a, out, |a| a);
}

#[inline(always)]
fn pack_with<const BITS: usize>(a: &Poly, out: &mut [u8], f: impl Fn(i32) -> i32) {
    assert_eq!(out.len(), N / 8 * BITS);
    if BITS == 4 {
        // The same, for vectors: signing does this in every attempt.
        for (out, [a, b]) in out.iter_mut().zip(a.as_chunks::<2>().0) {
            *out = (f(*a) | f(*b) << 4) as u8;
        }
        return;
    }
    // Bits that wait until there are eight of them.
    let (mut bits, mut count) = (0u64, 0);
    let mut out = out.iter_mut();
    for a in a {
        bits |= (f(*a) as u64) << count;
        count += BITS;
        while count >= 8 {
            *out.next().expect("the length is right") = bits as u8;
            bits >>= 8;
            count -= 8;
        }
    }
}

/// `BitUnpack` (Algorithm 19): what [`pack`] has packed.
///
/// # Panics
///
/// If `bytes` are not `32 * BITS`.
pub fn unpack<const BITS: usize>(bytes: &[u8], top: i32, a: &mut Poly) {
    unpack_with::<BITS>(bytes, a, |a| top - a);
}

/// `SimpleBitUnpack` (Algorithm 18): what [`pack_simply`] has packed.
///
/// # Panics
///
/// As [`unpack`].
pub fn unpack_simply<const BITS: usize>(bytes: &[u8], a: &mut Poly) {
    unpack_with::<BITS>(bytes, a, |a| a);
}

#[inline(always)]
fn unpack_with<const BITS: usize>(bytes: &[u8], a: &mut Poly, f: impl Fn(i32) -> i32) {
    // Up to seven bits before a number, and the number, are in four bytes.
    const { assert!(BITS <= 20) };
    assert_eq!(bytes.len(), N / 8 * BITS);
    // Eight numbers are `BITS` bytes.
    for (a, bytes) in a
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(bytes.as_chunks::<BITS>().0)
    {
        let mut padded = [0; 24];
        padded[..BITS].copy_from_slice(bytes);
        for (i, a) in a.iter_mut().enumerate() {
            let at = i * BITS;
            let word = padded[at / 8..].first_chunk().expect("21 bytes at most");
            let word = u32::from_le_bytes(*word) >> (at % 8);
            *a = f((word & ((1 << BITS) - 1)) as i32);
        }
    }
}

/// Packs numbers from -4 to 4, and does not check that they are.
pub fn pack_short(a: &Poly, out: &mut [u8]) {
    pack::<4>(a, crate::ETA, out);
}

/// Unpacks numbers that should be from -4 to 4. The answer says whether they are:
/// there are more numbers of four bits.
pub fn unpack_short(bytes: &[u8], a: &mut Poly) -> Mask {
    unpack::<4>(bytes, crate::ETA, a);
    !crate::ring::any_reaches(a, crate::ETA + 1)
}

/// `HintBitPack` (Algorithm 20), of a hint that is public, with no more than
/// `OMEGA` ones.
pub fn pack_hint(hint: &[Poly; K], out: &mut [u8; OMEGA + K]) {
    out.fill(0);
    let mut count = 0;
    for (i, hint) in hint.iter().enumerate() {
        for (j, h) in hint.iter().enumerate() {
            if *h != 0 {
                out[count] = j as u8;
                count += 1;
            }
        }
        out[OMEGA + i] = count as u8;
    }
}

/// `HintBitUnpack` (Algorithm 21). A hint has only one encoding: anything else is
/// refused, or there would be several signatures from one. These are the faults that
/// others had: indices that repeat (GHSA-5x2r-hc65-25f9), and a count beyond the end
/// (RUSTSEC-2026-0076).
#[must_use]
pub fn unpack_hint(bytes: &[u8; OMEGA + K], hint: &mut [Poly; K]) -> Option<()> {
    let (indices, ends) = bytes.split_at(OMEGA);
    let mut start = 0;
    for (hint, end) in hint.iter_mut().zip(ends) {
        hint.fill(0);
        // None if it is before `start` or after `OMEGA`: line 4.
        let end = usize::from(*end);
        let indices = indices.get(start..end)?;
        // Line 9.
        if !indices.is_sorted_by(|a, b| a < b) {
            return None;
        }
        for i in indices {
            hint[usize::from(*i)] = 1;
        }
        start = end;
    }
    // Lines 16 to 19.
    indices[start..].iter().all(|i| *i == 0).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn there_and_back<const BITS: usize>() {
        let mut bytes = vec![0; 32 * BITS];
        keccak_simd::shake128(&[&[BITS as u8]], &mut bytes);
        let bit = |i: usize| i32::from(bytes[i / 8] >> (i % 8) & 1);
        let (mut a, mut b) = ([0; N], [0; N]);
        unpack_simply::<BITS>(&bytes, &mut a);
        for (i, a) in a.iter().enumerate() {
            let expected: i32 = (0..BITS).map(|j| bit(i * BITS + j) << j).sum();
            assert_eq!(*a, expected);
        }
        unpack::<BITS>(&bytes, 7, &mut b);
        assert_eq!(b, a.map(|a| 7 - a));
        let mut again = vec![0; 32 * BITS];
        pack_simply::<BITS>(&a, &mut again);
        assert_eq!(again, bytes);
        again.fill(0);
        pack::<BITS>(&b, 7, &mut again);
        assert_eq!(again, bytes);
    }

    #[test]
    fn bits() {
        there_and_back::<4>();
        there_and_back::<10>();
        there_and_back::<13>();
        there_and_back::<20>();
    }

    #[test]
    fn short_numbers_are_checked() {
        let mut a = [0; N];
        for at in [0, 1, 127] {
            for value in 0..=255u8 {
                let mut bytes = [0x44; 128];
                bytes[at] = value;
                let fine = value & 15 <= 8 && value >> 4 <= 8;
                assert_eq!(unpack_short(&bytes, &mut a).declassify(), fine);
                if fine {
                    let mut again = [0; 128];
                    pack_short(&a, &mut again);
                    assert_eq!(again, bytes);
                }
            }
        }
    }

    fn encoding(rows: [&[u8]; K]) -> [u8; OMEGA + K] {
        let (mut bytes, mut at) = ([0; OMEGA + K], 0);
        for (i, row) in rows.iter().enumerate() {
            bytes[at..at + row.len()].copy_from_slice(row);
            at += row.len();
            bytes[OMEGA + i] = at as u8;
        }
        bytes
    }

    #[test]
    fn hints_have_one_encoding() {
        let mut hint = [[0; N]; K];
        let most: Vec<u8> = (200..=254).collect();
        assert_eq!(most.len(), OMEGA);
        for rows in [
            [&[][..]; K],
            [&[0, 1, 255], &[], &[255], &[0], &[3, 9], &[7]],
            [&[], &[], &[], &[], &[], &most],
            [&most, &[], &[], &[], &[], &[]],
        ] {
            let bytes = encoding(rows);
            assert!(unpack_hint(&bytes, &mut hint).is_some());
            for (row, hint) in rows.iter().zip(&hint) {
                for (i, h) in hint.iter().enumerate() {
                    assert_eq!(*h, i32::from(row.contains(&(i as u8))));
                }
            }
            let mut again = [1; OMEGA + K];
            pack_hint(&hint, &mut again);
            assert_eq!(again, bytes);
        }

        // Not in order; the same one twice; also twice zero, which looks like
        // padding.
        for rows in [
            [&[2, 1][..], &[], &[], &[], &[], &[]],
            [&[], &[7, 7], &[], &[], &[], &[]],
            [&[], &[], &[], &[], &[], &[0, 0]],
        ] {
            assert!(unpack_hint(&encoding(rows), &mut hint).is_none());
        }
        // The same one in the next polynomial is another one.
        let fine = encoding([&[7], &[7], &[0], &[0], &[], &[]]);
        assert!(unpack_hint(&fine, &mut hint).is_some());
        // Padding that is not zero.
        for at in 4..OMEGA {
            for value in 1..=255 {
                let mut bytes = fine;
                bytes[at] = value;
                assert!(unpack_hint(&bytes, &mut hint).is_none(), "{at} {value}");
            }
        }
        // Counts beyond the end, or that go back.
        for i in 0..K {
            for value in 0..=255 {
                let mut bytes = fine;
                bytes[OMEGA + i] = value;
                let before = if i == 0 { 0 } else { bytes[OMEGA + i - 1] };
                if usize::from(value) > OMEGA || value < before {
                    assert!(unpack_hint(&bytes, &mut hint).is_none(), "{i} {value}");
                }
            }
        }
    }

    /// All the encodings that the decoder takes are the ones that the encoder
    /// makes, for any bytes.
    #[test]
    fn what_is_decoded_is_encoded_alike() {
        let mut xof = keccak_simd::Shake128::new();
        xof.absorb(b"hints");
        let (mut hint, mut taken) = ([[0; N]; K], 0);
        for _ in 0..200_000 {
            let mut r = [0; 16];
            xof.squeeze(&mut r);
            // Few ones, and small numbers, or none of it would be taken.
            let mut bytes = [0; OMEGA + K];
            for i in 0..6 {
                bytes[i] = r[i] % 8;
                bytes[OMEGA + i] = r[6 + i] % 8;
            }
            if r[12] < 128 {
                bytes[OMEGA..].sort_unstable();
            }
            if unpack_hint(&bytes, &mut hint).is_some() {
                let mut again = [0; OMEGA + K];
                pack_hint(&hint, &mut again);
                assert_eq!(again, bytes);
                taken += 1;
            }
        }
        assert!(taken > 1000, "{taken}");
    }
}
