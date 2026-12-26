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

Only this parameter set, since it is the only one that wavey-rt uses. Not here: ML-KEM-512
and ML-KEM-1024. They would need another number of rows, noise with `η = 3` for the first, and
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
* **The stack and the registers**: nothing that differs between two secrets is left there
  after a call: `tests/residue.rs` for the public functions, `src/tests/residue.rs` with
  every kernel. Both passed on 26 December 2026 on x86-64 with AVX-512, AVX2 and the portable
  kernels, and on AArch64 under qemu. Without the wipe of the registers the second one finds
  16 to 376 words (the sum over four calls) and fails. Wiping them takes about 60 to 80
  instructions a call, and about 6 cycles by itself on a Zen 5 (EPYC 9845).
* **How much stack**: 16 kB are wiped. In the builds that were named for `tests/trace.rs`,
  and in two for `target-cpu=native`, something secret went 3.8 to 6.4 kB deep; with an
  earlier keccak-simd (`7fde3b1`) it was 8.2 kB once, in a build for size by Rust 1.92. The
  test fails if there is not half as much again to spare. `tools/check.sh` also runs it for
  1, `s` and `z`.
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
* The registers are wiped at the end of a call, on x86-64 and AArch64 only. While a call
  works, a signal has the kernel write them to memory.
* Anything on hardware, such as power or faults.
* The matrix is public, and time depends on it.

## Speed

