# Cryptography: whose it is, and what it was tested against

As of 26 December 2026. **None of the cryptography in wavey-rt has been audited by anybody
outside.** It is our own code, written from the standards, tested and reviewed by ourselves. An
audit is a review by an outside party with a published report; there is none, for any part.

**wavey-rt has no dependencies from outside**, on no system: no crate from crates.io and no code
from a git repository, in no build, normal, build-time or for tests, of `wavey-rt-core`,
`wavey-rt-mio`, `wavey-rt` and `wavey-rt-identity`. That is the owner's decision of December 2026: a
library from outside is one more place where somebody else's compromised account becomes our
problem. The price is that nobody but us has looked at what replaced them, while `aes-gcm`,
`curve25519-dalek` and `subtle` had been audited in old versions (2019 and 2020) and `libcrux-ml-kem`
and `curve25519-dalek` are proved in part. Who prefers those can use the crates with keys from a
handshake of their own (`SessionCrypto::from_keys`); AES-256-GCM and BLAKE3 stay ours even then.

Crates from outside are left only in programs under `tools/` for comparing and measuring, each a
workspace of its own that nothing depends on and that is not published: `crypto-check` (below),
`os-check`, `async-check`, `model-check`, `fanout-tokio` and `libsrt-bench` (`libc`, `windows-sys`, `mio`, `loom`,
`smol`, `tokio`, `socket2`).

[`scripts/allowed-crates.txt`](../scripts/allowed-crates.txt) lists the crates that may be in a
program; `scripts/check_dependencies.sh` and the test `wavey-rt-core/tests/dependencies.rs` hold the
trees to it for 16 targets, and fail for anything that is not in this repository, whatever the list
says.

## What there is

| Crate or file | For | Used by |
| --- | --- | --- |
| `aes-gcm-simd` | AES-256-GCM: every packet | `wavey-rt-core` |
| `ml-kem-simd` | ML-KEM-768 (FIPS 203): handshake | `wavey-rt-core` |
| `x25519-simd` | X25519 (RFC 7748): handshake | `wavey-rt-core` |
| `keccak-simd` | SHA-3 and SHAKE (FIPS 202) | `ml-kem-simd`, `ml-dsa-simd` |
| `secret-bytes` | comparing in constant time, wiping, random bytes of the system | all of them |
| `blake3-simd` | BLAKE3: session keys, hello tags, cookies | `wavey-rt-core` |
| `ml-dsa-simd`, `slh-dsa-simd` | ML-DSA-65 (FIPS 204), SLH-DSA-SHA2-128s (FIPS 205): identities | `wavey-rt-identity` only |
| `test-support` | what a call leaves behind; vector files | tests only |

The crates are in the repository `session-crypto`. BLAKE3 was a part of `wavey-rt-core` until
26 December 2026. [`third_party/session-crypto`](../third_party/session-crypto)
is an exact copy of one commit of it, without four directories of vector files (17 MB) that only its own tests
read: [`third_party/session-crypto.files`](../third_party/session-crypto.files) names the commit and
what is left out, `scripts/third_party_copy.sh` checks the copy and replaces it, and
`wavey-rt-core/tests/third_party_copy.rs` runs the check with the other tests. All of it is Rust with
`core::arch` intrinsics: no C, no assembly, no build scripts, no proc macros.

## What it was tested against

Each crate's README has the details, and says what was not done. In short:

| | Known answers | The same results as |
| --- | --- | --- |
| AES-256-GCM | NIST CAVP, Wycheproof, the GCM specification | OpenSSL 4.1; RustCrypto `aes-gcm` 0.11.1 |
| ML-KEM-768 | NIST ACVP, Wycheproof, C2SP CCTV | OpenSSL 4.1; `libcrux-ml-kem` 0.0.13; `fips203` 0.4.3 |
| X25519 | RFC 7748, Wycheproof | OpenSSL 4.1; `x25519-dalek` 3.0.0 |
| SHA-3, SHAKE | NIST CAVP and ACVP | OpenSSL 4.1; `sha3` 0.10; `libcrux-sha3` 0.0.13 |
| ML-DSA-65 | NIST ACVP, Wycheproof | OpenSSL; `fips204` 0.5.2, each verifying the other's signatures |
| SLH-DSA-SHA2-128s | NIST ACVP | OpenSSL; `fips205` 0.5.0, each verifying the other's signatures |
| BLAKE3 | the official vectors | `blake3` 1.8 |

- **`tools/crypto-check`** holds our crates against the ones that wavey-rt had before, on random and on
  damaged inputs, and both ends of a whole handshake against ends that are built from the old crates.
  It is a workspace of its own, nothing depends on it, and it is the only place where crates for
  cryptography from outside are left. `cargo test --release` there needs a network the first time.
