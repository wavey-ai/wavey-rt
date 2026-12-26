//! The portable kernel: GCM (SP 800-38D) on [`aes`] and [`ghash`], for
//! processors without AES instructions.
//!
//! Unlike the fast kernels, it does not decrypt until the tag is verified: a
//! forgery leaves no plaintext anywhere, not even for the duration of the call.
//! Expanded keys and hash powers live in the key; the states, keystream and
//! partial products that it makes on the way are on the stack, and each call
//! overwrites them before it returns ([`STACK`]).

mod aes;
mod ghash;
#[cfg(any(
    target_arch = "x86_64",
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    )
))]
mod single;
#[cfg(target_arch = "x86_64")]
mod x86;

use crate::kernel::{bit_lengths, Imp, Nonce, Ops, Store};
use aes::{Native, RoundKeys};
use core::mem::MaybeUninit;
use ghash::Powers;

/// The key material of the kernels of this module.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct KeyData {
    round_keys: RoundKeys<Native>,
    powers: Powers,
}

/// How many bytes of the stack a call may use, which it overwrites before it
/// returns. How much it does use depends on the build. With the overwriting taken
/// out, `tests/residue.rs` found the deepest word that depends on a secret 1.8 KiB
/// down in the x86-64 release build of `portable`, and at most 2.7 KiB in twelve
/// builds of it and of the `bitsliced-ssse3` kernels (`opt-level` "z" without LTO);
/// `bitsliced-avx2` takes more, 2.5 KiB and at most 4.1, and has a larger number of
/// its own (`x86.rs`). The same test finds what a still deeper build leaves behind.
const STACK: usize = 4096;

/// How many bytes of the stack key setup may use, which it overwrites before it
/// returns: found as for `STACK`, at most 3.2 KiB. More in builds with debug
/// assertions.
const SETUP_STACK: usize = if cfg!(debug_assertions) {
    16 * 1024
} else {
    4096
};

/// This kernel's entry for the table of kernels.
pub(crate) static KERNEL: Imp = Imp {
    name: "portable",
    automatic: || true,
    supported: || true,
    ops: Ops {
        setup: setup::<Portable>,
        used: size_of::<KeyData>(),
        seal: seal_portable,
        open: open_portable,
        #[cfg(test)]
        keystream: tests::keystream::<Portable>,
    },
};

/// The other kernels without AES instructions, which need instructions that not
/// every processor of the architecture has, in the order of preference. They
/// come after all kernels with AES instructions, and before `portable`.
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::KERNELS;
#[cfg(not(target_arch = "x86_64"))]
pub(crate) static KERNELS: [&Imp; 0] = [];

/// What a kernel of this module computes with instructions of its own: AES of 8
/// or 16 blocks, and GHASH of a group of up to 8. The rest of a call is the same
/// for all.
pub(crate) trait Engine {
    /// Whether [`Engine::wide`] is to be used.
    const WIDE: bool;
    /// Encrypts 16 blocks.
    ///
    /// # Safety
    ///
    /// This processor has the kernel's instructions.
    unsafe fn wide(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 16]);
    /// Encrypts 8 blocks.
    ///
    /// # Safety
    ///
    /// As [`Engine::wide`].
    unsafe fn narrow(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 8]);
    /// [`ghash::group`].
    ///
    /// # Safety
    ///
    /// As [`Engine::wide`]; `1 <= count <= 8`.
    unsafe fn group(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128;
    /// Writes the round keys of `key` in the form of the planes, and returns
    /// `AES_K(0)`, which is the key of GHASH. What it leaves on the stack, `setup`
    /// overwrites.
    ///
    /// # Safety
    ///
    /// As [`Engine::wide`].
    #[inline(always)]
    unsafe fn keys(key: &[u8; 32], expanded: &mut RoundKeys<Native>) -> [u8; 16] {
        let mut round_keys = [[0u8; 16]; 15];
        aes::schedule(key, &mut round_keys);
        aes::expand(&round_keys, expanded);
        let mut h = [[0u8; 16]; 8];
        // SAFETY: the caller's processor.
        unsafe { Self::narrow(expanded, &mut h) };
        h[0]
    }
    /// Fills the table of powers from `h = phi(AES_K(0))`, as `Powers::fill`.
    ///
    /// # Safety
    ///
    /// As [`Engine::wide`].
    #[inline(always)]
    unsafe fn powers(powers: &mut Powers, h: u128) {
        powers.fill(h);
    }
}

