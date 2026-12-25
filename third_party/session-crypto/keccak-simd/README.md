# keccak-simd

SHA3-256, SHA3-512, SHAKE128 and SHAKE256 (FIPS 202): one input at a time, or
several of equal length at once, as the samplers of ML-KEM and ML-DSA need them.
**Not audited.** Nobody outside has looked at this code.

Written from FIPS 202. The rotation offsets, the lane that pi moves and the round
constants are computed by the standard's algorithms when it is compiled; the
kernels take them from there.

Whole bytes only. No SHA3-224, SHA3-384, cSHAKE or KMAC.

## Kernels

Every kernel is the same 24 rounds, on 25 values of a type that holds one lane of
each state it permutes, and says what five operations are for its type. The round is
written in two forms, both in `src/kernels/mod.rs` and both made of `plane!`:

- `round!`, which all the vector kernels use (AVX2, AVX-512, NEON);
- `round_with_parity!`, which the two scalar kernels use. It carries the parity of the
  columns over to the next round. This is what runs for single inputs, and for a state
  that is left over, on every processor without AVX-512.

An audit has to read both.

| Kernel | States | Instructions |
|---|---|---|
| scalar | 1 | general registers |
| scalar, BMI | 1 | the same, compiled with `andn` and `rorx` (x86-64 with BMI1 and BMI2) |
| AVX2 | 4 | 256-bit; rotations by two shifts and an or, by 8 and 56 bits with `vpshufb` |
| AVX-512 | 8, 4, 2 | 512, 256 and 128-bit (F and VL); `vprolq`, and `vpternlogq` for chi (`0xD2`) and for the parity of three lanes (`0x96`) |
| NEON with SHA-3 | 2 | Armv8.2 FEAT_SHA3: `eor3`, `rax1`, `xar`, `bcax` |

Which ones the processor has is found out once, with the standard library's
feature detection (which also asks the system whether it saves the registers),
and is no secret. `N` states are taken in groups of the widest kernel; the rest
goes to whatever is cheapest, sometimes a wider kernel with lanes of zeroes,
which are made in registers (each kernel is compiled for each number of states
it may be given). As measured on the build machines:

- AVX-512 F and VL: groups of 8; of what is left, 5 to 7 also go to the 8-wide
  kernel, 3 or 4 to the 4-wide, 1 or 2 to the 2-wide.
- AVX2: groups of 4; 2 or 3 left also go to the 4-wide kernel, 1 to the scalar
  one (with BMI if the processor has it).
- AArch64 with FEAT_SHA3: pairs; 1 left goes to the scalar kernel. Not timed: the
  only AArch64 machine is shared, and takes no measurements.
- Anything else: the scalar kernel.

A lone state goes into a 128-bit register of AVX-512 rather than into general
registers because that was faster on Zen 5 (about 240 against 300 ns, indicative),
with one of its two lanes unused.

The scalar kernels compute the parity of the columns for the next round while
each lane is made, in a register (`round_with_parity!`): 3% fewer instructions
on x86-64 (354 instead of 364 in the loop with BMI, 494 instead of 509 without),
none fewer on AArch64 (299 instead of 297). Timed against each other on Zen 3,
in one job, five runs of each in turn, the two were level (5,548 against 5,583 ns
for SHA3-256 of 1184 bytes, 663 against 653 for SHA3-512 of 33; the machine was
so busy that both were 50% slower than in the table below). The vector kernels
do not, because with `vpternlogq` the parity is two instructions a column anyway
and carrying it cost AVX-512 6 instructions a loop. This is an old idea in Keccak
software; it was written here from the definition of theta, and no paper is at
hand for it.

