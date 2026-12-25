//! Every kernel against OpenSSL's AES-256-GCM, with random keys, nonces and
//! associated data, for every message length to 2 KiB and some longer ones.
//!
//! OpenSSL is not a dependency: the test opens the system's `libcrypto` at run
//! time (`dlopen`), and is skipped if there is none, unless
//! `AES_GCM_SIMD_OPENSSL=require` makes that a failure (as the build scripts
//! do, on machines with OpenSSL 4.1). `AES_GCM_SIMD_OPENSSL_LIB` names another
//! file to open.
#![cfg(all(target_os = "linux", target_pointer_width = "64"))]
// Each symbol is turned into the type of the field it goes into, which says it.
#![allow(clippy::missing_transmute_annotations)]

use aes_gcm_simd::{Aes256Gcm, Kernel};
use std::ffi::{c_char, c_int, c_void, CStr, CString};

extern "C" {
    fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

const RTLD_NOW: c_int = 2;
const EVP_CTRL_GCM_GET_TAG: c_int = 0x10;
const EVP_CTRL_GCM_SET_TAG: c_int = 0x11;

type Ctx = *mut c_void;
type Cipher = *const c_void;

/// The few functions of OpenSSL's EVP interface that GCM needs.
struct OpenSsl {
    new: unsafe extern "C" fn() -> Ctx,
    free: unsafe extern "C" fn(Ctx),
    aes_256_gcm: unsafe extern "C" fn() -> Cipher,
    encrypt_init: unsafe extern "C" fn(Ctx, Cipher, *mut c_void, *const u8, *const u8) -> c_int,
    encrypt_update: unsafe extern "C" fn(Ctx, *mut u8, *mut c_int, *const u8, c_int) -> c_int,
    encrypt_final: unsafe extern "C" fn(Ctx, *mut u8, *mut c_int) -> c_int,
    decrypt_init: unsafe extern "C" fn(Ctx, Cipher, *mut c_void, *const u8, *const u8) -> c_int,
    decrypt_update: unsafe extern "C" fn(Ctx, *mut u8, *mut c_int, *const u8, c_int) -> c_int,
    decrypt_final: unsafe extern "C" fn(Ctx, *mut u8, *mut c_int) -> c_int,
    ctrl: unsafe extern "C" fn(Ctx, c_int, c_int, *mut c_void) -> c_int,
    version: Option<unsafe extern "C" fn(c_int) -> *const c_char>,
}

impl OpenSsl {
    fn load() -> Option<OpenSsl> {
        let names = match std::env::var("AES_GCM_SIMD_OPENSSL_LIB") {
            Ok(name) => vec![name],
            Err(_) => ["libcrypto.so.4", "libcrypto.so.3", "libcrypto.so"]
                .map(String::from)
                .to_vec(),
        };
        let handle = names.iter().find_map(|name| {
            let name = CString::new(name.as_str()).unwrap();
            // SAFETY: a valid C string; loading the library runs its
            // initialisers, which is what it is for.
            let h = unsafe { dlopen(name.as_ptr(), RTLD_NOW) };
            (!h.is_null()).then_some(h)
        });
        let Some(handle) = handle else {
            // SAFETY: `dlerror` returns null or a C string.
            let why = unsafe { dlerror() };
            if !why.is_null() {
                // SAFETY: as above.
                println!("no libcrypto: {:?}", unsafe { CStr::from_ptr(why) });
            }
            return None;
        };
        let sym = |name: &str| {
            let name = CString::new(name).unwrap();
            // SAFETY: a valid handle and C string.
            let p = unsafe { dlsym(handle, name.as_ptr()) };
            assert!(!p.is_null(), "libcrypto has no {name:?}");
            p
        };
        // SAFETY: each symbol is the OpenSSL function of that name, whose C
        // signature is the type it is given here.
        unsafe {
            Some(OpenSsl {
                new: std::mem::transmute(sym("EVP_CIPHER_CTX_new")),
                free: std::mem::transmute(sym("EVP_CIPHER_CTX_free")),
                aes_256_gcm: std::mem::transmute(sym("EVP_aes_256_gcm")),
                encrypt_init: std::mem::transmute(sym("EVP_EncryptInit_ex")),
                encrypt_update: std::mem::transmute(sym("EVP_EncryptUpdate")),
                encrypt_final: std::mem::transmute(sym("EVP_EncryptFinal_ex")),
                decrypt_init: std::mem::transmute(sym("EVP_DecryptInit_ex")),
                decrypt_update: std::mem::transmute(sym("EVP_DecryptUpdate")),
                decrypt_final: std::mem::transmute(sym("EVP_DecryptFinal_ex")),
                ctrl: std::mem::transmute(sym("EVP_CIPHER_CTX_ctrl")),
                version: {
                    let name = CString::new("OpenSSL_version").unwrap();
                    let p = dlsym(handle, name.as_ptr());
                    (!p.is_null()).then(|| std::mem::transmute(p))
                },
            })
        }
    }

    fn seal(
        &self,
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        plain: &[u8],
    ) -> (Vec<u8>, [u8; 16]) {
        let mut out = vec![0u8; plain.len() + 16];
        let mut tag = [0u8; 16];
        // SAFETY: OpenSSL's documented use; every buffer is as long as given.
        unsafe {
            let ctx = (self.new)();
            assert!(!ctx.is_null());
            let null = std::ptr::null_mut();
            assert_eq!(
                (self.encrypt_init)(
                    ctx,
                    (self.aes_256_gcm)(),
                    null,
                    key.as_ptr(),
                    nonce.as_ptr()
                ),
                1
            );
            let mut n = 0;
            assert_eq!(
                (self.encrypt_update)(
                    ctx,
                    std::ptr::null_mut(),
                    &mut n,
                    aad.as_ptr(),
                    aad.len() as c_int
                ),
                1
            );
            let mut done = 0;
            if !plain.is_empty() {
                assert_eq!(
                    (self.encrypt_update)(
                        ctx,
                        out.as_mut_ptr(),
                        &mut n,
                        plain.as_ptr(),
                        plain.len() as c_int
                    ),
                    1
                );
                done = n as usize;
            }
            assert_eq!(
                (self.encrypt_final)(ctx, out.as_mut_ptr().add(done), &mut n),
                1
            );
            done += n as usize;
            assert_eq!(done, plain.len());
            assert_eq!(
                (self.ctrl)(ctx, EVP_CTRL_GCM_GET_TAG, 16, tag.as_mut_ptr().cast()),
                1
            );
            (self.free)(ctx);
        }
        out.truncate(plain.len());
        (out, tag)
    }

    /// Seals `len` zeroes after `aad_len` zeroes of associated data, a piece at a
    /// time: `each` gets the ciphertext and where in the message it is.
    fn seal_zeroes(
        &self,
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad_len: usize,
        len: usize,
        mut each: impl FnMut(usize, &[u8]),
    ) -> [u8; 16] {
        const PIECE: usize = 1 << 20;
        let (zeroes, mut out) = (vec![0u8; PIECE], vec![0u8; PIECE + 16]);
        let mut tag = [0u8; 16];
        // SAFETY: as in `seal`; no piece is longer than `PIECE`.
        unsafe {
            let ctx = (self.new)();
            assert!(!ctx.is_null());
            let null = std::ptr::null_mut();
            let cipher = (self.aes_256_gcm)();
            let ok = (self.encrypt_init)(ctx, cipher, null, key.as_ptr(), nonce.as_ptr());
            assert_eq!(ok, 1);
            let mut n = 0;
            for (total, dst) in [(aad_len, std::ptr::null_mut()), (len, out.as_mut_ptr())] {
                let mut done = 0;
                while done < total {
                    let now = PIECE.min(total - done);
                    let src = zeroes.as_ptr();
                    let ok = (self.encrypt_update)(ctx, dst, &mut n, src, now as c_int);
                    assert_eq!((ok, n as usize), (1, now));
                    if !dst.is_null() {
                        each(done, std::slice::from_raw_parts(dst, now));
                    }
                    done += now;
                }
            }
            assert_eq!((self.encrypt_final)(ctx, out.as_mut_ptr(), &mut n), 1);
            let ok = (self.ctrl)(ctx, EVP_CTRL_GCM_GET_TAG, 16, tag.as_mut_ptr().cast());
            assert_eq!(ok, 1);
            (self.free)(ctx);
        }
        tag
    }

    fn open(
        &self,
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        cipher: &[u8],
        tag: &[u8; 16],
    ) -> Option<Vec<u8>> {
        let mut out = vec![0u8; cipher.len() + 16];
        let mut tag = *tag;
        // SAFETY: as in `seal`.
        let ok = unsafe {
            let ctx = (self.new)();
            assert!(!ctx.is_null());
            let null = std::ptr::null_mut();
            assert_eq!(
                (self.decrypt_init)(
                    ctx,
                    (self.aes_256_gcm)(),
                    null,
                    key.as_ptr(),
                    nonce.as_ptr()
                ),
                1
            );
            let mut n = 0;
            assert_eq!(
                (self.decrypt_update)(
                    ctx,
                    std::ptr::null_mut(),
                    &mut n,
                    aad.as_ptr(),
                    aad.len() as c_int
                ),
                1
            );
            let mut done = 0;
            if !cipher.is_empty() {
                assert_eq!(
                    (self.decrypt_update)(
                        ctx,
                        out.as_mut_ptr(),
                        &mut n,
                        cipher.as_ptr(),
                        cipher.len() as c_int
                    ),
                    1
                );
                done = n as usize;
            }
            assert_eq!(
                (self.ctrl)(ctx, EVP_CTRL_GCM_SET_TAG, 16, tag.as_mut_ptr().cast()),
                1
            );
            let ok = (self.decrypt_final)(ctx, out.as_mut_ptr().add(done), &mut n) == 1;
            (self.free)(ctx);
            ok
        };
        out.truncate(cipher.len());
        ok.then_some(out)
    }
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes()[..chunk.len()]);
        }
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut b = [0; N];
        self.fill(&mut b);
        b
    }

    fn vec(&mut self, len: usize) -> Vec<u8> {
        let mut v = vec![0; len];
        self.fill(&mut v);
        v
    }
}

