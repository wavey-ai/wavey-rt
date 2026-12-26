# ml-dsa-simd

ML-DSA-65 (FIPS 204): keys, signatures and verification. **Not audited.**

Written from the standard, with the owner's
[ml-dsa-blood](https://github.com/wavey-ai/ml-dsa-blood) as the starting point. No code of
other libraries is in it. Two techniques in `src/ring.rs` are not from the standard:

- the modular multiplication: G. Seiler, "Faster AVX2 optimized NTT multiplication for
  Ring-LWE lattice cryptography", 2018;
- the reduction of a number of 32 bits, in which 2^23 stands for q: `reduce32` in the
  [reference implementation](https://github.com/pq-crystals/dilithium) of
  CRYSTALS-Dilithium, from which ml-dsa-blood has it.

```rust
let key = SigningKey::generate()?;                   // or from_seed, from_expanded
let signature = key.sign(message, b"what it is for")?;
let public = VerifyingKey::from_bytes(key.verifying_key().as_bytes());
assert!(public.verify(message, &signature, b"what it is for"));
```

- `sign` is hedged, with random bytes of the operating system. `sign_deterministic`
  and `sign_with_randomness` are there for tests and for who needs them.
- Contexts of up to 255 bytes. A longer one is an error for the signer, and no
  signature is valid for it.
- `verify` takes a signature of any length and says yes or no. It never panics.
- `from_expanded` takes a private key only if everything in it follows from its
  parts; the standard does not ask for that. Only the 32 bytes of `K` cannot be
  checked.
- A `VerifyingKey` is about 40 kB, on the heap: it holds the expanded matrix, so that
  only the first use of a key costs that.

Not here: the other parameter sets, ML-DSA-44 and ML-DSA-87; the pre-hashed variant,
HashML-DSA; and the standard's internal functions.

## How it is written

There are no intrinsics. The loops go over rows of 16 numbers, and the compiler makes
vector code of them: on x86-64 twice, for every processor and for AVX2, with one
`unsafe` call in `src/ring.rs` that chooses. Most of the time goes to SHAKE, which is
`keccak-simd`'s.

There is no code for AVX-512 on purpose: valgrind cannot run it, so `tests/memcheck.rs`
could say nothing about it. That is so if the compiler is not told to use it. With
`-C target-cpu=native` on a processor that has AVX-512, or with `x86-64-v4`, it makes
AVX-512 code of the same loops, and memcheck stops at the first such instruction. Do not
build it like that, or look at the compiled code in another way, as below.

**Constant time.** No branch, index or division depends on a secret in the source.
Masks go through `black_box`, so that the compiler does not make branches of them. What
is made public on purpose is marked and explained where it happens: the public key,
which attempts at signing fail, the challenge of each, which half-bytes the sampler of
the private key passes over, and the finished signature.

**Secrets** are wiped when dropped, and 48 kB of the stack after each call that handles
them, which is more than these need. That holds for optimised builds; a build with
`opt-level = 0` needs more, and leaves words there that depend on secrets. The registers
are wiped too, on x86-64 and AArch64.

## What is checked

| | |
|---|---|
| NIST ACVP, all groups for this size | key generation 25, verification 60, signing 56 of 360 here; the 360 passed on 26 December 2026 |
| Wycheproof | verification 210, signing 105 and 78 |
| C2SP CCTV | the hash of 10,000 keys and signatures, and of the rounding of every number modulo q |
| OpenSSL 3.5 or later | the same keys and signatures, each verified by the other: `tests/openssl.rs`, which says so if it finds no OpenSSL |
| The transform | on all 256 powers of X against the definition, and with the largest inputs |
| `z` too large and nothing else wrong | signatures on both sides of the bound |
| Wrong bits | each of a signature, one in each byte of a public key, several in each byte of an expanded one |
| Random bytes | 32 are asked for, and all of them used, for a key and for a signature; without them there is an error |
| The samplers | against a simple version, with limits that make them need many more blocks than real seeds do |
| Branches and addresses | valgrind, with and without AVX2: `tests/memcheck.rs` |
| Divisions | none in the compiled code, x86-64 and AArch64 |
| What is left on the stack and in registers | nothing made from a secret, but for what is public, and no call goes deeper than what it wipes: `tests/residue.rs`, x86-64 and AArch64 |

The vectors of NIST and Wycheproof run a second time without AVX2, and so do the tests of
the arithmetic. All of it is run with the pinned compiler, and with Rust 1.92, the oldest
that is allowed.

On 25 December 2026, with a tool that is not in this repository, every instruction and
every address was recorded while keys were made, read, refused and written, and while
messages were signed, and compared between secrets: 15 builds on x86-64, three of them
with AVX-512, and one on AArch64 (Apple M4). They differ only in what is public: how many
attempts at signing there were and, in one build, how the hint was written. Left out of
that record are the samplers and the writing of the hint, whose branches are public, and
the indices of AVX-512's gather and scatter instructions. Since then the samplers of the
matrix and of the private key, the loop of the transform and the way in which the hash of
the message is handed on have changed (26 December 2026). Valgrind and the tests above were
run again, that comparison was not.

Not checked: the timing itself, but for measurements on busy machines that say little; the
compiled code for processors other than x86-64 and AArch64; valgrind on AArch64; faults
and power analysis, against which there is nothing but the hedged signature; CCTV's hash
of 60 million keys.

## Speed

Measured on 26 December 2026 at commit `c38ffee`, against libcrux-ml-dsa 0.0.13, fips204
0.5.2 and ml-dsa-blood 0.1.0. Cycles in user mode for one operation, with the least and the
most in brackets: medians of 21 rounds on a Zen 5 (EPYC 9845) that was hired for this alone;
the programs for the three post-quantum crates ran side by side there, each on a core of its
own. In a round the libraries take turns on one core, and each round has fresh processes and
the functions of each program in another order in memory. All get the same inputs, without
random numbers, and every output is compared with the right one.

The crate has changed once since that commit, in how the hash of the message is handed on.
That took no time that could be measured: in 19 rounds on the same Zen 5 the version before
it needed 0.999 to 1.008 times the cycles (the medians of the ten rows here and below).

The programs are built with the pinned compiler and thin LTO for any x86-64 processor (the
Blood package for x86-64-v3, by Blood 0.0.22), and the libraries choose their kernels when
they run. The measuring program is not in this repository, since it needs the other
libraries.

| | ml-dsa-simd | libcrux-ml-dsa | fips204 | ml-dsa-blood |
|---|---|---|---|---|
| make a key, and both as bytes | 134,407 (131,635 to 145,826) | 230,333 (229,689 to 236,420) | 918,349 (912,528 to 924,687) | 320,116 (316,462 to 321,678) |
| sign, key in bytes | 400,082 (394,350 to 460,073) | 522,696 (520,608 to 584,087) | 2,344,196 (2,337,353 to 2,357,118) | 1,117,974 (1,115,948 to 1,124,014) |
| sign, key kept ready | 267,743 (263,678 to 316,378) | 522,151 (519,565 to 582,891) | 2,212,046 (2,207,289 to 2,223,435) | 1,118,637 (1,117,042 to 1,124,172) |
| verify, key in bytes | 94,482 (93,938 to 97,318) | 232,382 (231,319 to 248,241) | 530,371 (528,782 to 534,751) | 242,741 (241,858 to 243,673) |
| verify, key kept ready | 32,027 (31,638 to 36,875) | 232,369 (231,415 to 248,681) | 456,934 (455,526 to 458,627) | 242,725 (241,936 to 244,208) |

On a Zen 3 (EPYC 7713), also with AVX2, 24 rounds, at commit `5b1abee`. That machine was
shared and busy, so its cycles are only an indication: the least and the most of a number
are up to 1.8 times apart. The instructions hardly vary. Medians, cycles / instructions:

| | ml-dsa-simd | libcrux-ml-dsa | fips204 | ml-dsa-blood |
|---|---|---|---|---|
| make a key, and both as bytes | 219,987 / 772,948 | 261,415 / 631,738 | 1,127,021 / 3,898,742 | 355,946 / 1,352,121 |
| sign, key in bytes | 605,496 / 2,007,573 | 639,061 / 1,808,919 | 3,110,286 / 9,480,807 | 1,415,772 / 5,803,575 |
| sign, key kept ready | 382,266 / 1,310,120 | 614,768 / 1,808,491 | 2,941,536 / 8,951,334 | 1,398,943 / 5,804,419 |
| verify, key in bytes | 159,482 / 561,323 | 265,793 / 657,925 | 681,511 / 2,497,902 | 295,135 / 1,261,115 |
| verify, key kept ready | 40,794 / 142,269 | 266,001 / 657,693 | 585,252 / 2,171,485 | 296,060 / 1,261,074 |

With `target-cpu=native` there:

| | ml-dsa-simd | libcrux-ml-dsa | fips204 | ml-dsa-blood |
|---|---|---|---|---|
| make a key, and both as bytes | 227,401 / 765,363 | 180,295 / 529,299 | 778,880 / 2,488,745 | 348,054 / 1,348,204 |
| sign, key in bytes | 612,013 / 1,976,214 | 486,064 / 1,586,841 | 2,221,115 / 6,109,506 | 1,365,417 / 5,730,695 |
| sign, key kept ready | 387,768 / 1,285,306 | 478,757 / 1,586,414 | 2,120,223 / 5,816,866 | 1,350,174 / 5,731,519 |
| verify, key in bytes | 157,256 / 548,937 | 172,310 / 536,463 | 500,015 / 1,755,081 | 289,465 / 1,257,094 |
| verify, key kept ready | 40,067 / 135,347 | 172,434 / 536,232 | 438,803 / 1,562,671 | 286,973 / 1,257,051 |

**With `target-cpu=native` on Zen 3, libcrux-ml-dsa is faster than this crate at two
things**: it takes 20% fewer cycles to make a key, and 20% fewer to sign with a key in
bytes. It was ahead in all 24 rounds of both. In two other runs on that machine it was 22 to
28% and 20 to 22%. The flag saves this crate next to nothing there, and libcrux-ml-dsa a
quarter to a third of its cycles.

Without the flag libcrux-ml-dsa also takes fewer instructions for these two. In cycles this
crate was ahead by 3% at signing with a key in bytes in this run, which is less than the
numbers vary, and behind by 2 to 3% in an earlier one, when the machine was busier.

Reading the bytes of a private key takes this crate as long as making a key, since it makes
the public key again to check them (see below). Who keeps the key saves that.

What is not the same work:

* Signing is deterministic, of 64 bytes, with one key and the same 64 messages for all, so
  that all have the same number of failed attempts.
* Reading a private key, this crate makes the public key again and refuses a key whose parts
  do not fit each other. The others do not. That is in "sign, key in bytes".
* "Kept ready" is the best form that a library has for a key that is used again. This crate
  keeps the key decoded and its matrix; the others make the matrix again for each operation.
* This crate wipes the private key, its working memory, the stack below it and the registers.
  fips204 wipes keys, hash states and some of the stack, ml-dsa-blood its working memory.
  libcrux-ml-dsa has no code that wipes anything.

With `target-cpu=native` on the same Zen 5, which this crate should not be built with (see
above):

| | ml-dsa-simd | libcrux-ml-dsa | fips204 | ml-dsa-blood |
|---|---|---|---|---|
| make a key, and both as bytes | 122,310 (120,066 to 125,334) | 131,787 (131,416 to 135,016) | 759,440 (753,845 to 766,599) | 323,079 (319,812 to 330,627) |
| sign, key in bytes | 329,901 (327,365 to 333,324) | 362,879 (361,158 to 423,637) | 1,853,138 (1,848,444 to 1,877,486) | 1,146,037 (1,141,430 to 1,159,736) |
| sign, key kept ready | 210,491 (208,594 to 273,084) | 363,316 (360,295 to 423,536) | 1,769,449 (1,763,884 to 1,795,545) | 1,146,692 (1,142,892 to 1,162,313) |
| verify, key in bytes | 87,908 (87,615 to 88,774) | 126,565 (125,981 to 132,218) | 503,646 (502,162 to 507,222) | 249,206 (247,815 to 251,325) |
| verify, key kept ready | 25,042 (24,930 to 30,150) | 126,384 (125,638 to 132,155) | 451,941 (450,323 to 454,578) | 249,016 (248,456 to 251,258) |

## Faults that others had

| | What it was | Here |
|---|---|---|
| RUSTSEC-2025-0144 | a division by secrets when rounding | none; the replacement is tested for every number |
| RUSTSEC-2026-0426, -0707, -0710 | the compiler made branches of masks | `black_box`, and valgrind |
| RUSTSEC-2026-0076 | a hint with a count beyond the end panicked | refused |
| GHSA-5x2r-hc65-25f9 | a hint with an index twice was taken | refused |
| RUSTSEC-2026-0077, -0586, -0593 | the size of `z` was not checked as it should be | both sides of the bound are tested |
| RUSTSEC-2026-0125, GHSA-h37v-hp6w-2pp8 | `UseHint` was wrong where the low bits are zero | every number is tested |
| RUSTSEC-2026-0126, -0682 | the inverse transform got numbers that were too large | it reduces them itself; tested with the largest |
| RUSTSEC-2026-0657 | a context that is too long gave memory that was not initialised | an error |