/// The engine of `portable`, which every processor has.
pub(crate) struct Portable;

impl Engine for Portable {
    const WIDE: bool = false;

    unsafe fn wide(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 16]) {
        for half in blocks.as_chunks_mut::<8>().0 {
            // SAFETY: `Native` is of the whole build.
            unsafe { Self::narrow(keys, half) };
        }
    }

    #[inline(never)]
    unsafe fn narrow(keys: &RoundKeys<Native>, blocks: &mut [[u8; 16]; 8]) {
        // SAFETY: `Native` is of the whole build.
        unsafe { aes::encrypt::<Native>(keys, blocks) }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ))]
    unsafe fn keys(key: &[u8; 32], expanded: &mut RoundKeys<Native>) -> [u8; 16] {
        let mut round_keys = [[0u8; 16]; 15];
        // SAFETY: NEON is enabled for the whole build.
        let h = unsafe { single::keys_and_zero::<single::neon::Quarters>(key, &mut round_keys) };
        aes::expand(&round_keys, expanded);
        h
    }

    /// One function for all: `ghash::group` is long, and it is called once for
    /// eight blocks.
    #[inline(never)]
    unsafe fn group(powers: &Powers, y: u128, blocks: &[[u8; 16]; 8], count: usize) -> u128 {
        ghash::group(powers, y, blocks, count)
    }
}

/// Sets up a key for the kernels of this module, the same for all, with the
/// AES and the products of `E`; leaves nothing of it on the stack.
///
/// # Safety
///
/// `store` is valid for writes of a whole `Store`; this processor has the
/// instructions of `E`.
unsafe fn setup<E: Engine>(store: *mut Store, key: &[u8; 32]) {
    secret_bytes::with_clean_stack::<SETUP_STACK, _>(|| {
        // SAFETY: the caller's contract.
        unsafe { setup_here::<E>(store, key) }
    });
}

/// # Safety
///
/// As `setup`.
#[inline(never)]
unsafe fn setup_here<E: Engine>(store: *mut Store, key: &[u8; 32]) {
    // SAFETY: the caller's contract; all zeroes is a valid `KeyData`, and it
    // is overwritten whole below.
    let k = unsafe { &mut (*store).soft };
    // SAFETY: the caller's processor.
    unsafe {
        let h = E::keys(key, &mut k.round_keys);
        E::powers(&mut k.powers, u128::from_be_bytes(h));
    }
}

/// The keystream of a message, 8 or 16 blocks at a time: `AES_K(nonce || i)` for
/// `i = 1`, which masks the tag, and then 2, 3 and so on for the data.
struct Keystream<'a, E> {
    keys: &'a RoundKeys<Native>,
    nonce: Nonce,
    /// The counter of the first of `blocks`.
    counter: u32,
    /// The first `made` are blocks of the keystream. The others may never have been
    /// written: most messages are short, and most kernels make 8 at once.
    blocks: [MaybeUninit<[u8; 16]>; 16],
    /// How many of `blocks` are made, and how many of those used up.
    made: usize,
    used: usize,
    /// How many blocks the message needs that are not made yet: 16 are made at
    /// once only if more than 8 are.
    left: usize,
    engine: core::marker::PhantomData<E>,
}

impl<'a, E: Engine> Keystream<'a, E> {
    /// The keystream of a message of `len` bytes, of which nothing is made yet.
    ///
    /// # Safety
    ///
    /// This processor has the instructions of `E`.
    #[inline(always)]
    unsafe fn new(k: &'a KeyData, nonce: Nonce, len: usize) -> Self {
        Keystream {
            keys: &k.round_keys,
            nonce,
            counter: 1,
            blocks: [MaybeUninit::uninit(); 16],
            made: 0,
            used: 0,
            left: 1 + len.div_ceil(16),
            engine: core::marker::PhantomData,
        }
    }

