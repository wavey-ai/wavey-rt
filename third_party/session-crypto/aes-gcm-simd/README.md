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
  it. The kernels with AES instructions decrypt while they hash, so a buffer
  holds plaintext for the duration of a call that then fails; those without
  (`portable` and the four `bitsliced-*`) check the tag first and write no
  plaintext at all for a forgery.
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
| `bitsliced-avx2-pclmulqdq` | x86-64 with AVX2 and PCLMULQDQ | yes, after all of the above |
| `bitsliced-avx2` | x86-64 with AVX2 | yes |
| `bitsliced-ssse3-pclmulqdq` | x86-64 with SSSE3 and PCLMULQDQ | yes |
| `bitsliced-ssse3` | x86-64 with SSSE3 | yes |
| `portable` | nothing | yes, last |

The kernels from `bitsliced-avx2-pclmulqdq` on use no AES instruction: they are
for processors without one, and for virtual machines that hide it. Where the
processor has AES-NI they are used only if asked for by name, or if every kernel
with AES fails its self-test.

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

### The kernels without AES instructions

`portable` and the four `bitsliced-*` kernels, written for this crate, from the
standards and these papers:

- AES in bitsliced form, eight blocks at a time (sixteen in `bitsliced-avx2`), after Käsper and Schwabe,
  "Faster and Timing-Attack Resistant AES-GCM" (CHES 2009), with the
  "fixslicing" of Adomnicai and Peyrin, "Fixslicing AES-like Ciphers" (TCHES
  2021/1), so that ShiftRows costs nothing; the S-box is the circuit of 115 gates
  of Boyar and Peralta, "A new combinational logic minimization technique with
  applications to cryptology" (SEA 2010, IACR ePrint 2009/191), checked here
  against the S-box computed from its definition for all 256 bytes. In
  `portable` the planes are SSE2 registers on x86-64 and x86, NEON registers on
  AArch64, 128-bit integers on other processors with 64 bits and four 32-bit
  integers on those with 32. The `bitsliced-ssse3` kernels move the bytes of a
  plane with one `PSHUFB` where SSE2 takes three or four instructions; the
  `bitsliced-avx2` kernels hold 16 blocks in 256-bit planes, blocks 0 to 7 in the
  lower half and 8 to 15 in the upper one, and use eight blocks only for the end
  of a message (and for all of it up to 112 bytes).
- GHASH with Karatsuba and one reduction for every eight blocks, and products in
  one of three ways. With integer multiplications, the "multiplication with
  holes" of Thomas Pornin ("Constant-Time Mul", BearSSL documentation): 32 by 32
  bits in four classes, two at a time in SSE2 registers, on x86-64 and x86, and one
  at a time on other processors with 32 bits; 64 by 64 bits in five classes on
  other processors with 64 bits. Or on AArch64 with NEON's carry-less products of
  bytes, after Câmara, Gouvêa, López and Dahab, "Fast Software Polynomial
  Multiplication on ARM Processors Using the NEON Engine" (MoCrySEN 2013).
  `bitsliced-avx2` takes the integer products four at a time in AVX2 registers;
  the two `-pclmulqdq` kernels use the processor's carry-less product, which
  some processors and virtual machines have without AES-NI.
- All five share the key (its round keys in bitsliced form, about 2 KiB), the
  code that makes counter blocks, hashes and checks the tag, and the order:
  the tag before any plaintext is written.
