# ml-kem-simd

ML-KEM-768 (FIPS 203), in Rust, with kernels for AVX2, AVX-512 and NEON.

**Not audited.** Nobody outside has looked at this. Do not rely on it for anything
that matters until somebody has.

```rust
let key = DecapsulationKey::generate()?;                    // one side
let ek = EncapsulationKey::new(key.encapsulation_key())?;   // the other: checks it
ek.encapsulate(&mut ciphertext, &mut theirs)?;
key.decapsulate(&ciphertext, &mut ours);                    // ours == theirs
```

Only this parameter set, since it is the only one that wavey-rt uses. ML-KEM-512 and
ML-KEM-1024 would need another number of rows, noise with `η = 3` for the first, and
ciphertexts with 11 and 5 bits for the second.

## Keys are kept ready for use

A `DecapsulationKey` (10 kB, on the heap) keeps the matrix, its secret transforms and
the hash of its public key, so that a decapsulation does not make the matrix again:
that would be 27 of 44 permutations of Keccak for who starts from the 2400 bytes of the
standard. `EncapsulationKey::expand` does the same for those who encapsulate to one key
more than once. `write_bytes` and `from_bytes` are the form of the standard,
`from_seed` the 64 bytes that a key can be made from again.

A `DecapsulationKey` is a pointer, so that moving it leaves no copy of the key behind.
`from_bytes` does the checks of FIPS 203, section 7.3, and no more: numbers in the key that
are not less than 3329 are taken modulo 3329. OpenSSL 4.1 refuses such keys, which nobody
makes by the standard; the documentation of the function says what follows from it.

The message of an encapsulation cannot be chosen. The functions with which the tests do that
are in a module `internal` that the documentation does not show: FIPS 203, section 3.3,
wants them kept from applications.

## Where the time goes, and what is done about it

* **Keccak** is most of it: 43 permutations for a key, 44 for an encapsulation. Nine of
  them are one long hash, of the public key or the ciphertext, whose blocks have to
  wait for each other. `src/lanes.rs` runs it in one lane while the others do the
  matrix and the noise, also in the generation of a key, where the public key is hashed
  while its last rows are still being made. That leaves 9 permutations one after the
  other for a decapsulation, 11 for an encapsulation and 13 for a key, which is as few
  as there can be with 8 lanes and with this order of hashes.
