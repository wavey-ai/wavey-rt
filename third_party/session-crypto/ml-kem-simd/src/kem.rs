//! ML-KEM-768: the algorithms of FIPS 203, sections 5 and 6, without randomness.
//!
//! Transforms of secrets are kept multiplied by a constant, which makes up for the
//! divisions in [`Backend::dot`] and [`Backend::inverse_ntt`]: see
//! [`Factor::SCALED`].

use crate::field::{Factor, NoiseTable};
use crate::lanes::{self, Job, Plan, LONG_RATE, SHA3, SHAKE};
use crate::simd::{Backend, Poly, Prepared, BLOCK};
use crate::{CIPHERTEXT_LEN, DECAPSULATION_KEY_LEN, ENCAPSULATION_KEY_LEN};
use keccak_simd::sha3_512;
use secret_bytes::{memcheck, Mask, Plain, Secret};

/// `k` of ML-KEM-768.
const K: usize = 3;
/// `12 k` times 32: three transforms, encoded.
const VECTOR_LEN: usize = 384 * K;

/// An encapsulation key with all that can be computed from it beforehand. No secret.
#[derive(Clone)]
pub(crate) struct Public {
    a: [[Poly; K]; K],
    t: [Poly; K],
    /// `H(ek)`.
    h: [u8; 32],
}

/// What a decapsulation key adds to that.
#[derive(Clone, Copy)]
pub(crate) struct Private {
    /// Scaled.
    s: [Prepared; K],
    z: [u8; 32],
}

// SAFETY: all zeroes are a value, and it owns nothing.
unsafe impl Plain for Private {}

/// The randomness of an encryption.
#[derive(Clone, Copy)]
struct Noise {
    /// Scaled.
    y: [Prepared; K],
    e1: [Poly; K],
    e2: Poly,
}

/// Room for the secrets of an operation, made and wiped by its caller, so that the
/// functions here need little of the stack. This one is for the making of a key.
#[derive(Clone, Copy)]
pub(crate) struct KeyRoom {
    /// `ρ || σ`.
    derived: [u8; 64],
    z: [u8; 32],
    e: [Poly; K],
    w: Poly,
}

/// For an encapsulation.
#[derive(Clone, Copy)]
pub(crate) struct EncapsulationRoom {
    noise: Noise,
    w: Poly,
    /// `K || r`.
    derived: [u8; 64],
}

/// For a decapsulation.
#[derive(Clone, Copy)]
pub(crate) struct DecapsulationRoom {
    /// While the message is not known, `u` and `v` are where the errors will be.
    again: EncapsulationRoom,
    /// `m || h`, for `G`.
    message: [u8; 64],
    rejection: [u8; 32],
    ciphertext: [u8; CIPHERTEXT_LEN],
}

// SAFETY: all zeroes are a value, and it owns nothing.
unsafe impl Plain for KeyRoom {}
// SAFETY: as above.
unsafe impl Plain for EncapsulationRoom {}
// SAFETY: as above.
unsafe impl Plain for DecapsulationRoom {}

impl Public {
    pub(crate) const ZERO: Self = Self {
        a: [[Poly::ZERO; K]; K],
        t: [Poly::ZERO; K],
        h: [0; 32],
    };
}

/// Part `i` of three encoded transforms.
#[inline(always)]
fn part(bytes: &[u8], i: usize) -> &[u8; 384] {
    bytes[384 * i..384 * (i + 1)].try_into().expect("384 bytes")
}

#[inline(always)]
fn part_mut(bytes: &mut [u8], i: usize) -> &mut [u8; 384] {
    (&mut bytes[384 * i..384 * (i + 1)])
        .try_into()
        .expect("384 bytes")
}

/// The first bytes of the output of a job.
#[inline(always)]
fn start_of<const LEN: usize>(bytes: &[u8; BLOCK]) -> &[u8; LEN] {
    bytes.first_chunk().expect("shorter than a block")
}

/// Picks one of three numbers of lanes that are known when this is compiled.
macro_rules! run {
    ($width:expr, $b:expr, $($arg:expr),*) => {
        match $width {
            2 => lanes::run::<_, _, 2>($b, $($arg),*),
            4 => lanes::run::<_, _, 4>($b, $($arg),*),
            _ => lanes::run::<_, _, 8>($b, $($arg),*),
        }
    };
}

