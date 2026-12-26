//! Looks for what the ciphers leave on the stack, where nothing would wipe it.
//! Used by `tests/residue.rs`; it goes through the public API only, so what it
//! runs is the library as it is shipped.
//!
//! Each call runs in a thread whose stack is ordinary memory of ours, zeroed
//! before and read afterwards. It is made twice, with two keys and with all else
//! the same: the same message, the same buffers, the same place on the stack.
//! What the two leave behind may differ only where it holds what an observer of
//! the network has anyway, ciphertext and the tag of a genuine message, or an
//! address. Whatever else differs was made from the key.
//!
//! That finds a product of a power of the hash key with some ciphertext as well
//! as the key itself. To say which it is, the stack is then searched for
//!
//! * every quadword of a session's keys (round keys, powers of the hash key and
//!   what is derived from them), the two halves of each block added up, and the
//!   hash key itself;
//! * every state of every AES block of the message, after each round but the
//!   last. The state after round 0 is a counter block, which anybody knows, XOR
//!   round key 0; the one before the last round gives the last round key to
//!   whoever has the plaintext and the ciphertext.

use super::stack::Stack;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use wavey_rt_core::crypto::{aead_kernel, SessionCrypto};

// ---------------------------------------------------------------------------
// AES, one round at a time
// ---------------------------------------------------------------------------

type Block = [u8; 16];

fn double(x: u8) -> u8 {
    (x << 1) ^ ((x >> 7) * 0x1b)
}

/// The S-box, by its definition: the inverse in GF(2^8) and an affine map.
fn sbox() -> [u8; 256] {
    let mut table = [0; 256];
    // `p` runs through the powers of 3, `q` through those of its inverse.
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p ^= double(p);
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        q ^= (q >> 7) * 0x09;
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        table[usize::from(p)] = x ^ 0x63;
        if p == 1 {
            break;
        }
    }
    table[0] = 0x63;
    table
}

/// FIPS 197 with everything that happens on the way in sight.
struct Aes256 {
    sbox: [u8; 256],
    round_keys: Vec<Block>,
}

impl Aes256 {
    fn new(key: &[u8; 32]) -> Self {
        let sbox = sbox();
        let mut w: Vec<[u8; 4]> = key.as_chunks().0.to_vec();
        let mut rcon = 1;
        for i in 8..60 {
            let mut t = w[i - 1];
            if i % 8 == 0 {
                t.rotate_left(1);
            }
            if i % 4 == 0 {
                t = t.map(|b| sbox[usize::from(b)]);
            }
            if i % 8 == 0 {
                t[0] ^= rcon;
                rcon = double(rcon);
            }
            w.push(std::array::from_fn(|j| t[j] ^ w[i - 8][j]));
        }
        let round_keys = w.chunks(4).map(|c| c.concat().try_into().unwrap());
        Self {
            sbox,
            round_keys: round_keys.collect(),
        }
    }

    /// The state after each round, 0 (the first round key added) to 14 (the
    /// encrypted block).
    fn states(&self, block: Block) -> Vec<Block> {
        let mut s = xor(block, self.round_keys[0]);
        let mut states = vec![s];
        for (r, rk) in self.round_keys.iter().enumerate().skip(1) {
            // SubBytes and ShiftRows.
            let t: Block =
                std::array::from_fn(|i| self.sbox[usize::from(s[(i + 4 * (i % 4)) % 16])]);
            s = t;
            if r != 14 {
                for (i, b) in s.iter_mut().enumerate() {
                    let row = |n| t[i / 4 * 4 + (i + n) % 4];
                    *b = double(row(0)) ^ double(row(1)) ^ row(1) ^ row(2) ^ row(3);
                }
            }
            s = xor(s, *rk);
            states.push(s);
        }
        states
    }

    fn encrypt(&self, block: Block) -> Block {
        self.states(block)[14]
    }
}

fn xor(a: Block, b: Block) -> Block {
    (u128::from_ne_bytes(a) ^ u128::from_ne_bytes(b)).to_ne_bytes()
}

