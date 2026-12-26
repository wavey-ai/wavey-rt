//! BLAKE3 once more, as short as its paper allows and as slow, to compare the kernels with:
//! the message is moved from round to round, and the tree is made by recursion from the top.
//! It shares no code with the library, not even the constants.

type Words = [u32; 8];

const START: u32 = 1;
const END: u32 = 2;
const PARENT: u32 = 4;
const ROOT: u32 = 8;

fn initial() -> Words {
    // The first 32 bits behind the point of the square roots of the first primes.
    [2u32, 3, 5, 7, 11, 13, 17, 19].map(|p| {
        // sqrt(p) * 2^32, by bisection.
        let (mut low, mut high) = (0u128, 5 << 32);
        while high - low > 1 {
            let middle = (low + high) / 2;
            if middle * middle <= u128::from(p) << 64 {
                low = middle;
            } else {
                high = middle;
            }
        }
        low as u32
    })
}

pub(super) fn words(bytes: &[u8]) -> Words {
    core::array::from_fn(|i| u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap()))
}

fn bytes(words: impl IntoIterator<Item = u32>) -> Vec<u8> {
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

/// All 64 bytes that come out.
pub(super) fn compress(h: Words, block: &[u8], counter: u64, flags: u32) -> Vec<u8> {
    let mut padded = block.to_vec();
    padded.resize(64, 0);
    let mut m: Vec<u32> = [&padded[..32], &padded[32..]]
        .into_iter()
        .flat_map(words)
        .collect();
    let mut v = [0; 16];
    v[..8].copy_from_slice(&h);
    v[8..12].copy_from_slice(&initial()[..4]);
    let len = u32::try_from(block.len()).unwrap();
    v[12..].copy_from_slice(&[counter as u32, (counter >> 32) as u32, len, flags]);
    for _ in 0..7 {
        for i in 0..8 {
            // Four columns, and then the diagonals.
            let at = |row: usize| 4 * row + (i + if i < 4 { 0 } else { row }) % 4;
            let [a, b, c, d] = [at(0), at(1), at(2), at(3)];
            for (x, right_d, right_b) in [(m[2 * i], 16, 12), (m[2 * i + 1], 8, 7)] {
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
                v[d] = (v[d] ^ v[a]).rotate_right(right_d);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right(right_b);
            }
        }
        m = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]
            .map(|i: usize| m[i])
            .to_vec();
    }
    bytes((0..16).map(|i| {
        if i < 8 {
            v[i] ^ v[i + 8]
        } else {
            v[i] ^ h[i - 8]
        }
    }))
}

/// Blocks one after the other. The last is not compressed, but returned with its flags.
fn all_but_last(mut h: Words, input: &[u8], counter: u64, mode: u32) -> (Words, &[u8], u32) {
    let mut blocks: Vec<&[u8]> = input.chunks(64).collect();
    let last = blocks.pop().unwrap_or(&[]);
    let mut start = START;
    for block in blocks {
        h = words(&compress(h, block, counter, mode | start));
        start = 0;
    }
    (h, last, mode | start | END)
}

/// The chaining value of a chunk that is not the only one.
pub(super) fn chunk(key: Words, input: &[u8], counter: u64, mode: u32) -> Words {
    let (h, last, flags) = all_but_last(key, input, counter, mode);
    words(&compress(h, last, counter, flags))
}

/// The two children of the node over `input`, which is more than a chunk.
fn children(key: Words, input: &[u8], counter: u64, mode: u32) -> Vec<u8> {
    // The left one has the most chunks that are a power of two and leave something.
    let left = 1 << ((input.len() - 1) / 1024).ilog2();
    let (a, b) = input.split_at(1024 * left);
    let node = |input: &[u8], counter| {
        if input.len() <= 1024 {
            chunk(key, input, counter, mode)
        } else {
            let children = children(key, input, counter, mode);
            words(&compress(key, &children, 0, mode | PARENT))
        }
    };
    bytes([node(a, counter), node(b, counter + left as u64)].concat())
}

/// `len` bytes of output. `mode` is the flag that all blocks have.
pub(super) fn hash(key: &[u8; 32], mode: u8, input: &[u8], len: usize) -> Vec<u8> {
    let (key, mode) = (words(key), u32::from(mode));
    let below;
    let (h, last, flags) = if input.len() <= 1024 {
        all_but_last(key, input, 0, mode)
    } else {
        below = children(key, input, 0, mode);
        (key, &below[..], mode | PARENT)
    };
    let blocks = (0..).map(|counter| compress(h, last, counter, flags | ROOT));
    blocks.take(len.div_ceil(64)).flatten().take(len).collect()
}
