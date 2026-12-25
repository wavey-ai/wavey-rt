//! Reed-Solomon erasure coding in about a hundred lines on top of the crate:
//! `K` data shards, `M` parity shards, any `K` of the `K + M` recover the data.
//!
//! ```text
//! cargo run --release --example reed_solomon
//! ```
//!
//! The code is systematic with a Cauchy matrix: parity row `r` multiplies data
//! shard `k` by `1 / (x_r + y_k)` with all `x` and `y` distinct, so that every
//! square part of the matrix can be inverted.

use gf256_simd::{inv, mul_add, mul_assign, mul_sum_copy};

const K: usize = 10;
const M: usize = 4;
const SHARD: usize = 1316;

/// The coefficient of data shard `k` in parity shard `r`.
fn cauchy(r: usize, k: usize) -> u8 {
    inv((K + r) as u8 ^ k as u8)
}

/// Computes parity shard `r` in one pass over `out`.
fn encode(data: &[Vec<u8>], r: usize, out: &mut [u8]) {
    let srcs: Vec<&[u8]> = data.iter().map(|d| &d[..]).collect();
    let coeffs: Vec<u8> = (0..K).map(|k| cauchy(r, k)).collect();
    mul_sum_copy(out, &srcs, &coeffs);
}

/// Fills in the missing data shards. `shards` holds `K` data shards followed
/// by `M` parity shards; at most `M` of them may be `None`.
fn recover(shards: &[Option<Vec<u8>>]) -> Option<Vec<Vec<u8>>> {
    let missing: Vec<usize> = (0..K).filter(|&k| shards[k].is_none()).collect();
    let n = missing.len();

    // One equation per missing shard: a parity shard with the known data taken
    // out equals the sum of the missing shards times their coefficients. The
    // left side is a matrix row, kept as bytes, and gets the same operations.
    let mut rows: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for r in (0..M).filter(|&r| shards[K + r].is_some()).take(n) {
        let mut rhs = shards[K + r].clone()?;
        for (k, shard) in shards[..K].iter().enumerate() {
            if let Some(known) = shard {
                mul_add(&mut rhs, known, cauchy(r, k));
            }
        }
        rows.push((missing.iter().map(|&k| cauchy(r, k)).collect(), rhs));
    }
    if rows.len() < n {
        return None;
    }

    // Gauss-Jordan elimination.
    for col in 0..n {
        let pivot = (col..n).find(|&i| rows[i].0[col] != 0)?;
        rows.swap(col, pivot);
        let (lhs, rhs) = &mut rows[col];
        let scale = inv(lhs[col]);
        mul_assign(lhs, scale);
        mul_assign(rhs, scale);
        let (lhs, rhs) = rows[col].clone();
        for (i, row) in rows.iter_mut().enumerate() {
            let c = row.0[col];
            if i != col && c != 0 {
                mul_add(&mut row.0, &lhs, c);
                mul_add(&mut row.1, &rhs, c);
            }
        }
    }

    let mut solved = rows.into_iter().map(|(_, rhs)| rhs);
    (0..K)
        .map(|k| shards[k].clone().or_else(|| solved.next()))
        .collect()
}

fn main() {
    let data: Vec<Vec<u8>> = (0..K)
        .map(|k| (0..SHARD).map(|i| (i * 7 + k * 31) as u8).collect())
        .collect();
    let mut shards: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
    for r in 0..M {
        let mut parity = vec![0u8; SHARD];
        encode(&data, r, &mut parity);
        shards.push(Some(parity));
    }

    // Every way to lose `M` of the `K + M` shards.
    let mut tried = 0;
    for lost in 0u32..1 << (K + M) {
        if lost.count_ones() as usize != M {
            continue;
        }
        let kept: Vec<Option<Vec<u8>>> = shards
            .iter()
            .enumerate()
            .map(|(i, s)| if lost >> i & 1 == 1 { None } else { s.clone() })
            .collect();
        assert_eq!(recover(&kept).as_deref(), Some(&data[..]), "lost {lost:b}");
        tried += 1;
    }
    // One more loss than there is parity cannot be repaired.
    let mut kept = shards.clone();
    kept[..=M].fill(None);
    assert_eq!(recover(&kept), None);
    println!("{K} data + {M} parity shards of {SHARD} bytes: recovered from all {tried} ways to lose {M}");
}