/// The product of two blocks in GHASH's field, bit by bit (SP 800-38D, 6.3).
fn ghash_product(a: Block, b: Block) -> Block {
    let (a, mut v, mut z) = (u128::from_be_bytes(a), u128::from_be_bytes(b), 0);
    for i in (0..128).rev() {
        z ^= v * ((a >> i) & 1);
        v = (v >> 1) ^ ((0xE1 << 120) * (v & 1));
    }
    z.to_be_bytes()
}

/// A power of the hash key as the kernels' tables hold it: times the field's
/// generator, in the bit order of a carry-less multiplication (see `gcm.rs`).
fn table_entry(power: Block) -> Block {
    let x = u128::from_be_bytes(power);
    ((x << 1) ^ (((0xC2 << 120) | 1) * (x >> 127))).to_be_bytes()
}

// ---------------------------------------------------------------------------
// The search
// ---------------------------------------------------------------------------

/// Quadwords that no stack may hold, and their names.
type Secrets = HashMap<u64, String>;

/// Adds both quadwords of `block`, as they are and in the other byte order.
fn add(secrets: &mut Secrets, block: Block, name: &str) {
    for x in block.as_chunks::<8>().0 {
        for x in [u64::from_ne_bytes(*x), u64::from_ne_bytes(*x).swap_bytes()] {
            // Too common to mean anything: zero and other small numbers.
            if x.to_ne_bytes().iter().filter(|b| **b == 0).count() < 4 {
                secrets.entry(x).or_insert_with(|| name.to_owned());
            }
        }
    }
}

/// The names of the secrets that are somewhere in `stack`, at any offset.
fn found(stack: &[u8], secrets: &[&Secrets]) -> Vec<String> {
    let mut names = Vec::new();
    // Most of the stack has never been written to.
    let mut start = 0;
    for chunk in stack.chunks(64) {
        if chunk.iter().any(|b| *b != 0) {
            for at in start.max(7) - 7..(start + chunk.len()).min(stack.len() - 7) {
                let x = u64::from_ne_bytes(stack[at..at + 8].try_into().unwrap());
                names.extend(secrets.iter().filter_map(|s| s.get(&x)).cloned());
            }
        }
        start += chunk.len();
    }
    names.sort();
    names.dedup();
    names
}

/// A session, and where on the heap its keys are.
pub type Made = (SessionCrypto, Range<usize>);

/// What a call may leave although it is not the same with another key.
struct Public {
    words: HashSet<u64>,
    /// Where the session and its keys are.
    addresses: [Range<usize>; 2],
}

impl Public {
    /// Every eight bytes in a row of `texts`, each padded with a block of
    /// zeroes, in both byte orders; and addresses in `made`.
    fn new(texts: &[&[u8]], made: &Made) -> Self {
        let mut words = HashSet::from([0]);
        for text in texts {
            let padded = [text, &[0; 16][..]].concat();
            for x in padded.windows(8) {
                let x = u64::from_ne_bytes(x.try_into().unwrap());
                words.extend([x, x.swap_bytes()]);
            }
        }
        let session = std::ptr::from_ref(made) as usize;
        let addresses = [session..session + size_of::<Made>(), made.1.clone()];
        Self { words, addresses }
    }

    fn has(&self, x: u64) -> bool {
        self.words.contains(&x) || self.addresses.iter().any(|at| at.contains(&(x as usize)))
    }
}

/// How many quadwords of two stacks were made from the key and are not public,
/// and how far the lowest is from the end of the stack.
fn secret_words(stacks: &[Vec<u8>; 2], public: &[Public; 2]) -> (usize, usize) {
    let [a, b] = stacks.each_ref().map(|s| s.as_chunks::<8>().0);
    let (mut words, mut deepest) = (0, 0);
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let explained = |x, p: &Public| p.has(u64::from_ne_bytes(x));
        if x != y && !(explained(*x, &public[0]) && explained(*y, &public[1])) {
            words += 1;
            deepest = deepest.max(8 * (a.len() - i));
        }
    }
    (words, deepest)
}