fn openssl() -> Option<OpenSsl> {
    let ssl = OpenSsl::load();
    if ssl.is_none() {
        assert_ne!(
            std::env::var("AES_GCM_SIMD_OPENSSL").as_deref(),
            Ok("require"),
            "AES_GCM_SIMD_OPENSSL=require, and there is no libcrypto"
        );
        println!("skipped: no libcrypto");
    }
    ssl
}

/// Messages and associated data whose lengths do not fit in 32 bits, neither in
/// bytes nor in bits: 4 GiB and a few bytes.
#[test]
#[ignore = "4 GiB of memory, and minutes: cargo test --release --test openssl -- --ignored --nocapture"]
fn every_kernel_agrees_with_openssl_beyond_32_bits() {
    let Some(ssl) = openssl() else { return };
    let (key, nonce) = ([0x5Cu8; 32], [0xA7u8; 12]);
    const FOUR_GIB: usize = 1 << 32;
    for (aad_len, len) in [(24, FOUR_GIB + 5), (FOUR_GIB + 15, 33), (0, 1 << 29)] {
        for kernel in Kernel::all().filter(|k| k.is_supported()) {
            let ours = Aes256Gcm::with_kernel(kernel, &key).unwrap();
            let (aad, mut buf) = (vec![0u8; aad_len], vec![0u8; len]);
            let tag = ours.seal_in_place(nonce, &aad, &mut buf);
            let want = ssl.seal_zeroes(&key, &nonce, aad_len, len, |at, piece| {
                assert!(buf[at..at + piece.len()] == *piece, "{kernel}: at {at}");
            });
            assert_eq!(tag, want, "{kernel}: {len} bytes, {aad_len} of AAD");
            let opened = ours.open_in_place(nonce, &aad, &mut buf, &want);
            assert!(opened.is_ok() && buf.iter().all(|b| *b == 0), "{kernel}");
            println!("{kernel}: {len} bytes, {aad_len} of AAD: as OpenSSL");
        }
    }
}