/// All entries of the matrix, by rows.
const ENTRIES: [Job; K * K] = {
    let mut jobs = [Job::Derive; K * K];
    let mut n = 0;
    while n < K * K {
        jobs[n] = Job::Entry(n / K, n % K);
        n += 1;
    }
    jobs
};

/// Algorithm 13, with `H(ek)`: `ek` is written as its rows become known, and hashed
/// as it is written.
struct KeyGen<'a, B> {
    b: B,
    sigma: &'a [u8; 32],
    a: &'a mut [[Poly; K]; K],
    ek: &'a mut [u8; ENCAPSULATION_KEY_LEN],
    s: &'a mut [Prepared; K],
    /// Divided by 128, as the products with `s` will be.
    e: &'a mut [Poly; K],
    w: &'a mut Poly,
    /// Jobs that are done, a bit for each: entries, and then noise.
    done: u32,
    /// Rows of `ek` that are written.
    rows: usize,
}

impl<B: Backend> KeyGen<'_, B> {
    const NOISE: u32 = (K * K) as u32;

    /// What row `i` waits for: its entries, all of `s`, and its part of `e`.
    const fn needed(i: usize) -> u32 {
        0b111 << (K * i) | 0b111 << Self::NOISE | 1 << (Self::NOISE as usize + K + i)
    }
}

impl<B: Backend> Plan for KeyGen<'_, B> {
    #[inline(always)]
    fn block(&self, i: usize) -> Option<[&[u8]; 2]> {
        let end = (LONG_RATE * (i + 1)).min(ENCAPSULATION_KEY_LEN);
        // After the rows comes `ρ`, which is there from the start.
        (end.min(VECTOR_LEN) <= 384 * self.rows).then(|| [&self.ek[LONG_RATE * i..end], &[]])
    }
    #[inline(always)]
    fn seed(&self, job: Job) -> Option<&[u8]> {
        Some(match job {
            Job::Noise(_) => self.sigma,
            _ => &self.ek[VECTOR_LEN..],
        })
    }
    #[inline(always)]
    fn entry(&mut self, i: usize, j: usize) -> &mut Poly {
        &mut self.a[i][j]
    }
    #[inline(always)]
    fn done(&mut self, job: Job, bytes: &[u8; BLOCK]) {
        let b = self.b;
        self.done |= match job {
            Job::Entry(i, j) => 1 << (K * i + j),
            Job::Noise(n) => {
                if n < K {
                    b.noise(start_of(bytes), NoiseTable::SCALED, self.w);
                    b.ntt(self.w);
                    // For the sake of decapsulations, in which the other factor is a
                    // transform too.
                    b.scale(self.w, Factor::ONE);
                    b.prepare(self.w, &mut self.s[n]);
                } else {
                    let e = &mut self.e[n - K];
                    b.noise(start_of(bytes), NoiseTable::OVER_128, e);
                    b.ntt(e);
                }
                1 << (Self::NOISE as usize + n)
            }
            Job::Derive => unreachable!("not in this queue"),
        };
        while self.rows < K && self.done & Self::needed(self.rows) == Self::needed(self.rows) {
            let i = self.rows;
            b.dot(self.a[i].each_ref(), self.s, self.w);
            b.add(self.w, &self.e[i]);
            b.encode(self.w, Factor::TIMES_128, part_mut(self.ek, i));
            self.rows += 1;
        }
    }
}

/// The start of `ML-KEM.KeyGen_internal(d, z)`, algorithm 16, with `seed = d || z`:
/// `(ρ, σ) = G(d || k)`.
pub(crate) fn derive(seed: &[u8; 64], room: &mut KeyRoom) {
    let (d, z) = seed.split_at(32);
    sha3_512(&[d, &[K as u8]], &mut room.derived);
    room.z.copy_from_slice(z);
}

/// In place of [`derive`], with `ρ || σ` as it is given.
pub(crate) fn set_derived(derived: &[u8; 64], z: &[u8; 32], room: &mut KeyRoom) {
    room.derived.copy_from_slice(derived);
    room.z.copy_from_slice(z);
}