- **The tests of `wavey-rt-core`** have what those crates answered, recorded
  (`tests/support/crypto_cases.rs`), the published vectors for AES-GCM through X25519, and the values
  that the Blood port computes.
- **`scripts/session_crypto_tests.sh`** runs the tests of the copied crates, but for those that need the
  vector files that were left out.
- **Constant time**: the crates have been run under valgrind with their secrets marked, where it knows
  the instructions, and one instruction after another with several secrets, where it does not. No
  branch, address or division depended on a secret in the builds that were looked at.

What tests do not show: that there is no mistake for inputs nobody tried, nothing about timing on a
processor or with a compiler that was not looked at, nothing about power analysis or faults. On
AArch64 the processor's mode for data-independent timing (PSTATE.DIT) is not switched on.

What the compiler makes of a wipe depends on its version and on the options of the build. With Rust
1.92 and `-C target-cpu=native` or `x86-64-v3`, the wipe in `blake3-simd` does not reach what a short
message left on the stack. `wavey-rt-core` therefore overwrites 2 KB itself after each hello tag and
cookie. `scripts/x86_64_builds.sh` and `scripts/aarch64_linux.sh` look at 26 and 11 builds; a build
with other options has not been looked at.

On an older processor those 2 KB cost more than the new BLAKE3 saves on a short message. Cycles for
one call, before BLAKE3 became a crate (commit `5e99a4a`), now, and without those 2 KB:

| AMD EPYC 7713 (Zen 3) | before | now | without the 2 KB |
| --- | ---: | ---: | ---: |
| tag of a hello of 92 bytes, which is what `wavey-rt-mio` sends | 577 | 595 (+3%) | 513 (-11%) |
| checking that tag | 587 | 596 (+2%) | 547 (-7%) |
| cookie | 347 | 392 (+13%) | 320 (-8%) |
| checking a cookie | 695 | 721 (+4%) | 677 (-3%) |
| tag of a hello of 1,200 bytes | 5,035 | 4,227 (-16%) | 4,143 (-18%) |

The column on the right still overwrites 512 bytes after a check. These are medians of 12 runs over
three ways of building, on 26 December 2026, on one core of a machine that others were using; the
runs of one row differ by up to 28%. In an earlier run, with another program, the cookie took 20%
more and the short tag 10%. The four large steps of a handshake (making the client's keys, the
server's answer, the client's use of it, X25519 alone) take 9 to 28% fewer cycles than before on
that processor. On an AMD EPYC 9845 (Zen 5) nothing in the table got slower: a cookie takes 85 ns
instead of 136, the short tag 137 instead of 224. The 2 KB can go once the wipe in `blake3-simd`
holds in every build.

## What a program that uses wavey-rt has to do

**Give its own `Cargo.toml` these lines**, if anybody ever runs an unoptimised build of it with keys
that matter. The code overwrites what it left on the stack to a certain depth; without optimisation
it goes many times deeper, and secrets stay there. Cargo takes profiles only from the workspace that is
built, so wavey-rt cannot do it for you:

```toml
[profile.dev.package.wavey-rt-core]
opt-level = 2
[profile.dev.package.secret-bytes]
opt-level = 3
[profile.dev.package.keccak-simd]
opt-level = 3
[profile.dev.package.ml-kem-simd]
opt-level = 3
[profile.dev.package.x25519-simd]
opt-level = 3
[profile.dev.package.aes-gcm-simd]
opt-level = 3
[profile.dev.package.blake3-simd]
opt-level = 3
```

and with `wavey-rt-identity` the same for `ml-dsa-simd` and `slh-dsa-simd`. A
release build needs nothing. It also makes such builds fast enough to use.

Without these lines an unoptimised build is slower than one with the crates from outside was, without
lines for those, wherever X25519 has to do with somebody else's key (instructions, x86-64):

| | with crates from outside | now |
| --- | ---: | ---: |
| `EphemeralKeypair::derive_session` | 3,899,951 | 7,347,592 (+88%) |
| `EphemeralKeypair::try_derive_session` refusing a key of low order | 3,728,177 | 7,264,752 (+95%) |
| `hybrid_encapsulate` refusing a key of low order | 5,392,878 | 7,285,407 (+35%) |
| `EphemeralKeypair::generate` | 1,365,939 | 2,099,692 (+54%) |

A whole hybrid handshake takes fewer instructions in such a build as well: `HybridKeypair::generate`
5.9 million instead of 12.7, `hybrid_encapsulate` 14.3 instead of 18.0, `decapsulate` 10.2 instead of
17.1. ("Now" was counted on 26 December 2026.)

