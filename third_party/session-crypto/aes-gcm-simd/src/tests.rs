//! Tests of every kernel this CPU can run, the portable one included.
//!
//! The oracle is `tests/support/reference.rs`: AES-256-GCM as the standards
//! write it, a byte and a bit at a time, which shares no code with any kernel.
//! Every test runs each kernel in turn through `RawKey`, so nothing here depends
//! on which kernel the process selected. Kernels the CPU lacks are skipped;
//! `kernels_on_this_cpu` prints which ran, and fails if a kernel named in
//! `AES_GCM_SIMD_TEST_REQUIRE` (comma-separated) is not among them.

#[cfg(target_arch = "x86_64")]
use crate::accel;
use crate::kernel::{bit_lengths, Imp, Kernel, Nonce, Ops, Store};
use crate::key::RawKey;
use crate::self_test::{self, spec};

#[path = "../tests/support/reference.rs"]
mod reference;
use std::fmt;
use std::mem::MaybeUninit;

// ---------------------------------------------------------------------------
// Support
// ---------------------------------------------------------------------------

/// A kernel: what each test runs on. (The crate this comes from had two key
/// sizes; `key_len` is always 32 here.)
#[derive(Clone, Copy)]
struct Target {
    kernel: Kernel,
    key_len: usize,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.kernel)
    }
}

impl Target {
    fn key(self, key: &[u8]) -> Box<RawKey> {
        let key: &[u8; 32] = key.try_into().expect("a 32-byte key");
        let k = RawKey::boxed(self.kernel, key).expect("supported kernel");
        assert_eq!(
            k.kernel(),
            self.kernel,
            "the key runs on the kernel asked for"
        );
        k
    }

    /// Test input that differs from target to target.
    fn rng(self, seed: u64) -> Rng {
        let name = self.kernel.name().bytes();
        Rng(name.fold(seed ^ self.key_len as u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3)
        }))
    }

    fn random_key(self, rng: &mut Rng) -> (Box<RawKey>, Oracle) {
        let bytes = rng.vec(self.key_len);
        (self.key(&bytes), Oracle::new(&bytes))
    }
}

/// The kernels this CPU supports, `portable` included.
fn kernels() -> impl Iterator<Item = Kernel> {
    Kernel::all().filter(|k| k.is_supported())
}

/// Those kernels as targets.
fn targets() -> impl Iterator<Item = Target> {
    kernels().map(|kernel| Target {
        kernel,
        key_len: 32,
    })
}

/// The reference implementation.
struct Oracle(reference::Gcm);

impl Oracle {
    fn new(key: &[u8]) -> Self {
        Self(reference::Gcm::new(key.try_into().expect("a 32-byte key")))
    }

    fn seal(&self, nonce: [u8; 12], aad: &[u8], plain: &[u8]) -> (Vec<u8>, [u8; 16]) {
        self.0.seal(nonce, aad, plain)
    }

    fn open(&self, nonce: [u8; 12], aad: &[u8], cipher: &[u8], tag: &[u8; 16]) -> Option<Vec<u8>> {
        self.0.open(nonce, aad, cipher, tag)
    }
}

/// SplitMix64: deterministic test input.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut b = [0u8; N];
        self.fill(&mut b);
        b
    }

    fn vec(&mut self, len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len];
        self.fill(&mut v);
        v
    }
}

const CANARY: u8 = 0xC3;

/// A byte window at a chosen offset from 64-byte alignment, with canary bytes
/// on both sides: a kernel that writes outside the slice it was given is
/// caught by `check`.
struct Window {
    buf: Vec<u8>,
    off: usize,
    len: usize,
}

impl Window {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![CANARY; capacity + 256],
            off: 0,
            len: 0,
        }
    }

    /// Places a window of `len` bytes whose address is `align` modulo 64.
    fn place(&mut self, align: usize, len: usize) -> &mut [u8] {
        assert!(align < 64 && len + 256 <= self.buf.len());
        self.buf.fill(CANARY);
        let base = self.buf.as_ptr() as usize;
        self.off = (64 - base % 64) % 64 + 64 + align;
        self.len = len;
        let w = &mut self.buf[self.off..self.off + len];
        assert_eq!(w.as_ptr() as usize % 64, align);
        w
    }

    fn put(&mut self, align: usize, data: &[u8]) {
        self.place(align, data.len()).copy_from_slice(data);
    }

    fn fill(&mut self, align: usize, len: usize, byte: u8) {
        self.place(align, len).fill(byte);
    }

    fn get(&self) -> &[u8] {
        &self.buf[self.off..self.off + self.len]
    }

    fn get_mut(&mut self) -> &mut [u8] {
        &mut self.buf[self.off..self.off + self.len]
    }

    #[track_caller]
    fn check(&self, what: &str) {
        let (before, rest) = self.buf.split_at(self.off);
        let after = &rest[self.len..];
        assert!(
            before.iter().chain(after).all(|&b| b == CANARY),
            "{what}: bytes outside the slice were written"
        );
    }
}

/// Scratch windows for one case: source, destination, associated data.
struct Arena {
    src: Window,
    dst: Window,
    aad: Window,
}

impl Arena {
    fn new(max_len: usize, max_aad: usize) -> Self {
        Self {
            src: Window::new(max_len),
            dst: Window::new(max_len),
            aad: Window::new(max_aad),
        }
    }
}

/// One way to forge a datagram.
#[derive(Clone, Copy, Debug)]
enum Tamper {
    /// Flip this bit of the tag.
    Tag(usize),
    /// Flip this bit of the ciphertext (modulo its length; none if empty).
    Cipher(usize),
    /// Flip this bit of the associated data (modulo its length; none if empty).
    Aad(usize),
    /// Flip this bit of the nonce.
    Nonce(usize),
    /// Drop the last ciphertext byte, keep the tag.
    Truncate,
    /// Drop the last byte of the associated data.
    AadTruncate,
}

impl Tamper {
    /// A different forgery for every `n`.
    fn pick(n: usize) -> Tamper {
        match n % 6 {
            0 => Tamper::Tag(n / 6),
            1 => Tamper::Cipher(n / 6),
            2 => Tamper::Aad(n / 6),
            3 => Tamper::Nonce(n / 6),
            4 => Tamper::Truncate,
            _ => Tamper::AadTruncate,
        }
    }

    /// Applies the forgery; `false` if it does not apply to this input.
    fn apply(
        self,
        nonce: &mut [u8; 12],
        aad: &mut Vec<u8>,
        cipher: &mut Vec<u8>,
        tag: &mut [u8; 16],
    ) -> bool {
        fn flip(bytes: &mut [u8], bit: usize) -> bool {
            if bytes.is_empty() {
                return false;
            }
            let bit = bit % (bytes.len() * 8);
            bytes[bit / 8] ^= 1 << (bit % 8);
            true
        }
        match self {
            Tamper::Tag(bit) => flip(tag, bit),
            Tamper::Cipher(bit) => flip(cipher, bit),
            Tamper::Aad(bit) => flip(aad, bit),
            Tamper::Nonce(bit) => flip(nonce, bit),
            Tamper::Truncate => cipher.pop().is_some(),
            Tamper::AadTruncate => aad.pop().is_some(),
        }
    }
}

/// Alignments (modulo 64) of the source, the destination and the AAD.
#[derive(Clone, Copy, Debug)]
struct Align(usize, usize, usize);

/// A forgery must be refused by both call shapes, and must not leave
/// plaintext behind: a separate destination comes back zeroed, an in-place
/// buffer holds the ciphertext it was given.
#[track_caller]
#[allow(clippy::too_many_arguments)]
fn check_rejected(
    key: &RawKey,
    oracle: &Oracle,
    arena: &mut Arena,
    nonce: [u8; 12],
    aad: &[u8],
    cipher: &[u8],
    tag: &[u8; 16],
    align: Align,
    what: &str,
) {
    assert!(
        oracle.open(nonce, aad, cipher, tag).is_none(),
        "{what}: the oracle accepts it"
    );
    arena.aad.put(align.2, aad);

    arena.src.put(align.0, cipher);
    arena.dst.fill(align.1, cipher.len(), 0xA5);
    let ok = key.open(
        nonce,
        arena.aad.get(),
        arena.src.get(),
        arena.dst.get_mut(),
        tag,
    );
    assert!(!ok, "{what}: open accepted a forgery");
    assert!(
        arena.dst.get().iter().all(|&b| b == 0),
        "{what}: open left output behind"
    );
    assert_eq!(arena.src.get(), cipher, "{what}: open changed its input");
    arena.src.check(what);
    arena.dst.check(what);

    arena.dst.put(align.1, cipher);
    let ok = key.open_in_place(nonce, arena.aad.get(), arena.dst.get_mut(), tag);
    assert!(!ok, "{what}: open_in_place accepted a forgery");
    assert_eq!(
        arena.dst.get(),
        cipher,
        "{what}: open_in_place did not restore the datagram"
    );
    arena.dst.check(what);
    assert_eq!(arena.aad.get(), aad, "{what}: the AAD was changed");
    arena.aad.check(what);
}

