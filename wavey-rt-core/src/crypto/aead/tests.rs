//! Tests of every AES-256-GCM kernel this CPU can run.
//!
//! The oracle is RustCrypto `aes-gcm`, called directly (not through
//! `portable::Key`, which is itself under test). Every test runs each kernel
//! in turn through `Key::with_kernel`, so nothing here depends on which kernel
//! the process selected. Kernels the CPU lacks are skipped;
//! `kernels_on_this_cpu` prints which ran, and fails if a kernel named in
//! `WAVEY_RT_TEST_REQUIRE` (comma-separated) is not among them.

use super::*;
use aes_gcm::aead::KeyInit;
use aes_gcm::{AeadInOut, Aes256Gcm};

// ---------------------------------------------------------------------------
// Support
// ---------------------------------------------------------------------------

/// The kernels this CPU supports, `portable` included.
fn kernels() -> Vec<Kernel> {
    Kernel::ALL
        .iter()
        .copied()
        .filter(|k| k.is_supported())
        .collect()
}

fn key_for(kernel: Kernel, key: &[u8; 32]) -> Key {
    let k = Key::with_kernel(kernel, key).expect("supported kernel");
    assert_eq!(k.kernel(), kernel, "the key runs on the kernel asked for");
    k
}

/// RustCrypto `aes-gcm`, the reference.
struct Oracle(Aes256Gcm);

impl Oracle {
    fn new(key: &[u8; 32]) -> Self {
        Self(Aes256Gcm::new(key.into()))
    }

    fn seal(&self, nonce: [u8; 12], aad: &[u8], plain: &[u8]) -> (Vec<u8>, [u8; 16]) {
        let mut buf = plain.to_vec();
        let tag = self
            .0
            .encrypt_inout_detached(&nonce.into(), aad, buf.as_mut_slice().into())
            .expect("oracle seal");
        (buf, tag.into())
    }

