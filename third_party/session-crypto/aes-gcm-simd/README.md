# aes-gcm-simd

AES-256-GCM (FIPS 197, NIST SP 800-38D) for messages the size of a network
packet, as wavey-rt uses it: 96-bit nonce, 128-bit tag, associated data of any
length (24 bytes in wavey-rt), in place or from one buffer into another, with
the key set up once. `core::arch` intrinsics; no C, no assembly, no build script,
no dependency outside this workspace.

> **Not audited.** No third party has reviewed this code. It is tested against
> published vectors, OpenSSL and a plain implementation of the standards, which
> finds wrong results and does not prove the absence of other mistakes.

## Use

```rust
use aes_gcm_simd::Aes256Gcm;

let key = Aes256Gcm::new(&secret);                       // &[u8; 32] -> Pin<Box<Aes256Gcm>>
let tag = key.seal_in_place(nonce, header, &mut packet); // [u8; 12], &[u8], &mut [u8]
key.open_in_place(nonce, header, &mut packet, &tag)?;    // Err(OpenError) if anything changed
```

- `seal` and `open` do the same from one buffer into another.
- `Aes256Gcm::new_in` builds a key in a place of the caller's (wavey-rt keeps two
  inside one allocation); `with_kernel` builds one for a named kernel.
- A key is `Send + Sync`; sealing and opening take `&self`. It is wiped when it
  is dropped. It is not `Clone`, and safe code cannot move it out of its box or
  exchange it with another (it comes in a `Pin`): each would leave a copy that
  nothing wipes. What stays with the caller is the place given to `new_in`, which
  must not be moved while the key lives, and that the key is dropped at all.
- `open` never leaves unauthenticated plaintext behind. If the tag is wrong, an
  in-place open leaves the ciphertext as it was, and an open into a buffer zeroes
  it. The fast kernels decrypt while they hash, so a buffer holds plaintext for
  the duration of a call that then fails; the portable kernel checks the tag
  first and writes no plaintext at all for a forgery.
- The crate reads no environment variable. A program that wants a switch passes a
  name to `Kernel::from_name` and checks it with `Kernel::self_test`.

**Never seal two different messages with the same key and nonce**: see the crate
documentation.

## Kernels

The first automatic kernel that the CPU supports and that passes a self-test is
used. If none passes, `portable` neither, `Aes256Gcm::new` panics: it never uses
one that has just computed something wrong.

| Kernel | Needs | Automatic |
|---|---|---|
| `vaes-vpclmulqdq-avx512` | x86-64 with VAES, VPCLMULQDQ, AVX-512F/BW/VL, BMI2 | on AMD Zen 5 only: not measured elsewhere |
| `vaes-vpclmulqdq-avx2` | x86-64 with VAES, VPCLMULQDQ, AVX2 | yes |
| `vaes-avx2` | x86-64 with VAES, AVX2, PCLMULQDQ | yes |
| `aesni-avx` | x86-64 or x86 with AES-NI, PCLMULQDQ, SSE4.1, AVX | yes |
| `aesni` | x86-64 or x86 with AES-NI, PCLMULQDQ, SSE4.1 | yes |
| `neon-aes` | AArch64 with AES and PMULL | yes |
| `neon-aes-eor3` | the same and SHA3 | no: not shown to be faster |
| `portable` | nothing | yes, last |

The fast kernels are those of wavey-rt `wip/cipher-stack` at e054991 (25
December, 08:50 UTC), the newer of the two versions, with these changes:

- the table that calls them (`src/accel/mod.rs`), their imports, one function for
  the lengths in GCM's last block, and two expressions that left a division in an
  out-of-line copy;
- places where, in some builds, a secret was left on the stack: the XOR of the tag
  and GHASH's last value in four kernels at `opt-level` 2 with full LTO; GHASH sums
  of `vaes-avx2` for `x86-64-v2`; in the same kernel for `x86-64-v3` at `opt-level`
  2 GHASH's state between two chunks, from which, with the ciphertext, the hash key
  can be computed and messages forged; and the plaintext of a chunk in the NEON
  kernels in most builds;
- `aesni` and `aesni-avx` are also built for 32-bit x86. It has eight vector
  registers and not sixteen, so there the stack is overwritten after each call.

What the crate 24ecc18 (03:21 UTC) fixed in its own copy, stack values across two
pages and round keys left on the stack, e054991 fixes in its own way, and
24ecc18's checks of both (`scripts/stack_moves.sh`, the residue test in many
builds) pass on this crate. What was not taken from 24ecc18: AES-128, the RustCrypto
traits, the `no_std` mode, `Clone`, and the overwriting of the stack after every
call (26 to 42 instructions), which e054991 replaced by keeping secrets off the
stack.

### The portable kernel

Written for this crate, from the standards and these papers:

