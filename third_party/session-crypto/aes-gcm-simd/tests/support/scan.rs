//! Looks for what the calls leave on the stack, where nothing would wipe it.
//! Used by `tests/residue.rs`; it goes through the public API only, so what it
//! runs is the library as it is shipped. (From wavey-rt's `wip/cipher-stack`,
//! e054991, where it tested the same kernels through wavey-rt's own API.)
//!
//! Each call runs in a thread whose stack is ordinary memory of ours, zeroed
//! before and read afterwards. It is made twice, with two keys and with all else
//! the same: the same message, the same buffers, the same place on the stack.
//! What the two leave behind may differ only where it holds what an observer of
//! the network has anyway, ciphertext and the tag of a genuine message, or an
//! address. Whatever else differs was made from the key.
//!
//! What was made from the plaintext alone is the same with both keys. So each way
//! to seal is also run twice with one key and two plaintexts. (When the two keys
//! open one ciphertext, what comes out is two plaintexts, so that the first
//! comparison sees those.)
//!
//! That finds a product of a power of the hash key with some ciphertext as well
//! as the key itself. To say which it is, the stack is then searched for
//!
//! * every quadword of a key (round keys, powers of the hash key and what is
//!   derived from them), the two halves of each block added up, and the hash
//!   key itself;
//! * every state of every AES block of the message, after each round but the
//!   last. The state after round 0 is a counter block, which anybody knows, XOR
//!   round key 0; the one before the last round gives the last round key to
//!   whoever has the plaintext and the ciphertext.

use super::reference::{ghash_product, table_entry, Aes256, Block};
use super::stack::Stack;
use aes_gcm_simd::{Aes256Gcm, Kernel};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::MaybeUninit;
use std::ops::Range;
use std::pin::Pin;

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

/// A key, and where on the heap it is.
pub type Made = (Pin<Box<Aes256Gcm>>, Range<usize>);

fn made(kernel: Kernel, key: &[u8; 32]) -> Made {
    let key = Aes256Gcm::with_kernel(kernel, key).expect("a supported kernel");
    let at = span(&*key);
    (key, at)
}

/// Where in memory something is.
fn span<T: ?Sized>(x: &T) -> Range<usize> {
    let at = std::ptr::from_ref(x).addr();
    at..at + size_of_val(x)
}

/// The bytes of a register, in which the stacks are compared: an address differs
/// from another in all of one word and in nothing beside it.
const WORD: usize = size_of::<usize>();

fn word(bytes: &[u8]) -> usize {
    usize::from_ne_bytes(bytes.try_into().unwrap())
}

/// What a call may leave although it is not the same with another key.
struct Public {
    words: HashSet<usize>,
    /// Where the things are that are not in one place for both calls.
    places: Vec<Range<usize>>,
}

impl Public {
    /// Every word of `texts` at any offset, each text padded with a block of
    /// zeroes, in both byte orders; and addresses in `places`.
    fn new(texts: &[&[u8]], places: &[Range<usize>]) -> Self {
        let mut words = HashSet::from([0]);
        for text in texts {
            let padded = [text, &[0; 16][..]].concat();
            for x in padded.windows(WORD).map(word) {
                words.extend([x, x.swap_bytes()]);
            }
        }
        let places = places.to_vec();
        Self { words, places }
    }

    fn has(&self, x: usize) -> bool {
        self.words.contains(&x) || self.places.iter().any(|at| at.contains(&x))
    }
}