#[test]
fn every_kernel_agrees_with_openssl() {
    let Some(ssl) = openssl() else { return };
    if let Some(version) = ssl.version {
        // SAFETY: `OpenSSL_version(0)` returns a static C string.
        println!("{:?}", unsafe { CStr::from_ptr(version(0)) });
    }
    let lens: Vec<usize> = (0..=2048)
        .chain([4095, 4096, 4097, 9000, 65_536, 100_003])
        .collect();
    let mut checked = Vec::new();
    for kernel in Kernel::all().filter(|k| k.is_supported()) {
        let mut rng = Rng(0x0BE5_5E1F ^ kernel.name().len() as u64);
        for &len in &lens {
            let key: [u8; 32] = rng.bytes();
            let nonce: [u8; 12] = rng.bytes();
            let aad_len = match len % 5 {
                0 => 24,
                1 => 0,
                _ => (rng.next() % 80) as usize,
            };
            let aad = rng.vec(aad_len);
            let plain = rng.vec(len);
            let ours = Aes256Gcm::with_kernel(kernel, &key).unwrap();
            let what = format!("{kernel}, {len} bytes, {} of AAD", aad.len());

            let (want, want_tag) = ssl.seal(&key, &nonce, &aad, &plain);
            let mut sealed = vec![0; len];
            let tag = ours.seal(nonce, &aad, &plain, &mut sealed);
            assert!(
                sealed == want && tag == want_tag,
                "{what}: sealed differently"
            );
            assert_eq!(
                ssl.open(&key, &nonce, &aad, &sealed, &tag).as_deref(),
                Some(&plain[..]),
                "{what}"
            );

            let mut opened = vec![0; len];
            ours.open(nonce, &aad, &want, &mut opened, &want_tag)
                .unwrap();
            assert!(opened == plain, "{what}: opened differently");

            // A forgery, refused by both.
            let mut bad = want_tag;
            bad[len % 16] ^= 1 << (len % 8);
            assert!(
                ssl.open(&key, &nonce, &aad, &want, &bad).is_none(),
                "{what}"
            );
            let mut buf = want.clone();
            assert!(
                ours.open_in_place(nonce, &aad, &mut buf, &bad).is_err(),
                "{what}"
            );
            assert!(buf == want, "{what}: a refused open changed the buffer");
        }
        checked.push(kernel.name());
    }
    println!("{} messages each on {checked:?}", lens.len());
}
