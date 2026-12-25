# Cryptography: what we depend on and who has examined it

As of 25 December 2026, for the versions in `Cargo.lock`. The list of allowed crates is
[`scripts/allowed-crates.txt`](../scripts/allowed-crates.txt); `scripts/check_dependencies.sh` and
the test `wavey-rt-core/tests/dependencies.rs` hold the trees to it. Every crate on it has to come
from crates.io, except our own `gf256-simd`: the table below says nothing about a local or patched copy.

**No part of the cryptography that wavey-rt runs has been audited at the version it runs.** We found
two outside audits, both of versions more than six years old: NCC Group's of `aes-gcm`, and
Quarkslab's of `curve25519-dalek`, `subtle` and, in passing, `x25519-dalek`. An audit is a review by
an outside party with a published report. A proof ("formally verified") covers the functions it names
under stated assumptions, and is not an audit.

## Our own code, not audited

- **AES-256-GCM**, `wavey-rt-core/src/crypto/aead`: encrypts and decrypts every packet on nearly
  every machine (x86-64 with AES-NI, aarch64 with the AES instructions). Nobody outside the project
  has examined it. It is tested against NIST CAVP and Wycheproof vectors and byte for byte against
  `aes-gcm`, and tests itself against a known answer before its first use.
- **BLAKE3**, `src/crypto/blake3.rs`: key derivation and cookies. Tested with the official vectors.
- **Random bytes**, `src/crypto/random.rs`: a system call and its error handling, no generator.

`aes-gcm` is only the fallback for CPUs without those instructions, and what the tests compare with.
Its audit says nothing about our kernels.

## The crates we name

| Crate | For | Audit | Proof | Open advisories |
| --- | --- | --- | --- | --- |
| `aes-gcm` 0.11.1, with `aes` 0.9.4, `ghash` 0.6.0, `polyval` 0.7.3 | AES-256-GCM, fallback | **Old versions only.** NCC Group for MobileCoin, report of 13 Feb 2020, five person-days, commit `a15698fd` of RustCrypto/AEADs: no vulnerability found [1]. Several breaking releases ago for all four. Tags are now compared by `ctutils` 0.4.9, "never independently audited" by its own README | None | None |
| `x25519-dalek` 3.0.0, with `curve25519-dalek` 5.1.0 | X25519 | **Old versions only.** Quarkslab for Tari Labs, report of 6 Aug 2019, 30 person-days: `curve25519-dalek` 1.2.1, `subtle` 2.1.0, and `x25519-dalek` 0.5.2 in passing; minor issues only [2] | Of the serial code, which is what X25519 runs: in Lean, released with 5.1.0, including X25519 as in RFC 7748 [3]. That proof is of a translation of `curve25519-dalek` made after small patches to its source, two of them to the scalar multiplications that X25519 runs (public keys, shared secrets); it assumes that `subtle` and `zeroize` do what they should, and it is about results, not about constant time. Earlier, in Verus, 280 functions of Signal's copy of 4.1.3 [4]. Neither covers the vector code or the wiping of memory | None (see below) |
| `libcrux-ml-kem` 0.0.13, with `libcrux-sha3` 0.0.13, `-intrinsics`, `-secrets`, `-platform`, `-traits` | ML-KEM-768 | **None found.** "Still pre-release", says its security policy | In part, by its authors, in F\*: nearly all of the portable and most of the AVX2 arithmetic. **Not** the NEON code (0 of 39 functions of its arithmetic, NTT, compression and serialisation), the generic encryption layer (`ind_cpa`, 0 of 21) or sampling (0 of 5) [5] | None |
| `subtle` 2.6.1 | Comparisons in constant time | **Old version only**: 2.1.0, by Quarkslab [2] | None | None |
| `zeroize` 1.9.2 | Wiping keys | None found | None | None |
| `getrandom` 0.2.17 | Random bytes on Windows, the BSDs, WASI and Linux on rarer CPUs; not in the tree elsewhere | None found | None | None |

Advisories: the RustSec database as of 25 December 2026 [6], every entry for every crate in
`Cargo.lock` compared with the exact version. The only hit is `proc-macro-error2` (unmaintained),
which is in the lock file for libcrux's own proofs and is never built.

`subtle` and `zeroize` stay: `curve25519-dalek` needs both, so dropping ours would remove nothing.

## Decisions