/// The rest of `ML-KEM.KeyGen_internal`, after [`derive`].
pub(crate) fn generate<B: Backend>(
    b: B,
    ek: &mut [u8; ENCAPSULATION_KEY_LEN],
    public: &mut Public,
    private: &mut Private,
    room: &mut KeyRoom,
) {
    private.z.copy_from_slice(&room.z);
    // Best with 2, 4 and 8 lanes: `s` and `e` as late as the second row allows.
    const QUEUE: [Job; K * K + 2 * K] = {
        let mut jobs = [Job::Derive; K * K + 2 * K];
        let mut n = 0;
        while n < 2 * K {
            jobs[n] = ENTRIES[n];
            jobs[2 * K + n] = Job::Noise(n);
            n += 1;
        }
        while n < K * K {
            jobs[2 * K + n] = ENTRIES[n];
            n += 1;
        }
        jobs
    };
    let (rho, sigma) = room
        .derived
        .split_first_chunk_mut::<32>()
        .expect("64 bytes");
    // It is a part of the encapsulation key.
    memcheck::mark_public(rho);
    ek[VECTOR_LEN..].copy_from_slice(rho);
    let mut plan = KeyGen {
        b,
        sigma: (&*sigma).try_into().expect("32 bytes"),
        a: &mut public.a,
        ek,
        s: &mut private.s,
        e: &mut room.e,
        w: &mut room.w,
        done: 0,
        rows: 0,
    };
    run!(B::KEY_LANES, b, &mut plan, &QUEUE, SHA3, &mut public.h);
    // This is what the encapsulation key is for.
    memcheck::mark_public(ek);
    memcheck::mark_public(&mut public.h);
    for (i, t) in public.t.iter_mut().enumerate() {
        b.decode(part(ek, i), t);
    }
}

/// The matrix, and `H(ek)` at the same time.
struct Expand<'a> {
    ek: &'a [u8; ENCAPSULATION_KEY_LEN],
    a: &'a mut [[Poly; K]; K],
}

impl Plan for Expand<'_> {
    #[inline(always)]
    fn block(&self, i: usize) -> Option<[&[u8]; 2]> {
        let end = (LONG_RATE * (i + 1)).min(ENCAPSULATION_KEY_LEN);
        Some([&self.ek[LONG_RATE * i..end], &[]])
    }
    #[inline(always)]
    fn seed(&self, _: Job) -> Option<&[u8]> {
        Some(&self.ek[VECTOR_LEN..])
    }
    #[inline(always)]
    fn entry(&mut self, i: usize, j: usize) -> &mut Poly {
        &mut self.a[i][j]
    }
    #[inline(always)]
    fn done(&mut self, _: Job, _: &[u8; BLOCK]) {}
}

impl Public {
    /// The modulus check of section 7.2.
    pub(crate) fn is_valid<B: Backend>(b: B, ek: &[u8; ENCAPSULATION_KEY_LEN]) -> bool {
        let mut t = Poly::ZERO;
        (0..K).fold(true, |valid, i| valid & b.decode(part(ek, i), &mut t))
    }

    /// Computes all of it from an encapsulation key.
    pub(crate) fn expand<B: Backend>(&mut self, b: B, ek: &[u8; ENCAPSULATION_KEY_LEN]) {
        for (i, t) in self.t.iter_mut().enumerate() {
            b.decode(part(ek, i), t);
        }
        let mut plan = Expand { ek, a: &mut self.a };
        run!(B::MATRIX_LANES, b, &mut plan, &ENTRIES, SHA3, &mut self.h);
    }
}

impl Noise {
    /// Lines 9 to 17 of algorithm 14: takes the output of `PRF_2(r, n)`.
    #[inline(always)]
    fn take<B: Backend>(&mut self, b: B, n: usize, bytes: &[u8; 128], w: &mut Poly) {
        match n {
            0..K => {
                b.noise(bytes, NoiseTable::SCALED, w);
                b.ntt(w);
                b.prepare(w, &mut self.y[n]);
            }
            K..6 => b.noise(bytes, NoiseTable::PLAIN, &mut self.e1[n - K]),
            _ => b.noise(bytes, NoiseTable::PLAIN, &mut self.e2),
        }
    }
}