/// How many words of two stacks differ and are not public, and how far the lowest
/// is from the end of the stack.
fn secret_words(stacks: &[Vec<u8>; 2], public: &[Public; 2]) -> (usize, usize) {
    let [a, b] = stacks.each_ref().map(|s| s.as_chunks::<WORD>().0);
    let (mut words, mut deepest) = (0, 0);
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        if x != y && !(public[0].has(word(x)) && public[1].has(word(y))) {
            words += 1;
            deepest = deepest.max(WORD * (a.len() - i));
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
    // SAFETY: the key is alive in `made`, and all of it was written: building a
    // key writes every byte of it.
    unsafe { std::slice::from_raw_parts(made.1.start as *const u8, made.1.len()) }
}

/// Whether `kernel` keeps its key as `portable` does, round keys in bitsliced
/// form: `portable` and the other kernels without AES instructions.
fn bitsliced(kernel: Kernel) -> bool {
    kernel == Kernel::PORTABLE || kernel.name().starts_with("bitsliced-")
}

/// What there is in the memory of a key: the words among `secrets` must be
/// there, and of a fast kernel's key nothing else but its two pointers. The
/// kernels without AES instructions keep their round keys in a bitsliced form
/// that this test does not compute; the comparison of two keys in `Twice` finds
/// those too.
fn check_key_memory(made: &Made, secrets: &Secrets) {
    let words = key_memory(made).as_chunks::<8>().0;
    let long = words
        .iter()
        .copied()
        .filter(|x| x.iter().filter(|b| **b != 0).count() > 4);
    let (known, other): (Vec<_>, Vec<_>) =
        long.partition(|x| secrets.contains_key(&u64::from_ne_bytes(*x)));
    if bitsliced(made.0.kernel()) {
        // 8 powers, each two halves and their sum.
        assert!(
            known.len() >= 8 * 3,
            "{} words of the key's tables",
            known.len()
        );
    } else {
        // 15 round keys and 8 powers at the least.
        assert!(
            known.len() >= 2 * (15 + 8),
            "{} words of the key's tables",
            known.len()
        );
        assert!(
            other.len() <= 2,
            "{} words that this test does not know",
            other.len()
        );
    }
}

/// The 256 bytes of the key's memory with the most words among `secrets`.
fn most_secret(memory: &[u8], secrets: &Secrets) -> [u8; 256] {
    let count = |at: usize| {
        memory[at..at + 256]
            .as_chunks::<8>()
            .0
            .iter()
            .filter(|x| secrets.contains_key(&u64::from_ne_bytes(**x)))
            .count()
    };
    let best = (0..=memory.len() - 256)
        .step_by(8)
        .max_by_key(|at| count(*at))
        .unwrap();
    memory[best..best + 256].try_into().unwrap()
}

/// Every eight bytes in a row of a plaintext.
fn plain_secrets(plain: &[u8]) -> Secrets {
    let mut secrets = Secrets::new();
    for x in plain.windows(8) {
        let x = u64::from_ne_bytes(x.try_into().unwrap());
        for x in [x, x.swap_bytes()] {
            secrets.insert(x, "plaintext".to_owned());
        }
    }
    secrets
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
    /// After how many calls there was something, a piece of the key, an AES
    /// state, and a piece of the plaintext.
    calls: [usize; 4],
    /// What it was after the first of each.
    first: [Option<String>; 4],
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
        self.0.values().all(|f| f.calls[1..] == [0; 3])
    }

    fn note(&mut self, op: &'static str, len: usize, aad_len: usize, names: Vec<String>) {
        if names.is_empty() {
            return;
        }
        let of_key = names.iter().any(|n| n.contains("key"));
        let state = names.iter().any(|n| n.contains("state"));
        let plain = names.iter().any(|n| n.contains("plaintext"));
        let finds = self.0.entry(op).or_default();
        for (i, there) in [true, of_key, state, plain].into_iter().enumerate() {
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
            let kinds = ["anything", "of the key", "AES states", "plaintext"];
            for (i, what) in kinds.iter().enumerate() {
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

/// Runs calls twice, once with each of two keys or two plaintexts, and compares.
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

    /// What `call` leaves, given each key and its tag, that is not a part of
    /// that key's `texts`: the names of those of `secrets` (the first key's)
    /// that are there, and how much there is.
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
        let public = [0, 1].map(|i| {
            let made = &self.made[i];
            Public::new(texts[i], &[span(made), made.1.clone()])
        });
        names_of_rest(&stacks, &public, secrets)
    }

    /// What `call` leaves of one or the other of `things` that `public` does not
    /// explain. `public` is asked after each call, outside of its stack.
    fn run_with<T>(
        &mut self,
        things: [&T; 2],
        secrets: &[&Secrets],
        mut call: impl FnMut(&T),
        mut public: impl FnMut(usize) -> Public,
    ) -> Vec<String> {
        let position = self.position();
        let mut now = things[0];
        let [a, b] = [0, 1].map(|i| {
            now = things[i];
            let stack = self.stack.after(position, || call(now)).to_vec();
            (stack, public(i))
        });
        names_of_rest(&[a.0, b.0], &[a.1, b.1], secrets)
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
/// associated data on `kernel`, and returns the number of calls and what they
/// left.
pub fn scan(kernel: Kernel, lens: &[usize], aad_lens: &[usize]) -> (usize, Left) {
    let mut left = Left::default();
    // On the heap, like all that is searched for: this thread has another
    // stack, but the closures below are on it for no reason.
    let keys: [Box<[u8; 32]>; 2] =
        [41, 160].map(|c| Box::new(std::array::from_fn(|i| (i * 73 + c) as u8)));
    let aes = keys.each_ref().map(|k| Aes256::new(k));
    let of_key = aes.each_ref().map(key_secrets);

    let made = keys.each_ref().map(|k| made(kernel, k));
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

    // Building a key, in a place of the caller's and on the heap. This finds what
    // the kernels without AES instructions make of a key as well, round keys in
    // bitsliced form, and pieces of the key itself.
    let slot = RefCell::new(Box::new(MaybeUninit::<Aes256Gcm>::uninit()));
    let new = Cell::new(None);
    let both: [&[u8; 32]; 2] = [&keys[0], &keys[1]];
    for _ in 0..4 {
        let names = twice.run_with(
            both,
            &[of_key],
            |key| {
                let made = Aes256Gcm::new_in(&mut slot.borrow_mut(), kernel, key).is_some();
                assert!(made);
            },
            |i| {
                // SAFETY: `new_in` made a key there, which is dropped once.
                unsafe { slot.borrow_mut().assume_init_drop() };
                Public::new(&[], &[span(both[i])])
            },
        );
        left.note("new_in", 0, 0, names);
        let names = twice.run_with(
            both,
            &[of_key],
            |key| new.set(Aes256Gcm::with_kernel(kernel, key)),
            |i| {
                let made = new.take().expect("a supported kernel");
                Public::new(&[], &[span(both[i]), span(&*made)])
            },
        );
        left.note("with_kernel", 0, 0, names);
    }

    for (n, &len) in lens.iter().enumerate() {
        let (conn_id, seq, kind) = (0xC1A5_5E5Du32, 0x0102_0300 + n as u32, 0xE7u8);
        for &aad_len in aad_lens {
            let (plain, aad) = (vec![7u8; len], vec![9u8; aad_len]);
            // A nonce made as wavey-rt makes its own.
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
                let tag = made[i].0.seal_in_place(nonce, &aad, &mut text);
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
            let names = twice.run(&no_tags, texts, secrets, |(k, _), _| {
                buf.copy_from_slice(&plain);
                tag = k.seal_in_place(nonce, &aad, &mut buf);
            });
            note("seal_in_place", names);
            assert!(tag == tags[1] && buf == sealed[1]);
            let names = twice.run(&no_tags, texts, secrets, |(k, _), _| {
                tag = k.seal(nonce, &aad, &plain, &mut out);
            });
            note("seal", names);
            assert!(tag == tags[1] && out == sealed[1]);

            // One key and two plaintexts: what was made of the plaintext alone.
            // They differ in every byte.
            if len > 0 {
                let texts = [0x3Bu8, 0xC4]
                    .map(|c| Vec::from_iter((0..len).map(|i| (i * 167 + i / 256 * 5) as u8 ^ c)));
                let sealed = texts.each_ref().map(|text| seal(0, text));
                let secrets = &[of_key, &plain_secrets(&texts[0])];
                let places = texts.each_ref().map(|text| [span(text), span(&text[..])]);
                let public = |i: usize| Public::new(&[&sealed[i].0, &sealed[i].1], &places[i]);
                let names = twice.run_with(
                    texts.each_ref(),
                    secrets,
                    |text| tag = made[0].0.seal(nonce, &aad, text, &mut out),
                    public,
                );
                note("seal, two plaintexts", names);
                assert!((&out, tag) == (&sealed[1].0, sealed[1].1));
                let bufs = texts.each_ref().map(|text| RefCell::new(text.clone()));
                let places = bufs.each_ref().map(|b| [span(b), span(&b.borrow()[..])]);
                let public = |i: usize| Public::new(&[&sealed[i].0, &sealed[i].1], &places[i]);
                let names = twice.run_with(
                    bufs.each_ref(),
                    secrets,
                    |buf| tag = made[0].0.seal_in_place(nonce, &aad, &mut buf.borrow_mut()),
                    public,
                );
                note("seal_in_place, two plaintexts", names);
                assert!((&*bufs[1].borrow(), tag) == (&sealed[1].0, sealed[1].1));
            }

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
            let names = twice.run(&tags, texts, secrets, |(k, _), tag| {
                ok = k.open(nonce, &aad, text, &mut out, tag).is_ok();
            });
            note("open", names);
            assert!(ok && out == other);
            let names = twice.run(&tags, texts, secrets, |(k, _), tag| {
                buf.copy_from_slice(text);
                ok = k.open_in_place(nonce, &aad, &mut buf, tag).is_ok();
            });
            note("open_in_place", names);
            assert!(ok && buf == other);

            // About a message that is refused there is nothing to know, least of
            // all the tag that would have done.
            let forged = [[0x5A; 16]; 2];
            buf.copy_from_slice(text);
            let names = twice.run(&forged, [&[], &[]], secrets, |(k, _), tag| {
                ok = k.open_in_place(nonce, &aad, &mut buf, tag).is_ok();
            });
            note("open_in_place, refused", names);
            assert!(!ok && buf == *text);
            let names = twice.run(&forged, [&[], &[]], secrets, |(k, _), tag| {
                ok = k.open(nonce, &aad, text, &mut out, tag).is_ok();
            });
            note("open, refused", names);
            assert!(!ok && out.iter().all(|b| *b == 0));
        }
    }
    (twice.calls, left)
}