- AES in bitsliced form, eight blocks at a time, after Käsper and Schwabe,
  "Faster and Timing-Attack Resistant AES-GCM" (CHES 2009), with the
  "fixslicing" of Adomnicai and Peyrin, "Fixslicing AES-like Ciphers" (TCHES
  2021/1), so that ShiftRows costs nothing; the S-box is the circuit of 115 gates
  of Boyar and Peralta, "A new combinational logic minimization technique with
  applications to cryptology" (SEA 2010, IACR ePrint 2009/191), checked here
  against the S-box computed from its definition for all 256 bytes. The planes
  are SSE2 registers on x86-64 and x86, NEON registers on AArch64, 128-bit
  integers on other processors with 64 bits and four 32-bit integers on those
  with 32.
- GHASH with Karatsuba and one reduction for every eight blocks, and products in
  one of three ways. With integer multiplications, the "multiplication with
  holes" of Thomas Pornin ("Constant-Time Mul", BearSSL documentation): 32 by 32
  bits in four classes, two at a time in SSE2 registers, on x86-64 and x86, and one
  at a time on other processors with 32 bits; 64 by 64 bits in five classes on
  other processors with 64 bits. Or on AArch64 with NEON's carry-less products of
  bytes, after Câmara, Gouvêa, López and Dahab, "Fast Software Polynomial
  Multiplication on ARM Processors Using the NEON Engine" (MoCrySEN 2013).

No table is indexed and no branch is taken on a secret; this relies on
multiplication taking the same time for all operands, which holds on the
processors this is for and not on some small microcontrollers.

## What it costs

Instructions per call, exact and repeatable but not time: retired user-space
instructions counted with Linux perf events on the 64-core Zen 5 build machine,
and for Arm the instructions that QEMU executed. The release profile of this
workspace (thin LTO), 24 bytes of associated data, generic targets.

| 1316 bytes, seal in place / open in place | wavey-rt e054991 | this crate |
|---|---|---|
| `vaes-vpclmulqdq-avx512` | 907 / 925 | 874 / 898 |
| `vaes-vpclmulqdq-avx2` | 1721 / 1726 | 1683 / 1702 |
| `vaes-avx2` | 2228 / 2228 | 2193 / 2204 |
| `aesni-avx` | 3103 / 3113 | 3065 / 3087 |
| `aesni` | 3456 / 3464 | 3418 / 3439 |
| `neon-aes` (QEMU) | 4203 / 4260 | 4149 / 4234 |
| `neon-aes-eor3` (QEMU) | 4041 / 4089 | 3980 / 4073 |

No case that was compared needs more than before. On x86-64 those are 12900 for
each of the five kernels, over lengths of message and associated data and kinds of
call, a refused forgery included (12 to 38 fewer); on AArch64 392 for the two
kernels together, over 49 lengths of message with 24 bytes of associated data,
without forgeries (6 to 188 fewer).

The portable kernel against RustCrypto `aes-gcm` 0.11 with its portable code (`--cfg
aes_backend="soft" --cfg polyval_backend="soft"`), in place, built in a throw-away
folder on the build machine; it is not a dependency of anything here:

| RustCrypto → `portable` | x86-64 | x86 (32 bits) | AArch64 | ARMv7 |
|---|---|---|---|---|
| seal, 0 bytes | 10497 → 6209 | 11499 → 7494 | 7714 → 3716 | 12357 → 27121 |
| seal, 64 bytes | 18894 → 7896 | 29123 → 9551 | 13536 → 4384 | 28939 → 32374 |
| seal, 188 bytes | 52486 → 15691 | 71011 → 19120 | 38445 → 8602 | 72768 → 64133 |
| seal, 1316 bytes | 197092 → 84894 | 380269 → 104095 | 138341 → 46229 | 363586 → 347442 |
| refused, 0 bytes | 7859 → 6218 | 10728 → 7508 | 5901 → 3736 | 9700 → 27139 |
| refused, 1316 bytes | 59305 → 38852 | 123117 → 47014 | 41362 → 15947 | 118400 → 131461 |
| key set-up | 12407 → 22286 | 13783 → 25071 | 10922 → 12200 | 13362 → 48966 |

On x86-64 and 32-bit x86 no message needs more than RustCrypto's, sealed, opened
or refused, at any of the 2051 lengths compared. For Arm a few lengths from 0 to 4096
bytes were compared. On AArch64 none needs more. **On ARMv7 many do**: sealing 0
and 64 bytes takes 2.2 and 1.1 times as many, and is cheaper at the lengths from 188
bytes on; a refused message takes 2.8 times as many at 0 bytes and still 1.02 times
at 4096. This kernel always works on eight blocks at a time, which costs a processor
without vector registers the most when there is little to do. **Setting up a key
costs more on all four.**