/// The secrets of a key: the round keys, and the powers of the hash key.
fn key_secrets(aes: &Aes256) -> Secrets {
    let mut secrets = Secrets::new();
    for (r, rk) in aes.round_keys.iter().enumerate() {
        add(&mut secrets, *rk, &format!("round key {r}"));
    }
    let hash_key = aes.encrypt([0; 16]);
    let mut power = hash_key;
    for p in 1..=32 {
        let entry = table_entry(power);
        let [a, b] = [0, 8].map(|at| u64::from_ne_bytes(entry[at..at + 8].try_into().unwrap()));
        // A factor of Karatsuba's middle product.
        let sum = u128::from(a ^ b).to_ne_bytes();
        add(&mut secrets, power, &format!("hash key ^ {p}"));
        add(&mut secrets, entry, &format!("hash key ^ {p}"));
        add(
            &mut secrets,
            sum,
            &format!("hash key ^ {p}, sum of its halves"),
        );
        power = ghash_product(power, hash_key);
    }
    secrets
}

fn key_memory(made: &Made) -> &[u8] {
    // SAFETY: the block is alive, the session in `made` owns it, and all of it
    // was written: it comes from `alloc_zeroed`.
    unsafe { std::slice::from_raw_parts(made.1.start as *const u8, made.1.len()) }
}

/// What there is in the memory of the session's keys: the words among `secrets` must be
/// there, and of a fast kernel's keys nothing else but two pointers in each, and the two
/// keys of the hello messages. The kernels without AES instructions keep their round keys
/// in a bitsliced form that this test does not compute; the comparison of two keys in
/// [`Twice`] finds those too.
fn check_key_memory(made: &Made, secrets: &Secrets) {
    let words = key_memory(made).as_chunks::<8>().0;
    let long = words
        .iter()
        .copied()
        .filter(|x| x.iter().filter(|b| **b != 0).count() > 4);
    let (known, other): (Vec<_>, Vec<_>) =
        long.partition(|x| secrets.contains_key(&u64::from_ne_bytes(*x)));
    // For each direction 15 round keys and 8 powers at the least; a bitsliced kernel has
    // for each power its two halves and their sum.
    let bitsliced = aead_kernel() == "portable" || aead_kernel().starts_with("bitsliced-");
    let least = if bitsliced { 8 * 3 } else { 2 * (15 + 8) };
    assert!(
        known.len() >= 2 * least,
        "{} words of the key's tables",
        known.len()
    );
    if !bitsliced {
        assert!(
            (2 * 4..=2 * (4 + 2)).contains(&other.len()),
            "{} words that this test does not know",
            other.len()
        );
    }
}

/// The 256 bytes of the keys' memory with the most words among `secrets`.
fn most_secret(memory: &[u8], secrets: &Secrets) -> [u8; 256] {
    let count = |at: usize| {
        let words = memory[at..at + 256].as_chunks::<8>().0.iter();
        words
            .filter(|w| secrets.contains_key(&u64::from_ne_bytes(**w)))
            .count()
    };
    let at = (0..memory.len() - 256)
        .step_by(8)
        .max_by_key(|at| count(*at));
    memory[at.unwrap()..][..256].try_into().unwrap()
}

/// The secrets of one message: every state of its AES blocks.
fn message_secrets(aes: &Aes256, nonce: [u8; 12], len: usize) -> Secrets {
    let mut secrets = Secrets::new();
    for counter in 1..=1 + len.div_ceil(16) as u32 {
        let mut block = [0; 16];
        block[..12].copy_from_slice(&nonce);
        block[12..].copy_from_slice(&counter.to_be_bytes());
        for (r, s) in aes.states(block)[..14].iter().enumerate() {
            add(&mut secrets, *s, &format!("AES state after round {r}"));
        }
    }
    secrets
}

/// What one kind of call left.
#[derive(Default)]
struct Finds {
    /// After how many calls there was something, a piece of the key, and an AES
    /// state.
    calls: [usize; 3],
    /// What it was after the first of each.
    first: [Option<String>; 3],
}