    /// Makes `blocks` from `counter`: 16 if the message needs more than 8.
    #[inline(always)]
    fn make(&mut self) {
        let n = if E::WIDE && self.left > 8 { 16 } else { 8 };
        for (i, block) in self.blocks[..n].iter_mut().enumerate() {
            // Modulo 2^32, as GCM's inc32.
            let counter = self.counter.wrapping_add(i as u32);
            block.write(counter_block(self.nonce, counter));
        }
        let blocks = self.blocks.as_mut_ptr().cast::<[u8; 16]>();
        // SAFETY: a value of this type is made only where the processor has the
        // instructions of `E` (`new`). `blocks` points to 16 blocks that are this
        // value's alone, of which the first `n`, 8 or 16, were written just now.
        unsafe {
            if n == 16 {
                E::wide(self.keys, &mut *blocks.cast::<[[u8; 16]; 16]>());
            } else {
                E::narrow(self.keys, &mut *blocks.cast::<[[u8; 16]; 8]>());
            }
        }
        self.made = n;
        self.left = self.left.saturating_sub(n);
    }

    /// The blocks that are made and not used up, at least one: the next ones are made
    /// if there is none. Whoever uses some of them adds their number to `used`.
    #[inline(always)]
    fn rest(&mut self) -> &[[u8; 16]] {
        if self.used == self.made {
            self.counter = self.counter.wrapping_add(self.made as u32);
            self.make();
            self.used = 0;
        }
        let blocks = self.blocks.as_ptr().cast::<[u8; 16]>();
        // SAFETY: the first `made` of the 16 blocks are written, and `used < made`.
        unsafe { core::slice::from_raw_parts(blocks.add(self.used), self.made - self.used) }
    }

    #[inline(always)]
    fn next(&mut self) -> [u8; 16] {
        let block = self.rest()[0];
        self.used += 1;
        block
    }
}

/// `nonce || counter`.
///
/// In one piece: the AES loads the whole block right after, and a load of bytes that
/// several stores have written has to wait until all of them are in the cache.
#[inline(always)]
fn counter_block(nonce: Nonce, counter: u32) -> [u8; 16] {
    let end = u64::from(counter.swap_bytes()) << 32 | u64::from(nonce.1);
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    {
        use core::arch::x86_64::*;
        let mut block = [0; 16];
        // SAFETY: SSE2 is enabled for the whole build; the store is of 16 bytes.
        unsafe {
            let x = _mm_set_epi64x(end as i64, nonce.0 as i64);
            _mm_storeu_si128(block.as_mut_ptr().cast(), x);
        }
        block
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
    (u128::from(end) << 64 | u128::from(nonce.0)).to_le_bytes()
}

/// GHASH over whole groups of eight blocks with one reduction each: the blocks
/// are collected here until there are eight, or until the end.
struct Hash<'a, E> {
    powers: &'a Powers,
    y: u128,
    blocks: [[u8; 16]; 8],
    count: usize,
    engine: core::marker::PhantomData<E>,
}

impl<'a, E: Engine> Hash<'a, E> {
    /// # Safety
    ///
    /// This processor has the instructions of `E`.
    unsafe fn new(powers: &'a Powers) -> Self {
        Hash {
            powers,
            y: 0,
            blocks: [[0; 16]; 8],
            count: 0,
            engine: core::marker::PhantomData,
        }
    }

    #[inline(always)]
    fn block(&mut self, block: [u8; 16]) {
        self.blocks[self.count] = block;
        self.count += 1;
        if self.count == 8 {
            self.group(8);
        }
    }

    /// Absorbs the first `count` of `blocks`.
    #[inline(always)]
    fn group(&mut self, count: usize) {
        // SAFETY: a value of this type is made only where the processor has the
        // instructions of `E` (`new`); `1 <= count <= 8`.
        self.y = unsafe { E::group(self.powers, self.y, &self.blocks, count) };
        self.count = 0;
    }

    /// `bytes`, the last block filled up with zeroes.
    fn bytes(&mut self, bytes: &[u8]) {
        let (whole, rest) = bytes.as_chunks::<16>();
        for block in whole {
            self.block(*block);
        }
        if !rest.is_empty() {
            let mut last = [0u8; 16];
            last[..rest.len()].copy_from_slice(rest);
            self.block(last);
        }
    }

    /// The hash after the lengths block.
    fn finish(mut self, aad_len: usize, len: usize) -> u128 {
        let (aad_bits, bits) = bit_lengths(aad_len, len);
        let mut lengths = [0u8; 16];
        lengths[..8].copy_from_slice(&aad_bits.to_be_bytes());
        lengths[8..].copy_from_slice(&bits.to_be_bytes());
        self.block(lengths);
        if self.count > 0 {
            self.group(self.count);
        }
        self.y
    }
}

