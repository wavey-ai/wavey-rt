# slh-dsa-simd

SLH-DSA-SHA2-128s (FIPS 205), signatures that rest on SHA-256 and nothing else, with
a SHA-256 of its own. One parameter set of the twelve, the "pure" variant only.

**Not audited.** Nobody outside has looked at it.

```rust
let key = SigningKey::generate()?;
let mut signature = [0; SIGNATURE_LEN];
key.sign(message, context, &mut signature)?;
assert!(key.public_key().verify(message, context, &signature));
```

| | |
|---|---|
| Public key | 32 bytes |
| Secret key | 64 bytes |
| Signature | 7856 bytes |
| A key | 0.3 million calls of the compression function |
| A signature | 2.2 million |
| A verification | 2 thousand, and one for 64 bytes of message |

`SigningKey::sign` uses random bytes, `sign_deterministic` does not. A key can be made
from its three seeds (`from_seeds`), stored (`write_to`) and read again (`from_bytes`,
which computes the public key anew and refuses a key that does not fit it). That finds
no change in `SK.prf`, bytes 16 to 31 of the 64: the public key does not depend on it,
and signatures made with another one are valid. If it matters, store a checksum too.

## How it is fast

Nearly all of a signature is steps in the 125,440 chains of the one-time keys, each of
them 15 calls of the compression function that wait for each other. The chains do not
wait, so there are engines that walk several at once, each in a lane that holds one of
the neighbouring leaves of a tree:

| Engine | At once | How |
|---|---|---|
| AVX-512F | 16 | a word of each in a register |
| SHA-NI | 2 | the processor's own instructions, two in turn |
| AArch64 SHA-2 | 2 | the same |
| AVX2 | 8 | a word of each in a register |
| portable | 1 | |

The first of them that the processor has is used for signing. Verifying uses SHA-NI
before AVX-512: many of its two thousand calls wait for the one before.

A chain stays in registers from the first step to the last. What does not change from
step to step, five of the 64 rounds and some of the message schedule, is computed once.

`cargo run --release --example speed` measures all of them.

## Where to look

| File | What |
|---|---|
| `src/lib.rs` | the interface |
| `src/internal.rs` | the three internal functions of FIPS 205; hidden, for tests |
| `src/tree.rs` | making keys and signatures |
| `src/verify.rs` | verifying |
| `src/hash.rs` | addresses, PRF, F, H, T_l, PRF_msg, H_msg |
| `src/signature.rs` | what is where in a signature |
| `src/sha256.rs` | SHA-256, and what an engine is |
| `src/sha256/lanes.rs` | SHA-256 with a word in each lane, for any width |
| `src/sha256/native.rs` | SHA-256 with a processor's own instructions |
| `src/sha256/x86.rs`, `arm.rs` | the instructions: all `unsafe` is here |
| `src/sha256/stand_in.rs` | what valgrind lacks, made of what it has: not in a normal build |

An engine is a value that only a test of the processor makes, so that nothing can call
instructions that are not there.

## What is checked

* NIST's ACVP vectors, all groups for this parameter set in both revisions, with every
  engine: 20 keys, 104 signatures, and 60 of the 84 verifications. In the other 24 the
  signature has a wrong length, and no engine sees it: `PublicKey::verify` refuses the
  8 of the pure variant, and the internal functions cannot even be called with the 16
  others. The groups with a hash of the message (HashSLH-DSA) go through the internal
  functions, as this crate has no interface for that variant. NIST's CAVP vectors for
  SHA-256.
* OpenSSL: `cargo test --release --test openssl -- --ignored`, keys and signatures both
  ways.
* One wrong bit in any of the 491 nodes of a signature, in the key or in the message;
  signatures of other lengths. A root that differs in one bit from that in the key.
* That all of a new key is random, and what goes into a signature.
* Branches and addresses that depend on the secret key, with all engines:
  `tools/memcheck.sh slh-dsa-simd`, from the workspace. Valgrind has neither SHA-NI nor
  AVX-512, so that for these two it sees everything but the instructions themselves,
  in the place of which are others.
* The real kernels for x86-64, as they are compiled: `slh-dsa-simd/tools/kernels.py`
  finds a jump or an address in them that depends on more than the pointers and the
  number of steps. `tools/check.sh` does not run it.
* What is left on the stack and in the registers, and that 64 kB of the stack are enough:
  `tests/residue.rs`.

## Limits

* An error of the processor while it signs can give a key away. `sign` verifies what it
  has made and hands out nothing that is wrong. But if one of the lower trees comes out
  wrong, the signature is valid all the same, and together with a right one from the
  same place it helps to forge others: Castelnovi, Martinelli, Prest, "Grafting Trees: A
  Fault Attack Against the SPHINCS Framework", 2018. Nothing here prevents that. What
  helps is to sign twice with `sign_deterministic` and to compare.
* **It has to be optimised.** Then making a key and signing take less than 64 kB of the
  stack, and what is secret there is wiped. Without optimisation they take up to 1.3 MB
  with AVX-512, which is too much for some threads, and most of it is not wiped. The
  `dev` profile here optimises, but that of a workspace that uses this crate does not
  unless it says so:

  ```toml
  [profile.dev.package.slh-dsa-simd]
  opt-level = 3
  [profile.dev.package.secret-bytes]
  opt-level = 3
  ```
* Power and electromagnetic radiation are not considered.
* The registers are wiped on x86-64 and AArch64 only, and not while the work is going on: a
  signal that comes then has the kernel write them to the stack.