- Key setup has no use for eight blocks at a time: each word of the key schedule
  depends on the one before it, and the hash key is one block. Where there is an
  instruction that looks bytes up in a register (`PSHUFB` in the `bitsliced-*`
  kernels, `TBL` in `portable` on AArch64), both are computed a block at a time and
  side by side, with the S-box as a table that is loaded into registers whole; every
  byte is looked up in all 256 entries, so that no address depends on it. (Such
  instructions for AES are the idea of Hamburg, "Accelerating AES with Vector
  Permute Instructions", CHES 2009.) Elsewhere `portable` uses the circuit. Of the
  powers of the hash key, H^2, H^4, H^6 and H^8 are squares, which only move bits
  apart; H^3, H^5 and H^7 are products, with PCLMULQDQ in the two `-pclmulqdq`
  kernels.
- All functions of the two `bitsliced-avx2` kernels that are compiled with AVX2,
  those of key setup included, align their frame to 32 bytes (one local of that
  alignment makes the compiler do it), so that no 256-bit value on the stack lies
  across two pages; `scripts/stack_moves.sh` looks at them, and at the key setup of
  the kernels with AES instructions, where the compiler keeps them as functions of
  their own (in 34 of the 35 builds below).

No address and no branch depends on a secret; this relies on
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

These counts are from before the x86-64 kernels loaded a header in pieces (next
section), which adds one instruction to a call, and up to six with
`vaes-vpclmulqdq-avx512`.

### A header written just before the call

Associated data is mostly a header that the caller has only just written. A
processor passes a store that is still on its way to the cache on to a later load
only if that one store covers all of the load. Otherwise the load waits, and with a
small packet everything else soon waits for it. So the kernels with AES for x86-64
and x86 load associated data eight bytes at a time (`vaes-vpclmulqdq-avx512`: if it
is 16 or 24 bytes long; other lengths take one masked load, and none if it is
empty). It takes both sides: **write the header in words of eight bytes, or copy it in
one piece; do not write it field by field, nor change a byte of it afterwards, right
before the call.**

Cycles per call on Zen 5 (EPYC 9845), one call after another on 64 datagrams in
turn, 24 bytes of associated data; the median of eight builds (thin and full LTO, 1
and 16 codegen units, x86-64 and `target-cpu=native`; each the median of 11 runs)
and the range of the eight. "Before" is a header written field by field, copied and
changed in one byte, as wavey-rt did at 7aaa962, and one load of 16 bytes or more;
"after" is words and loads of eight bytes.

| before → after | 160 bytes | 1316 bytes |
|---|---|---|
| `vaes-vpclmulqdq-avx512`, seal | 164 (163..166) → 82 (80..83) | 409 (406..412) → 325 (322..328) |
| `vaes-vpclmulqdq-avx512`, open | 82 (81..83) → 65 (63..73) | 304 (295..311) → 284 (273..295) |
| `vaes-vpclmulqdq-avx2`, seal | 235 (232..238) → 158 (154..161) | 593 (590..595) → 523 (521..525) |
| `vaes-vpclmulqdq-avx2`, open | 154 (150..156) → 117 (114..120) | 490 (487..494) → 475 (471..476) |
| `aesni`, seal | 269 (266..272) → 193 (189..196) | 981 (968..992) → 911 (898..924) |
| `aesni`, open | 170 (167..174) → 148 (143..154) | 871 (854..885) → 859 (842..872) |

With a header that was written long before, the loads of eight bytes gain nothing and
cost little: over eight builds (four of them with shuffled functions) the median
difference was between 1 cycle less and 2 more for each kind of call of the two
`vaes-vpclmulqdq` kernels with 160 or 1316 bytes and a header of 16 or 24, and in no
single build more than 3 more.
Between other work, which the processor goes on with while the load waits, the gain is
smaller: 18 to 23 cycles for a seal, but none for the AVX-512 seal of 160 bytes (60
before and 63 after, 55 to 69 in single builds), and none that could be measured for
an open.

**In a whole wavey-rt engine the gain is 1 to 3% of the cycles for sending, and all of
it comes from the caller's half**, the header in words. With 512 sessions, eight
builds, 12 runs each, median and range of the builds:

| cycles per datagram sent | 160 bytes | 1316 bytes |
|---|---|---|
| header field by field, this crate at a479b62 | 1392 (1306..1427) | 1693 (1593..1746) |
| header in words, this crate at a479b62 | 1343 (1275..1379) | 1643 (1565..1724) |
| header in words, loads of eight bytes | 1366 (1283..1385) | 1665 (1569..1702) |

The last line is lower than the first in seven of the eight builds, for either size, and
than the second in three and four of them: between those two the layout of the code
decides, by up to 100 cycles either way. Receiving did not become cheaper: from the
first line to the last the median of twelve builds was 19 cycles more of 1718 with 160
bytes and 18 more of 2542 with 1316, in single builds between 202 less and 142 more.

The portable kernel against RustCrypto `aes-gcm` 0.11 with its portable code (`--cfg
aes_backend="soft" --cfg polyval_backend="soft"`), in place, built in a throw-away
folder on the build machine; it is not a dependency of anything here. **Measured
at e91f511**, before the `bitsliced-*` kernels, and not again for the other columns
of the table. What has changed in `portable` since, in the two that were counted
again, with another harness (which gives 6221 where the table has 6209):

| `portable`, e91f511 → now | x86-64 | AArch64 (QEMU) |
|---|---|---|
| seal, 0 bytes | 6221 → 6262 | 3716 → 3706 |
| seal, 16 bytes | 6321 → 6344 | 3889 → 3861 |
| seal, 48 bytes | 7160 → 7095 | 4219 → 4099 |
| seal, 1316 bytes | 84906 → 82256 | 46229 → 42616 |
| open, 0 bytes | 6232 → 6266 | 3732 → 3710 |
| open, 1316 bytes | 85241 → 82254 | 46334 → 42618 |
| refused, 0 bytes | 6237 → 6265 | 3733 → 3703 |
| refused, 1316 bytes | 38925 → 39095 | 15947 → 15321 |
| key set-up and drop | 22945 → 11738 | 12862 → 4409 |

**On x86-64 it is not cheaper everywhere**: messages of 0 and 16 bytes, and
refused ones, take 0.2 to 0.7 percent more instructions than at e91f511. In cycles
sealing 0 and 16 bytes is nevertheless faster (1788 instead of 1894, and 1868
instead of 1985: Zen 5, as below); refused messages were not timed.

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
cost more on all four**; the counts of today are below RustCrypto's on x86-64 and
AArch64, and the two 32-bit columns were not counted again.

Where RustCrypto finds AES-NI by itself, this crate's fast kernels need fewer
instructions on x86-64, but for a key set-up (481 there, 1494 to 1936 here at
e91f511; since then 1036 to 1491 fewer, by kernel, and fewer cycles than there: see below) and for
long refused messages with the kernels without VPCLMULQDQ (`aesni-avx` and `aesni` at
1316 bytes: 3513 there, 4943 and 5458 here; `vaes-avx2` at 64 KiB). The fast kernels
decrypt those, and overwrite the plaintext before the call returns; RustCrypto
verifies first. On 32-bit x86 `aesni-avx` needs fewer for packets
(1316 bytes: 7388 there, 6790 here) and more for long messages (64 KiB: 266397
there, 337453 here) and refused ones (4791 there, 9675 here).

### Without AES instructions, and a new key

Cycles per call on a dedicated Linode with AMD Zen 5 (8 CPUs), 25 December 2026:
medians of 12 rounds, the rounds interleaved, each from fresh copies of the
programs in four code layouts. The ranges lay within 2 % of the medians in 40 of the
49 cells and within 9 % in all but two, for one slow round each (`portable` at e91f511
at 1448 bytes, up to 32321, and `bitsliced-avx2-pclmulqdq` at 1316, up to 10664).
The kernels are forced by name; the build is the release profile for any x86-64
(`portable` at e91f511 as well); 24 bytes of associated data, from one buffer into
another. Blood is `std.crypto` of blood-std
559b4d3, built as the three-way benchmark of that day builds it for a processor
without AES instructions: for x86-64-v3, so with AVX2, and without AES and
carry-less products. RustCrypto is `aes-gcm` 0.11.1 with its software backends;
its column was measured earlier that day on the same machine, in 10 rounds.

| seal, bytes | RustCrypto | Blood | `bitsliced-avx2-pclmulqdq` | `bitsliced-avx2` | `bitsliced-ssse3-pclmulqdq` | `bitsliced-ssse3` | `portable` | `portable` at e91f511 |
|---|---|---|---|---|---|---|---|---|
| 48 | 6319 | 2528 | 1545 | 1858 | 1525 | 1941 | 1992 | 2152 |
| 188 | 11013 | 4154 | 1668 | 2248 | 2883 | 3903 | 4088 | 4350 |
| 512 | 15474 | 7231 | 4351 | 5679 | 6795 | 9087 | 9603 | 10168 |
| 1316 | 39375 | 13794 | 8690 | 11674 | 14810 | 20254 | 21439 | 22577 |
| 1448 | 42691 | 14195 | 8823 | 12013 | 16141 | 22087 | 23380 | 24658 |
| open, 1316 | 39388 | 13797 | 8717 | 11719 | 14815 | 20307 | 21468 | 22893 |
| new key and seal, 48 | 9030 | 5203 | 2829 | 3368 | 2885 | 3854 | 5341 | 8319 |
| instructions, seal 1316 | 190781 | 39796 | 24650 | 36938 | 46195 | 76791 | 82265 | 84921 |

Open costs as much as seal, within 2 percent, with each of these kernels at every size
measured (48, 188, 512, 1316 and 1448 bytes). What Blood is compared with is
`bitsliced-avx2`, which uses no carry-less product either: 0.54 to 0.85 of Blood's cycles for
seal and open, 0.65 for a new key and a seal. `portable`, which uses SSE2 only,
takes 1.33 to 1.65 times as much as Blood's AVX2 build from 512 bytes on, and 1.03
times as much for a new key and a seal.

**These are ratios on Zen 5.** On the 32-core Zen 3 build machine, which is shared
and gives no timing that would count as a result, runs for orientation had
`bitsliced-avx2` ahead of Blood up to 188 bytes and for a new key and a seal (0.70 to
0.88 of its cycles), but between 0.97 and 1.24 from 512 bytes on, by how busy the
machine was: **no margin over Blood was shown there**.
`bitsliced-avx2-pclmulqdq` was ahead at every size tried (0.46 to 0.84). Blood as it is
built needs AVX2; on a processor without it, where the SSSE3 kernels and `portable`
run, Blood was not built and not measured. No Intel processor, no ARM board and no
processor with SSSE3 but without AVX2 was measured: on AArch64 `portable` is the
kernel without AES instructions (NEON), and only its instructions under QEMU were
counted.

With AES instructions, built for this processor (`-C target-cpu=native`), a new key
and a 48-byte seal, medians of 12 rounds and their ranges:

| | RustCrypto | e91f511 | this commit |
|---|---|---|---|
| `vaes-vpclmulqdq-avx512` | 505 (498 to 528) | 1051 (1045 to 1064) | 442 (439 to 449) |
| `vaes-vpclmulqdq-avx2` |  | 1040 (1027 to 1078) | 477 (473 to 494) |
| `vaes-avx2` |  | 960 (958 to 1001) | 454 (446 to 462) |
| `aesni-avx` |  | 962 (955 to 972) | 452 (447 to 472) |
| `aesni` |  | 958 (955 to 983) | 454 (447 to 463) |

The round keys come from `AESKEYGENASSIST` (as in Gueron's white paper on AES-NI)
instead of the S-box circuit; four of the eight powers of the hash key are squares (two
carry-less products each, without the mixed ones), and the 16 and 20 powers of the two
`vaes-vpclmulqdq` kernels come from products of two and four lanes at once. Only what a
kernel's setup can have put on the stack is overwritten (1 KiB, not 16 KiB). In the
build measured, sealing and opening are the same machine code as at e91f511 in each of
these five kernels, but for addresses. `neon-aes` takes 2 instructions more for a seal
or an open than at e91f511 (QEMU), and 1492 instead of 2561 for a key set-up and drop.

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
  something of the kernels' with AES instructions can be left. Those without
  overwrite the stack that they used, and nothing of theirs was found there at any
  of these levels (x86-64; `tools/check.sh` looks at `"s"` and `"z"`, a kernel at a time). **It is a property of each build, not
  of the source**: a compiler, a target CPU or a profile that is not in those
  scripts has to be tried with this test (`cargo test --release --test residue`
  with the same settings);
- `tests/memcheck.rs` (`tools/memcheck.sh aes-gcm-simd`): valgrind reports no
  branch and no address made from the key or the plaintext in `aesni`,
  `aesni-avx`, the four `bitsliced-*` kernels and `portable`. Valgrind 3.25
  cannot run VAES, wide VPCLMULQDQ or AVX-512.

A reviewer also ran every kernel, those that valgrind cannot run included, one
instruction at a time with pairs of keys and plaintexts, on Zen 5 and for AArch64
in QEMU: the same instructions in the same order at the same addresses, and no
conditional jump on a flag that differed. That program is not in this repository,
and the `bitsliced-*` kernels, which came later, were not run through it.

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
MIT. The portable and the `bitsliced-*` kernels are new. `tests/data/`: see `tests/data/SOURCES.md`.