/// `K-PKE.Encrypt`, algorithm 14, from line 18 on. Adds `m` to `noise.e2`.
fn encrypt<B: Backend>(
    b: B,
    public: &Public,
    m: &[u8; 32],
    noise: &mut Noise,
    w: &mut Poly,
    ciphertext: &mut [u8; CIPHERTEXT_LEN],
) {
    let (c1, c2) = ciphertext.split_at_mut(320 * K);
    for (i, c1) in c1.as_chunks_mut::<320>().0.iter_mut().enumerate() {
        let column = [&public.a[0][i], &public.a[1][i], &public.a[2][i]];
        b.dot(column, &noise.y, w);
        b.inverse_ntt(w);
        b.compress_10(w, &noise.e1[i], c1);
    }
    b.dot(public.t.each_ref(), &noise.y, w);
    b.inverse_ntt(w);
    b.add_message(m, &mut noise.e2);
    b.compress_4(w, &noise.e2, c2.try_into().expect("128 bytes"));
}

/// `ML-KEM.Encaps_internal(ek, m)`, algorithm 17.
pub(crate) fn encapsulate<B: Backend>(
    b: B,
    public: &Public,
    m: &[u8; 32],
    ciphertext: &mut [u8; CIPHERTEXT_LEN],
    shared_secret: &mut [u8; 32],
    room: &mut EncapsulationRoom,
) {
    sha3_512(&[m, &public.h], &mut room.derived);
    let (k, r) = room.derived.split_at(32);
    let r = r.try_into().expect("32 bytes");
    let (noise, w) = (&mut room.noise, &mut room.w);
    if B::NOISE_LANES == 8 {
        lanes::noise::<_, 8>(b, r, |n, bytes| noise.take(b, n, start_of(bytes), w));
    } else {
        lanes::noise::<_, 7>(b, r, |n, bytes| noise.take(b, n, start_of(bytes), w));
    }
    encrypt(b, public, m, noise, w, ciphertext);
    shared_secret.copy_from_slice(k);
    // It is sent.
    memcheck::mark_public(ciphertext);
}

/// `G(m || h)`, then the noise of the encryption, and `J(z || c)` at the same time.
struct Reencrypt<'a, B> {
    b: B,
    z: &'a [u8; 32],
    ciphertext: &'a [u8; CIPHERTEXT_LEN],
    message: &'a [u8; 64],
    derived: &'a mut [u8; 64],
    is_derived: bool,
    noise: &'a mut Noise,
    w: &'a mut Poly,
}

impl<B: Backend> Plan for Reencrypt<'_, B> {
    #[inline(always)]
    fn block(&self, i: usize) -> Option<[&[u8]; 2]> {
        let end = (LONG_RATE * (i + 1) - 32).min(CIPHERTEXT_LEN);
        Some(match i {
            0 => [self.z, &self.ciphertext[..end]],
            _ => [&self.ciphertext[LONG_RATE * i - 32..end], &[]],
        })
    }
    #[inline(always)]
    fn seed(&self, job: Job) -> Option<&[u8]> {
        match job {
            Job::Derive => Some(self.message),
            _ => self.is_derived.then_some(&self.derived[32..]),
        }
    }
    #[inline(always)]
    fn entry(&mut self, _: usize, _: usize) -> &mut Poly {
        unreachable!("not in this queue")
    }
    #[inline(always)]
    fn done(&mut self, job: Job, bytes: &[u8; BLOCK]) {
        if let Job::Noise(n) = job {
            self.noise.take(self.b, n, start_of(bytes), self.w);
        } else {
            self.derived.copy_from_slice(&bytes[..64]);
            self.is_derived = true;
        }
    }
}