Where RustCrypto finds AES-NI by itself, this crate's fast kernels need fewer
instructions on x86-64, but for a key set-up (481 there, 1494 to 1936 here) and for
long refused messages with the kernels without VPCLMULQDQ (`aesni-avx` and `aesni` at
1316 bytes: 3513 there, 4943 and 5458 here; `vaes-avx2` at 64 KiB). The fast kernels
decrypt those, and overwrite the plaintext before the call returns; RustCrypto
verifies first. On 32-bit x86 `aesni-avx` needs fewer for packets
(1316 bytes: 7388 there, 6790 here) and more for long messages (64 KiB: 266397
there, 337453 here) and refused ones (4791 there, 9675 here).

## What was checked

`cargo test --release -p aes-gcm-simd` runs, for every kernel the CPU has, the
portable one included:

- NIST CAVP (375 encryption and 375 decryption cases) and Wycheproof (66) vectors,
  the GCM specification's test cases, FIPS 197 appendix A.3 and C.3;
- comparison with `tests/support/reference.rs`, AES-256-GCM as the standards
  write it a byte and a bit at a time: every length, alignment and AAD length
  around the block and chunk sizes, random messages, long ones, every single-bit
  forgery, buffers next to inaccessible pages;
- block counters that carry at 2^8, 2^16 and 2^24 and that wrap at 2^32, through
  each kernel's own generators; the lengths in the last block, and the limits on
  them, at the limit and one above;
- `tests/openssl.rs`: random messages of every length to 2048 bytes and some
  longer, against the system's OpenSSL, opened through `dlopen` (OpenSSL 4.1.0
  on the build machines; skipped where there is none unless
  `AES_GCM_SIMD_OPENSSL=require`). With `--ignored` also 4 GiB of message and 4 GiB
  of associated data;
- forged messages are refused by every call without releasing plaintext, and the
  self-test notices kernels that are careless about it. `portable` refuses them in
  memory that it cannot write to, and without having decrypted anything;
- the choice of a kernel passes over one that fails its self-test, and panics if
  all do;
- `tests/residue.rs`: after building a key, sealing and opening, nothing on the
  stack differs between two keys, or between two plaintexts, but ciphertext, tags
  and addresses. Run in the builds of `scripts/x86_64_builds.sh`,
  `scripts/aarch64_linux.sh` and `scripts/linux_32_bit.sh`: `opt-level` 3 and 2.
  At 1, `"s"` and `"z"`, and with `lto = "off"` and several codegen units,
  something of the fast kernels' can be left. **It is a property of each build, not
  of the source**: a compiler, a target CPU or a profile that is not in those
  scripts has to be tried with this test (`cargo test --release --test residue`
  with the same settings);
- `tests/memcheck.rs` (`tools/memcheck.sh aes-gcm-simd`): valgrind reports no
  branch and no address made from the key or the plaintext in `aesni`,
  `aesni-avx` and `portable`. Valgrind 3.25 cannot run VAES, wide VPCLMULQDQ
  or AVX-512.

A reviewer also ran every kernel, those that valgrind cannot run included, one
instruction at a time with pairs of keys and plaintexts, on Zen 5 and for AArch64
in QEMU: the same instructions in the same order at the same addresses, and no
conditional jump on a flag that differed. That program is not in this repository.

Scripts, for a build machine: `scripts/x86_64_builds.sh` (the residue test and
`stack_moves.sh` in 35 builds), `scripts/stack_moves.sh` (no wide vector moved
to the stack at an address that may cross a page), `scripts/old_x86_cpus.sh`
(CPUs that lack what a kernel needs, in QEMU), `scripts/aarch64_linux.sh` (the
NEON kernels and the portable one for AArch64 Linux, in QEMU),
`scripts/linux_32_bit.sh` (32-bit x86, and ARMv7 in QEMU),
`scripts/no_c_toolchain.sh` (built and tested with no C toolchain in reach),
`scripts/extract_vectors.py` (makes `tests/data/`). Under Miri run
`every_route_on_exact_allocations` (its documentation has the commands).

What was run and what was not, for the state of this commit, is in its commit
message.

What rests on the processor: that AES rounds, carry-less products and
multiplications take the same time for all operands. AArch64 from Armv8.4 on has a
mode for that (`PSTATE.DIT`), and Intel from Ice Lake on another (DOITM). This
crate switches on neither.

## Requirements

Rust 1.92 (the workspace's minimum); x86-64, x86 with SSE2 or AArch64 for the
fast kernels; the portable kernel builds anywhere.

## Origin and licence

The fast kernels, the self-test, the tests and the scripts come from the owner's
own wavey-rt (`wip/cipher-stack`, e054991) and the crate made from it (24ecc18),
MIT. The portable kernel is new. `tests/data/`: see `tests/data/SOURCES.md`.