/// Everything a key must do for one input, against the oracle: seal and open,
/// into a second buffer and in place, byte-identical output, no write outside
/// the slices, inputs untouched, and (if asked) one forgery refused.
#[track_caller]
#[allow(clippy::too_many_arguments)]
fn check_case(
    key: &RawKey,
    oracle: &Oracle,
    arena: &mut Arena,
    nonce: [u8; 12],
    aad: &[u8],
    plain: &[u8],
    align: Align,
    tamper: Option<Tamper>,
) {
    let what = format!(
        "{} len={} aad={} align={align:?} tamper={tamper:?}",
        key.kernel(),
        plain.len(),
        aad.len()
    );
    let what = what.as_str();
    let (want_cipher, want_tag) = oracle.seal(nonce, aad, plain);
    arena.aad.put(align.2, aad);

    // Seal into a second buffer.
    arena.src.put(align.0, plain);
    arena.dst.fill(align.1, plain.len(), 0xA5);
    let tag = key.seal(nonce, arena.aad.get(), arena.src.get(), arena.dst.get_mut());
    assert_eq!(tag, want_tag, "{what}: seal tag");
    assert_eq!(arena.dst.get(), want_cipher, "{what}: seal ciphertext");
    assert_eq!(arena.src.get(), plain, "{what}: seal changed its input");
    arena.src.check(what);
    arena.dst.check(what);

    // Seal in place.
    arena.dst.put(align.1, plain);
    let tag = key.seal_in_place(nonce, arena.aad.get(), arena.dst.get_mut());
    assert_eq!(tag, want_tag, "{what}: seal_in_place tag");
    assert_eq!(
        arena.dst.get(),
        want_cipher,
        "{what}: seal_in_place ciphertext"
    );
    arena.dst.check(what);

    // Open into a second buffer.
    arena.src.put(align.0, &want_cipher);
    arena.dst.fill(align.1, plain.len(), 0xA5);
    let ok = key.open(
        nonce,
        arena.aad.get(),
        arena.src.get(),
        arena.dst.get_mut(),
        &want_tag,
    );
    assert!(ok, "{what}: open refused a genuine datagram");
    assert_eq!(arena.dst.get(), plain, "{what}: open plaintext");
    assert_eq!(
        arena.src.get(),
        want_cipher,
        "{what}: open changed its input"
    );
    arena.src.check(what);
    arena.dst.check(what);

    // Open in place.
    arena.dst.put(align.1, &want_cipher);
    let ok = key.open_in_place(nonce, arena.aad.get(), arena.dst.get_mut(), &want_tag);
    assert!(ok, "{what}: open_in_place refused a genuine datagram");
    assert_eq!(arena.dst.get(), plain, "{what}: open_in_place plaintext");
    arena.dst.check(what);
    assert_eq!(arena.aad.get(), aad, "{what}: the AAD was changed");
    arena.aad.check(what);

    if let Some(tamper) = tamper {
        let (mut n, mut a, mut c, mut t) = (nonce, aad.to_vec(), want_cipher, want_tag);
        if tamper.apply(&mut n, &mut a, &mut c, &mut t) {
            check_rejected(key, oracle, arena, n, &a, &c, &t, align, what);
        }
    }
}

fn unhex(s: &str) -> Vec<u8> {
    if s == "-" {
        return Vec::new();
    }
    assert!(s.len().is_multiple_of(2), "odd hex length");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// One line of a vector file under `tests/data/`.
struct Vector {
    key: Vec<u8>,
    nonce: [u8; 12],
    aad: Vec<u8>,
    /// `None` where the file gives none (a NIST decryption case that fails).
    plain: Option<Vec<u8>>,
    cipher: Vec<u8>,
    tag: [u8; 16],
    genuine: bool,
    id: String,
}

fn parse_vectors(text: &str) -> Vec<Vector> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.starts_with('#') && !line.trim().is_empty())
        .map(|(n, line)| {
            let f: Vec<&str> = line.split_whitespace().collect();
            assert!(
                f.len() == 7 || f.len() == 8,
                "line {}: {} fields",
                n + 1,
                f.len()
            );
            let genuine = match f[6] {
                "ok" => true,
                "bad" => false,
                other => panic!("line {}: result {other}", n + 1),
            };
            Vector {
                key: unhex(f[0]),
                nonce: unhex(f[1]).try_into().expect("96-bit nonce"),
                aad: unhex(f[2]),
                plain: (genuine || f.len() == 8).then(|| unhex(f[3])),
                cipher: unhex(f[4]),
                tag: unhex(f[5]).try_into().expect("128-bit tag"),
                genuine,
                id: f
                    .get(7)
                    .map_or_else(|| format!("line {}", n + 1), |id| format!("tcId {id}")),
            }
        })
        .collect()
}

/// Runs a vector file through every kernel; returns (genuine, forged) counts.
fn run_vectors(name: &str, text: &str) -> (usize, usize) {
    let vectors = parse_vectors(text);
    let mut arena = Arena::new(
        vectors.iter().map(|v| v.cipher.len()).max().unwrap_or(0),
        vectors.iter().map(|v| v.aad.len()).max().unwrap_or(0),
    );
    for t in targets().filter(|t| t.key_len == vectors[0].key.len()) {
        for v in &vectors {
            let what = format!("{name} {} on {t}", v.id);
            let key = t.key(&v.key);
            let oracle = Oracle::new(&v.key);
            if v.genuine {
                let plain = v.plain.as_deref().expect("genuine vectors carry plaintext");
                // The vector itself, independent of the oracle.
                let mut cipher = vec![0u8; plain.len()];
                let tag = key.seal(v.nonce, &v.aad, plain, &mut cipher);
                assert_eq!(cipher, v.cipher, "{what}: ciphertext");
                assert_eq!(tag, v.tag, "{what}: tag");
                let mut out = vec![0xA5u8; plain.len()];
                assert!(
                    key.open(v.nonce, &v.aad, &v.cipher, &mut out, &v.tag),
                    "{what}: open"
                );
                assert_eq!(out, plain, "{what}: plaintext");
                // And every call shape, with a forgery of each kind.
                for t in 0..6 {
                    let align = Align(t, 15 - t, 3 * t);
                    check_case(
                        &key,
                        &oracle,
                        &mut arena,
                        v.nonce,
                        &v.aad,
                        plain,
                        align,
                        Some(Tamper::pick(t + 6 * (v.cipher.len() + t))),
                    );
                }
            } else {
                check_rejected(
                    &key,
                    &oracle,
                    &mut arena,
                    v.nonce,
                    &v.aad,
                    &v.cipher,
                    &v.tag,
                    Align(1, 2, 3),
                    &what,
                );
            }
        }
    }
    let genuine = vectors.iter().filter(|v| v.genuine).count();
    (genuine, vectors.len() - genuine)
}

// ---------------------------------------------------------------------------
// Which kernels ran
// ---------------------------------------------------------------------------

/// Prints what this CPU supports and what the process selected. With
/// `AES_GCM_SIMD_TEST_REQUIRE=<name>,<name>` it fails unless each named kernel
/// is supported here and passes its self-test: an emulated or cross run sets
/// it, so that a kernel silently missing from the run is an error and not a
/// quietly shorter test.
#[test]
fn kernels_on_this_cpu() {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::is_x86_feature_detected as has;
        println!(
            "x86_64 features detected: ssse3={} sse4.1={} aes={} pclmulqdq={} avx={} avx2={} \
             vaes={} vpclmulqdq={} bmi2={} avx512f={} avx512bw={} avx512vl={}",
            has!("ssse3"),
            has!("sse4.1"),
            has!("aes"),
            has!("pclmulqdq"),
            has!("avx"),
            has!("avx2"),
            has!("vaes"),
            has!("vpclmulqdq"),
            has!("bmi2"),
            has!("avx512f"),
            has!("avx512bw"),
            has!("avx512vl"),
        );
        let supported = |name| Kernel::from_name(name).unwrap().is_supported();
        let aesni = has!("ssse3") && has!("sse4.1") && has!("aes") && has!("pclmulqdq");
        assert_eq!(supported("aesni"), aesni);
        assert_eq!(supported("aesni-avx"), aesni && has!("avx"));
        let vaes = aesni && has!("avx") && has!("avx2") && has!("vaes");
        assert_eq!(supported("vaes-avx2"), vaes);
        assert_eq!(
            supported("vaes-vpclmulqdq-avx2"),
            vaes && has!("vpclmulqdq")
        );
        let avx512 = has!("bmi2") && has!("avx512f") && has!("avx512bw") && has!("avx512vl");
        assert_eq!(
            supported("vaes-vpclmulqdq-avx512"),
            vaes && has!("vpclmulqdq") && avx512
        );
        // Those without AES instructions.
        assert_eq!(
            supported("bitsliced-avx2-pclmulqdq"),
            has!("avx2") && has!("pclmulqdq")
        );
        assert_eq!(supported("bitsliced-avx2"), has!("avx2"));
        assert_eq!(
            supported("bitsliced-ssse3-pclmulqdq"),
            has!("ssse3") && has!("pclmulqdq")
        );
        assert_eq!(supported("bitsliced-ssse3"), has!("ssse3"));
        // Automatic on the processors it was measured on, by the operating
        // system's account of which processor this is and not by ours. (In an
        // emulator the two differ: its CPU is not the machine's.)
        #[cfg(target_os = "linux")]
        if std::env::var_os("AES_GCM_SIMD_TEST_EMULATED").is_none() {
            let info = std::fs::read_to_string("/proc/cpuinfo").unwrap();
            let field = |name| {
                let line = info.lines().find(|l| l.starts_with(name)).unwrap();
                line.split_once(": ").unwrap().1.trim().to_owned()
            };
            let (vendor, family) = (field("vendor_id"), field("cpu family"));
            println!("vendor_id={vendor} family={family}");
            assert_eq!(
                accel::processor(),
                (
                    vendor.as_bytes().try_into().unwrap(),
                    family.parse().unwrap()
                )
            );
            let avx512 = Kernel::from_name("vaes-vpclmulqdq-avx512").unwrap();
            assert_eq!(
                avx512.is_automatic(),
                avx512.is_supported()
                    && (vendor.as_str(), family.as_str()) == ("AuthenticAMD", "26")
            );
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::is_aarch64_feature_detected as has;
        println!(
            "aarch64 features detected: neon={} aes={} pmull={} sha3={}",
            has!("neon"),
            has!("aes"),
            has!("pmull"),
            has!("sha3"),
        );
        let supported = |name| Kernel::from_name(name).unwrap().is_supported();
        let aes = has!("neon") && has!("aes") && has!("pmull");
        assert_eq!(supported("neon-aes"), aes);
        assert_eq!(supported("neon-aes-eor3"), aes && has!("sha3"));
    }
    for kernel in Kernel::all() {
        let supported = kernel.is_supported();
        println!(
            "kernel {kernel:22} supported={supported:5} self-test={:5} automatic={}",
            kernel.self_test(),
            kernel.is_automatic()
        );
        assert_eq!(
            kernel.self_test(),
            supported,
            "{kernel} fails its self-test"
        );
        assert_eq!(RawKey::boxed(kernel, &[0; 32]).is_some(), supported);
    }
    println!("selected for this process: {}", Kernel::selected());
    if let Ok(required) = std::env::var("AES_GCM_SIMD_TEST_REQUIRE") {
        for name in required.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            let kernel = Kernel::from_name(name).unwrap_or_else(|| {
                panic!("AES_GCM_SIMD_TEST_REQUIRE names an unknown kernel: {name}")
            });
            assert!(
                kernel.is_supported(),
                "required kernel {name} is not supported by this CPU"
            );
        }
    }
}