/// Encrypts or decrypts `len` bytes from `src` to `dst` with the `keystream`.
///
/// # Safety
///
/// As `Ops::seal`.
#[inline(always)]
unsafe fn ctr<E: Engine>(
    keystream: &mut Keystream<'_, E>,
    src: *const u8,
    dst: *mut u8,
    len: usize,
) {
    #[cfg(test)]
    tests::CTR_CALLS.with(|calls| calls.set(calls.get() + 1));
    let xor = |block: &mut [u8; 16], keystream: &[u8; 16]| {
        let x = u128::from_ne_bytes(*block) ^ u128::from_ne_bytes(*keystream);
        *block = x.to_ne_bytes();
    };
    let mut done = 0;
    while len - done >= 16 {
        let mut used = 0;
        for k in keystream.rest().iter().take((len - done) / 16) {
            // SAFETY: `done + 16 <= len`, within both ranges, which are identical or
            // disjoint: this block is read whole before it is written.
            let mut block = unsafe { src.add(done).cast::<[u8; 16]>().read_unaligned() };
            xor(&mut block, k);
            // SAFETY: as above.
            unsafe { dst.add(done).cast::<[u8; 16]>().write_unaligned(block) };
            done += 16;
            used += 1;
        }
        keystream.used += used;
    }
    let n = len - done;
    if n > 0 {
        let mut block = [0u8; 16];
        // SAFETY: as above, for the last `n < 16` bytes.
        unsafe { core::ptr::copy_nonoverlapping(src.add(done), block.as_mut_ptr(), n) };
        xor(&mut block, &keystream.next());
        // SAFETY: as above.
        unsafe { core::ptr::copy_nonoverlapping(block.as_ptr(), dst.add(done), n) };
    }
}

/// # Safety
///
/// As `Ops::seal`, with a store that `setup` made, on a processor with the
/// instructions of `E`.
#[inline(always)]
unsafe fn seal<E: Engine, const STACK: usize>(
    store: &Store,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
) -> [u8; 16] {
    // SAFETY: `setup` made the `soft` field.
    let k = unsafe { &store.soft };
    let mut tag = [0u8; 16];
    secret_bytes::with_clean_stack::<STACK, _>(|| {
        // SAFETY: the caller's processor. (One after the other: a pair of the two would
        // be a copy of both.)
        let mut keystream = unsafe { Keystream::<E>::new(k, nonce, len) };
        let mask = u128::from_be_bytes(keystream.next());
        // SAFETY: as above.
        let mut hash = unsafe { Hash::<E>::new(&k.powers) };
        hash.bytes(aad);
        // One after the other: with each block hashed as soon as it is encrypted, 1316
        // bytes took 2 to 6 percent longer (Zen 5).
        // SAFETY: the caller's contract; `ctr` has written the `len` bytes at `dst`,
        // which are the caller's alone.
        unsafe {
            ctr(&mut keystream, src, dst, len);
            hash.bytes(core::slice::from_raw_parts(dst, len));
        }
        tag = (hash.finish(aad.len(), len) ^ mask).to_be_bytes();
    });
    tag
}

/// # Safety
///
/// As `Ops::open`, with a store that `setup` made, on a processor with the
/// instructions of `E`.
#[inline(always)]
unsafe fn open<E: Engine, const STACK: usize>(
    store: &Store,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
    tag: &[u8; 16],
) -> bool {
    // SAFETY: `setup` made the `soft` field.
    let k = unsafe { &store.soft };
    // Written by reference: a `bool` that is returned leaves the rest of its
    // register behind, in which the two tags were compared.
    let mut authentic = false;
    secret_bytes::with_clean_stack::<STACK, _>(|| {
        // SAFETY: the caller's processor. (One after the other: a pair of the two would
        // be a copy of both.)
        let mut keystream = unsafe { Keystream::<E>::new(k, nonce, len) };
        let mask = u128::from_be_bytes(keystream.next());
        // SAFETY: as above.
        let mut hash = unsafe { Hash::<E>::new(&k.powers) };
        hash.bytes(aad);
        // SAFETY: `src` is readable for `len` bytes.
        hash.bytes(unsafe { core::slice::from_raw_parts(src, len) });
        let expected = (hash.finish(aad.len(), len) ^ mask).to_be_bytes();
        // Whether the message is authentic is not secret: the caller learns it,
        // and so does whoever sent it, from what the receiver does next.
        if !secret_bytes::Mask::equal_bytes(&expected, tag).declassify() {
            if !core::ptr::eq(src, dst) {
                // SAFETY: `dst` is writable for `len` bytes.
                unsafe { dst.write_bytes(0, len) };
            }
            return;
        }
        // SAFETY: the caller's contract.
        unsafe { ctr(&mut keystream, src, dst, len) };
        authentic = true;
    });
    authentic
}

