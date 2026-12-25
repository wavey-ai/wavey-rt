//! `crypto_counts`: how many instructions a sealed, an opened and a refused datagram take,
//! at every length, on every AES-256-GCM kernel this processor has. x86-64 and AArch64
//! Linux, and only where the processor's counters may be read (`perf_event_open(2)`).
//!
//! ```text
//! cargo run --release -p wavey-rt-core --example crypto_counts [0 1500 [step]]
//! ```
//!
//! The counts are of user space, exact and repeatable to an instruction or two, so two
//! builds can be compared line by line: `kernel <TAB> call <TAB> length <TAB> count`. They
//! are not time.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::ffi::{c_int, c_long, c_ulong};
    use std::hint::black_box;
    use std::io::{Error, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use wavey_rt_core::crypto::{aead_kernel, SessionCrypto};
    use wavey_rt_core::CookieKey;

    const KERNELS: &[&str] = &[
        "vaes-vpclmulqdq-avx512",
        "vaes-vpclmulqdq-avx2",
        "vaes-avx2",
        "aesni-avx",
        "aesni",
        "neon-aes",
        "neon-aes-eor3",
        "portable",
    ];

    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    /// The first version of `struct perf_event_attr`.
    #[repr(C)]
    struct Attr {
        kind: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
        bp_type: u32,
        bp_addr: u64,
    }

    /// Counts this thread's instructions in user space.
    struct Counter {
        fd: std::fs::File,
        /// What `count` itself takes.
        idle: u64,
    }

    impl Counter {
        fn new() -> std::io::Result<Self> {
            const PERF_EVENT_OPEN: c_long = if cfg!(target_arch = "x86_64") {
                298
            } else {
                241
            };
            const DISABLED: u64 = 1;
            const EXCLUDE_KERNEL: u64 = 1 << 5;
            const EXCLUDE_HYPERVISOR: u64 = 1 << 6;
            let attr = Attr {
                kind: 0, // PERF_TYPE_HARDWARE
                size: size_of::<Attr>() as u32,
                config: 1, // PERF_COUNT_HW_INSTRUCTIONS
                sample_period: 0,
                sample_type: 0,
                read_format: 0,
                flags: DISABLED | EXCLUDE_KERNEL | EXCLUDE_HYPERVISOR,
                wakeup_events: 0,
                bp_type: 0,
                bp_addr: 0,
            };
            // SAFETY: `attr` is valid for the call, which keeps no pointer to it: this
            // thread, any processor, no group, no flags.
            let fd = unsafe { syscall(PERF_EVENT_OPEN, &attr, 0, -1, -1, 0) };
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            // SAFETY: a new descriptor, which nobody else has.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as c_int) };
            let mut counter = Self {
                fd: fd.into(),
                idle: 0,
            };
            counter.idle = (0..100).map(|_| counter.count(|| ())).min().unwrap();
            Ok(counter)
        }

        #[inline(never)]
        fn count(&mut self, f: impl FnOnce()) -> u64 {
            const ENABLE: c_ulong = 0x2400;
            const DISABLE: c_ulong = 0x2401;
            const RESET: c_ulong = 0x2403;
            let fd = self.fd.as_raw_fd();
            // SAFETY: requests without an argument, for this counter.
            unsafe {
                ioctl(fd, RESET, 0);
                ioctl(fd, ENABLE, 0);
            }
            f();
            // SAFETY: as above.
            unsafe { ioctl(fd, DISABLE, 0) };
            let mut n = [0; 8];
            self.fd.read_exact(&mut n).expect("read the counter");
            u64::from_ne_bytes(n) - self.idle
        }

        /// The lowest of a few counts: an interrupt can only add to one.
        fn best(&mut self, mut prepare: impl FnMut(), mut f: impl FnMut()) -> u64 {
            let one = |_| {
                prepare();
                self.count(&mut f)
            };
            (0..5).map(one).min().unwrap()
        }
    }

    fn this_kernel(counter: &mut Counter, lens: impl Iterator<Item = usize>) {
        let kernel = aead_kernel();
        let say = |call: &str, len: usize, n: u64| println!("{kernel}\t{call}\t{len}\t{n}");
        let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
        let (tx, rx) = (
            SessionCrypto::from_keys(a, b),
            SessionCrypto::from_keys(b, a),
        );
        let mut made = None;
        let n = counter.best(
            || (),
            || made = Some(SessionCrypto::from_keys(black_box(a), black_box(b))),
        );
        say("from_keys", 0, n);
        // The first is dropped by the second, so this has a drop in it, too.
        let n = counter.best(
            || (),
            || drop(SessionCrypto::from_keys(black_box(a), black_box(b))),
        );
        say("from_keys_and_drop", 0, n);
        drop(made);
        let hello = [0x5A; 1200];
        let tag = tx.sign_hello(&hello);
        let mut signed = tag;
        let n = counter.best(|| (), || signed = tx.sign_hello(black_box(&hello)));
        say("sign_hello", hello.len(), n);
        let mut ok = true;
        let n = counter.best(|| (), || ok &= rx.verify_hello(black_box(&hello), &signed));
        assert!(ok);
        say("verify_hello", hello.len(), n);
        let key = CookieKey::from_bytes([0x33; 32]);
        let peer = "192.0.2.1:4433".parse().unwrap();
        let mut cookie = key.compute(peer, &[9; 32], 77);
        let n = counter.best(
            || (),
            || cookie = key.compute(black_box(peer), black_box(&[9; 32]), 77),
        );
        say("cookie", 0, n);
        let n = counter.best(
            || (),
            || ok &= key.verify(black_box(peer), &[9; 32], 77, black_box(&cookie)),
        );
        assert!(ok);
        say("verify_cookie", 0, n);

        let aad = [0x5Au8; 24];
        for len in lens {
            let plain: Vec<u8> = (0..len).map(|i| (i * 131 + 7) as u8).collect();
            let mut cipher = vec![0; len];
            let tag = tx.encrypt_into(1, 7, 0, &aad, &plain, &mut cipher);
            let mut bad = tag;
            bad[len % 16] ^= 1;
            let mut out = vec![0; len];
            let buf = std::cell::RefCell::new(vec![0; len]);
            let (aad, plain, cipher) = (black_box(&aad), black_box(&plain), black_box(&cipher));

            let mut got = [0; 16];
            let n = counter.best(
                || (),
                || got = tx.encrypt_into(1, 7, 0, aad, plain, &mut out),
            );
            assert!(got == tag && out == *cipher);
            say("seal_into", len, n);
            let n = counter.best(
                || buf.borrow_mut().copy_from_slice(plain),
                || got = tx.encrypt_in_place(1, 7, 0, aad, &mut buf.borrow_mut()),
            );
            assert!(got == tag && *buf.borrow() == *cipher);
            say("seal", len, n);
            let mut ok = false;
            let n = counter.best(
                || (),
                || ok = rx.decrypt_into(1, 7, 0, aad, cipher, &mut out, &tag),
            );
            assert!(ok && out == *plain);
            say("open_into", len, n);
            let n = counter.best(
                || buf.borrow_mut().copy_from_slice(cipher),
                || ok &= rx.decrypt_in_place(1, 7, 0, aad, &mut buf.borrow_mut(), &tag),
            );
            assert!(ok && *buf.borrow() == *plain);
            say("open", len, n);
            let n = counter.best(
                || (),
                || ok &= !rx.decrypt_into(1, 7, 0, aad, cipher, &mut out, &bad),
            );
            say("refuse_into", len, n);
            let n = counter.best(
                || buf.borrow_mut().copy_from_slice(cipher),
                || ok &= !rx.decrypt_in_place(1, 7, 0, aad, &mut buf.borrow_mut(), &bad),
            );
            assert!(ok && *buf.borrow() == *cipher);
            say("refuse", len, n);
        }
    }

    pub fn main() {
        let mut args = std::env::args()
            .skip(1)
            .map(|a| a.parse().expect("a length"));
        let (from, to) = (args.next().unwrap_or(0), args.next().unwrap_or(1500));
        let lens = (from..=to).step_by(args.next().unwrap_or(1));
        if let Ok(name) = std::env::var("WAVEY_RT_AEAD") {
            if name == aead_kernel() {
                let mut counter = Counter::new().expect("a counter of instructions");
                this_kernel(&mut counter, lens);
            }
            return;
        }
        // The kernel is chosen once per process.
        for name in KERNELS {
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(std::env::args_os().skip(1))
                .env("WAVEY_RT_AEAD", name)
                .status()
                .unwrap();
            assert!(ended.success(), "{name}");
        }
    }
}

fn main() {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    linux::main();
}