/// Which processors get 512-bit vectors without being asked: only those of the
/// measured family.
#[cfg(target_arch = "x86_64")]
#[test]
fn avx512_is_automatic_only_where_it_was_measured() {
    println!("this processor: {:x?}", accel::processor());
    for (vendor, family, automatic) in [
        (b"AuthenticAMD", 0x1A, true),  // Zen 5
        (b"AuthenticAMD", 0x19, false), // Zen 3 and Zen 4
        (b"AuthenticAMD", 0x17, false),
        (b"HygonGenuine", 0x18, false),
        (b"GenuineIntel", 0x06, false),
        (b"GenuineIntel", 0x1A, false),
    ] {
        assert_eq!(
            accel::measured_with_avx512((*vendor, family)),
            automatic,
            "{vendor:?} {family:#x}"
        );
    }
}

#[test]
fn kernel_names_are_unique() {
    for kernel in Kernel::all() {
        assert_eq!(Kernel::from_name(kernel.name()), Some(kernel));
        assert_eq!(
            Kernel::all().filter(|k| k.name() == kernel.name()).count(),
            1
        );
        assert_eq!(kernel.to_string(), kernel.name());
    }
    for name in ["", "no-such-kernel", "PORTABLE", "neon aes"] {
        assert_eq!(Kernel::from_name(name), None);
    }
    assert_eq!(Kernel::all().last(), Some(Kernel::PORTABLE));
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

#[test]
fn selection_prefers_the_first_usable_automatic_kernel() {
    let first = kernels().find(|k| k.is_automatic()).unwrap();
    assert_eq!(Kernel::first_sound(Kernel::all()).1, first);
    // Once to choose, once to look it up.
    assert_eq!((Kernel::selected(), Kernel::selected()), (first, first));
    #[cfg(target_arch = "x86_64")]
    assert!(
        Kernel::all()
            .map(Kernel::name)
            .take(2)
            .eq(["vaes-vpclmulqdq-avx512", "vaes-vpclmulqdq-avx2"]),
        "the widest vectors come first"
    );
    // The kernels without AES instructions come after all with them, and are
    // chosen only on a processor without (or with a broken AES kernel).
    let names: Vec<_> = Kernel::all().map(Kernel::name).collect();
    let first_soft = names
        .iter()
        .position(|n| n.starts_with("bitsliced-") || *n == "portable")
        .unwrap();
    assert!(names[first_soft..]
        .iter()
        .all(|n| n.starts_with("bitsliced-") || *n == "portable"));
    #[cfg(target_arch = "x86_64")]
    assert_eq!(
        names[first_soft..],
        [
            "bitsliced-avx2-pclmulqdq",
            "bitsliced-avx2",
            "bitsliced-ssse3-pclmulqdq",
            "bitsliced-ssse3",
            "portable"
        ]
    );
}

/// The way that `Kernel::selected` takes, with kernels that make mistakes.
#[test]
fn selection_skips_a_kernel_that_fails_its_self_test() {
    let good = Kernel::PORTABLE;
    for wrong in [careless::kernel::<{ careless::HALF_TAG }>, wrong_tag] {
        let bad = wrong(true, true);
        assert!(bad.is_automatic() && !bad.self_test());
        assert_eq!(Kernel::first_sound([good, bad].into_iter()), (0, good));
        assert_eq!(Kernel::first_sound([bad, good].into_iter()), (1, good));
        assert_eq!(
            Kernel::first_sound([bad, wrong(true, true), good].into_iter()),
            (2, good)
        );
    }
    // Not one that is right and only used if asked for, nor one that this CPU does
    // not have.
    let sound = careless::kernel::<{ careless::NONE }>;
    assert!(sound(true, true).self_test());
    let table = [sound(false, true), sound(true, false), good];
    assert_eq!(Kernel::first_sound(table.into_iter()), (2, good));
    // The index is the one that finds the kernel again.
    let (index, chosen) = Kernel::first_sound(Kernel::all());
    assert_eq!(Kernel::all().nth(index), Some(chosen));
}

/// Every kernel of this CPU, the ones without AES instructions included, is
/// refused once one bit of its tags is wrong, and the next sound one is chosen
/// (if it is one that is chosen automatically at all).
#[test]
fn selection_skips_any_kernel_with_a_wrong_tag() {
    /// Kernel `I` of `Kernel::all()`, but for one bit of the tag of a sealed
    /// message.
    ///
    /// # Safety
    ///
    /// As `Ops::seal`; `store` is that of a key of kernel `I`.
    unsafe fn seal<const I: usize>(
        store: &Store,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
    ) -> [u8; 16] {
        let kernel = Kernel::all().nth(I).unwrap();
        // SAFETY: the caller's contract.
        let mut tag = unsafe { (kernel.ops().seal)(store, nonce, aad, src, dst, len) };
        tag[15] ^= 0x80;
        tag
    }
    type Seal = unsafe fn(&Store, Nonce, &[u8], *const u8, *mut u8, usize) -> [u8; 16];
    let wrong: [Seal; 10] = [
        seal::<0>, seal::<1>, seal::<2>, seal::<3>, seal::<4>, seal::<5>, seal::<6>, seal::<7>,
        seal::<8>, seal::<9>,
    ];
    assert!(Kernel::all().count() <= wrong.len());
    let mut refused = 0;
    for (kernel, seal) in Kernel::all().zip(wrong) {
        if !kernel.is_supported() {
            continue;
        }
        let bad = made_up(
            true,
            true,
            Ops {
                seal,
                ..*kernel.ops()
            },
        );
        assert!(!bad.self_test(), "{kernel}");
        assert!(kernel.self_test(), "{kernel}");
        if kernel.is_automatic() {
            assert_eq!(Kernel::first_sound([bad, kernel].into_iter()), (1, kernel));
        }
        refused += 1;
    }
    assert_eq!(refused, kernels().count());
}

/// If even the portable kernel computes something else, there is no kernel: not
/// one that is known to be wrong.
#[test]
#[should_panic(expected = "no implementation of AES-GCM passes its self-test")]
fn selection_fails_closed() {
    let table = [
        wrong_tag(true, true),
        careless::kernel::<{ careless::BLIND }>(true, true),
    ];
    let _ = Kernel::first_sound(table.into_iter());
}

/// `portable`, but for one bit of the tag of a sealed message.
fn wrong_tag(automatic: bool, supported: bool) -> Kernel {
    /// # Safety
    ///
    /// As `Ops::seal`; `store` is that of a `portable` key.
    unsafe fn seal(
        store: &Store,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
    ) -> [u8; 16] {
        // SAFETY: the caller's contract.
        let mut tag = unsafe { (Kernel::PORTABLE.ops().seal)(store, nonce, aad, src, dst, len) };
        tag[7] ^= 1;
        tag
    }
    made_up(
        automatic,
        supported,
        Ops {
            seal,
            ..*Kernel::PORTABLE.ops()
        },
    )
}

/// A kernel of the tests' own.
fn made_up(automatic: bool, supported: bool, ops: Ops) -> Kernel {
    Kernel::made_up(Box::leak(Box::new(Imp {
        name: "made up",
        automatic: if automatic { || true } else { || false },
        supported: if supported { || true } else { || false },
        ops,
    })))
}

/// The pinned self-test checksum is what the reference computes. (The crate
/// 24ecc18 checked the same value against RustCrypto `aes-gcm`.)
#[test]
fn self_test_checksum_is_the_reference_output() {
    let oracles = self_test::CASE_KEYS.map(|key| Oracle::new(&key));
    let mut sum = self_test::Checksum::new();
    for (n, &(len, aad_len)) in self_test::CASES.iter().enumerate() {
        let (mut aad, mut plain) = (vec![0; aad_len], vec![0; len]);
        let nonce = self_test::case(n, &mut aad, &mut plain);
        let (cipher, tag) = oracles[n % 2].seal(nonce, &aad, &plain);
        sum.update(&cipher);
        sum.update(&tag);
    }
    assert_eq!(sum.0, self_test::CHECKSUM, "computed: {:#x}", sum.0);
    for t in targets() {
        let [set, clear] = self_test::CASE_KEYS.map(|key| t.key(&key));
        assert_eq!(
            self_test::checksum([&set, &clear]),
            Some(self_test::CHECKSUM),
            "{t}"
        );
    }
}

/// The self-test is what stands between a kernel that has never run on this
/// CPU and its first real message, so it must take every route: both cases of
/// the key setup, every way to handle a partial block, every step of the main
/// loop.
#[test]
fn self_test_covers_every_route() {
    let top_bits =
        self_test::CASE_KEYS.map(|key| reference::Aes256::new(&key).encrypt([0; 16])[0] >> 7);
    assert_eq!(top_bits, [1, 0], "H with its top bit set, and clear");

    // Each key gets full chunks, and a payload that ends in a partial block.
    let cases = self_test::CASES;
    for key in 0..2 {
        let mine = || cases.iter().skip(key).step_by(2);
        assert!(mine().any(|c| c.0 >= 4 * 256), "key {key}: several chunks");
        assert!(
            mine().any(|c| c.0 > 16 && c.0 % 16 != 0),
            "key {key}: a partial block"
        );
    }
    // The ways to handle the last `n % 16` bytes (0: a whole block or none).
    let ways = [0..=0, 1..=1, 2..=2, 3..=3, 4..=7, 8..=15];
    for (what, lens) in [("payload", cases.map(|c| c.0)), ("AAD", cases.map(|c| c.1))] {
        for way in &ways {
            assert!(
                lens.iter().any(|n| *n > 0 && way.contains(&(n % 16))),
                "no {what} ends in {way:?} bytes"
            );
        }
        assert!(lens.contains(&0), "no empty {what}");
    }
    // The steps for a payload, by chunk size: chunks, 128 bytes, 64 bytes, and
    // a final batch of zero to four blocks.
    for chunk in [128usize, 256] {
        let routes = cases.map(|(len, _)| {
            let (chunks, rest) = (len / chunk, len % chunk);
            let (half, rest) = (rest >= 128, rest % 128);
            let four = rest > 64;
            let last = if four { rest - 64 } else { rest }.div_ceil(16);
            (chunks, half, four, last)
        });
        for chunks in 0..=2 {
            let found = routes.iter().any(|r| r.0.min(2) == chunks);
            assert!(found, "{chunk}: {chunks} chunks");
        }
        assert!(
            chunk == 128 || routes.iter().any(|r| r.1),
            "{chunk}: the 128-byte step"
        );
        assert!(routes.iter().any(|r| r.2), "{chunk}: the four-block step");
        for last in 0..=4 {
            assert!(
                routes.iter().any(|r| r.3 == last),
                "{chunk}: {last} last blocks"
            );
        }
        // Two, so that the second is chained to the first.
        assert!(
            cases.iter().any(|c| c.1 > 2 * chunk),
            "{chunk}: chunks of AAD"
        );
    }
}

/// The same for `vaes-vpclmulqdq-avx512`, which divides a message in its own
/// way (`pass` in `x86_avx512.rs`).
#[test]
fn self_test_covers_every_route_of_the_512_bit_kernel() {
    const CHUNK: usize = 512;
    const LAST: usize = 560;
    #[cfg(target_arch = "x86_64")]
    assert_eq!((accel::AVX512_CHUNK, accel::AVX512_LAST), (CHUNK, LAST));

    struct Route {
        /// AAD, payload and lengths are one GHASH group.
        short: bool,
        chunks: usize,
        /// Bytes after the chunks, and the vectors they take with the tag's
        /// counter block.
        rem: usize,
        vectors: usize,
        aad: usize,
    }
    let routes = self_test::CASES.map(|(len, aad)| {
        let short = aad.div_ceil(16) < 4 && aad.div_ceil(16) + len.div_ceil(16) < 16;
        let (mut chunks, mut rem) = (0, len);
        while !short && rem > LAST {
            chunks += 1;
            rem -= CHUNK;
        }
        Route {
            short,
            chunks,
            rem,
            vectors: rem.div_ceil(16) / 4 + 1,
            aad,
        }
    });
    let has = |what: &str, route: &dyn Fn(&Route) -> bool| {
        assert!(routes.iter().any(route), "{what}");
    };

    // Each number of vectors is code of its own.
    for v in 1..=4 {
        has(&format!("a whole message in {v} vectors"), &|r| {
            r.short && r.vectors == v
        });
    }
    for v in 1..=9 {
        has(&format!("{v} vectors at the end"), &|r| {
            !r.short && r.vectors == v
        });
    }
    for short in [true, false] {
        for blocks in 0..4 {
            has(
                &format!("short={short}: {blocks} blocks beside the tag's counter"),
                &|r| r.short == short && r.rem.div_ceil(16) % 4 == blocks,
            );
        }
        // The last vector but one is masked too.
        has(
            &format!("short={short}: a partial block before the last vector"),
            &|r| r.short == short && r.rem % 64 > 48,
        );
        has(
            &format!("short={short}: whole vectors and an empty one"),
            &|r| r.short == short && r.rem > 0 && r.rem.is_multiple_of(64),
        );
        has(&format!("short={short}: no AAD"), &|r| {
            r.short == short && r.aad == 0
        });
        // A header of 16 or 24 bytes is loaded in pieces, any other length with a
        // mask.
        for aad in [16, 24] {
            has(&format!("short={short}: {aad} bytes of AAD"), &|r| {
                r.short == short && r.aad == aad
            });
        }
        has(&format!("short={short}: AAD under a mask"), &|r| {
            r.short == short && ![0, 16, 24].contains(&(r.aad % 64))
        });
    }
    // The end is one GHASH group or two, and the state it starts from is that
    // of the AAD or the four lanes of a chunk.
    for after_chunk in [false, true] {
        for two in [false, true] {
            has(&format!("chunks={after_chunk}, two groups={two}"), &|r| {
                !r.short && (r.chunks > 0) == after_chunk && (r.vectors > 4) == two
            });
        }
    }
    has("a chunk after a chunk", &|r| r.chunks > 1);
    has("the least that a chunk leaves", &|r| {
        r.chunks > 0 && r.rem == LAST + 1 - CHUNK
    });
    has("the most that a chunk leaves", &|r| {
        !r.short && r.rem == LAST
    });
    has("one vector of AAD", &|r| {
        !r.short && (1..=64).contains(&r.aad)
    });
    has("several vectors of AAD", &|r| !r.short && r.aad > 128);
}

/// The same for the kernels without AES instructions, `portable` included: the
/// batches of `Keystream` and the groups of `Hash` in `soft/mod.rs`.
#[test]
fn self_test_covers_every_route_of_the_bitsliced_kernels() {
    // Associated data, ciphertext and the block of lengths are hashed by eights. How
    // the last ones are laid out, and which powers they take, goes by their number.
    // After a whole group, so that the state that they are added to is not zero.
    let groups = self_test::CASES.map(|(len, aad)| aad.div_ceil(16) + len.div_ceil(16) + 1);
    for last in 1..=8 {
        assert!(
            groups.iter().any(|n| *n > 8 && (n - 1) % 8 + 1 == last),
            "a last group of {last} blocks"
        );
    }
    // The keystream is made in batches. Blocks of a batch that are not used may be
    // wrong without anybody noticing.
    #[derive(PartialEq)]
    struct Batch {
        made: usize,
        /// The block that masks the tag included.
        used: usize,
    }
    for wide in [8, 16] {
        let batches = self_test::CASES.map(|(len, _)| {
            let (mut left, mut batches) = (1 + len.div_ceil(16), Vec::new());
            while left > 0 {
                let made = if left > 8 { wide } else { 8 };
                let used = left.min(made);
                batches.push(Batch { made, used });
                left -= used;
            }
            batches
        });
        let has = |what: &str, route: &dyn Fn(&[Batch]) -> bool| {
            assert!(batches.iter().any(|b| route(b)), "{wide}: {what}");
        };
        for made in [8, wide] {
            has("a batch alone", &|b| b.len() == 1 && b[0].made == made);
            has("a batch after others", &|b| {
                b.len() > 1 && b[b.len() - 1].made == made
            });
            has("a last batch that is not used up", &|b| {
                b.last().is_some_and(|b| b.made == made && b.used < made)
            });
            has("a last batch that is used up", &|b| {
                b.last() == Some(&Batch { made, used: made })
            });
        }
    }
}

/// Kernels that encrypt and decrypt without a mistake, and are careless with a
/// message that is not authentic.
mod careless {
    use super::*;

    pub(super) const NONE: u8 = 0;
    /// Compares only the first half of the tag.
    pub(super) const HALF_TAG: u8 = 1;
    const ACCEPTS_ALL: u8 = 2;
    /// Does not see a change of one bit in the middle of the ciphertext.
    pub(super) const BLIND: u8 = 3;
    /// Leaves the plaintext in the buffer of a refused in-place open.
    const KEPT_IN_PLACE: u8 = 4;
    /// Leaves the plaintext in the output of a refused open.
    const KEPT_IN_OUTPUT: u8 = 5;

    /// `portable`, with a mistake.
    ///
    /// # Safety
    ///
    /// As `Ops::open`; `store` is that of a `portable` key.
    unsafe fn open<const MISTAKE: u8>(
        store: &Store,
        nonce: Nonce,
        aad: &[u8],
        src: *const u8,
        dst: *mut u8,
        len: usize,
        tag: &[u8; 16],
    ) -> bool {
        // Encrypts, which is also to decrypt.
        let crypt = |data: &[u8]| {
            let mut out = vec![0; len];
            let seal = Kernel::PORTABLE.ops().seal;
            // SAFETY: two buffers of `len` bytes; the rest is the contract.
            let tag = unsafe { seal(store, nonce, aad, data.as_ptr(), out.as_mut_ptr(), len) };
            (out, tag)
        };
        // SAFETY: `src` is readable for `len` bytes.
        let mut cipher = unsafe { std::slice::from_raw_parts(src, len) }.to_vec();
        let plain = crypt(&cipher).0;
        let want = crypt(&plain).1;
        let mut ok = match MISTAKE {
            HALF_TAG => tag[..8] == want[..8],
            ACCEPTS_ALL => true,
            _ => *tag == want,
        };
        if MISTAKE == BLIND && len > 0 {
            cipher[len / 2] ^= 0x40;
            ok |= *tag == crypt(&crypt(&cipher).0).1;
        }
        let in_place = std::ptr::eq(src, dst);
        // SAFETY: `dst` is writable for `len` bytes.
        unsafe {
            if ok
                || MISTAKE
                    == if in_place {
                        KEPT_IN_PLACE
                    } else {
                        KEPT_IN_OUTPUT
                    }
            {
                dst.copy_from_nonoverlapping(plain.as_ptr(), len);
            } else if !in_place {
                dst.write_bytes(0, len);
            }
        }
        ok
    }

    pub(super) fn kernel<const MISTAKE: u8>(automatic: bool, supported: bool) -> Kernel {
        let ops = Ops {
            open: open::<MISTAKE>,
            ..*Kernel::PORTABLE.ops()
        };
        made_up(automatic, supported, ops)
    }

    fn passes<const MISTAKE: u8>() -> bool {
        kernel::<MISTAKE>(false, true).self_test()
    }

    #[test]
    fn self_test_notices_carelessness_about_forgeries() {
        assert!(passes::<NONE>());
        assert!(!passes::<HALF_TAG>());
        assert!(!passes::<ACCEPTS_ALL>());
        assert!(!passes::<BLIND>());
        assert!(!passes::<KEPT_IN_PLACE>());
        assert!(!passes::<KEPT_IN_OUTPUT>());
    }
}

/// The checksum notices a change of any one byte, and of a length.
#[test]
fn self_test_checksum_notices_every_byte() {
    let sum = |bytes: &[u8]| {
        let mut sum = self_test::Checksum::new();
        sum.update(bytes);
        sum.update(&[7; 16]);
        sum.0
    };
    let data = Rng(1).vec(100);
    for len in [1, 7, 8, 9, 100] {
        let good = sum(&data[..len]);
        for i in 0..len {
            let mut bad = data[..len].to_vec();
            bad[i] ^= 1;
            assert_ne!(sum(&bad), good, "byte {i} of {len}");
        }
        assert_ne!(sum(&data[..len - 1]), good);
        assert_ne!(sum(&[&data[..len], &[0]].concat()), good);
    }
}

// ---------------------------------------------------------------------------
// Known answers
// ---------------------------------------------------------------------------

/// McGrew & Viega, "The Galois/Counter Mode of Operation": the test cases with
/// a 96-bit IV for AES-256 (13 to 16).
#[test]
fn gcm_specification_test_cases() {
    let key = "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308";
    let plain = concat!(
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
        "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255"
    );
    let cipher_256 = concat!(
        "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa",
        "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad"
    );
    let aad = "feedfacedeadbeeffeedfacedeadbeefabaddad2";
    let (zero_key, zero_nonce, zero_block) = ("00".repeat(32), "00".repeat(12), "00".repeat(16));
    let nonce = "cafebabefacedbaddecaf888";
    // (test case, key length, key, nonce, aad, plaintext, ciphertext, tag)
    #[rustfmt::skip]
    let cases = [
        (13, 32, &*zero_key, &*zero_nonce, "-", "-", "-", "530f8afbc74536b9a963b4f1c4cb738b"),
        (14, 32, &zero_key, &zero_nonce, "-", &zero_block, "cea7403d4d606b6e074ec5d3baf39d18", "d0d1c8a799996bf0265b98b5d48ab919"),
        (15, 32, key, nonce, "-", plain, cipher_256, "b094dac5d93471bdec1a502270e3cc6c"),
        (16, 32, key, nonce, aad, &plain[..120], &cipher_256[..120], "76fc6ece0f4e1768cddf8853bb2d551b"),
    ];
    for t in targets() {
        for (n, key_len, key, nonce, aad, plain, cipher, tag) in cases {
            if key_len != t.key_len {
                continue;
            }
            let what = format!("test case {n} on {t}");
            let k = t.key(&unhex(key)[..key_len]);
            let nonce: [u8; 12] = unhex(nonce).try_into().unwrap();
            let (aad, plain, cipher) = (unhex(aad), unhex(plain), unhex(cipher));
            let tag: [u8; 16] = unhex(tag).try_into().unwrap();

            let mut out = vec![0u8; plain.len()];
            assert_eq!(k.seal(nonce, &aad, &plain, &mut out), tag, "{what}: tag");
            assert_eq!(out, cipher, "{what}: ciphertext");
            let mut buf = plain.clone();
            assert_eq!(
                k.seal_in_place(nonce, &aad, &mut buf),
                tag,
                "{what}: tag in place"
            );
            assert_eq!(buf, cipher, "{what}: ciphertext in place");
            assert!(
                k.open_in_place(nonce, &aad, &mut buf, &tag),
                "{what}: open in place"
            );
            assert_eq!(buf, plain, "{what}: plaintext in place");
            let mut out = vec![0u8; plain.len()];
            assert!(k.open(nonce, &aad, &cipher, &mut out, &tag), "{what}: open");
            assert_eq!(out, plain, "{what}: plaintext");
        }
    }
}

/// NIST CAVP `gcmEncryptExtIV256.rsp`: all cases with a 96-bit IV and a
/// 128-bit tag, 375.
#[test]
fn nist_cavp_encrypt_vectors() {
    let aes256 = include_str!("../tests/data/nist_cavp_gcm_encrypt_ext_iv_256.txt");
    assert_eq!(
        run_vectors("NIST CAVP gcmEncryptExtIV256", aes256),
        (375, 0)
    );
}

/// NIST CAVP `gcmDecrypt256.rsp`: all cases with a 96-bit IV and a 128-bit
/// tag, 375, about half of them forgeries that must be refused.
#[test]
fn nist_cavp_decrypt_vectors() {
    let aes256 = include_str!("../tests/data/nist_cavp_gcm_decrypt_256.txt");
    assert_eq!(run_vectors("NIST CAVP gcmDecrypt256", aes256), (184, 191));
}

/// Project Wycheproof `aes_gcm_test.json`: all cases with a 96-bit IV, a
/// 128-bit tag and a 256-bit key, 66.
#[test]
fn wycheproof_vectors() {
    let aes256 = include_str!("../tests/data/wycheproof_aes_gcm_256.txt");
    assert_eq!(
        run_vectors("Wycheproof aes_gcm_test, 256", aes256),
        (39, 27)
    );
}

// ---------------------------------------------------------------------------
// Differential against the reference
// ---------------------------------------------------------------------------

/// Every payload length from 0 to 2048 bytes with every AAD length from 0 to
/// 64 bytes: 133 185 inputs per kernel and key size, each sealed and opened in both call
/// shapes with random key, nonce and alignments, and one forgery refused.
#[test]
fn every_length_matches_the_reference() {
    for t in targets() {
        let mut rng = t.rng(0x5EED_0001);
        let mut arena = Arena::new(2048, 64);
        let mut cases = 0usize;
        for len in 0..=2048usize {
            // A fresh key per length; fresh nonce, data and alignments per case.
            let (key, oracle) = t.random_key(&mut rng);
            let plain = rng.vec(len);
            let aad = rng.vec(64);
            for aad_len in 0..=64usize {
                let align = Align(rng.below(16), rng.below(16), rng.below(16));
                let tamper = Tamper::pick(rng.below(6 * 8 * (len + 80)));
                check_case(
                    &key,
                    &oracle,
                    &mut arena,
                    rng.bytes(),
                    &aad[..aad_len],
                    &plain,
                    align,
                    Some(tamper),
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 2049 * 65);
    }
}

/// Every combination of source and destination alignment (0..16 each) at the
/// lengths where the code changes route: around each block and chunk
/// boundary, and the transport's packet sizes.
#[test]
fn every_alignment_matches_the_reference() {
    let mut lens: Vec<usize> = (0..=144).collect();
    lens.extend([
        159, 160, 161, 188, 191, 192, 193, 255, 256, 257, 383, 384, 385, 447, 448, 449, 511, 512,
        513, 639, 640, 641, 767, 768, 769, 1023, 1024, 1025, 1316, 1448, 2047, 2048,
    ]);
    let aad_lens = [
        24usize, 0, 1, 15, 16, 17, 31, 32, 33, 64, 127, 128, 129, 200,
    ];
    for t in targets() {
        let mut rng = t.rng(0x5EED_0002);
        let (key, oracle) = t.random_key(&mut rng);
        let mut arena = Arena::new(2048, 200);
        let mut n = 0usize;
        for &len in &lens {
            let plain = rng.vec(len);
            for src_align in 0..16 {
                for dst_align in 0..16 {
                    n += 1;
                    let aad = rng.vec(aad_lens[n % aad_lens.len()]);
                    // A forgery on one case in four (they dominate the cost).
                    let tamper = n
                        .is_multiple_of(4)
                        .then(|| Tamper::pick(rng.below(1 << 20)));
                    check_case(
                        &key,
                        &oracle,
                        &mut arena,
                        rng.bytes(),
                        &aad,
                        &plain,
                        Align(src_align, dst_align, n % 16),
                        tamper,
                    );
                }
            }
        }
    }
}

/// Every combination of source and destination alignment modulo 64, the widest
/// vector and a cache line, at a few lengths.
#[test]
fn every_alignment_in_a_cache_line_matches_the_reference() {
    for t in targets() {
        let mut rng = t.rng(0x5EED_0009);
        let (key, oracle) = t.random_key(&mut rng);
        let mut arena = Arena::new(1316, 24);
        for len in [1, 48, 63, 64, 65, 188, 256, 561, 1316] {
            let (aad, plain) = (rng.vec(24), rng.vec(len));
            for n in 0..64 * 64 {
                let align = Align(n / 64, n % 64, (n * 7) % 64);
                let tamper = n
                    .is_multiple_of(16)
                    .then(|| Tamper::pick(rng.below(1 << 20)));
                check_case(
                    &key,
                    &oracle,
                    &mut arena,
                    rng.bytes(),
                    &aad,
                    &plain,
                    align,
                    tamper,
                );
            }
        }
    }
}

/// AAD of every length from 0 to 400 bytes: the AAD takes
/// the same wide and tail routes through GHASH as the ciphertext.
#[test]
fn every_aad_length_matches_the_reference() {
    for t in targets() {
        let mut rng = t.rng(0x5EED_0003);
        let (key, oracle) = t.random_key(&mut rng);
        let mut arena = Arena::new(1316, 400);
        for aad_len in 0..=400usize {
            for len in [0usize, 1, 16, 48, 129, 188, 1316] {
                let (aad, plain) = (rng.vec(aad_len), rng.vec(len));
                let align = Align(rng.below(16), rng.below(16), aad_len % 16);
                let tamper = Tamper::pick(rng.below(1 << 20));
                check_case(
                    &key,
                    &oracle,
                    &mut arena,
                    rng.bytes(),
                    &aad,
                    &plain,
                    align,
                    Some(tamper),
                );
            }
        }
    }
}

/// Every single-bit forgery of a short datagram: each bit of the tag, the
/// ciphertext, the AAD and the nonce, and both truncations.
#[test]
fn every_single_bit_forgery_is_refused() {
    for t in targets() {
        let mut rng = t.rng(0x5EED_0004);
        let (key, oracle) = t.random_key(&mut rng);
        let mut arena = Arena::new(200, 24);
        for len in [0usize, 1, 15, 16, 17, 48, 65, 130, 200] {
            let (aad, plain, nonce) = (rng.vec(24), rng.vec(len), rng.bytes::<12>());
            let (cipher, tag) = oracle.seal(nonce, &aad, &plain);
            let mut forgeries: Vec<Tamper> = vec![Tamper::Truncate, Tamper::AadTruncate];
            forgeries.extend((0..128).map(Tamper::Tag));
            forgeries.extend((0..len * 8).map(Tamper::Cipher));
            forgeries.extend((0..aad.len() * 8).map(Tamper::Aad));
            forgeries.extend((0..96).map(Tamper::Nonce));
            for (i, tamper) in forgeries.into_iter().enumerate() {
                let (mut n, mut a, mut c, mut g) = (nonce, aad.clone(), cipher.clone(), tag);
                if tamper.apply(&mut n, &mut a, &mut c, &mut g) {
                    let what = format!("{t} len={len} {tamper:?}");
                    let align = Align(i % 16, (i / 16) % 16, (i / 3) % 16);
                    check_rejected(&key, &oracle, &mut arena, n, &a, &c, &g, align, &what);
                }
            }
        }
    }
}

/// A forged datagram of every route's length, opened in place, comes back as
/// exactly the bytes that went in (the one-pass kernels have by then written
/// plaintext over it and must take it back), and the same buffer then opens
/// with the right tag: the restore left the kernel's key and the buffer in a
/// usable state.
#[test]
fn failed_open_in_place_restores_the_datagram() {
    for t in targets() {
        let mut rng = t.rng(0x5EED_0005);
        let (key, oracle) = t.random_key(&mut rng);
        for len in (1..=300usize).chain([511, 512, 513, 1316, 1448, 4095, 4096, 4097, 65507]) {
            let (aad, plain, nonce) = (rng.vec(24), rng.vec(len), rng.bytes::<12>());
            let (cipher, tag) = oracle.seal(nonce, &aad, &plain);
            let mut bad_tag = tag;
            bad_tag[rng.below(16)] ^= 1 << rng.below(8);

            let mut buf = cipher.clone();
            assert!(!key.open_in_place(nonce, &aad, &mut buf, &bad_tag));
            assert_eq!(buf, cipher, "{t} len={len}: not restored");
            assert!(key.open_in_place(nonce, &aad, &mut buf, &tag));
            assert_eq!(buf, plain, "{t} len={len}");

            // Into a second buffer: zeroes, never the plaintext, and the
            // ciphertext is untouched.
            let mut out = vec![0xA5u8; len];
            assert!(!key.open(nonce, &aad, &cipher, &mut out, &bad_tag));
            assert!(out.iter().all(|&b| b == 0), "{t} len={len}: output left");
        }
    }
}

/// Lengths past 4 KB and up to a megabyte: the block counter's low byte, and
/// then its second byte, carry (the NEON kernel generates counters with a
/// byte-wise shortcut that has to notice), and a maximal datagram.
#[test]
fn long_inputs_match_the_reference() {
    let mut lens: Vec<usize> = (4000..=4130).collect();
    lens.extend([8191, 8192, 8193, 65507, 65536, 70001, (1 << 20) + 5]);
    for t in targets() {
        let mut rng = t.rng(0x5EED_0006);
        let (key, oracle) = t.random_key(&mut rng);
        let max = *lens.iter().max().unwrap();
        let mut arena = Arena::new(max, 24);
        for &len in &lens {
            let (aad, plain) = (rng.vec(24), rng.vec(len));
            let align = Align(rng.below(16), rng.below(16), rng.below(16));
            let tamper = Tamper::pick(rng.below(1 << 24));
            check_case(
                &key,
                &oracle,
                &mut arena,
                rng.bytes(),
                &aad,
                &plain,
                align,
                Some(tamper),
            );
        }
    }
}

fn soak(iterations: usize, seed: u64) {
    for t in targets() {
        let mut rng = t.rng(seed);
        let mut arena = Arena::new(4096, 96);
        let (mut key, mut oracle) = t.random_key(&mut rng);
        for i in 0..iterations {
            if i % 64 == 0 {
                (key, oracle) = t.random_key(&mut rng);
            }
            // Mostly packet-sized, sometimes tiny, sometimes several chunks.
            let len = match rng.below(8) {
                0 => rng.below(17),
                1 => rng.below(130),
                2 => 1200 + rng.below(300),
                3 => rng.below(4097),
                _ => rng.below(1500),
            };
            let aad_len = if rng.below(3) == 0 { rng.below(97) } else { 24 };
            let (aad, plain) = (rng.vec(aad_len), rng.vec(len));
            let align = Align(rng.below(16), rng.below(16), rng.below(16));
            let tamper = (rng.below(2) == 0).then(|| Tamper::pick(rng.below(1 << 24)));
            check_case(
                &key,
                &oracle,
                &mut arena,
                rng.bytes(),
                &aad,
                &plain,
                align,
                tamper,
            );
        }
    }
}

/// Random keys, nonces, lengths, alignments and forgeries: 4000 per kernel.
#[test]
fn random_soak() {
    soak(4000, 0x50AC_50AC);
}

/// The same with `AES_GCM_SIMD_SOAK_ITERS` iterations per kernel (default one
/// million) and a seed from `AES_GCM_SIMD_SOAK_SEED` (default: the clock).
#[test]
#[ignore = "long: cargo test --release --lib random_soak_long -- --ignored --nocapture"]
fn random_soak_long() {
    let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let iterations = var("AES_GCM_SIMD_SOAK_ITERS").unwrap_or(1_000_000) as usize;
    let seed = var("AES_GCM_SIMD_SOAK_SEED").unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
    });
    println!(
        "soak: {iterations} iterations each, seed {seed}, kernels {:?}",
        kernels().collect::<Vec<_>>()
    );
    soak(iterations, seed);
}

// ---------------------------------------------------------------------------
// Limits and the block counter
// ---------------------------------------------------------------------------

/// The plaintext limit is exactly the point up to which the 32-bit block
/// counter cannot wrap: the tag uses counter 1, the data 2 onwards.
#[test]
fn plaintext_limit_keeps_the_counter_from_wrapping() {
    assert_eq!(crate::MAX_PLAINTEXT_LEN % 16, 0);
    let last_counter = 1 + crate::MAX_PLAINTEXT_LEN / 16;
    assert_eq!(last_counter, u64::from(u32::MAX));
}

/// The limits themselves are allowed, and one more is not.
#[cfg(target_pointer_width = "64")]
#[test]
fn inputs_up_to_the_limits_are_accepted() {
    use crate::key::within_limits;
    let (aad, len) = (
        crate::MAX_AAD_LEN as usize,
        crate::MAX_PLAINTEXT_LEN as usize,
    );
    // SP 800-38D: 2^39 - 256 and 2^64 - 1 bits.
    assert_eq!(len as u64 * 8, (1 << 39) - 256);
    assert_eq!(aad as u64, u64::MAX / 8);
    assert!(within_limits(0, 0) && within_limits(aad, len));
    assert!(within_limits(0, len - 1) && within_limits(aad - 1, 0));
    assert!(!within_limits(0, len + 1) && !within_limits(aad + 1, 0));
}

/// The lengths in GCM's last block have 64 bits, and matter to messages of 2^29
/// bytes and more: too long to make one here. (An ignored test in
/// `tests/openssl.rs` does.)
#[test]
fn lengths_are_counted_in_64_bits() {
    assert_eq!(bit_lengths(0, 0), (0, 0));
    assert_eq!(bit_lengths(24, 1316), (192, 10528));
    assert_eq!(bit_lengths(1 << 29, 3 << 29), (1 << 32, 3 << 32));
    #[cfg(target_pointer_width = "64")]
    {
        let (aad, len) = (crate::MAX_AAD_LEN, crate::MAX_PLAINTEXT_LEN);
        assert_eq!(
            bit_lengths(1 << 32, (1 << 32) + 5),
            (1 << 35, (1 << 35) + 40)
        );
        assert_eq!(
            bit_lengths(aad as usize, len as usize),
            (u64::MAX - 7, (1 << 39) - 256)
        );
    }
}

/// Longer inputs are refused before a byte of them is touched. (The pointers
/// are not valid for so much; that is the point.)
#[cfg(target_pointer_width = "64")]
#[test]
fn over_long_input_is_refused() {
    let len = crate::MAX_PLAINTEXT_LEN as usize + 1;
    for t in targets() {
        let key = t.key(&[7; 32][..t.key_len]);
        let mut buf = [0xA5u8; 16];
        let p = buf.as_mut_ptr();
        // SAFETY: not within the contract, which asks for `len` valid bytes;
        // but `seal_raw` and `open_raw` return before they use the pointers if
        // `len` is over the limit, which is what is tested here.
        unsafe {
            assert_eq!(key.seal_raw([0; 12], b"", p, p, len), None);
            assert!(!key.open_raw([0; 12], b"", p, p, len, &[0; 16]));
        }
        assert_eq!(buf, [0xA5; 16]);
    }
}

/// The counter blocks that follow `skipped` data blocks.
fn counter_blocks_after(nonce: &[u8; 12], skipped: u64) -> Vec<[u8; 16]> {
    (0..208u64)
        .map(|j| {
            let mut block = [0u8; 16];
            block[..12].copy_from_slice(nonce);
            // inc32: modulo 2^32, the nonce never changes.
            let counter = (2 + skipped + j) as u32;
            block[12..].copy_from_slice(&counter.to_be_bytes());
            block
        })
        .collect()
}

/// After `singles + 8 * eights` blocks, every route through each kernel (the
/// chunk, the 128-byte step, the short batches, the stitched chunk) must use
/// exactly the next counter blocks: its keystream is compared with AES of the
/// blocks written out by hand.
fn check_counters(targets: impl Iterator<Item = Target>, eight_counts: &[u64]) {
    let nonce: [u8; 12] = [
        0xff, 0xff, 0xff, 0xff, 0x01, 0x23, 0x45, 0x67, 0x89, 0xff, 0xff, 0xff,
    ];
    for t in targets {
        let key = t.key(&[0x3c; 32][..t.key_len]);
        for &eights in eight_counts {
            for singles in 0..8usize {
                let blocks = counter_blocks_after(&nonce, singles as u64 + 8 * eights);
                let (got, want) = key.keystream(nonce, singles, eights, blocks);
                assert!(got.len() >= 24, "two chunks and the short batches");
                assert_eq!(got, want, "{t} singles={singles} eights={eights}");
            }
        }
    }
}

/// The counter blocks themselves, across every byte carry of the counter that
/// a test can reach quickly: 2^8, 2^16 and 2^24 blocks into a message, in all
/// eight phases relative to the eight-block step.
#[test]
fn counter_blocks_carry_between_bytes() {
    let counts = [
        0,
        1,
        2,
        27,
        28,
        29,
        30,
        31,
        32,
        33,
        (1 << 13) - 4,
        (1 << 13) - 3,
        (1 << 13) - 2,
        (1 << 13) - 1,
        1 << 13,
        (1 << 21) - 4,
        (1 << 21) - 2,
        (1 << 21) - 1,
        1 << 21,
    ];
    check_counters(targets(), &counts);
}

/// The same at 2^32 blocks: the counter wraps to zero and the nonce does not
/// change. No input can get here (the length limit stops two blocks short);
/// this pins what the generators would do. About half a billion generator
/// steps per case, which take some seconds for all.
#[test]
fn counter_blocks_wrap_modulo_2_pow_32() {
    // The generators do not depend on the key size.
    let targets = targets().filter(|t| t.key_len == 32);
    check_counters(
        targets,
        &[(1 << 29) - 4, (1 << 29) - 2, (1 << 29) - 1, 1 << 29],
    );
}

// ---------------------------------------------------------------------------
// Argument checks
// ---------------------------------------------------------------------------

#[test]
fn mismatched_lengths_are_refused_loudly() {
    for t in targets() {
        let seal = std::panic::catch_unwind(|| {
            let key = t.key(&[7; 32][..t.key_len]);
            let mut out = [0u8; 15];
            key.seal([0; 12], &[], &[0u8; 16], &mut out)
        });
        assert!(seal.is_err(), "{t}: seal with a short output must panic");
        let open = std::panic::catch_unwind(|| {
            let key = t.key(&[7; 32][..t.key_len]);
            let mut out = [0u8; 17];
            key.open([0; 12], &[], &[0u8; 16], &mut out, &[0; 16])
        });
        assert!(open.is_err(), "{t}: open with a long output must panic");
    }
}

// ---------------------------------------------------------------------------
// Key wipe
// ---------------------------------------------------------------------------

/// After a key is dropped, every byte of it is zero, on every kernel.
#[test]
fn key_material_is_wiped_on_drop() {
    for t in targets() {
        let mut slot = MaybeUninit::uninit();
        // No byte of it twice: AES-256 round keys of a key that repeats one
        // byte have many zeroes.
        let key: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        assert!(RawKey::init(&mut slot, t.kernel, &key));
        let bytes = |slot: &MaybeUninit<RawKey>| {
            // SAFETY: `init` has written every byte of `slot`, padding too.
            unsafe { std::slice::from_raw_parts(slot.as_ptr().cast::<u8>(), size_of::<RawKey>()) }
                .to_vec()
        };
        let before = bytes(&slot).iter().filter(|&&b| b != 0).count();
        // The schedule and at least one 16-byte GHASH key.
        let schedule = 16 * (t.key_len / 4 + 7);
        assert!(
            before > (schedule + 16) * 9 / 10,
            "{t}: {before} B of key material"
        );
        // SAFETY: `init` returned `true`, so `slot` holds a key; it is dropped
        // exactly once, and only read as bytes afterwards.
        unsafe { slot.assume_init_drop() };
        assert!(
            bytes(&slot).iter().all(|&b| b == 0),
            "{t}: key bytes survive the drop"
        );
    }
}

/// `RawKey::init` replaces whatever was in the slot, and refuses a kernel the
/// CPU does not have.
#[test]
fn a_key_is_built_over_anything() {
    for kernel in Kernel::all() {
        {
            let sealed = spec::SEALED;
            let mut slot = MaybeUninit::<RawKey>::uninit();
            // SAFETY: writes the bytes of `slot`, which admits any.
            unsafe { slot.as_mut_ptr().write_bytes(0xEE, 1) };
            let built = RawKey::init(&mut slot, kernel, &spec::KEY);
            assert_eq!(built, kernel.is_supported(), "{kernel}");
            if built {
                // SAFETY: `init` returned `true`.
                let key = unsafe { slot.assume_init() };
                let mut out = [0u8; 60];
                let tag = key.seal(spec::NONCE, &spec::AAD, &spec::PLAIN, &mut out);
                assert_eq!((out, tag), sealed, "{kernel}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// No access outside the caller's slices
// ---------------------------------------------------------------------------

/// Every route through the code once, on heap blocks of exactly the size of the
/// message, small enough to run under Miri, which checks every access against
/// the block and the borrow it was made through:
///
/// ```text
/// RUSTFLAGS="-C target-feature=+ssse3,+sse4.1,+aes,+pclmulqdq,+avx,+avx2,+bmi2,+vaes,+vpclmulqdq,\
/// +avx512f,+avx512bw,+avx512vl" \
///     cargo miri test -p aes-gcm-simd --lib every_route
/// cargo miri test -p aes-gcm-simd --lib every_route --target s390x-unknown-linux-gnu
/// ```
///
/// The first is for all kernels of x86-64, `portable` included, the second for
/// `portable` on a processor with the other byte order. Miri has no `asm!`, so the
/// pins are left out there, and none of NEON's AES instructions.
#[test]
fn every_route_on_exact_allocations() {
    let lens = [
        0, 1, 3, 5, 8, 15, 16, 17, 40, 64, 65, 100, 128, 143, 256, 257, 400, 600,
    ];
    for t in targets() {
        let mut rng = t.rng(0x5EED_0009);
        let (key, oracle) = t.random_key(&mut rng);
        for (n, len) in lens.into_iter().enumerate() {
            let aad = rng.vec([24, 0, 13, 150][n % 4]).into_boxed_slice();
            let plain = rng.vec(len).into_boxed_slice();
            let nonce = rng.bytes();
            let what = format!("{t} len={len}");
            let (cipher, tag) = oracle.seal(nonce, &aad, &plain);
            let mut bad_tag = tag;
            bad_tag[n % 16] ^= 1;

            let mut out = vec![0xA5; len].into_boxed_slice();
            assert_eq!(key.seal(nonce, &aad, &plain, &mut out), tag, "{what}");
            assert_eq!(*out, *cipher, "{what}");
            assert!(
                !key.open_in_place(nonce, &aad, &mut out, &bad_tag),
                "{what}"
            );
            assert_eq!(*out, *cipher, "{what}");
            assert!(key.open_in_place(nonce, &aad, &mut out, &tag), "{what}");
            assert_eq!(out, plain, "{what}");
            assert_eq!(key.seal_in_place(nonce, &aad, &mut out), tag, "{what}");
            assert_eq!(*out, *cipher, "{what}");
            assert!(key.open(nonce, &aad, &cipher, &mut out, &tag), "{what}");
            assert_eq!(out, plain, "{what}");
            assert!(
                !key.open(nonce, &aad, &cipher, &mut out, &bad_tag),
                "{what}"
            );
            assert!(out.iter().all(|&b| b == 0), "{what}");
        }
    }
}

/// Buffers that end, or begin, exactly at an inaccessible page: a load or a
/// store one byte outside the slice it was given faults.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod guard {
    use super::*;
    use std::ffi::c_void;

    /// `off_t`.
    #[cfg(all(target_env = "gnu", target_pointer_width = "32"))]
    type Offset = i32;
    #[cfg(not(all(target_env = "gnu", target_pointer_width = "32")))]
    type Offset = i64;

    extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: Offset,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
        fn pipe(fds: *mut i32) -> i32;
        fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
        fn close(fd: i32) -> i32;
    }

    const PROT_NONE: i32 = 0;
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_PRIVATE: i32 = 2;
    #[cfg(target_os = "linux")]
    const MAP_ANONYMOUS: i32 = 0x20;
    #[cfg(target_os = "macos")]
    const MAP_ANONYMOUS: i32 = 0x1000;

    /// A multiple of every page size in use (4, 16 and 64 KiB).
    const SPAN: usize = 64 * 1024;

    /// `SPAN` accessible bytes with `SPAN` inaccessible bytes on each side.
    pub(super) struct Guarded {
        base: *mut u8,
    }

    impl Guarded {
        pub(super) fn new() -> Self {
            // SAFETY: a fresh anonymous private mapping, not backed by a
            // file; the kernel picks the address. Its first and last `SPAN`
            // bytes (page-aligned, since `SPAN` is a multiple of the page
            // size) are then made inaccessible.
            unsafe {
                let base = mmap(
                    std::ptr::null_mut(),
                    3 * SPAN,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    -1,
                    0,
                );
                assert!(!base.is_null() && base as isize != -1, "mmap failed");
                assert_eq!(mprotect(base, SPAN, PROT_NONE), 0, "mprotect failed");
                assert_eq!(
                    mprotect(base.add(2 * SPAN), SPAN, PROT_NONE),
                    0,
                    "mprotect failed"
                );
                Self { base: base.cast() }
            }
        }

        /// `len` bytes that end at the upper inaccessible page.
        pub(super) fn tail(&mut self, len: usize) -> &mut [u8] {
            assert!(len <= SPAN);
            // SAFETY: the range lies inside the accessible middle span, which
            // this value owns exclusively (`&mut self`); fresh anonymous
            // memory is zero-initialised.
            unsafe { std::slice::from_raw_parts_mut(self.base.add(2 * SPAN - len), len) }
        }

        /// `len` bytes that begin right after the lower inaccessible page.
        pub(super) fn head(&mut self, len: usize) -> &mut [u8] {
            assert!(len <= SPAN);
            // SAFETY: as in `tail`.
            unsafe { std::slice::from_raw_parts_mut(self.base.add(SPAN), len) }
        }

        /// Makes the accessible bytes read-only: a write to them, even of what is
        /// there, is a segmentation fault from now on.
        pub(super) fn read_only(self) -> ReadOnly {
            // SAFETY: the middle span of this mapping, of which nobody has a
            // reference: `self` is taken by value.
            let done = unsafe { mprotect(self.base.add(SPAN).cast(), SPAN, PROT_READ) };
            assert_eq!(done, 0, "mprotect failed");
            ReadOnly(self)
        }

        /// Whether the kernel refuses to read one byte at `offset` into the
        /// mapping: `write(2)` to a pipe reports `EFAULT` instead of raising
        /// a signal, so the guard can be probed without crashing the test.
        pub(super) fn unreadable(&self, offset: usize) -> bool {
            let mut fds = [0i32; 2];
            // SAFETY: `pipe` fills the two descriptors; `write` is given an
            // address inside this mapping and reads at most one byte from it
            // (or fails with `EFAULT`); both descriptors are closed.
            unsafe {
                assert_eq!(pipe(fds.as_mut_ptr()), 0, "pipe failed");
                let n = write(fds[1], self.base.add(offset).cast(), 1);
                close(fds[0]);
                close(fds[1]);
                n != 1
            }
        }
    }

    pub(super) struct ReadOnly(Guarded);

    impl ReadOnly {
        /// The last `len` bytes. Reading is all that they are good for.
        pub(super) fn tail(&self, len: usize) -> *mut u8 {
            assert!(len <= SPAN);
            // SAFETY: inside of the mapping.
            unsafe { self.0.base.add(2 * SPAN - len) }
        }
    }

    impl Drop for Guarded {
        fn drop(&mut self) {
            // SAFETY: unmaps exactly the mapping made in `new`; no slice into
            // it outlives `self`.
            unsafe {
                munmap(self.base.cast(), 3 * SPAN);
            }
        }
    }

    /// The guard pages are real: the byte just below and just above the
    /// accessible span cannot be read, the span's own first and last can.
    #[test]
    fn guard_pages_are_inaccessible() {
        let g = Guarded::new();
        assert!(g.unreadable(SPAN - 1));
        assert!(!g.unreadable(SPAN));
        assert!(!g.unreadable(2 * SPAN - 1));
        assert!(g.unreadable(2 * SPAN));
    }

    /// `portable` and the other kernels without AES instructions verify before
    /// they decrypt: each opens a forgery in memory that it cannot write to, and
    /// neither this way nor into another buffer does it get as far as the
    /// function that writes a plaintext.
    #[test]
    fn bitsliced_kernels_write_nothing_before_the_tag_is_verified() {
        let soft = targets()
            .filter(|t| t.kernel == Kernel::PORTABLE || t.kernel.name().starts_with("bitsliced-"));
        for t in soft {
            writes_nothing_before_the_tag_is_verified(t);
        }
    }

    fn writes_nothing_before_the_tag_is_verified(t: Target) {
        let mut rng = t.rng(0x5EED_000A);
        let (key, oracle) = t.random_key(&mut rng);
        let decrypted = || crate::soft::tests::CTR_CALLS.with(std::cell::Cell::get);
        for len in [1usize, 15, 16, 17, 112, 113, 128, 300, 1316] {
            let (aad, plain, nonce) = (rng.vec(24), rng.vec(len), rng.bytes::<12>());
            let (cipher, tag) = oracle.seal(nonce, &aad, &plain);
            let mut memory = Guarded::new();
            memory.tail(len).copy_from_slice(&cipher);
            let memory = memory.read_only();
            let p = memory.tail(len);
            let mut bad_tag = tag;
            bad_tag[len % 16] ^= 1;

            let before = decrypted();
            // SAFETY: `p` can be read for `len` bytes. It cannot be written to, as
            // the contract asks: that a forgery is refused without a write is what
            // is tested here.
            assert!(!unsafe { key.open_raw(nonce, &aad, p, p, len, &bad_tag) });
            let mut out = vec![0xA5; len];
            assert!(!key.open(nonce, &aad, &cipher, &mut out, &bad_tag));
            assert!(out.iter().all(|b| *b == 0));
            assert_eq!(decrypted(), before, "{t} len={len}");
            assert!(key.open(nonce, &aad, &cipher, &mut out, &tag));
            assert_eq!((out, decrypted()), (plain, before + 1));
        }
    }

    /// Seal and open, both call shapes, genuine and forged, with the source,
    /// the destination and the AAD each ending at (then beginning at) an
    /// inaccessible page, for every length from 0 to 790 bytes and the
    /// transport's packet sizes. A read or write outside a slice is a
    /// segmentation fault, which fails the whole test binary.
    #[test]
    fn nothing_is_read_or_written_outside_the_slices() {
        let (mut src, mut dst, mut aad_map) = (Guarded::new(), Guarded::new(), Guarded::new());
        assert!(src.unreadable(2 * SPAN) && dst.unreadable(SPAN - 1));
        for t in targets() {
            let mut rng = t.rng(0x5EED_0007);
            let (key, oracle) = t.random_key(&mut rng);
            for len in (0..=790usize).chain([1316, 1448, 2048, 4095, 4097]) {
                for at_tail in [true, false] {
                    let aad_len = [24usize, 0, 1, 15, 16, 17, 127, 128, 129, 300][len % 10];
                    let (plain, aad_bytes, nonce) =
                        (rng.vec(len), rng.vec(aad_len), rng.bytes::<12>());
                    let (want_cipher, want_tag) = oracle.seal(nonce, &aad_bytes, &plain);
                    let what = format!("{t} len={len} aad={aad_len} tail={at_tail}");

                    let aad = if at_tail {
                        aad_map.tail(aad_len)
                    } else {
                        aad_map.head(aad_len)
                    };
                    aad.copy_from_slice(&aad_bytes);
                    let aad = &*aad;
                    let s = if at_tail {
                        src.tail(len)
                    } else {
                        src.head(len)
                    };
                    let d = if at_tail {
                        dst.tail(len)
                    } else {
                        dst.head(len)
                    };

                    s.copy_from_slice(&plain);
                    assert_eq!(key.seal(nonce, aad, s, d), want_tag, "{what}");
                    assert_eq!(d, want_cipher, "{what}");
                    assert_eq!(key.seal_in_place(nonce, aad, s), want_tag, "{what}");
                    assert_eq!(s, want_cipher, "{what}");

                    d.fill(0xA5);
                    assert!(key.open(nonce, aad, s, d, &want_tag), "{what}");
                    assert_eq!(d, plain, "{what}");
                    assert!(key.open_in_place(nonce, aad, s, &want_tag), "{what}");
                    assert_eq!(s, plain, "{what}");

                    // The cold paths: a forgery, zeroed and restored.
                    let mut bad_tag = want_tag;
                    bad_tag[len % 16] ^= 0x10;
                    s.copy_from_slice(&want_cipher);
                    d.fill(0xA5);
                    assert!(!key.open(nonce, aad, s, d, &bad_tag), "{what}");
                    assert!(d.iter().all(|&b| b == 0), "{what}");
                    assert!(!key.open_in_place(nonce, aad, s, &bad_tag), "{what}");
                    assert_eq!(s, want_cipher, "{what}");
                }
            }
        }
    }
}