* **The transforms** are Barrett multiplications by constants (Becker, Hwang,
  Kannwischer, Yang and Yang, "Neon NTT: Faster Dilithium, Kyber, and Saber on
  Cortex-A72 and Apple M1", TCHES 2022), on all three instruction sets. Sums are
  reduced only where they have to be. The transforms of secrets are kept multiplied by
  `2^16 / 128`, which saves every later scaling; the constant is in the tables that
  noise is looked up in.
* **Products** of a row and a vector are 32-bit sums of six products, with one
  reduction at the end, and with the products by `γ` made once for each secret (the
  "asymmetric multiplication" of the same paper).
* **Compression** takes sums that are not reduced: see `Compress` in `src/simd.rs`.

## What is checked, and how

* **Bounds.** Coefficients are 16-bit numbers that are not always reduced, and a sum
  that does not fit would be wrong for some inputs only. `src/simd/bounds.rs` runs the
  algorithms of `src/kem.rs` themselves, and the generic code that the kernels are made
  of, on intervals instead of numbers, for 8, 16 and 32 lanes, from the largest inputs
  that there can be (12-bit coefficients that are not less than `q` included). No sum
  leaves `i16`, or `i32` in products. This has found one, which random inputs would hardly
  ever have shown; if the reduction that was the answer to it is taken out of `kem.rs`
  again, the test fails.
* **Every value.** Multiplication by each constant, encoding, compression,
  decompression and the decoding of messages are compared with the definition for all
  65,536 or 4,096 inputs, or for all within the bounds, with every kernel.
* **Known answers**, with every kernel that the processor has: all groups for
  ML-KEM-768 of NIST's ACVP, key checks included, Wycheproof, and C2SP's CCTV (a matrix
  that needs many blocks, keys with one coefficient that is too large for each value and
  each place, ciphertexts that `strcmp` would accept, and the hash over 10,000 rounds;
  over 1,000,000 with `--ignored`). `tests/data/SOURCES.md` says where they are from.
* **Implicit rejection**: ciphertexts with one changed bit give `SHAKE256(z || c)`.
* **New keys**: every part of a key that `generate` makes differs from those before.
* **Branches and addresses**, in the compiled code:
  - `tests/trace.rs` has the processor run every operation one instruction after the
    other, and compares four secrets: the same instructions, the same addresses, the same
    flags at every conditional jump, whether the ciphertext is accepted or not, and no
    division. Keys are made with the same matrix each time. It finds three counter-examples
    that are planted in it. This is part of `cargo test --release` on x86-64 Linux, and it
    is the check of the kernels for AVX-512, which valgrind cannot run. It passed on
    25 December 2026 with AVX-512 (Zen 5) in nine builds and with AVX2 (Zen 3) in seven:
    optimisation levels 1, 2, 3, s and z, no, thin and fat LTO, two of them with Rust 1.92.
    It cannot follow a build with `target-cpu=native` on Zen 5: the compiler uses gathers
    there, whose addresses are in vectors, and the test fails and says so. Two such builds
    were compared with another program, which looks at these vectors too, for nine
    secrets: no difference.
  - `tools/memcheck.sh ml-kem-simd` follows the secrets themselves, with valgrind, in the
    kernels for AVX2 and in the portable ones.
  - With NEON every operation was compared in the same way on the M4, for four to six
    secrets, in one build: no difference. That program is not here either.
* **Divisions**: none, `tools/no_division.sh ml-kem-simd` (KyberSlash).
* **The stack**: `tests/residue.rs`, and `src/tests/residue.rs` with every kernel. 16 kB are
  wiped. In the builds that were just named, and in two for `target-cpu=native`, something
  secret went 3.8 to 6.4 kB deep; with an earlier keccak-simd (`7fde3b1`) it was 8.2 kB
  once, in a build for size by Rust 1.92. The test fails if there is not half as much
  again to spare. `tools/check.sh` also runs it for `s` and `z`.
* **Freed memory**: `tests/freed.rs`. A key that was read, moved, used, made or refused
  leaves nothing that depends on the secret.

On that day a million rounds with random keys, messages, wrong ciphertexts and damaged
keys gave the same as OpenSSL 4.1.0 and as libcrux-ml-kem 0.0.13, once with AVX-512 and
once with AVX2, and with the scalar Keccak 300,000 each. With NEON it was 10,000 rounds
with OpenSSL 4.1.1 only. Those programs are not here: they need both.

What is not checked, or not so:

* **Builds without optimisation leave secrets on the stack**, down to 88 kB, of which 16
  are wiped. Cargo does not take the `opt-level = 2` of this workspace's `dev` profile along
  to a workspace that depends on this crate; that one has to say so itself:

  ```toml
  [profile.dev.package.ml-kem-simd]
  opt-level = 2
  [profile.dev.package.keccak-simd]
  opt-level = 2
  [profile.dev.package.secret-bytes]
  opt-level = 2
  ```

* On AArch64, PSTATE.DIT is not set. Arm promises data-independent timing of
  instructions only with it set. On Apple's M3 it also turns off the prefetcher that takes
  values in memory for addresses (the GoFetch attack, 2024); on the M1 and M2 it does
  not, say the authors of the attack (<https://gofetch.fail>), who do not mention the M4,
  and we have not looked. Setting it takes an instruction, which the rules of this
  workspace allow only as an intrinsic, and `core::arch` has none for it. This holds for
  every crate here, not only this one.
* What stays in registers, and anything on hardware, such as power or faults.
* The matrix is public, and time depends on it.

## Speed

Measured on 25 December 2026, 64 random keys in turn, against libcrux-ml-kem 0.0.13 with the
same inputs. Instructions in user mode are exact; cycles are the least of five runs on
**shared, busy machines**, and only an indication: the same program varied by up to half.
"Scalar" is with the keccak-simd of the first commit, "vector" with the kernels that it
has had since (its commit `4ea75d3`).

wavey-rt uses the interface of libcrux in which a key is bytes, and which makes the matrix
again for each decapsulation ("libcrux"). It has another that keeps the key unpacked, as this
crate always does ("libcrux, unpacked"), and that is the one to compare a decapsulation with
if the work is to be the same.

| Instructions | libcrux | libcrux, unpacked | scalar Keccak | vector Keccak |
|---|---|---|---|---|
| Zen 3 (AVX2): generate | 216,792 | 204,854 | 314,505 | **110,851** |
| encapsulate | 210,462 | | 315,379 | **97,068** |
| encapsulate, expanded key | | 61,116 | 68,748 | **27,909** |
| decapsulate | 221,884 | 131,999 | 152,481 | **66,350** |
| check a public key | 15,499 | | 992 | 992 |
| Zen 5 (AVX-512): generate | 210,063 | 197,194 | 365,252 | **56,661** |
| encapsulate | 203,624 | | 301,226 | **49,311** |
| encapsulate, expanded key | | 59,313 | 62,737 | **12,019** |
| decapsulate | 214,838 | 129,882 | 157,130 | **39,850** |
| check a public key | 14,866 | | 441 | 441 |
| Apple M4 (NEON, SHA-3): generate | not measured | | | 110,589 |
| encapsulate | not measured | | | 100,458 |
| encapsulate, expanded key | | not measured | | 35,138 |
| decapsulate | not measured | | | 57,397 |

| Cycles, about | libcrux | libcrux, unpacked | scalar Keccak | vector Keccak |
|---|---|---|---|---|
| Zen 3: generate | 94,000 | 86,000 | 67,000 | **34,000** |
| encapsulate | 82,000 | | 67,000 | **29,000** |
| encapsulate, expanded key | | 24,000 | 16,000 | **9,000** |
| decapsulate | 85,000 | 41,000 | 34,000 | **21,000** |
| Zen 5: generate | 86,000 | 75,000 | 95,000 | **20,000** |
| encapsulate | 70,000 | | 62,000 | **17,000** |
| encapsulate, expanded key | | 19,000 | 14,000 | **5,000** |
| decapsulate | 79,000 | 32,000 | 31,000 | **14,000** |

So with the vector Keccak a decapsulation takes a quarter of the cycles of the libcrux that
wavey-rt has on Zen 3 and a sixth on Zen 5, and half and less than half of those of the
unpacked one. With the scalar Keccak, everything takes more instructions than the unpacked
libcrux, and `generate` and `encapsulate` more than the other too: libcrux has a Keccak for
four states, and here seven permutations at a time are then seven one after the other. They
took fewer cycles all the same, but for `generate` on Zen 5.

On the M4 the cycles were about 28,000 for a key or an encapsulation and 15,000 for a
decapsulation, on a Mac that was busy with other things; libcrux was not run there. Reading a
key of 2400 bytes takes 73,720 instructions on Zen 3, 39,847 on Zen 5 and 70,963 on the M4,
since that makes the matrix.