/// `ML-KEM.Decaps_internal(dk, c)`, algorithm 18.
pub(crate) fn decapsulate<B: Backend>(
    b: B,
    public: &Public,
    private: &Private,
    ciphertext: &[u8; CIPHERTEXT_LEN],
    shared_secret: &mut [u8; 32],
    room: &mut DecapsulationRoom,
) {
    // `K-PKE.Decrypt`, algorithm 15.
    let (c1, c2) = ciphertext.split_at(320 * K);
    let Noise { e1: u, e2: v, .. } = &mut room.again.noise;
    let w = &mut room.again.w;
    for (i, u) in u.iter_mut().enumerate() {
        b.decompress_10(&c1.as_chunks().0[i], u);
        b.ntt(u);
    }
    b.dot(u.each_ref(), &private.s, w);
    b.inverse_ntt(w);
    b.decompress_4(c2.try_into().expect("128 bytes"), v);
    let (m, h) = room
        .message
        .split_first_chunk_mut::<32>()
        .expect("64 bytes");
    b.message(v, w, m);
    h.copy_from_slice(&public.h);

    const QUEUE: [Job; 8] = {
        let mut jobs = [Job::Derive; 8];
        let mut n = 0;
        while n < 7 {
            jobs[n + 1] = Job::Noise(n);
            n += 1;
        }
        jobs
    };
    let mut plan = Reencrypt {
        b,
        z: &private.z,
        ciphertext,
        message: &room.message,
        derived: &mut room.again.derived,
        is_derived: false,
        noise: &mut room.again.noise,
        w: &mut room.again.w,
    };
    run!(
        B::REJECTION_LANES,
        b,
        &mut plan,
        &QUEUE,
        SHAKE,
        &mut room.rejection
    );
    let m = room.message.first_chunk().expect("64 bytes");
    encrypt(
        b,
        public,
        m,
        &mut room.again.noise,
        &mut room.again.w,
        &mut room.ciphertext,
    );

    // Whether they are the same is secret: the caller gets a key in either case, and
    // is not told which.
    let same = Mask::equal_bytes(ciphertext, &room.ciphertext);
    shared_secret.copy_from_slice(&room.rejection);
    same.assign(shared_secret, &room.again.derived[..32]);
}

/// The decapsulation key as in the standard: `dk_PKE || ek || H(ek) || z`.
pub(crate) fn write<B: Backend>(
    b: B,
    ek: &[u8; ENCAPSULATION_KEY_LEN],
    public: &Public,
    private: &Private,
    dk: &mut [u8; DECAPSULATION_KEY_LEN],
) {
    let mut s = Secret::<Poly>::zeroed();
    let (dk_pke, rest) = dk.split_at_mut(VECTOR_LEN);
    for (i, prepared) in private.s.iter().enumerate() {
        for (s, swapped) in
            s.0.as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(prepared.swapped.0.as_chunks::<2>().0)
        {
            *s = [swapped[1], swapped[0]];
        }
        b.encode(&s, Factor::UNSCALED, part_mut(dk_pke, i));
    }
    rest[..ENCAPSULATION_KEY_LEN].copy_from_slice(ek);
    rest[ENCAPSULATION_KEY_LEN..][..32].copy_from_slice(&public.h);
    rest[ENCAPSULATION_KEY_LEN + 32..].copy_from_slice(&private.z);
}

/// The reverse of [`write`], and whether `dk` passes the hash check of section 7.3.
pub(crate) fn read<B: Backend>(
    b: B,
    dk: &[u8; DECAPSULATION_KEY_LEN],
    ek: &mut [u8; ENCAPSULATION_KEY_LEN],
    public: &mut Public,
    private: &mut Private,
    room: &mut KeyRoom,
) -> bool {
    let (dk_pke, rest) = dk.split_at(VECTOR_LEN);
    for (i, prepared) in private.s.iter_mut().enumerate() {
        // Not all numbers of 12 bits are less than `q`, but the standard has no check
        // for that here, and `ByteDecode_12` reduces them.
        b.decode(part(dk_pke, i), &mut room.w);
        b.scale(&mut room.w, Factor::SCALED);
        b.prepare(&room.w, prepared);
    }
    ek.copy_from_slice(&rest[..ENCAPSULATION_KEY_LEN]);
    let mut h: [u8; 32] = rest[ENCAPSULATION_KEY_LEN..][..32]
        .try_into()
        .expect("32 bytes");
    private
        .z
        .copy_from_slice(&rest[ENCAPSULATION_KEY_LEN + 32..]);
    // These are what the other side has.
    memcheck::mark_public(ek);
    memcheck::mark_public(&mut h);
    // It has no check of the coefficients of this one either.
    public.expand(b, ek);
    public.h == h
}
