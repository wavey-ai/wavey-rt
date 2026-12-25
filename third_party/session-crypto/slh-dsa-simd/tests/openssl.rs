//! Keys and signatures both ways with the command `openssl` (3.5 or later), which is
//! somebody else's program and need not be there:
//!
//!     cargo test --release --test openssl -- --ignored
//!
//! `OPENSSL` names another one.

use slh_dsa_simd::{PublicKey, SigningKey, PUBLIC_KEY_LEN, SECRET_KEY_LEN, SIGNATURE_LEN};
use std::path::{Path, PathBuf};
use std::process::Command;
use test_support::hex;

/// PKCS #8 with id-slh-dsa-sha2-128s, 2.16.840.1.101.3.4.3.20, and the 64 bytes of a
/// secret key (RFC 9909).
const PRIVATE: [u8; 20] = [
    0x30, 0x52, 2, 1, 0, 0x30, 11, 6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 3, 20, 4, 64,
];
/// SubjectPublicKeyInfo with the same, and the 32 bytes of a public key.
const PUBLIC: [u8; 18] = [
    0x30, 0x30, 0x30, 11, 6, 9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 3, 20, 3, 33, 0,
];

struct OpenSsl {
    folder: PathBuf,
}

impl OpenSsl {
    fn new() -> Self {
        let folder = std::env::temp_dir().join(format!("slh-dsa-openssl-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        Self { folder }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn run(&self, args: &[&str], files: &[(&str, &Path)]) -> bool {
        let program = std::env::var_os("OPENSSL").unwrap_or("openssl".into());
        let mut command = Command::new(program);
        command.args(args);
        for (option, path) in files {
            command.arg(option).arg(path);
        }
        let out = command.output().expect("openssl runs");
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        // That a signature is wrong is an answer, anything else is not.
        assert!(
            out.status.success()
                || String::from_utf8_lossy(&out.stdout).contains("Verification Failure"),
            "{args:?}: {text}"
        );
        out.status.success()
    }
}

impl Drop for OpenSsl {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

#[test]
#[ignore = "needs the command openssl"]
fn both_ways() {
    let openssl = OpenSsl::new();
    let contexts: [&[u8]; 3] = [b"", b"wavey-rt-v1-identity-cert", &[0xA5; 255]];
    for round in 0..12 {
        // Their keys in half of the rounds, ours in the other half.
        let private = openssl.path("private.der");
        let key = if round % 2 == 0 {
            let args = [
                "genpkey",
                "-algorithm",
                "SLH-DSA-SHA2-128s",
                "-outform",
                "DER",
            ];
            assert!(openssl.run(&args, &[("-out", &private)]));
            let der = std::fs::read(&private).unwrap();
            let raw: &[u8; SECRET_KEY_LEN] = der.last_chunk().unwrap();
            assert_eq!(der.len(), 20 + SECRET_KEY_LEN);
            assert_eq!(der[..20], PRIVATE);
            SigningKey::from_bytes(raw).unwrap()
        } else {
            let key = SigningKey::generate().unwrap();
            let mut raw = [0; SECRET_KEY_LEN];
            key.write_to(&mut raw);
            openssl.write("private.der", &[&PRIVATE[..], &raw].concat());
            key
        };
        let public_der = openssl.path("public.der");
        let args = ["pkey", "-inform", "DER", "-pubout", "-outform", "DER"];
        assert!(openssl.run(&args, &[("-in", &private), ("-out", &public_der)]));
        let der = std::fs::read(&public_der).unwrap();
        assert_eq!(der[..18], PUBLIC);
        let public: &[u8; PUBLIC_KEY_LEN] = der.last_chunk().unwrap();
        assert_eq!(key.public_key(), PublicKey::from_bytes(*public));

        let context = contexts[round % 3];
        let message: Vec<u8> = (0..round * 331).map(|i| (i * round) as u8).collect();
        let message_file = openssl.write("message", &message);
        let theirs = openssl.path("theirs");
        let context_option = format!("hexcontext-string:{}", hex(context));
        let sign = |deterministic: &str| {
            let mut args = vec!["pkeyutl", "-sign", "-rawin", "-keyform", "DER"];
            args.extend(["-pkeyopt", deterministic]);
            if !context.is_empty() {
                args.extend(["-pkeyopt", &context_option]);
            }
            let files = [
                ("-inkey", private.as_path()),
                ("-in", &message_file),
                ("-out", &theirs),
            ];
            assert!(openssl.run(&args, &files));
            std::fs::read(&theirs).unwrap()
        };
        let verify = |signature: &[u8]| {
            let ours = openssl.write("ours", signature);
            let mut args = vec!["pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER"];
            if !context.is_empty() {
                args.extend(["-pkeyopt", &context_option]);
            }
            let files = [
                ("-inkey", public_der.as_path()),
                ("-in", &message_file),
                ("-sigfile", &ours),
            ];
            openssl.run(&args, &files)
        };

        // What they sign, we accept.
        let random = sign("deterministic:0");
        assert!(key.public_key().verify(&message, context, &random));
        assert!(!key.public_key().verify(&message, b"another", &random));

        // Without random numbers, it is the same signature.
        let mut signature = [0; SIGNATURE_LEN];
        key.sign_deterministic(&message, context, &mut signature)
            .unwrap();
        assert!(sign("deterministic:1") == signature);

        // What we sign, they accept, and what is wrong they do not.
        key.sign(&message, context, &mut signature).unwrap();
        assert!(random != signature);
        assert!(verify(&signature));
        signature[round * 600] ^= 1;
        assert!(!verify(&signature));
        assert!(!key.public_key().verify(&message, context, &signature));
        println!(
            "round {round}: {} bytes, context {}",
            message.len(),
            context.len()
        );
    }
}