**X25519: from `x25519-dalek` 2 to 3.** The 4.1.3 that version 2 brings is subject to
RUSTSEC-2026-0620 (29 Nov 2026): wrong results from the AVX-512 code, which a nightly compiler turns on
and a CPU such as Zen 5 runs. X25519 does not use that code, so our keys were never wrong; there is no
fixed 4.x. Against the change: 5.1.0 is less than a month old, and the reviews others have published
are of 4.1.3. Results are identical for 25 million pairs of random and extreme keys, all 518
Wycheproof cases and the iterated vector of RFC 7748.

**ML-KEM: libcrux stays.** No pure Rust implementation has an audit that we could find. The others are
RustCrypto `ml-kem` ("has never been independently audited! Use at your own risk!") and `fips203`
(claims none); neither has proofs. In February 2026 Symbolic Software reported 13 defects in libcrux
and `hpke-rs` and disputed how the proofs were advertised [7]; Cryspen answered that not all of
libcrux is verified, and that nothing is proved about side channels [8]. The tests compare it with
`fips203` in both directions. To look at again when any of them is audited. On aarch64 we run its
unproved NEON code. A program that prefers the portable code, most of which is proved, sets
`LIBCRUX_DISABLE_SIMD128=1` when it is built; what that costs has not been measured.

**Signatures: out of `wavey-rt-core`.** Neither the handshake, `wavey-rt-mio` nor `wavey-rt` uses
ML-DSA-65 or SLH-DSA-SHA2-128s. The code and its tests are in
[`wavey-rt-identity`](../wavey-rt-identity/), outside the workspace, with `fips204` 0.5.2 and `fips205`
0.5.0; `wavey-rt-core/tests/identity.rs` runs its test with those of the workspace. Neither is
audited, nor is any other pure Rust implementation we found: RustCrypto `ml-dsa` and `slh-dsa` say so
themselves, and `libcrux-ml-dsa` had four advisories in 2026.

**Random bytes: our own call** on Linux, Android and Apple systems. `random.rs` gives the reasons and
tests short reads, interrupted calls, a missing or forbidden call, and a system that gives nothing.

## What is left that is not cryptography

`wavey-rt-core` brings 39 crates to x86-64 Linux (54 before) and 34 to aarch64 Linux, Android, macOS
and iOS, none in two versions. One of them is our own `gf256-simd`, so 38 are from others, as the
README says; its 57 is the earlier count for all three crates. We cannot remove these without
replacing a crate above:

- **`libc`**, with `libcrux-platform` everywhere, and `cpufeatures` on aarch64.
- **`rand`, `rand_core`**, with `libcrux-traits`; traits only, no generator is built.
- **Build scripts** (8): `curve25519-dalek`, `cpufeatures`, `libc`, `libcrux-ml-kem`, `libcrux-sha3`,
  `libcrux-intrinsics`, `proc-macro2`, `quote`. None compiles C.
- **`rustc_version`, `semver`**, for the first of those.

### Proc macros on x86-64

Five more crates (`curve25519-dalek-derive`, `syn`, `quote`, `proc-macro2`, `unicode-ident`) come with
the vector code of `curve25519-dalek`, which X25519 never runs. No feature turns it off, only a
compiler flag, and that only the final program can set:

```sh
RUSTFLAGS='--cfg curve25519_dalek_backend="serial"' cargo build --release
```

That leaves 34 crates on x86-64 too, and no proc macro. A handshake then takes 0.8% more instructions
than without the flag (2,387,000 to 2,368,000 on Zen 5), which is why the repository does not set it.

## Sources

1. <https://www.nccgroup.com/research/public-report-rustcrypto-aesgcm-and-chacha20pluspoly1305-implementation-review/>
   (read through web.archive.org)
2. <https://blog.quarkslab.com/security-audit-of-dalek-libraries.html>, report 19-06-594-REP v1.2
3. <https://github.com/dalek-cryptography/curve25519-dalek/pull/927>, merged 24 Nov 2026 as `511e2fb`;
   its limits are in `curve25519-dalek/lean/README.md`, the patches in `lean/translation-patches/`,
   the assumptions in `lean/ForHumans/AxiomCheck.lean`
4. <https://verilib.org/cert/5132>, 15 Apr 2026
5. `libcrux-ml-kem/proofs/verification_status.md` and `SECURITY.md` in
   <https://github.com/cryspen/libcrux>, read 25 Dec 2026
6. <https://github.com/RustSec/advisory-db>
7. <https://eprint.iacr.org/2026/192>, "Verification Theatre". We could not open the paper; this is
   from its abstract in a search result.
8. <https://cryspen.com/post/strengths-and-limitations/>, 12 Feb 2026