A kernel for five states on AVX2, four in vectors and one in general registers
in the same stream of instructions (the idea of Becker and Kannwischer, "Hybrid
scalar/vector implementations of Keccak and SPHINCS+ on AArch64", TCHES 2022),
was no faster on Zen 3 than four and then one (about 1,370 ns against 760 and
400 to 600, indicative): its loop had 822 instructions, 267 of them to or from
the stack, as 16 vector and 16 general registers do not hold both. It was taken
out.

Absorbing and squeezing stay lane by lane, but whole words are copied as words.
A version that transposed 8 by 8 or 4 by 4 words in vector registers and stored
whole vectors was slower on both machines (stores across cache lines into the
504-byte blocks of ML-KEM are the likely reason, not confirmed) and was taken out.

## Secrets

- No kernel has a branch or an address that depends on the states: their only
  branches are the round counter and bounds checks of public indices, as read in
  the compiled code of every kernel on x86-64 (scalar, BMI, AVX2, AVX-512 ×2, ×4,
  ×8, all instantiations) and on AArch64 (scalar, NEON); no division.
- valgrind finds nothing in the scalar, BMI and AVX2 kernels (`tests/memcheck.rs`,
  and `memcheck_every_set` in the library, which runs each set of kernels;
  `tools/memcheck.sh` runs both). valgrind 3.25 has no AVX-512. NEON was not run
  under valgrind (no AArch64 Linux machine).
- AVX-512: the compiled kernels were read, see above; and in a review the library was run
  one instruction at a time, outside this repository, with four different secrets, in
  four builds on Zen 5 (thin LTO, none, x86-64-v4, and Rust 1.92 for that processor
  with fat LTO). All took the same instructions and the same addresses, about 0.5
  million instructions each.
- Built for a processor with AVX-512 (`-C target-cpu`), the copying in and out of
  states has gather and scatter instructions. Their indices are multiples of a
  counter, or constants, and not secret.
- Stack: every operation runs as a whole, copying included, in a frame below its
  caller's, and what it needed is wiped once at its end: 4,096 bytes after
  permutations of several states, 2,048 after those of one, 1,024 and 256 after
  copying only. The deepest kernel, AVX-512 ×8, has a frame of 1.2 kB, and of 1.8 kB
  in a build without LTO; the functions above it have up to about 450 bytes. That does
  not grow with the number of states: arrays that do are passed by reference, and are
  the caller's.
- `tests/residue.rs` looks for what differs on the stack after the same operation on
  two secrets, and checks that no operation went further down than what it wipes. It
  tries 1 to 17 states, 24, 30, 32 and 56, with inputs shorter than a block, as long
  and longer. It finds nothing in release builds on Zen 3
  (AVX2, and the scalar kernels by themselves), Zen 5 (AVX-512) and a Mac (NEON), with
  thin LTO and without; on the first two also with `opt-level = "s"`, 2 without LTO,
  and for the machine's own processor with fat LTO; and on Zen 5 with Rust 1.92.
  `tools/check.sh` runs it with thin LTO and without.
  It says nothing about other compilers or profiles: run it with yours.
- `State::words` and `words_mut` hand out the states themselves. What a caller does with
  them is compiled into the caller, and can leave words of them in its frame; that is
  for the caller to wipe (`secret_bytes::with_clean_stack`).
- Registers: every kernel ends with zeroes in all the registers that it need not
  restore (`src/kernels/clear.rs`). Without that, a signal that comes afterwards, or a
  panic that is caught, writes nearly all of the last states to memory that nobody
  wipes, and from a whole state the input can be computed back. What remains: words of
  the output that were copied after the last permutation, and words of the input after
  `absorb` or `start` with less than a block, are still in registers when the function
  returns. A signal that comes *during* an operation saves whatever is in them then; no
  library can prevent that.

## Speed

Exact instructions for each operation, the difference of two runs under
`perf stat -e instructions:u` of `examples/speed`; "before" is the scalar code
of the first commit:

| | before | Zen 3 (AVX2) | Zen 5 (AVX-512) |
|---|---:|---:|---:|
| SHA3-512 of 33 bytes | 6,566 | 5,061 | 3,452 |
| SHA3-256 of 1184 bytes | 57,717 | 42,080 | 28,081 |
| SHAKE256 of 32 and 1088 bytes | 57,882 | 42,137 | 28,139 |
| ML-KEM matrix, 3 entries (504 bytes each) | 60,148 | 19,703 | 11,957 |
| ML-KEM matrix, 4 entries | 79,738 | 19,592 | 11,792 |
| ML-KEM matrix, 8 entries | 159,360 | 38,418 | 13,527 |
| ML-KEM noise, 4 polynomials | 26,424 | 7,250 | 4,519 |
| ML-KEM noise, 7 polynomials | 47,168 | 13,835 | 5,545 |
| ML-DSA mask, 5 polynomials (640 bytes) | 165,494 | 55,138 | 20,826 |
| ML-DSA mask, 8 polynomials | 263,647 | 62,257 | 20,931 |

Instructions in the loop of two rounds, read in the compiled code: scalar 494,
scalar BMI 354, AVX2 ×4 about 440, AVX-512 230 (×2, ×4 and ×8 alike) on x86-64;
NEON ×2 150 and scalar 299 on AArch64. Twelve times that is one permutation of
as many states as the kernel takes.

Timings are **indicative only**: shared machines, with `RB_QUIET=1` (8 cores that
no other build uses, but other work on the machine), best of two runs, nanoseconds.
"libcrux" is libcrux-sha3 0.0.13 built for x86-64-v3, as libcrux-ml-kem uses it
(its four-way functions are AVX2; built without, they are a hundred times
slower); "sha3" is the RustCrypto crate 0.10.9; OpenSSL 4.1 through EVP with a
reused context. The batches are one call at a time for OpenSSL and sha3, and four
at a time for libcrux. These crates were built in a throw-away folder on the
build machines, never in this repository.

Zen 5 (EPYC 9845, AVX-512):

| | ours | OpenSSL | sha3 | libcrux |
|---|---:|---:|---:|---:|
| SHA3-512 of 33 bytes | 263 | 278 | 314 | 273 |
| SHA3-256 of 1184 bytes | 2,221 | 2,308 | 2,790 | 2,348 |
| SHAKE256 of 32 and 1088 bytes | 2,249 | 2,330 | 3,193 | 2,420 |
| ML-KEM matrix, 3 entries | 925 | 2,438 | 3,859 | 1,256 |
| ML-KEM matrix, 4 entries | 867 | 3,248 | 5,154 | 1,267 |
| ML-KEM matrix, 8 entries | 1,070 | 6,514 | 10,257 | 2,521 |
| ML-KEM noise, 4 polynomials | 336 | 1,204 | 3,124 | 429 |
| ML-KEM noise, 8 polynomials | 415 | 2,435 | 5,704 | 860 |
| ML-DSA mask, 4 polynomials | 1,421 | 5,315 | 8,481 | 2,075 |
| ML-DSA mask, 5 polynomials | 1,648 | 6,666 | 9,440 | 4,143 |

Zen 3 (EPYC 7713, AVX2):

| | ours | OpenSSL | sha3 | libcrux |
|---|---:|---:|---:|---:|
| SHA3-512 of 33 bytes | 456 | 383 | 452 | 584 |
| SHA3-256 of 1184 bytes | 3,779 | 3,131 | 3,980 | 3,322 |
| SHAKE256 of 32 and 1088 bytes | 3,734 | 3,158 | 4,417 | 3,255 |
| ML-KEM matrix, 3 entries | 1,602 | 3,316 | 5,402 | 1,647 |
| ML-KEM matrix, 4 entries | 1,716 | 4,435 | 7,238 | 1,668 |
| ML-KEM matrix, 8 entries | 3,350 | 8,907 | 14,515 | 3,292 |
| ML-KEM noise, 4 polynomials | 629 | 1,629 | 3,696 | 568 |
| ML-KEM noise, 8 polynomials | 1,296 | 3,284 | 7,977 | 1,135 |
| ML-DSA mask, 4 polynomials | 2,765 | 7,191 | 10,718 | 2,673 |
| ML-DSA mask, 5 polynomials | 4,971 | 9,155 | 13,430 | 5,356 |

On Zen 3, OpenSSL (about 17%) and libcrux's portable code (about 12%) are faster
for a single input: the scalar kernel is the weak part there. The four-way
kernel is about level with libcrux's, which is ahead by up to 14% in some rows
(the noise of ML-KEM). These numbers were taken while the machines were busy
(load averages of 50 to 110); the same code varied by up to 40% between runs on
Zen 3. They were taken before the parity was carried, see above.

The tables for OpenSSL, sha3 and libcrux are also from before more of the stack was
wiped and the kernels cleared the registers. Against the version before, in one job,
the best of six runs of each in turn, single inputs took between 1% less and
3% more on both, which is within the noise, and batches up to 7% more on Zen 3 and up
to 10% more on Zen 5: most for the noise of ML-KEM, which is one permutation (on Zen 3 657 instead
of 613 ns for 4 polynomials, on Zen 5 440 instead of 411 for 8). The spread between
runs is about as large.

## Checks

- NIST CAVP and ACVP vectors, see `tests/vectors.rs` and `tests/data/SOURCES.md`.
- Every kernel, for each number of states it may be given and at every place
  among other states, against FIPS 202 as written (`permutation::reference`); every
  set of kernels for 1 to 25 states; batches against single inputs, also after other
  inputs and with output taken from the middle of a word.
- That the best kernels a processor has are the ones that are used.
- The same outputs as OpenSSL 4.1 (701 messages, 0 to 700 bytes, all four
  functions, 333 bytes of SHAKE output), RustCrypto sha3 0.10.9 and libcrux-sha3
  0.0.13, portable and four-way (2,844 comparisons), on Zen 3 and on Zen 5.
- `cargo test --release -p keccak-simd --lib -- --ignored --nocapture` times each
  kernel by itself.