**Run the tests for what is left behind with its own compiler and profile**, if that matters to it:
`cargo test --release -p wavey-rt-core --test residue --test handshake_residue`, and
`cargo test --release --test residue` in `wavey-rt-identity`. What an optimiser
puts on the stack is a property of each build. Those that `scripts/x86_64_builds.sh` and
`scripts/aarch64_linux.sh` name were found to leave nothing on the stack, in registers or in freed
memory. `opt-level` 1, `"s"` and `"z"`, and `lto = "off"` with more than one codegen unit, are not among
them: there something of AES-GCM's can be left. Nor is a build with a profile (`-Cprofile-use`), unless
it is made as `scripts/pgo.sh` does, with `-Cllvm-args=-disable-preinline` and without a word about this
code in the profile: [build-flags.md](build-flags.md).

**Mind the processor's registers**, if that matters to it. The calls of a handshake, for a hello tag and
for a cookie end with zeroes in all registers that a function need not give back as it found them, on
x86-64 and AArch64; `handshake_residue` looks at those too. **Sealing and opening a packet do not clear
them.** They leave 12 to 160 words there that depend on the session's key (measured in `session-crypto`
on 26 December 2026), until something else uses the registers. A signal or a panic at that moment can
write them to memory, which nobody wipes. A program that minds can call `wipe_registers()` of the crate
`secret-bytes` on the thread that sealed or opened, after the last packet.

## Systems

Random bytes come from the system, for all of the crates by way of `secret-bytes`: `getrandom` on
Linux, Android, FreeBSD, DragonFly BSD, NetBSD, illumos and Solaris, `getentropy` on macOS, OpenBSD and
WASI, CommonCrypto on iOS, `ProcessPrng` on Windows. Where Linux has no such call or a sandbox forbids
it, `/dev/urandom` is read, once the kernel's generator is seeded. If the system gives none in either
way, the functions that make keys, answer a handshake or sign **panic**: they return no key.

The tests have been run on Linux, macOS and, those of `secret-bytes`, on Windows. **For all other
systems it was only checked that it compiles**: `wavey-rt-core` and `wavey-rt-identity` for NetBSD,
OpenBSD, DragonFly BSD, FreeBSD, illumos, Solaris, WASI, iOS, Android and Windows, and for Linux on x86
(also x32), Arm, RISC-V 64, LoongArch 64, POWER (32 and 64 bits), s390x and SPARC 64;
`wavey-rt-mio` and `wavey-rt` for those of them whose sockets they know, which excludes WASI and Linux
with 32 bits or the high byte first. On a system that is not in the table of
`secret-bytes/src/random.rs` (`wasm32-unknown-unknown`, Haiku) the crates do not compile.

The fast code for AES-GCM needs the processor's AES instructions: any x86-64 of the last ten years,
AArch64 with the cryptography extension. Without them AES is calculated with logical operations on
whole registers ("bitsliced"), in constant time. On x86-64 there are four such kernels, which use
SSSE3 or AVX2, and PCLMULQDQ where there is any; on all other processors `portable` runs. They take
9 to 66 times as many cycles for a packet as the code with AES instructions:

| Kernel | Needs | Seal 160 bytes | Seal 1,316 bytes |
| --- | --- | ---: | ---: |
| `vaes-vpclmulqdq-avx512`, the choice on Zen 5 | AVX-512 and wide AES | 64 | 326 |
| `aesni`, the least with AES instructions | AES-NI, PCLMULQDQ, SSE4.1 | 189 | 921 |
| `bitsliced-avx2-pclmulqdq` | AVX2, PCLMULQDQ | 1,623 | 8,707 |
| `bitsliced-avx2` | AVX2 | 2,176 | 11,702 |
| `bitsliced-ssse3-pclmulqdq` | SSSE3, PCLMULQDQ | 2,826 | 14,803 |
| `bitsliced-ssse3` | SSSE3 | 3,753 | 20,277 |
| `portable` | nothing | 3,950 | 21,450 |

These are cycles for one call, on an AMD EPYC 9845 (Zen 5), 26 December 2026: medians of 10 runs, each
kernel forced by name (`WAVEY_RT_AEAD`). Opening takes as long as sealing without AES instructions, and
less with them. This processor has AES instructions, so the table compares the kernels; a processor
without them was not measured, and no AArch64 was.

BLAKE3 uses SSE4.1, AVX2, AVX-512 or NEON where there are any, and general registers for short messages
on Zen 5. ML-KEM uses AVX2, AVX-512 or NEON, and X25519 AVX2 or AVX-512 IFMA.

## Not for the handshake: signatures

Neither the handshake, `wavey-rt-mio` nor `wavey-rt` signs anything. ML-DSA-65 and SLH-DSA-SHA2-128s are
in [`wavey-rt-identity`](../wavey-rt-identity/), outside the workspace, for programs that carry a
signature and a certificate themselves; `wavey-rt-core/tests/identity.rs` runs its tests with those of
the workspace. Keys, contexts and signatures are what they were with `fips204` and `fips205`.
