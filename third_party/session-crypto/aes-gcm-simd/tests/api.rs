//! The crate as its users see it: only the public API.

use aes_gcm_simd::{Aes256Gcm, Kernel, OpenError, NONCE_LEN};
use std::mem::MaybeUninit;
use std::pin::Pin;

const NONCE: [u8; NONCE_LEN] = [9; NONCE_LEN];
const AAD: &[u8] = b"header";

fn message(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 + 5) as u8).collect()
}

/// McGrew & Viega test cases 13 and 14: the zero key, the zero nonce, an
/// empty message and one zero block.
#[test]
fn published_test_cases() {
    let n = [0; 12];
    let (key, mut block) = (Aes256Gcm::new(&[0; 32]), [0; 16]);
    let empty = u128::from_be_bytes(key.seal_in_place(n, &[], &mut []));
    assert_eq!(empty, 0x530f8afbc74536b9a963b4f1c4cb738b);
    let tag = u128::from_be_bytes(key.seal_in_place(n, &[], &mut block));
    assert_eq!(
        u128::from_be_bytes(block),
        0xcea7403d4d606b6e074ec5d3baf39d18
    );
    assert_eq!(tag, 0xd0d1c8a799996bf0265b98b5d48ab919);
}

mod aes_256 {
    use super::*;

    const KEY: [u8; aes_gcm_simd::KEY_LEN] = [0x42; aes_gcm_simd::KEY_LEN];

    #[test]
    fn both_forms_agree_and_round_trip() {
        let key = Aes256Gcm::new(&KEY);
        for len in [0, 1, 16, 100, 1316, 10_000] {
            let plain = message(len);
            let mut sealed = vec![0; len];
            let tag = key.seal(NONCE, AAD, &plain, &mut sealed);
            let mut buf = plain.clone();
            assert_eq!(key.seal_in_place(NONCE, AAD, &mut buf), tag);
            assert_eq!(buf, sealed);
            assert!(len < 16 || buf != plain);

            let mut opened = vec![0; len];
            assert_eq!(key.open(NONCE, AAD, &sealed, &mut opened, &tag), Ok(()));
            assert_eq!(opened, plain);
            assert_eq!(key.open_in_place(NONCE, AAD, &mut buf, &tag), Ok(()));
            assert_eq!(buf, plain);
        }
    }

    #[test]
    fn anything_changed_is_refused_and_not_shown() {
        let key = Aes256Gcm::new(&KEY);
        let plain = message(100);
        let mut sealed = plain.clone();
        let tag = key.seal_in_place(NONCE, AAD, &mut sealed);

        let mut flipped = sealed.clone();
        flipped[50] ^= 1;
        let (mut nonce, mut bad_tag) = (NONCE, tag);
        nonce[11] ^= 1;
        bad_tag[15] ^= 0x80;
        // Nonce, associated data, ciphertext and tag.
        type Forgery<'a> = ([u8; 12], &'a [u8], &'a [u8], [u8; 16]);
        let forgeries: [Forgery<'_>; 6] = [
            (NONCE, AAD, &flipped, tag),
            (NONCE, AAD, &sealed[..99], tag),
            (NONCE, b"Header", &sealed, tag),
            (NONCE, &[], &sealed, tag),
            (nonce, AAD, &sealed, tag),
            (NONCE, AAD, &sealed, bad_tag),
        ];
        for (n, aad, cipher, tag) in forgeries {
            let mut out = vec![0xEE; cipher.len()];
            assert_eq!(key.open(n, aad, cipher, &mut out, &tag), Err(OpenError));
            assert!(out.iter().all(|&b| b == 0), "the output is zeroed");
            let mut buf = cipher.to_vec();
            assert_eq!(key.open_in_place(n, aad, &mut buf, &tag), Err(OpenError));
            assert_eq!(buf, cipher, "the ciphertext is still there");
        }
        let mut other = KEY;
        other[0] ^= 1;
        let mut buf = sealed.clone();
        assert!(Aes256Gcm::new(&other)
            .open_in_place(NONCE, AAD, &mut buf, &tag)
            .is_err());
    }

    #[test]
    fn every_kernel_gives_the_same_bytes() {
        let plain = message(1500);
        let mut want = plain.clone();
        let tag = Aes256Gcm::new(&KEY).seal_in_place(NONCE, AAD, &mut want);
        for kernel in Kernel::all() {
            let Some(key) = Aes256Gcm::with_kernel(kernel, &KEY) else {
                assert!(!kernel.is_supported());
                continue;
            };
            assert_eq!(key.kernel(), kernel);
            let mut buf = plain.clone();
            assert_eq!(key.seal_in_place(NONCE, AAD, &mut buf), tag, "{kernel}");
            assert_eq!(buf, want, "{kernel}");
        }
    }

    #[test]
    fn one_key_serves_many_threads() {
        let key = Aes256Gcm::new(&KEY);
        std::thread::scope(|scope| {
            for t in 0..4u8 {
                let key = &key;
                scope.spawn(move || {
                    let plain = message(700 + usize::from(t));
                    for i in 0..500u32 {
                        let mut nonce = [t; 12];
                        nonce[8..].copy_from_slice(&i.to_be_bytes());
                        let mut buf = plain.clone();
                        let tag = key.seal_in_place(nonce, &[t], &mut buf);
                        key.open_in_place(nonce, &[t], &mut buf, &tag).unwrap();
                        assert_eq!(buf, plain);
                    }
                });
            }
        });
    }