Measured on 26 December 2026 at commit `c38ffee`, against libcrux-ml-kem 0.0.13, fips203
0.4.3 and [ml-kem-blood](https://github.com/wavey-ai/ml-kem-blood) 0.2.0. Cycles in user
mode for one operation, with the least and the most in brackets: medians of 21 rounds on a
Zen 5 (EPYC 9845) that was hired for this alone; the programs for the three post-quantum
crates ran side by side there, each on a core of its own. In a round the libraries take
turns on one core, and each round has fresh processes and the functions of each program in
another order in memory. All get the same inputs, without random numbers, and every output
is compared with the right one.

The programs are built with the pinned compiler and thin LTO for any x86-64 processor (the
Blood package for x86-64-v3, by Blood 0.0.22), and the libraries choose their kernels when
they run. The measuring program is not in this repository, since it needs the other
libraries.

| | ml-kem-simd | libcrux, unpacked | libcrux | fips203 | ml-kem-blood |
|---|---|---|---|---|---|
| make a key, and both as bytes | 16,910 (16,811 to 17,144) |  | 81,909 (81,683 to 82,759) | 169,873 (168,837 to 171,992) | 74,501 (74,184 to 75,848) |
| make a key, kept ready | 16,393 (16,257 to 16,683) | 75,308 (74,959 to 76,287) |  |  |  |
| check a public key | 99 (96 to 110) |  | 3,596 (3,560 to 3,707) | 3,993 (3,924 to 4,129) | 354 (354 to 361) |
| encapsulate to a key in bytes | 14,437 (14,315 to 14,706) |  | 75,214 (74,575 to 75,889) | 180,488 (174,315 to 188,137) | 67,944 (67,101 to 72,856) |
| encapsulate, key kept ready | 4,067 (4,044 to 4,118) | 19,421 (19,308 to 19,568) | 71,326 (70,713 to 72,078) | 168,631 (166,851 to 171,358) | 65,163 (64,985 to 69,936) |
| decapsulate, key in bytes | 22,123 (22,029 to 22,598) |  | 85,471 (85,169 to 87,139) | 236,948 (232,250 to 239,226) | 81,978 (81,520 to 87,662) |
| decapsulate, key kept ready | 11,040 (10,944 to 11,198) | 33,177 (33,038 to 33,914) | 74,190 (73,852 to 75,931) | 215,807 (212,205 to 218,040) | 72,953 (72,754 to 78,852) |

fips203 0.5.0, the newest, takes 96 to 104% of the cycles of 0.4.3. With `target-cpu=native`
this crate takes as many cycles as here, but libcrux only 44 to 70% of them, packed or not:

| | ml-kem-simd | libcrux, unpacked | libcrux | fips203 | ml-kem-blood |
|---|---|---|---|---|---|
| make a key, and both as bytes | 16,789 (16,681 to 17,016) |  | 36,291 (35,983 to 37,883) | 197,703 (196,189 to 199,813) | 68,767 (68,147 to 69,398) |
| make a key, kept ready | 16,381 (16,279 to 16,725) | 35,539 (35,430 to 36,850) |  |  |  |
| check a public key | 92 (90 to 106) |  | 2,500 (2,479 to 2,530) | 3,427 (3,419 to 3,446) | 191 (191 to 191) |
| encapsulate to a key in bytes | 14,432 (14,342 to 14,756) |  | 40,239 (40,102 to 41,101) | 193,752 (184,512 to 199,102) | 59,866 (58,709 to 61,204) |
| encapsulate, key kept ready | 4,065 (4,043 to 4,109) | 11,364 (11,330 to 12,244) | 37,452 (37,352 to 38,619) | 177,414 (176,403 to 180,541) | 56,526 (56,309 to 57,203) |
| decapsulate, key in bytes | 22,223 (22,116 to 22,469) |  | 49,607 (49,412 to 50,703) | 246,658 (244,448 to 250,069) | 70,824 (70,415 to 72,270) |
| decapsulate, key kept ready | 11,052 (10,995 to 11,438) | 22,849 (22,700 to 24,134) | 39,919 (39,625 to 40,761) | 226,007 (224,654 to 228,402) | 60,883 (60,606 to 62,329) |

On a Zen 3 (EPYC 7713), where the kernels are those for AVX2, 24 rounds, at commit
`5b1abee`. That machine was shared and busy, so its cycles are only an indication: the least
and the most of a number are up to 2.0 times apart. The instructions hardly vary. Medians,
cycles / instructions:

| | ml-kem-simd | libcrux, unpacked | libcrux | fips203 | ml-kem-blood |
|---|---|---|---|---|---|
| make a key, and both as bytes | 30,989 / 109,878 |  | 93,397 / 217,154 | 206,079 / 793,946 | 81,430 / 279,286 |
| make a key, kept ready | 29,972 / 107,628 | 85,614 / 204,708 |  |  |  |
| check a public key | 195 / 867 |  | 4,720 / 15,543 | 4,932 / 25,786 | 434 / 1,631 |
| encapsulate to a key in bytes | 28,001 / 96,008 |  | 87,575 / 226,389 | 240,079 / 903,113 | 89,638 / 303,174 |
| encapsulate, key kept ready | 8,740 / 27,948 | 24,617 / 61,278 | 82,044 / 210,200 | 216,221 / 876,376 | 78,213 / 302,513 |
| decapsulate, key in bytes | 37,948 / 134,576 |  | 98,678 / 282,088 | 306,277 / 1,183,574 | 102,247 / 368,271 |
| decapsulate, key kept ready | 18,219 / 64,523 | 40,903 / 132,126 | 85,684 / 221,595 | 274,771 / 1,098,040 | 88,180 / 326,898 |

With `target-cpu=native` there this crate takes as many cycles as without (12% fewer to check a
public key), and libcrux 53 to 86% of them, packed or not. This crate still has the fewest
in every row. The nearest is libcrux at making a key, with 1.6 times as many.

What is not the same work:

* "Kept ready" is the best form that a library has for a key that is used again. This crate
  and "libcrux, unpacked" keep the key decoded and its matrix. The other three keep bytes,
  or make the matrix again for each operation. So compare "key kept ready" with
  "libcrux, unpacked".
* This crate wipes its working memory, the stack below it and the registers. The others wipe
  their working memory or parts of it; we have seen nothing in them that wipes registers.
* Keys in bytes are checked by all as FIPS 203 asks. libcrux does that in a call of its own,
  so that it decodes the key twice. ml-kem-blood and fips203 also refuse a private key with
  numbers that are not less than 3329, which the standard does not ask for.
* The random bytes of the operating system are not in these numbers.

On an Apple M4 (NEON, SHA-3), measured on 25 December 2026 on a Mac that was busy with other
things, before the registers were wiped, a key took 110,589 instructions, an encapsulation
100,458, one with an expanded key 35,138, and a decapsulation 57,397. The cycles were about
28,000 for a key or an encapsulation and 15,000 for a decapsulation. Nothing else was run
there to compare with.