/// What each kind of call left.
#[derive(Default)]
pub struct Left(BTreeMap<&'static str, Finds>);

impl Left {
    pub fn nothing(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether there was no secret among it that has a name.
    pub fn nothing_known(&self) -> bool {
        self.0.values().all(|f| f.calls[1..] == [0, 0])
    }

    fn note(&mut self, op: &'static str, len: usize, aad_len: usize, names: Vec<String>) {
        if names.is_empty() {
            return;
        }
        let of_key = names.iter().any(|n| n.contains("key"));
        let state = names.iter().any(|n| n.contains("state"));
        let finds = self.0.entry(op).or_default();
        for (i, there) in [true, of_key, state].into_iter().enumerate() {
            if there {
                finds.calls[i] += 1;
                finds.first[i]
                    .get_or_insert_with(|| format!("{len} B, AAD {aad_len} B: {names:?}"));
            }
        }
    }
}

impl std::fmt::Display for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return f.write_str("nothing");
        }
        for (op, finds) in &self.0 {
            write!(f, "\n  {op}:")?;
            for (i, what) in ["anything", "of the key", "AES states"].iter().enumerate() {
                if let Some(first) = &finds.first[i] {
                    write!(
                        f,
                        "\n    {what}: after {} calls, first {first}",
                        finds.calls[i]
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Runs calls twice, once with each of two sessions, and compares.
struct Twice<'a> {
    stack: Stack,
    made: &'a [Made; 2],
    calls: usize,
}

impl Twice<'_> {
    /// Where the next call's frame is in a cache line: not in step with the few
    /// calls that are made in turn.
    fn position(&mut self) -> usize {
        self.calls += 1;
        self.calls + self.calls / 4
    }

    /// What `call` leaves, given each session and its tag, that is not a part of
    /// that session's `texts`: the names of those of `secrets` (the first
    /// session's) that are there, and how much there is.
    fn run(
        &mut self,
        tags: &[[u8; 16]; 2],
        texts: [&[&[u8]]; 2],
        secrets: &[&Secrets],
        mut call: impl FnMut(&Made, &[u8; 16]),
    ) -> Vec<String> {
        let position = self.position();
        // In one place for both, so that its address is the same.
        let mut now = (&self.made[0], tags[0]);
        let stacks = [0, 1].map(|i| {
            now = (&self.made[i], tags[i]);
            self.stack.after(position, || call(now.0, &now.1)).to_vec()
        });
        let public = [0, 1].map(|i| Public::new(texts[i], &self.made[i]));
        names_of_rest(&stacks, &public, secrets)
    }
}

/// See `Twice::run`.
fn names_of_rest(stacks: &[Vec<u8>; 2], public: &[Public; 2], secrets: &[&Secrets]) -> Vec<String> {
    let (words, deepest) = secret_words(stacks, public);
    if words == 0 {
        return Vec::new();
    }
    let mut names = found(&stacks[0], secrets);
    names.push(format!("{words} words, the lowest {deepest} bytes down"));
    names
}

/// Runs every operation with every pair of a length and a length of the
/// associated data on the kernel this process uses, and returns the number of
/// calls and what they left. `make` is given a function that makes a session.
pub fn scan(
    make: impl Fn(&mut dyn FnMut() -> SessionCrypto) -> Made,
    lens: &[usize],
    aad_lens: &[usize],
) -> (usize, Left) {
    let mut left = Left::default();
    // On the heap, like all that is searched for: this thread has another
    // stack, but the closures below are on it for no reason.
    let keys: [Box<[u8; 32]>; 2] =
        [41, 160].map(|c| Box::new(std::array::from_fn(|i| (i * 73 + c) as u8)));
    let aes = keys.each_ref().map(|k| Aes256::new(k));
    let of_key = aes.each_ref().map(key_secrets);

    // One key for both directions, so that a session opens what it seals.
    let made = keys
        .each_ref()
        .map(|k| make(&mut || SessionCrypto::from_keys(**k, **k)));
    check_key_memory(&made[0], &of_key[0]);
    let (aes, of_key) = (&aes[0], &of_key[0]);

    let mut twice = Twice {
        stack: Stack::new(),
        made: &made,
        calls: 0,
    };
    let no_tags = [[0; 16]; 2];

    // The search finds what there is to find.
    let names = twice.run(&no_tags, [&[], &[]], &[of_key], |made, _| {
        let copy = most_secret(key_memory(made), of_key);
        std::hint::black_box(copy);
    });
    assert!(names.len() >= 8, "a copy of some of the key: {names:?}");

    // What else is made on the way to a session, `tests/handshake_residue.rs` looks for.
    for _ in 0..4 {
        let position = twice.position();
        let mut new = None;
        let stack = twice.stack.after(position, || {
            new = Some(SessionCrypto::from_keys(*keys[0], *keys[0]));
        });
        left.note("from_keys", 0, 0, found(stack, &[of_key]));
        assert!(new.is_some());
    }

    for (n, &len) in lens.iter().enumerate() {
        let (conn_id, seq, kind) = (0xC1A5_5E5Du32, 0x0102_0300 + n as u32, 0xE7u8);
        for &aad_len in aad_lens {
            let (plain, aad) = (vec![7u8; len], vec![9u8; aad_len]);
            // `SessionCrypto::make_nonce`.
            let mut nonce = [0; 12];
            nonce[..4].copy_from_slice(&conn_id.to_be_bytes());
            nonce[4..8].copy_from_slice(&seq.to_be_bytes());
            nonce[8] = kind;
            nonce[10] = aad.get(1).copied().unwrap_or(0);
            let of_message = message_secrets(aes, nonce, len);
            let secrets = &[of_key, &of_message];
            let mut note = |op, names| left.note(op, len, aad_len, names);
            let seal = |i: usize, text: &[u8]| {
                let mut text = text.to_vec();
                let tag = made[i]
                    .0
                    .encrypt_in_place(conn_id, seq, kind, &aad, &mut text);
                (text, tag)
            };

            let (sealed, tags): (Vec<_>, Vec<_>) =
                [0, 1].map(|i| seal(i, &plain)).into_iter().unzip();
            if len > 0 {
                // The nonce, and so every AES state searched for, is right.
                let mut block = [0; 16];
                block[..12].copy_from_slice(&nonce);
                block[15] = 2;
                assert_eq!(sealed[0][0] ^ plain[0], aes.encrypt(block)[0]);
            }
            let texts: [&[&[u8]]; 2] = [&[&sealed[0], &tags[0]], &[&sealed[1], &tags[1]]];
            let (mut buf, mut out, mut tag) = (plain.clone(), vec![0; len], [0; 16]);
            let names = twice.run(&no_tags, texts, secrets, |(s, _), _| {
                buf.copy_from_slice(&plain);
                tag = s.encrypt_in_place(conn_id, seq, kind, &aad, &mut buf);
            });
            note("encrypt_in_place", names);
            assert!(tag == tags[1] && buf == sealed[1]);
            let names = twice.run(&no_tags, texts, secrets, |(s, _), _| {
                tag = s.encrypt_into(conn_id, seq, kind, &aad, &plain, &mut out);
            });
            note("encrypt_into", names);
            assert!(tag == tags[1] && out == sealed[1]);

            // One ciphertext for both to open: to the second key it is that of
            // another plaintext, and has another tag.
            let text = &sealed[0];
            let mut other = plain.clone();
            for (i, p) in other.iter_mut().enumerate() {
                *p ^= sealed[0][i] ^ sealed[1][i];
            }
            let (same, other_tag) = seal(1, &other);
            assert!(same == *text);
            let tags = [tags[0], other_tag];
            let texts: [&[&[u8]]; 2] = [&[&tags[0]], &[&tags[1]]];
            let mut ok = false;
            let names = twice.run(&tags, texts, secrets, |(s, _), tag| {
                ok = s.decrypt_into(conn_id, seq, kind, &aad, text, &mut out, tag);
            });
            note("decrypt_into", names);
            assert!(ok && out == other);
            let names = twice.run(&tags, texts, secrets, |(s, _), tag| {
                buf.copy_from_slice(text);
                ok = s.decrypt_in_place(conn_id, seq, kind, &aad, &mut buf, tag);
            });
            note("decrypt_in_place", names);
            assert!(ok && buf == other);

            // About a message that is refused there is nothing to know, least of
            // all the tag that would have done.
            let forged = [[0x5A; 16]; 2];
            buf.copy_from_slice(text);
            let names = twice.run(&forged, [&[], &[]], secrets, |(s, _), tag| {
                ok = s.decrypt_in_place(conn_id, seq, kind, &aad, &mut buf, tag);
            });
            note("decrypt_in_place, refused", names);
            assert!(!ok && buf == *text);
            let names = twice.run(&forged, [&[], &[]], secrets, |(s, _), tag| {
                ok = s.decrypt_into(conn_id, seq, kind, &aad, text, &mut out, tag);
            });
            note("decrypt_into, refused", names);
            assert!(!ok && out.iter().all(|b| *b == 0));
        }
    }
    (twice.calls, left)
}
