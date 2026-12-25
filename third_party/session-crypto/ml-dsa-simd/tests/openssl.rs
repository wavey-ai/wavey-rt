//! Keys and signatures both ways with OpenSSL, by its command, from 3.5 on. Where there
//! is none, or an older one, this says so and passes.
//!
//! `ML_DSA_ROUNDS` is how many keys, 20 if it is not set.

use keccak_simd::shake256;
use ml_dsa_simd::{SigningKey, VerifyingKey, EXPANDED_KEY_LEN, PUBLIC_KEY_LEN};
use std::path::{Path, PathBuf};
use std::process::Command;
use test_support::{hex, unhex};

/// What comes before the seed in a PKCS #8 key (RFC 9881), and before the bytes of a
/// public key in a SubjectPublicKeyInfo.
const PRIVATE: &str = "3034020100300b060960864801650304031204228020";
const PUBLIC: &str = "308207b2300b0609608648016503040312038207a100";

struct OpenSsl {
    folder: PathBuf,
}

impl OpenSsl {
    fn new() -> Option<Self> {
        let list = Command::new("openssl")
            .args(["list", "-signature-algorithms"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&list.stdout)
            .contains("ML-DSA-65")
            .then(|| Self {
                folder: Path::new(env!("CARGO_TARGET_TMPDIR")).join("ml-dsa-simd-openssl"),
            })
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::create_dir_all(&self.folder).unwrap();
        std::fs::write(self.folder.join(name), bytes).unwrap();
    }

    /// The arguments are divided by spaces. What it wrote to its output, if it says
    /// that all went well.
    fn run(&self, args: &str) -> Option<Vec<u8>> {
        let output = Command::new("openssl")
            .args(args.split(' '))
            .current_dir(&self.folder)
            .output()
            .unwrap();
        output.status.success().then_some(output.stdout)
    }

    fn verifies(&self, message: &[u8], signature: &[u8], context: &[u8]) -> bool {
        self.write("message", message);
        self.write("signature", signature);
        let args = "pkeyutl -verify -pubin -keyform DER -inkey public -in message";
        let context = option(context);
        self.run(&format!("{args} -sigfile signature{context}"))
            .is_some()
    }

    fn signs(&self, message: &[u8], context: &[u8], more: &str) -> Vec<u8> {
        self.write("message", message);
        let args = "pkeyutl -sign -keyform DER -inkey private -in message";
        let context = option(context);
        self.run(&format!("{args}{context}{more}"))
            .expect("a signature")
    }
}

fn option(context: &[u8]) -> String {
    if context.is_empty() {
        String::new()
    } else {
        format!(" -pkeyopt hexcontext-string:{}", hex(context))
    }
}

#[test]
fn both_ways() {
    let Some(openssl) = OpenSsl::new() else {
        println!("SKIPPED: no openssl with ML-DSA");
        return;
    };
    let rounds = std::env::var("ML_DSA_ROUNDS").map_or(20, |n| n.parse().unwrap());
    for round in 0..rounds {
        // A seed, a message of up to 499 bytes and a context of up to 255.
        let mut random = [0; 32 + 499 + 255 + 3];
        shake256(&[b"openssl", &u32::to_le_bytes(round)], &mut random);
        let (seed, rest) = random.split_first_chunk::<32>().unwrap();
        let (message, rest) = rest.split_at(499);
        let (context, lengths) = rest.split_at(255);
        let number = usize::from(lengths[0]) << 8 | usize::from(lengths[1]);
        let message = &message[..number % 500];
        let context = &context[..usize::from(lengths[2])];

        let key = SigningKey::from_seed(seed);
        let public = key.verifying_key();
        openssl.write("private", &[&unhex(PRIVATE), &seed[..]].concat());

        // The same keys.
        let theirs = openssl.run("pkey -inform DER -in private -pubout -outform DER");
        let theirs = theirs.expect("a public key");
        assert_eq!(theirs, [&unhex(PUBLIC), &public.as_bytes()[..]].concat());
        openssl.write("public", &theirs);
        let mut expanded = [0; EXPANDED_KEY_LEN];
        key.write_expanded(&mut expanded);
        let both = openssl.run("pkey -inform DER -in private -outform DER");
        assert!(both.expect("a private key").ends_with(&expanded));

        // The same signature, and verified by either.
        let ours = key.sign_deterministic(message, context).unwrap();
        let theirs = openssl.signs(message, context, " -pkeyopt deterministic:1");
        assert_eq!(hex(&ours), hex(&theirs));
        let randomness = [round as u8; 32];
        let ours = key.sign_with_randomness(message, context, &randomness);
        let entropy = format!(" -pkeyopt hextest-entropy:{}", hex(&randomness));
        assert_eq!(
            hex(&ours.unwrap()),
            hex(&openssl.signs(message, context, &entropy))
        );

        // Signatures that nobody knows before.
        let ours = key.sign(message, context).unwrap();
        assert!(openssl.verifies(message, &ours, context));
        let theirs = openssl.signs(message, context, "");
        let bytes: &[u8; PUBLIC_KEY_LEN] = public.as_bytes();
        assert!(VerifyingKey::from_bytes(bytes).verify(message, &theirs, context));

        // Any bit that is wrong.
        let mut wrong = ours;
        wrong[number % ours.len()] ^= 1 << (lengths[2] % 8);
        assert!(!openssl.verifies(message, &wrong, context));
        assert!(!public.verify(message, &wrong, context));
        let mut other = context.to_vec();
        other.pop();
        if !context.is_empty() {
            assert!(!openssl.verifies(message, &ours, &other));
            assert!(!public.verify(message, &ours, &other));
        }
    }
    println!("{rounds} keys");
    std::fs::remove_dir_all(&openssl.folder).unwrap();
}