    /// A dropped key is zero from its first byte to its last, on every
    /// kernel.
    #[test]
    fn a_dropped_key_is_all_zero() {
        for kernel in Kernel::all().filter(|k| k.is_supported()) {
            let mut slot = MaybeUninit::<Aes256Gcm>::uninit();
            let made = Aes256Gcm::new_in(&mut slot, kernel, &KEY).unwrap();
            let _ = made.seal_in_place(NONCE, AAD, &mut [1; 40]);
            // SAFETY: the slot holds a key, dropped once; the drop
            // writes every byte of it, so they can be read.
            let bytes = unsafe {
                slot.assume_init_drop();
                std::slice::from_raw_parts(slot.as_ptr().cast::<u8>(), size_of_val(&slot))
            };
            assert!(bytes.iter().all(|&b| b == 0), "{kernel}");
        }
    }

    #[test]
    fn debug_shows_no_key() {
        let text = format!("{:?}", Aes256Gcm::new(&KEY));
        assert!(text.starts_with(stringify!(Aes256Gcm)), "{text}");
        assert!(!text.contains("66") && !text.contains("42"), "{text}");
    }

    #[test]
    #[should_panic]
    fn lengths_that_differ_are_a_bug_of_the_caller() {
        let _ = Aes256Gcm::new(&KEY).seal(NONCE, AAD, &[0; 10], &mut [0; 11]);
    }
}

#[test]
fn types_are_what_a_server_needs() {
    fn shareable<T: Send + Sync + 'static>() {}
    shareable::<Aes256Gcm>();
    shareable::<Kernel>();
    fn copy<T: Copy>() {}
    copy::<Kernel>();
    fn error<T: std::error::Error + Send + Sync + 'static>(_: T) {}
    error(OpenError);
}

/// Whether a type is `Unpin`: the method of the reference is only found where the
/// trait has none.
trait Movable {
    fn movable(&self) -> bool;
}
struct Probe<T>(std::marker::PhantomData<T>);
impl<T: Unpin> Probe<T> {
    fn movable(&self) -> bool {
        true
    }
}
impl<T> Movable for Probe<T> {
    fn movable(&self) -> bool {
        false
    }
}

/// Safe code has no way to a key by value or to a `&mut` of one, which is what it
/// would take to move it and leave its bytes behind. (That such code does not
/// compile is for the documentation tests of `Aes256Gcm` to show.)
#[test]
fn a_key_stays_where_it_was_built() {
    assert!(!Probe::<Aes256Gcm>(std::marker::PhantomData).movable());
    assert!(Probe::<Kernel>(std::marker::PhantomData).movable());
    let _: Pin<Box<Aes256Gcm>> = Aes256Gcm::new(&[1; 32]);
    let _: Option<Pin<Box<Aes256Gcm>>> = Aes256Gcm::with_kernel(Kernel::PORTABLE, &[1; 32]);
    let mut slot = MaybeUninit::<Aes256Gcm>::uninit();
    let made: Option<Pin<&mut Aes256Gcm>> =
        Aes256Gcm::new_in(&mut slot, Kernel::PORTABLE, &[1; 32]);
    assert!(made.is_some());
    // SAFETY: `new_in` made a key there.
    unsafe { slot.assume_init_drop() };
}

#[test]
fn kernels_can_be_listed_and_named() {
    let selected = Kernel::selected();
    assert!(selected.is_supported() && selected.self_test());
    assert_eq!(Kernel::selected(), selected, "the choice stays");
    assert!(Kernel::all().any(|k| k == selected));
    assert_eq!(Kernel::all().last(), Some(Kernel::PORTABLE));
    for kernel in Kernel::all() {
        assert_eq!(Kernel::from_name(kernel.name()), Some(kernel));
        assert_eq!(kernel.to_string(), kernel.name());
    }
    assert_eq!(Kernel::from_name("rot13"), None);
}

/// A key that the caller builds in place, as inside a larger structure.
#[test]
fn a_key_built_in_place_works_and_is_wiped() {
    let mut slot = Box::<Aes256Gcm>::new_uninit();
    let key = Aes256Gcm::new_in(&mut slot, Kernel::selected(), &[0x42; 32]).unwrap();
    let mut buf = message(100);
    let tag = key.seal_in_place(NONCE, AAD, &mut buf);
    let boxed = Aes256Gcm::new(&[0x42; 32]);
    let mut other = message(100);
    assert_eq!(boxed.seal_in_place(NONCE, AAD, &mut other), tag);
    assert_eq!(buf, other);
    // SAFETY: `new_in` made a key there.
    let key = Box::into_pin(unsafe { slot.assume_init() });
    key.open_in_place(NONCE, AAD, &mut buf, &tag).unwrap();
    assert_eq!(buf, message(100));
}

/// The portable kernel is there on every CPU, and refuses a forgery without
/// writing any plaintext: a separate output stays all zero, an in-place
/// buffer keeps its ciphertext.
#[test]
fn the_portable_kernel_is_always_there() {
    assert!(Kernel::PORTABLE.is_supported() && Kernel::PORTABLE.self_test());
    let key = Aes256Gcm::with_kernel(Kernel::PORTABLE, &[0x42; 32]).unwrap();
    let plain = message(300);
    let mut sealed = plain.clone();
    let tag = key.seal_in_place(NONCE, AAD, &mut sealed);
    let mut bad = tag;
    bad[15] ^= 0x80;
    let mut out = vec![0x77; 300];
    assert_eq!(
        key.open(NONCE, AAD, &sealed, &mut out, &bad),
        Err(OpenError)
    );
    assert!(out.iter().all(|b| *b == 0));
    let mut buf = sealed.clone();
    assert_eq!(
        key.open_in_place(NONCE, AAD, &mut buf, &bad),
        Err(OpenError)
    );
    assert_eq!(buf, sealed);
    key.open(NONCE, AAD, &sealed, &mut out, &tag).unwrap();
    assert_eq!(out, plain);
}