    fn open(&self, nonce: [u8; 12], aad: &[u8], cipher: &[u8], tag: &[u8; 16]) -> Option<Vec<u8>> {
        let mut buf = cipher.to_vec();
        self.0
            .decrypt_inout_detached(
                &nonce.into(),
                aad,
                buf.as_mut_slice().into(),
                &(*tag).into(),
            )
            .ok()
            .map(|()| buf)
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
fn check_rejected(
    key: &Key,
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
fn check_case(
    key: &Key,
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
        key.kernel().name(),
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
    assert!(s.len() % 2 == 0, "odd hex length");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// One line of a vector file under `tests/data/aead/`.
struct Vector {
    key: [u8; 32],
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
                key: unhex(f[0]).try_into().expect("256-bit key"),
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
    for kernel in kernels() {
        for v in &vectors {
            let what = format!("{name} {} on {}", v.id, kernel.name());
            let key = key_for(kernel, &v.key);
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
/// `WAVEY_RT_TEST_REQUIRE=<name>,<name>` it fails unless each named kernel is
/// supported here and passes its self-test: an emulated or cross run sets it,
/// so that a kernel silently missing from the run is an error and not a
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
        assert_eq!(
            Kernel::VaesAvx2.is_supported(),
            has!("ssse3")
                && has!("sse4.1")
                && has!("aes")
                && has!("pclmulqdq")
                && has!("avx")
                && has!("avx2")
                && has!("vaes")
        );
        assert_eq!(
            Kernel::VaesVpclmulAvx2.is_supported(),
            Kernel::VaesAvx2.is_supported() && has!("vpclmulqdq")
        );
        assert_eq!(
            Kernel::VaesVpclmulAvx512.is_supported(),
            Kernel::VaesVpclmulAvx2.is_supported()
                && has!("bmi2")
                && has!("avx512f")
                && has!("avx512bw")
                && has!("avx512vl")
        );
        // Automatic on the processors it was measured on, by the operating
        // system's account of which processor this is and not by ours.
        #[cfg(target_os = "linux")]
        {
            let info = std::fs::read_to_string("/proc/cpuinfo").unwrap();
            let field = |name| {
                let line = info.lines().find(|l| l.starts_with(name)).unwrap();
                line.split_once(": ").unwrap().1.trim().to_owned()
            };
            let (vendor, family) = (field("vendor_id"), field("cpu family"));
            println!("vendor_id={vendor} family={family}");
            assert_eq!(
                processor(),
                (
                    vendor.as_bytes().try_into().unwrap(),
                    family.parse().unwrap()
                )
            );
            assert_eq!(
                Kernel::automatic().any(|k| k == Kernel::VaesVpclmulAvx512),
                Kernel::VaesVpclmulAvx512.is_supported()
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
    }
    for &kernel in Kernel::ALL {
        let supported = kernel.is_supported();
        println!(
            "kernel {:22} supported={supported:5} self-test={:5} automatic={}",
            kernel.name(),
            supported && self_test(kernel),
            Kernel::automatic().any(|k| k == kernel),
        );
        if supported {
            assert!(self_test(kernel), "{} fails its self-test", kernel.name());
        } else {
            assert!(Key::with_kernel(kernel, &[0; 32]).is_none());
        }
    }
    println!("selected for this process: {}", selected().name());
    if let Ok(required) = std::env::var("WAVEY_RT_TEST_REQUIRE") {
        for name in required.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            let kernel = Kernel::from_name(name)
                .unwrap_or_else(|| panic!("WAVEY_RT_TEST_REQUIRE names an unknown kernel: {name}"));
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
    for (vendor, family, automatic) in [
        (b"AuthenticAMD", 0x1A, true),  // Zen 5
        (b"AuthenticAMD", 0x19, false), // Zen 3 and Zen 4
        (b"AuthenticAMD", 0x17, false),
        (b"HygonGenuine", 0x18, false),
        (b"GenuineIntel", 0x06, false),
        (b"GenuineIntel", 0x1A, false),
    ] {
        assert_eq!(
            measured_with_avx512((*vendor, family)),
            automatic,
            "{vendor:?} {family:#x}"
        );
    }
}

#[test]
fn kernel_names_round_trip() {
    for &kernel in Kernel::ALL {
        assert_eq!(Kernel::from_name(kernel.name()), Some(kernel));
        assert_eq!(Kernel::from_id(kernel as u8), Some(kernel));
        assert_eq!(
            Kernel::ALL
                .iter()
                .filter(|k| k.name() == kernel.name())
                .count(),
            1
        );
    }
    assert_eq!(Kernel::from_name("no-such-kernel"), None);
    assert_eq!(Kernel::from_id(0), None);
    assert!(Kernel::AUTOMATIC.iter().all(|k| Kernel::ALL.contains(k)));
    assert_eq!(Kernel::AUTOMATIC.last(), Some(&Kernel::Portable));
    #[cfg(target_arch = "x86_64")]
    assert_eq!(
        Kernel::AUTOMATIC[..2],
        [Kernel::VaesVpclmulAvx512, Kernel::VaesVpclmulAvx2],
        "the widest vectors come first"
    );
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

#[test]
fn selection_prefers_the_first_usable_automatic_kernel() {
    let first = Kernel::automatic().find(|k| k.is_supported()).unwrap();
    assert_eq!(choose(None), first);
    // The process-wide choice is that one too, unless the environment forces
    // another (the lab does that; then it must be a supported kernel).
    match std::env::var("WAVEY_RT_AEAD") {
        Ok(name) => assert_eq!(selected(), choose(Some(&name))),
        Err(_) => assert_eq!(selected(), first),
    }
    assert!(selected().is_supported());
}

#[test]
fn selection_honours_a_forced_kernel() {
    assert_eq!(choose(Some("portable")), Kernel::Portable);
    assert_eq!(choose(Some("  portable\n")), Kernel::Portable);
    for &kernel in Kernel::ALL {
        let want = if kernel.is_supported() {
            kernel
        } else {
            choose(None)
        };
        assert_eq!(
            choose(Some(kernel.name())),
            want,
            "forcing {}",
            kernel.name()
        );
    }
    // Unknown names fall back to the automatic choice.
    for name in ["", "fastest", "PORTABLE", "aws-lc", "neon aes"] {
        assert_eq!(choose(Some(name)), choose(None), "forcing {name:?}");
    }
}

#[test]
fn selection_skips_a_kernel_that_fails_its_self_test() {
    let supported: Vec<Kernel> = Kernel::automatic().filter(|k| k.is_supported()).collect();
    // Fail the first n kernels: the next one is chosen.
    for n in 0..supported.len() {
        let chosen = choose_with(None, |k| k.is_supported() && !supported[..n].contains(&k));
        assert_eq!(chosen, supported[n]);
    }
    // Everything fails (it cannot: `portable` is RustCrypto): still portable.
    assert_eq!(choose_with(None, |_| false), Kernel::Portable);
    // A forced kernel that fails is not used.
    for &kernel in Kernel::ALL {
        assert_eq!(
            choose_with(Some(kernel.name()), |k| k == Kernel::Portable),
            Kernel::Portable
        );
    }
}

/// The pinned self-test digest is what RustCrypto computes, today.
#[test]
fn self_test_digest_is_rustcrypto_output() {
    assert_eq!(self_test_digest(Kernel::Portable), Some(SELF_TEST_DIGEST));

    // The same cases, sealed by the oracle directly.
    let oracles = SELF_TEST_KEYS.map(|key| Oracle::new(&key));
    let mut digest = super::super::blake3::Hasher::new();
    let mut nonce = [0x5au8; 12];
    for (n, &(len, aad_len)) in SELF_TEST_CASES.iter().enumerate() {
        nonce[0] = n as u8;
        nonce[11] = len as u8;
        let aad: Vec<u8> = (0..aad_len).map(|i| (i * 7 + n) as u8).collect();
        let plain: Vec<u8> = (0..len).map(|i| (i * 131 + 7 * n + 3) as u8).collect();
        let (cipher, tag) = oracles[n % 2].seal(nonce, &aad, &plain);
        digest.update(&cipher).update(&tag);
    }
    assert_eq!(digest.finalize(), SELF_TEST_DIGEST);

    for kernel in kernels() {
        assert_eq!(
            self_test_digest(kernel),
            Some(SELF_TEST_DIGEST),
            "{}",
            kernel.name()
        );
        assert!(self_test(kernel), "{}", kernel.name());
    }
}

/// The self-test is what stands between a kernel that has never run on this
/// CPU and the network, so it must take every route: both cases of the key
/// setup, every way to handle a partial block, every step of the main loop.
#[test]
fn self_test_covers_every_route() {
    use aes_gcm::aes::cipher::BlockCipherEncrypt;
    let top_bit = SELF_TEST_KEYS.map(|key| {
        let mut h = [0u8; 16].into();
        aes_gcm::aes::Aes256Enc::new(&key.into()).encrypt_block(&mut h);
        h[0] >> 7
    });
    assert_eq!(top_bit, [1, 0], "H with its top bit set, and clear");

    // Each key gets full chunks, and a payload that ends in a partial block.
    for key in 0..2 {
        let mine = || SELF_TEST_CASES.iter().skip(key).step_by(2);
        assert!(mine().any(|c| c.0 >= 4 * 256), "key {key}: several chunks");
        assert!(mine().any(|c| c.0 > 16 && c.0 % 16 != 0), "key {key}: a partial block");
    }
    // The ways to handle the last `n % 16` bytes (0: a whole block or none).
    let ways = [0..=0, 1..=1, 2..=2, 3..=3, 4..=7, 8..=15];
    for (what, lens) in [
        ("payload", SELF_TEST_CASES.map(|c| c.0)),
        ("AAD", SELF_TEST_CASES.map(|c| c.1)),
    ] {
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
        let routes: Vec<(usize, bool, bool, usize)> = SELF_TEST_CASES
            .iter()
            .map(|&(len, _)| {
                let (chunks, rest) = (len / chunk, len % chunk);
                let (half, rest) = (rest >= 128, rest % 128);
                let four = rest > 64;
                (chunks, half, four, if four { rest - 64 } else { rest }.div_ceil(16))
            })
            .collect();
        for chunks in 0..=2 {
            assert!(routes.iter().any(|r| r.0.min(2) == chunks), "{chunk}: {chunks} chunks");
        }
        assert!(chunk == 128 || routes.iter().any(|r| r.1), "{chunk}: the 128-byte step");
        assert!(routes.iter().any(|r| r.2), "{chunk}: the four-block step");
        for last in 0..=4 {
            assert!(routes.iter().any(|r| r.3 == last), "{chunk}: {last} last blocks");
        }
        // Two, so that the second is chained to the first.
        assert!(SELF_TEST_CASES.iter().any(|c| c.1 > 2 * chunk), "{chunk}: chunks of AAD");
    }
}

/// The same for `vaes-vpclmulqdq-avx512`, which divides a message in its own
/// way (`pass` in `x86_avx512.rs`).
#[test]
fn self_test_covers_every_route_of_the_512_bit_kernel() {
    const CHUNK: usize = 512;
    const LAST: usize = 560;
    #[cfg(target_arch = "x86_64")]
    assert_eq!((x86_avx512::CHUNK, x86_avx512::LAST), (CHUNK, LAST));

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
    let routes = SELF_TEST_CASES.map(|(len, aad)| {
        let short = aad.div_ceil(16) < 4 && aad.div_ceil(16) + len.div_ceil(16) < 16;
        let (mut chunks, mut rem) = (0, len);
        while !short && rem > LAST {
            chunks += 1;
            rem -= CHUNK;
        }
        let vectors = rem.div_ceil(16) / 4 + 1;
        Route {
            short,
            chunks,
            rem,
            vectors,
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
            &|r| r.short == short && r.rem > 0 && r.rem % 64 == 0,
        );
        has(&format!("short={short}: no AAD"), &|r| {
            r.short == short && r.aad == 0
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

// ---------------------------------------------------------------------------
// Known answers
// ---------------------------------------------------------------------------

/// McGrew & Viega, "The Galois/Counter Mode of Operation": the four AES-256
/// test cases with a 96-bit IV (13 to 16).
#[test]
fn gcm_specification_test_cases() {
    let zero_key = "0000000000000000000000000000000000000000000000000000000000000000";
    let key = "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308";
    let plain_15 = concat!(
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72",
        "1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255"
    );
    let cipher_15 = concat!(
        "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa",
        "8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad"
    );
    // (key, nonce, aad, plaintext, ciphertext, tag)
    let cases = [
        (
            zero_key,
            "000000000000000000000000",
            "-",
            "-",
            "-",
            "530f8afbc74536b9a963b4f1c4cb738b",
        ),
        (
            zero_key,
            "000000000000000000000000",
            "-",
            "00000000000000000000000000000000",
            "cea7403d4d606b6e074ec5d3baf39d18",
            "d0d1c8a799996bf0265b98b5d48ab919",
        ),
        (
            key,
            "cafebabefacedbaddecaf888",
            "-",
            plain_15,
            cipher_15,
            "b094dac5d93471bdec1a502270e3cc6c",
        ),
        (
            key,
            "cafebabefacedbaddecaf888",
            "feedfacedeadbeeffeedfacedeadbeefabaddad2",
            &plain_15[..120],
            &cipher_15[..120],
            "76fc6ece0f4e1768cddf8853bb2d551b",
        ),
    ];
    for kernel in kernels() {
        for (n, (key, nonce, aad, plain, cipher, tag)) in cases.iter().enumerate() {
            let what = format!("test case {} on {}", 13 + n, kernel.name());
            let k = key_for(kernel, &unhex(key).try_into().unwrap());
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

/// NIST CAVP `gcmEncryptExtIV256.rsp`: all 375 cases with a 96-bit IV and a
/// 128-bit tag.
#[test]
fn nist_cavp_encrypt_vectors() {
    let counts = run_vectors(
        "NIST CAVP gcmEncryptExtIV256",
        include_str!("../../../tests/data/aead/nist_cavp_gcm_encrypt_ext_iv_256.txt"),
    );
    assert_eq!(counts, (375, 0));
}

/// NIST CAVP `gcmDecrypt256.rsp`: all 375 cases with a 96-bit IV and a
/// 128-bit tag; 191 of them are forgeries that must be refused.
#[test]
fn nist_cavp_decrypt_vectors() {
    let counts = run_vectors(
        "NIST CAVP gcmDecrypt256",
        include_str!("../../../tests/data/aead/nist_cavp_gcm_decrypt_256.txt"),
    );
    assert_eq!(counts, (184, 191));
}

/// Project Wycheproof `aes_gcm_test.json`: all 66 cases with a 256-bit key, a
/// 96-bit IV and a 128-bit tag.
#[test]
fn wycheproof_vectors() {
    let (genuine, forged) = run_vectors(
        "Wycheproof aes_gcm_test",
        include_str!("../../../tests/data/aead/wycheproof_aes_gcm_256.txt"),
    );
    assert_eq!(genuine + forged, 66);
    assert!(
        genuine >= 30 && forged >= 27,
        "{genuine} genuine, {forged} forged"
    );
}

// ---------------------------------------------------------------------------
// Differential against RustCrypto
// ---------------------------------------------------------------------------

/// Every payload length from 0 to 2048 bytes with every AAD length from 0 to
/// 64 bytes: 133 185 inputs per kernel, each sealed and opened in both call
/// shapes with random key, nonce and alignments, and one forgery refused.
#[test]
fn every_length_matches_rustcrypto() {
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0001 ^ kernel as u64);
        let mut arena = Arena::new(2048, 64);
        let mut cases = 0usize;
        for len in 0..=2048usize {
            // A fresh key per length; fresh nonce, data and alignments per case.
            let key_bytes: [u8; 32] = rng.bytes();
            let key = key_for(kernel, &key_bytes);
            let oracle = Oracle::new(&key_bytes);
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
fn every_alignment_matches_rustcrypto() {
    let mut lens: Vec<usize> = (0..=144).collect();
    lens.extend([
        159, 160, 161, 188, 191, 192, 193, 255, 256, 257, 383, 384, 385, 447, 448, 449, 511, 512,
        513, 639, 640, 641, 767, 768, 769, 1023, 1024, 1025, 1316, 1448, 2047, 2048,
    ]);
    let aad_lens = [
        24usize, 0, 1, 15, 16, 17, 31, 32, 33, 64, 127, 128, 129, 200,
    ];
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0002 ^ kernel as u64);
        let key_bytes: [u8; 32] = rng.bytes();
        let key = key_for(kernel, &key_bytes);
        let oracle = Oracle::new(&key_bytes);
        let mut arena = Arena::new(2048, 200);
        let mut n = 0usize;
        for &len in &lens {
            let plain = rng.vec(len);
            for src_align in 0..16 {
                for dst_align in 0..16 {
                    n += 1;
                    let aad = rng.vec(aad_lens[n % aad_lens.len()]);
                    // A forgery on one case in four (they dominate the cost).
                    let tamper = (n % 4 == 0).then(|| Tamper::pick(rng.below(1 << 20)));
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
fn every_alignment_in_a_cache_line_matches_rustcrypto() {
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0008 ^ kernel as u64);
        let key_bytes: [u8; 32] = rng.bytes();
        let key = key_for(kernel, &key_bytes);
        let oracle = Oracle::new(&key_bytes);
        let mut arena = Arena::new(1316, 24);
        for len in [1, 48, 63, 64, 65, 188, 256, 561, 1316] {
            let (aad, plain) = (rng.vec(24), rng.vec(len));
            for n in 0..64 * 64 {
                let align = Align(n / 64, n % 64, (n * 7) % 64);
                let tamper = (n % 16 == 0).then(|| Tamper::pick(rng.below(1 << 20)));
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

/// AAD of every length from 0 to 400 bytes (the wire uses 24): the AAD takes
/// the same wide and tail routes through GHASH as the ciphertext.
#[test]
fn every_aad_length_matches_rustcrypto() {
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0003 ^ kernel as u64);
        let key_bytes: [u8; 32] = rng.bytes();
        let key = key_for(kernel, &key_bytes);
        let oracle = Oracle::new(&key_bytes);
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
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0004 ^ kernel as u64);
        let key_bytes: [u8; 32] = rng.bytes();
        let key = key_for(kernel, &key_bytes);
        let oracle = Oracle::new(&key_bytes);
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
                let (mut n, mut a, mut c, mut t) = (nonce, aad.clone(), cipher.clone(), tag);
                if tamper.apply(&mut n, &mut a, &mut c, &mut t) {
                    let what = format!("{} len={len} {tamper:?}", kernel.name());
                    let align = Align(i % 16, (i / 16) % 16, (i / 3) % 16);
                    check_rejected(&key, &oracle, &mut arena, n, &a, &c, &t, align, &what);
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
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0005 ^ kernel as u64);
        let key_bytes: [u8; 32] = rng.bytes();
        let key = key_for(kernel, &key_bytes);
        let oracle = Oracle::new(&key_bytes);
        for len in (1..=300usize).chain([511, 512, 513, 1316, 1448, 4095, 4096, 4097, 65507]) {
            let (aad, plain, nonce) = (rng.vec(24), rng.vec(len), rng.bytes::<12>());
            let (cipher, tag) = oracle.seal(nonce, &aad, &plain);
            let mut bad_tag = tag;
            bad_tag[rng.below(16)] ^= 1 << rng.below(8);

            let mut buf = cipher.clone();
            assert!(!key.open_in_place(nonce, &aad, &mut buf, &bad_tag));
            assert_eq!(buf, cipher, "{} len={len}: not restored", kernel.name());
            assert!(key.open_in_place(nonce, &aad, &mut buf, &tag));
            assert_eq!(buf, plain, "{} len={len}", kernel.name());

            // Into a second buffer: zeroes, never the plaintext, and the
            // ciphertext is untouched.
            let mut out = vec![0xA5u8; len];
            assert!(!key.open(nonce, &aad, &cipher, &mut out, &bad_tag));
            assert!(
                out.iter().all(|&b| b == 0),
                "{} len={len}: output left",
                kernel.name()
            );
        }
    }
}

/// Lengths past 4 KB and up to a megabyte: the block counter's low byte, and
/// then its second byte, carry (the NEON kernel generates counters with a
/// byte-wise shortcut that has to notice), and a maximal datagram.
#[test]
fn long_inputs_match_rustcrypto() {
    let mut lens: Vec<usize> = (4000..=4130).collect();
    lens.extend([8191, 8192, 8193, 65507, 65536, 70001, (1 << 20) + 5]);
    for kernel in kernels() {
        let mut rng = Rng(0x5EED_0006 ^ kernel as u64);
        let key_bytes: [u8; 32] = rng.bytes();
        let key = key_for(kernel, &key_bytes);
        let oracle = Oracle::new(&key_bytes);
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
    for kernel in kernels() {
        let mut rng = Rng(seed ^ ((kernel as u64) << 32));
        let mut arena = Arena::new(4096, 96);
        let mut key_bytes: [u8; 32] = rng.bytes();
        let mut key = key_for(kernel, &key_bytes);
        let mut oracle = Oracle::new(&key_bytes);
        for i in 0..iterations {
            if i % 64 == 0 {
                key_bytes = rng.bytes();
                key = key_for(kernel, &key_bytes);
                oracle = Oracle::new(&key_bytes);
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

/// The same with `WAVEY_RT_SOAK_ITERS` iterations per kernel (default two
/// million) and a seed from `WAVEY_RT_SOAK_SEED` (default: the clock).
#[test]
#[ignore = "long: cargo test --release -p wavey-rt-core --lib aead::tests::random_soak_long -- --ignored --nocapture"]
fn random_soak_long() {
    let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let iterations = var("WAVEY_RT_SOAK_ITERS").unwrap_or(2_000_000) as usize;
    let seed = var("WAVEY_RT_SOAK_SEED").unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
    });
    println!(
        "soak: {iterations} iterations per kernel, seed {seed}, kernels {:?}",
        kernels()
    );
    soak(iterations, seed);
}

// ---------------------------------------------------------------------------
// Limits and the block counter
// ---------------------------------------------------------------------------

/// The plaintext limit is exactly the point up to which the 32-bit block
/// counter cannot wrap: the tag uses counter 1, the data 2 onwards.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn plaintext_limit_keeps_the_counter_from_wrapping() {
    assert_eq!(gcm::P_MAX % 16, 0);
    let blocks = gcm::P_MAX / 16;
    let last_counter = 1 + blocks;
    assert_eq!(last_counter, u64::from(u32::MAX));
    assert!(within_limits(&[], 65507));
    assert!(within_limits(&[0; 24], gcm::P_MAX as usize));
    assert!(!within_limits(&[], gcm::P_MAX as usize + 1));
}

/// The counter blocks that follow `skipped` data blocks.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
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
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn check_counters(eight_counts: &[u64]) {
    let nonce: [u8; 12] = [
        0xff, 0xff, 0xff, 0xff, 0x01, 0x23, 0x45, 0x67, 0x89, 0xff, 0xff, 0xff,
    ];
    for kernel in kernels() {
        if kernel == Kernel::Portable {
            continue;
        }
        let key = key_for(kernel, &[0x3c; 32]);
        for &eights in eight_counts {
            for singles in 0..8usize {
                let blocks = counter_blocks_after(&nonce, singles as u64 + 8 * eights);
                let (got, want) = key.keystream(gcm::nonce_words(nonce), singles, eights, blocks);
                assert!(got.len() >= 24, "two chunks and the short batches");
                assert_eq!(
                    got,
                    want,
                    "{} singles={singles} eights={eights}",
                    kernel.name()
                );
            }
        }
    }
}

/// The counter blocks themselves, across every byte carry of the counter that
/// a test can reach quickly: 2^8, 2^16 and 2^24 blocks into a message, in all
/// eight phases relative to the eight-block step.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn counter_blocks_carry_between_bytes() {
    check_counters(&[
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
    ]);
}

/// The same at 2^32 blocks: the counter wraps to zero and the nonce does not
/// change. No input can get here (the length limit stops two blocks short);
/// this pins what the generators would do. About half a billion generator
/// steps per case, hence ignored by default.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
#[ignore = "slow: cargo test --release -p wavey-rt-core --lib aead::tests::counter_blocks_wrap -- --ignored"]
fn counter_blocks_wrap_modulo_2_pow_32() {
    check_counters(&[(1 << 29) - 4, (1 << 29) - 2, (1 << 29) - 1, 1 << 29]);
}

// ---------------------------------------------------------------------------
// Argument checks
// ---------------------------------------------------------------------------

#[test]
fn mismatched_lengths_are_refused_loudly() {
    for kernel in kernels() {
        let seal = std::panic::catch_unwind(|| {
            let key = key_for(kernel, &[7; 32]);
            let mut out = [0u8; 15];
            key.seal([0; 12], &[], &[0u8; 16], &mut out)
        });
        assert!(
            seal.is_err(),
            "{}: seal with a short output must panic",
            kernel.name()
        );
        let open = std::panic::catch_unwind(|| {
            let key = key_for(kernel, &[7; 32]);
            let mut out = [0u8; 17];
            key.open([0; 12], &[], &[0u8; 16], &mut out, &[0; 16])
        });
        assert!(
            open.is_err(),
            "{}: open with a long output must panic",
            kernel.name()
        );
    }
}

// ---------------------------------------------------------------------------
// Key wipe
// ---------------------------------------------------------------------------

/// After a key is dropped, every byte of it is zero, on every kernel.
#[test]
fn key_material_is_wiped_on_drop() {
    for kernel in kernels() {
        let mut slot = MaybeUninit::uninit();
        assert!(Key::init(&mut slot, kernel, &[0x42; 32]));
        let len = std::mem::size_of::<Key>();
        let bytes = |slot: &MaybeUninit<Key>| {
            // SAFETY: `init` has written every byte of `slot`, padding too.
            unsafe { std::slice::from_raw_parts(slot.as_ptr().cast::<u8>(), len) }.to_vec()
        };
        let before = bytes(&slot).iter().filter(|&&b| b != 0).count();
        // The schedule and at least one 16-byte GHASH key.
        assert!(
            before > (240 + 16) * 9 / 10,
            "{}: {before} B of key material",
            kernel.name()
        );
        // SAFETY: `init` returned `true`, so `slot` holds a key; it is dropped
        // exactly once, and only read as bytes afterwards.
        unsafe { slot.assume_init_drop() };
        assert!(
            bytes(&slot).iter().all(|&b| b == 0),
            "{}: key bytes survive the drop",
            kernel.name()
        );
    }
}

/// `Key::init` replaces whatever was in the slot, and refuses a kernel the
/// CPU does not have.
#[test]
fn a_key_is_built_over_anything() {
    for &kernel in Kernel::ALL {
        let mut slot = MaybeUninit::<Key>::uninit();
        // SAFETY: writes the bytes of `slot`, which admits any.
        unsafe { slot.as_mut_ptr().cast::<u8>().write_bytes(0xEE, std::mem::size_of::<Key>()) };
        let built = Key::init(&mut slot, kernel, &tc16::KEY);
        assert_eq!(built, kernel.is_supported(), "{}", kernel.name());
        if built {
            // SAFETY: `init` returned `true`.
            let key = unsafe { slot.assume_init() };
            let mut out = [0u8; 60];
            let tag = key.seal(tc16::NONCE, &tc16::AAD, &tc16::PLAIN, &mut out);
            assert_eq!((out, tag), (tc16::CIPHER, tc16::TAG), "{}", kernel.name());
        }
    }
}

// ---------------------------------------------------------------------------
// What stays on the stack
// ---------------------------------------------------------------------------

/// `vaes-vpclmulqdq-avx512` keeps the key in the key: neither key setup nor a
/// seal or an open leaves a round key or a power of the hash key on the stack,
/// where nothing would wipe it.
///
/// This is about the compiled code. It failed when a part of the pass was a
/// closure without the kernel's target features that the compiler had not
/// inlined here: every intrinsic in it was then a call with its operands in
/// memory. It needs optimised code; the workspace's `dev` profile has that for
/// this crate.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod stack {
    use super::*;
    use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::hint::black_box;

    /// `pthread_attr_t`: 56 bytes in glibc and in musl.
    #[repr(C, align(16))]
    struct Attr([u64; 8]);

    type Start = extern "C" fn(*mut c_void) -> *mut c_void;

    extern "C" {
        fn pthread_attr_init(attr: *mut Attr) -> i32;
        fn pthread_attr_setstack(attr: *mut Attr, base: *mut c_void, size: usize) -> i32;
        fn pthread_attr_destroy(attr: *mut Attr) -> i32;
        fn pthread_create(id: *mut usize, attr: *const Attr, f: Start, arg: *mut c_void) -> i32;
        fn pthread_join(id: usize, result: *mut *mut c_void) -> i32;
    }

    /// Runs `f` well below the frames that the thread uses on its way out, so
    /// that those do not overwrite what `f` leaves.
    #[inline(never)]
    fn further_down(f: &mut dyn FnMut()) {
        let mut pad = [0u8; 48 * 1024];
        black_box(&mut pad);
        f();
        black_box(&mut pad);
    }

    extern "C" fn start(arg: *mut c_void) -> *mut c_void {
        // SAFETY: `arg` is the `&mut &mut dyn FnMut()` of `Stack::after`, which
        // waits for this thread.
        further_down(unsafe { *arg.cast::<&mut dyn FnMut()>() });
        std::ptr::null_mut()
    }

    /// Memory that serves as a thread's stack and can be read as plain bytes
    /// once the thread has ended.
    struct Stack(*mut u8);

    impl Stack {
        const LAYOUT: Layout = match Layout::from_size_align(256 * 1024, 4096) {
            Ok(layout) => layout,
            Err(_) => panic!(),
        };

        fn new() -> Self {
            // SAFETY: the size is not zero.
            let base = unsafe { alloc_zeroed(Self::LAYOUT) };
            if base.is_null() {
                handle_alloc_error(Self::LAYOUT);
            }
            Self(base)
        }

        /// The whole stack after `f` has run on it. `f` must not panic.
        fn after(&mut self, mut f: impl FnMut()) -> &[u8] {
            let size = Self::LAYOUT.size();
            let mut f: &mut dyn FnMut() = &mut f;
            let (mut attr, mut id) = (Attr([0; 8]), 0usize);
            // SAFETY: the block is `size` bytes, aligned to a page, and has no
            // other user until the thread has been joined; `f` outlives the
            // thread for the same reason.
            unsafe {
                self.0.write_bytes(0, size);
                assert_eq!(pthread_attr_init(&mut attr), 0);
                assert_eq!(pthread_attr_setstack(&mut attr, self.0.cast(), size), 0);
                assert_eq!(
                    pthread_create(&mut id, &attr, start, (&raw mut f).cast()),
                    0
                );
                assert_eq!(pthread_join(id, std::ptr::null_mut()), 0);
                assert_eq!(pthread_attr_destroy(&mut attr), 0);
                std::slice::from_raw_parts(self.0, size)
            }
        }
    }

    impl Drop for Stack {
        fn drop(&mut self) {
            // SAFETY: allocated in `new` with this layout.
            unsafe { dealloc(self.0, Self::LAYOUT) }
        }
    }

    /// The quadwords that no stack may hold, with their names: all of the key
    /// tables, and the sums of the two limbs of each power of the hash key.
    fn secrets(key: &Key) -> Vec<(u64, String)> {
        // SAFETY: the callers' key is not `Portable`.
        let k = unsafe { key.tables() };
        let mut all = Vec::new();
        for (i, [a, b]) in k.h.iter().enumerate() {
            let p = k.h.len() - i;
            all.push((*a, format!("H^{p}")));
            all.push((*b, format!("H^{p}")));
            all.push((a ^ b, format!("H^{p} sum")));
        }
        for (i, x) in k.hx.iter().enumerate() {
            all.push((*x, format!("hx{i}")));
        }
        for (r, rk) in k.rk.iter().enumerate() {
            for half in rk.chunks(8) {
                all.push((
                    u64::from_le_bytes(half.try_into().unwrap()),
                    format!("rk{r}"),
                ));
            }
        }
        all
    }

    /// The names of the secrets that are somewhere in `stack`.
    fn found(stack: &[u8], secrets: &[(u64, String)]) -> Vec<String> {
        let set: HashSet<u64> = secrets.iter().map(|s| s.0).collect();
        let mut names: Vec<String> = stack
            .windows(8)
            .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
            .filter(|x| *x != 0 && set.contains(x))
            .flat_map(|x| {
                secrets
                    .iter()
                    .filter(move |s| s.0 == x)
                    .map(|s| s.1.clone())
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    #[test]
    fn no_key_material_is_left_on_the_stack() {
        let kernel = Kernel::VaesVpclmulAvx512;
        if !kernel.is_supported() {
            return;
        }
        let mut stack = Stack::new();
        let mut rng = Rng(0x5EED_0009);
        let key_bytes = Box::new(rng.bytes::<32>());
        let mut slot = Box::new(MaybeUninit::<Key>::uninit());

        let mut built = false;
        let left = stack
            .after(|| built = Key::init(&mut slot, kernel, &key_bytes))
            .to_vec();
        assert!(built);
        // SAFETY: `init` returned `true`. (Not dropped, so not wiped: it is no
        // secret.)
        let key = unsafe { slot.assume_init_ref() };
        let secrets = secrets(key);
        assert_eq!(found(&left, &secrets), [""; 0], "after key setup");

        // The search finds what there is to find.
        let left = stack.after(|| {
            // SAFETY: not `Portable`.
            black_box(unsafe { key.tables() }.rk);
        });
        assert_eq!(found(left, &secrets).len(), 15, "a copy of the round keys");

        // One length or more for each route through the kernel.
        for len in [
            0, 48, 100, 188, 208, 209, 240, 300, 357, 400, 480, 512, 560, 1200, 1316, 4000,
        ] {
            let (nonce, aad, plain) = (rng.bytes::<12>(), rng.vec(24), rng.vec(len));
            let mut buf = plain.clone();
            let mut tag = [0u8; 16];
            let left = stack.after(|| tag = key.seal_in_place(nonce, &aad, &mut buf));
            assert_eq!(found(left, &secrets), [""; 0], "after sealing {len} bytes");

            let mut bad_tag = tag;
            bad_tag[len % 16] ^= 1;
            let mut opened = true;
            let left = stack.after(|| opened = key.open_in_place(nonce, &aad, &mut buf, &bad_tag));
            assert_eq!(found(left, &secrets), [""; 0], "after refusing {len} bytes");
            assert!(!opened);
            let left = stack.after(|| opened = key.open_in_place(nonce, &aad, &mut buf, &tag));
            assert_eq!(found(left, &secrets), [""; 0], "after opening {len} bytes");
            assert!(opened && buf == plain);
        }
    }
}

// ---------------------------------------------------------------------------
// No access outside the caller's slices
// ---------------------------------------------------------------------------

/// Buffers that end, or begin, exactly at an inaccessible page: a load or a
/// store one byte outside the slice it was given faults.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
mod guard {
    use super::*;
    use std::ffi::c_void;

    extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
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

    /// Seal and open, both call shapes, genuine and forged, with the source,
    /// the destination and the AAD each ending at (then beginning at) an
    /// inaccessible page, for every length from 0 to 790 bytes and the
    /// transport's packet sizes. A read or write outside a slice is a
    /// segmentation fault, which fails the whole test binary.
    #[test]
    fn nothing_is_read_or_written_outside_the_slices() {
        let (mut src, mut dst, mut aad_map) = (Guarded::new(), Guarded::new(), Guarded::new());
        assert!(src.unreadable(2 * SPAN) && dst.unreadable(SPAN - 1));
        for kernel in kernels() {
            let mut rng = Rng(0x5EED_0007 ^ kernel as u64);
            let key_bytes: [u8; 32] = rng.bytes();
            let key = key_for(kernel, &key_bytes);
            let oracle = Oracle::new(&key_bytes);
            for len in (0..=790usize).chain([1316, 1448, 2048, 4095, 4097]) {
                for at_tail in [true, false] {
                    let aad_len = [24usize, 0, 1, 15, 16, 17, 127, 128, 129, 300][len % 10];
                    let (plain, aad_bytes, nonce) =
                        (rng.vec(len), rng.vec(aad_len), rng.bytes::<12>());
                    let (want_cipher, want_tag) = oracle.seal(nonce, &aad_bytes, &plain);
                    let what = format!("{} len={len} aad={aad_len} tail={at_tail}", kernel.name());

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