/// # Safety
///
/// As `Ops::seal`, with a store that `setup` made.
unsafe fn seal_portable(
    store: &Store,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
) -> [u8; 16] {
    // SAFETY: the caller's contract; every processor has `Portable`'s.
    unsafe { seal::<Portable, STACK>(store, nonce, aad, src, dst, len) }
}

/// # Safety
///
/// As `Ops::open`, with a store that `setup` made.
unsafe fn open_portable(
    store: &Store,
    nonce: Nonce,
    aad: &[u8],
    src: *const u8,
    dst: *mut u8,
    len: usize,
    tag: &[u8; 16],
) -> bool {
    // SAFETY: the caller's contract; every processor has `Portable`'s.
    unsafe { open::<Portable, STACK>(store, nonce, aad, src, dst, len, tag) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::aes::{self, Plane, Rows, Stored, Wide};
    use super::{ctr, Engine, Keystream, Nonce, Store};
    use std::cell::Cell;

    std::thread_local! {
        /// How often [`ctr`] was called: the only place that writes a plaintext.
        pub(crate) static CTR_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    /// What `gcm::keystream` is for the fast kernels: the keystream after
    /// `singles + 8 * eights` data blocks, through the real `ctr`, and `AES_K` of
    /// the blocks in `want` by `portable`'s AES.
    ///
    /// The message is of 36 blocks after those skipped: with a kernel of 16
    /// blocks, the last batch is one of 8 for some values of `singles`, and one
    /// of 16 for the others.
    ///
    /// # Safety
    ///
    /// `store` was set up by this kernel, on a processor with the instructions
    /// of `E`.
    pub(crate) unsafe fn keystream<E: Engine>(
        store: &Store,
        nonce: Nonce,
        singles: usize,
        eights: u64,
        want: &mut Vec<[u8; 16]>,
    ) -> Vec<[u8; 16]> {
        // SAFETY: the caller's contract.
        let k = unsafe { &store.soft };
        let mut got = vec![[0u8; 16]; 36];
        // SAFETY: the caller's processor.
        let mut keystream = unsafe { Keystream::<E>::new(k, nonce, 16 * (singles + got.len())) };
        for _ in 0..=singles {
            keystream.next();
        }
        // The blocks skipped: the batch that is there is made again further on.
        keystream.counter = keystream.counter.wrapping_add((8 * eights) as u32);
        keystream.left += keystream.made;
        keystream.make();
        let p = got.as_mut_ptr().cast::<u8>();
        // SAFETY: the 16 * 36 bytes of `got`, in place.
        unsafe { ctr(&mut keystream, p, p, 16 * got.len()) };
        want.truncate(got.len());
        for eight in want.as_chunks_mut::<8>().0 {
            // SAFETY: `Native` is of the whole build.
            unsafe { aes::encrypt::<aes::Native>(&k.round_keys, eight) };
        }
        let whole = want.len() / 8 * 8;
        let mut rest = [[0u8; 16]; 8];
        rest[..want.len() - whole].copy_from_slice(&want[whole..]);
        // SAFETY: as above.
        unsafe { aes::encrypt::<aes::Native>(&k.round_keys, &mut rest) };
        let n = want.len() - whole;
        want[whole..].copy_from_slice(&rest[..n]);
        got
    }

    /// The S-box by its definition (FIPS 197 §5.1.1): the inverse in GF(2^8)
    /// as `x^254`, then the affine map.
    fn sbox(x: u8) -> u8 {
        let mul = |mut a: u8, mut b: u8| {
            let mut r = 0;
            while b != 0 {
                if b & 1 != 0 {
                    r ^= a;
                }
                a = (a << 1) ^ if a & 0x80 != 0 { 0x1b } else { 0 };
                b >>= 1;
            }
            r
        };
        let mut inv = 1;
        for _ in 0..254 {
            inv = mul(inv, x);
        }
        // b_i + b_(i+4) + b_(i+5) + b_(i+6) + b_(i+7) + c_i.
        inv ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63
    }

    #[test]
    fn s_box_circuit_for_all_bytes() {
        assert_eq!((sbox(0), sbox(1), sbox(0x53)), (0x63, 0x7c, 0xed));
        for x in 0..=255u8 {
            let mut planes = [0u8; 8];
            for (i, p) in planes.iter_mut().enumerate() {
                *p = 0u8.wrapping_sub((x >> i) & 1);
            }
            aes::sub_bytes(&mut planes);
            let mut y = 0x63;
            for (i, p) in planes.iter().enumerate() {
                y ^= (p & 1) << i;
                assert!(*p == 0 || *p == 0xff);
            }
            assert_eq!(y, sbox(x), "{x:#04x}");
        }
    }

    fn encrypt_one<P: Stored>(key: &[u8; 32], block: [u8; 16]) -> [u8; 16] {
        let mut rk = [[0u8; 16]; 15];
        aes::schedule(key, &mut rk);
        let mut keys = [[P::broadcast(&[0; 16])[0]; 8]; 15];
        aes::expand(&rk, &mut keys);
        let mut blocks = [[0u8; 16]; 8];
        for (i, b) in blocks.iter_mut().enumerate() {
            *b = block;
            b[0] ^= i as u8;
        }
        // SAFETY: the stored planes are of the whole build.
        unsafe { aes::encrypt::<P>(&keys, &mut blocks) };
        // Every block is one of its own: block i was the input with byte 0
        // changed, and comes out different from block 0.
        for b in &blocks[1..] {
            assert_ne!(*b, blocks[0]);
        }
        blocks[0]
    }

    /// FIPS 197 appendix C.3.
    #[test]
    fn fips_197_c3() {
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let plain: [u8; 16] = core::array::from_fn(|i| (i as u8) * 0x11);
        let cipher = [
            0x8e, 0xa2, 0xb7, 0xca, 0x51, 0x67, 0x45, 0xbf, 0xea, 0xfc, 0x49, 0x90, 0x4b, 0x49,
            0x60, 0x89,
        ];
        assert_eq!(encrypt_one::<Wide>(&key, plain), cipher);
        assert_eq!(encrypt_one::<Rows>(&key, plain), cipher);
        assert_eq!(encrypt_one::<aes::Native>(&key, plain), cipher);
    }

    /// FIPS 197 appendix A.3: the key expansion of AES-256.
    #[test]
    fn fips_197_a3() {
        let key = [
            0x60, 0x3d, 0xeb, 0x10, 0x15, 0xca, 0x71, 0xbe, 0x2b, 0x73, 0xae, 0xf0, 0x85, 0x7d,
            0x77, 0x81, 0x1f, 0x35, 0x2c, 0x07, 0x3b, 0x61, 0x08, 0xd7, 0x2d, 0x98, 0x10, 0xa3,
            0x09, 0x14, 0xdf, 0xf4,
        ];
        let mut rk = [[0u8; 16]; 15];
        aes::schedule(&key, &mut rk);
        // w[56..60].
        assert_eq!(
            rk[14],
            [
                0xfe, 0x48, 0x90, 0xd1, 0xe6, 0x18, 0x8d, 0x0b, 0x04, 0x6d, 0xf3, 0x44, 0x70, 0x6c,
                0x63, 0x1e
            ]
        );
    }

    /// The planes of every kind agree on every operation.
    #[test]
    fn planes_agree() {
        let blocks: [[u8; 16]; 8] =
            core::array::from_fn(|b| core::array::from_fn(|i| (b * 37 + i * 101 + 5) as u8));
        fn via<P: Plane>(blocks: &[[u8; 16]; 8], op: impl Fn(P) -> P) -> [[u8; 16]; 8] {
            // SAFETY: the planes of the tests are of the whole build.
            let planes = unsafe { P::pack(blocks) }.map(op);
            let mut out = [[0; 16]; 8];
            P::unpack(&planes, &mut out);
            out
        }
        macro_rules! agree {
            ($($op:ident $(::<$k:literal>)?),*) => {$({
                let want = via::<Wide>(&blocks, |p| p.$op$(::<$k>)?());
                assert_eq!(via::<Rows>(&blocks, |p| p.$op$(::<$k>)?()), want);
                assert_eq!(via::<aes::Native>(&blocks, |p| p.$op$(::<$k>)?()), want);
            })*};
        }
        agree!(clone, last, rho::<0>, rho::<1>, rho::<2>, rho::<3>);
        agree!(rho2::<0>, rho2::<1>, rho2::<2>, rho2::<3>);
        assert_eq!(via::<Wide>(&blocks, |p| p), blocks);
        fn s_box<P: Plane>(blocks: &[[u8; 16]; 8]) -> [[u8; 16]; 8] {
            // SAFETY: as above.
            let (mut planes, mut out) = (unsafe { P::pack(blocks) }, [[0; 16]; 8]);
            P::sub_bytes(&mut planes);
            P::unpack(&planes, &mut out);
            out
        }
        let want = blocks.map(|b| b.map(|x| sbox(x) ^ 0x63));
        assert_eq!(s_box::<Wide>(&blocks), want);
        assert_eq!(s_box::<Rows>(&blocks), want);
        assert_eq!(s_box::<aes::Native>(&blocks), want);
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("ssse3") {
            let ssse3 = |op: fn(aes::ssse3::V) -> aes::ssse3::V| {
                // SAFETY: this processor has SSSE3.
                let planes = unsafe { aes::ssse3::V::pack(&blocks) }.map(op);
                let mut out = [[0; 16]; 8];
                aes::ssse3::V::unpack(&planes, &mut out);
                out
            };
            assert_eq!(ssse3(|p| p), blocks);
            assert_eq!(ssse3(Plane::last), via::<Wide>(&blocks, Plane::last));
            assert_eq!(
                ssse3(Plane::rho::<1>),
                via::<Wide>(&blocks, Plane::rho::<1>)
            );
            assert_eq!(
                ssse3(Plane::rho::<3>),
                via::<Wide>(&blocks, Plane::rho::<3>)
            );
            assert_eq!(
                ssse3(Plane::rho2::<1>),
                via::<Wide>(&blocks, Plane::rho2::<1>)
            );
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            use aes::avx2::W;
            let mut sixteen = [[0u8; 16]; 16];
            sixteen[..8].copy_from_slice(&blocks);
            for (i, b) in sixteen[8..].iter_mut().enumerate() {
                *b = blocks[7 - i].map(|x| x.rotate_left(3));
            }
            let wide = |op: fn(W) -> W| {
                // SAFETY: this processor has AVX2.
                let planes = unsafe { W::pack(&sixteen) }.map(op);
                let mut out = [[0; 16]; 16];
                W::unpack(&planes, &mut out);
                out
            };
            let halves = |op: fn(Wide) -> Wide| {
                let mut out = [[0; 16]; 16];
                for (half, o) in sixteen.chunks(8).zip(out.chunks_mut(8)) {
                    let half: &[[u8; 16]; 8] = half.try_into().unwrap();
                    o.copy_from_slice(&via::<Wide>(half, op));
                }
                out
            };
            assert_eq!(wide(|p| p), sixteen);
            assert_eq!(wide(Plane::last), halves(Plane::last));
            assert_eq!(wide(Plane::rho::<2>), halves(Plane::rho::<2>));
            assert_eq!(wide(Plane::rho2::<1>), halves(Plane::rho2::<1>));
        }
        // Round keys in each form, turned by each number of columns.
        fn round_key<P: Stored>(rk: &[u8; 16], j: u32, constant: u8) -> [[u8; 16]; 8] {
            let mut out = [[0; 16]; 8];
            P::unpack(&P::round_key(rk, j, constant), &mut out);
            out
        }
        for (j, rk) in blocks.iter().enumerate() {
            let (j, constant) = ((j % 4) as u32, [0, 0x63][j / 4]);
            let want = round_key::<Wide>(rk, j, constant);
            assert_eq!(round_key::<Rows>(rk, j, constant), want);
            assert_eq!(round_key::<aes::Native>(rk, j, constant), want);
            let mut turned = [0u8; 16];
            for r in 0..4 {
                for c in 0..4 {
                    turned[r + 4 * c] = rk[r + 4 * ((c + 4 - (j as usize * r) % 4) % 4)] ^ constant;
                }
            }
            assert_eq!(want, [turned; 8]);
        }
        // rho by one row and one column, by its definition on the state.
        let moved = via::<Wide>(&blocks, |p| p.rho::<1>());
        for (b, m) in blocks.iter().zip(&moved) {
            for r in 0..4 {
                for c in 0..4 {
                    assert_eq!(m[r + 4 * c], b[(r + 1) % 4 + 4 * ((c + 1) % 4)]);
                }
            }
        }
    }
}
