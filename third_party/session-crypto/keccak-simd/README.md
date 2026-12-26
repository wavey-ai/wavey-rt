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

In `round!`, the x86-64 kernels rotate the five parities of theta before any of
its xors, and add the round constant after the last plane of chi rather than the
first (`REORDERED` in `src/kernels/x86.rs`). They are the same instructions; a build
for Zen 5 (`-C target-cpu=native`) schedules them better in that order: 791
cycles against 816 for the kernel of a lone state, 794 against 817 for four, while
a build for any x86-64 stays at 767 and 768 (each kernel by itself, one program on
the Linode below). It was found by comparison with kernels written out in full,
one value after the other. NEON keeps the order it had, with `rax1`: not measured.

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
registers because that is faster on Zen 5 (767 against 865 cycles, each kernel by
itself), with one of its two lanes unused.

The x86-64 kernels, and the scalar one everywhere, are compiled for three ways
of being called. States stored by themselves, a lone state (`State<1>`) or exactly
as many as the kernel is wide (`State<2>`, `<4>`, `<8>`), get a function in which
where each lane lies is a constant (`Kernel::run_one`, `Kernel::run_whole`). Any
other group, at a stride and a place known only when it runs, gets one in which
the compiler cannot see the stride and the place again after the rounds
(`forget_place`, a `core::hint::black_box` of them, which are not secret).
Before, the compiler worked out where each of the 25 lanes goes back before the
rounds and kept it through them, in registers that the lanes need or on the
stack. The NEON kernel is called as it was: not measured. Cycles of each kernel
by itself on Zen 5 (the Linode below; the median of one program; where the
kernel is used for several numbers of states, the spread between those is up to
4%), before and now:

| Kernel, states | before | lone, or as wide as the kernel | at a stride |
|---|---:|---:|---:|
| scalar BMI, 1 | 1,081 | 865 | 898 |
| scalar, 1 | 1,249 | 1,034 | 1,065 |
| AVX-512 ×2, 1 | 882 | 767 | 775 |
| AVX-512 ×4, 4 | 893 | 768 | 803 |
| AVX-512 ×8, 8 | | 792 | 838 (stride 30) |
| AVX-512 ×8, 5 of 30 | 1,036 | | 936 |
| AVX2 ×4, 4 | 1,550 | 1,381 | 1,399 |
| Blood's `std.crypto` kernel, 1 | 871 | | |

Built for Zen 5 (`-C target-cpu=native`): AVX-512 ×2 791 and 800, ×4 793 and 821,
AVX2 ×4 815 and 834; scalar BMI 880 and 915; Blood's 870.

On Zen 3, the shared machine, with `RB_QUIET=1`, the kernels as they are now
against the commit before, three runs in turn, in which Blood's kernel took 972 to
975 cycles each time: scalar BMI for a lone state 962 to 964, and at a stride
999 to 1,008 (before: 1,201 to 1,985); AVX2 ×4 for four states at a stride of 30
1,398 in two runs and 1,971 in a busier one (before: 1,536 to 1,558), and at a
stride of 4 1,368 to 1,434 (before: 1,541 to 2,441). Earlier, before the
reordering above and with the lanes checked again after the rounds, two runs
gave AVX2 ×4 1,338 to 1,364 as wide as the kernel.

The scalar kernels compute the parity of the columns for the next round while
each lane is made, in a register (`round_with_parity!`): 3% fewer instructions
on x86-64 (354 instead of 364 in the loop with BMI, 494 instead of 509 without,
as counted when that was decided),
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
Whole words are squeezed word by word, the word of every state in turn, where they
lie next to each other, if there are two to eight states and more than 64 bytes a
call; else state by state. On Zen 5 word by word took ×0.79 to ×1.03 the cycles of
state by state for calls of 72 bytes to 8 kB (the least for eight states; more than
×1.01 only for five), and on Zen 3 ×0.91 to ×1.01 (shared, indicative). But for calls
of 16, 32 and 64 bytes it took up to ×1.75 on Zen 5, with fewer instructions: the
processor waits for loads. Why is not known; it is the size of a call that matters, not
how far apart the outputs are. For 24, 40, 48 and 56 bytes word by word would be better
as well, ×0.77 to ×0.96 for four to eight states. They stay state by state, a little
faster than they were: nothing here squeezes so few, and what the compiler makes of a
loop of at most eight words, which it unrolls, varies too much to rely on. For thirty
states word by word took 31,470 cycles against 22,588, and its frame would grow with
the number of states.

The two ways are functions of their own. A first version (431c2d6), word by word for
every size and with both ways in one function, made squeezing 16, 32 or 64 bytes from 4
to 8 states up to 1.70 times as slow as it had been, and 8 bytes from 32 states 1.66
times; an independent review found that, not the tests of its author.

What a single input costs besides the permutations is mostly wiping: 2,048 bytes of
stack after every operation on it that permutes (39 cycles on Zen 5, 70 to 87 on Zen
3), the state, and the registers. Blood's `std.crypto` wipes the buffers that hold
the state; its documentation calls clearing the registers and the compiler's spill
slots best-effort, and its source wipes no stack below. On Zen 3 (the shared
machine, three runs of 12 layouts), this crate built without the wipe after one
state, as an experiment only, took 5.5 to 7% less for SHA3-256 of 32 bytes (1,117
against 1,186 cycles in the quietest run) and 1.6 to 1.8% less for SHAKE128 of 34
bytes to 504; Blood still took 6 to 7% and 2.6 to 3.8% less than that. So the wipe
is about half of what Blood is ahead by there. The other half was not found: outside
the kernel this crate runs 122 instructions more than Blood for 32 bytes (4,818
against 4,696 without the wipe), while for 1184 bytes it runs 428 fewer in all, and
by themselves the scalar BMI kernel took 962 to 964 cycles on Zen 3 against 972 to
975 for Blood's. Wiping only 1,024 bytes after a lone state was tried:
`tests/residue.rs` then found words of the state 1,768 to 1,872 bytes down in a
build with `opt-level = "z"` on Zen 5, so it stays at 2,048. Xoring the last bit of
the padding as a whole word (the compiler makes a store of one byte of it, which is
not forwarded to the kernel's load of the word) was 0.8% faster for 32 bytes on Zen
5, not measurably so on Zen 3, and 0.8% slower for four SHAKE128 at once built for
Zen 5; it was left out.

## Secrets

- No kernel has a branch or an address that depends on the states: their only
  branches are the round counter and bounds checks of public indices, as read in
  the compiled code of every kernel on x86-64 (scalar, BMI, AVX2, AVX-512 ×2, ×4,
  ×8, all instantiations) and on AArch64 (scalar, NEON); no division. The functions
  for states stored by themselves were read so twice, by the author and in a review
  (25 December 2026, builds for any x86-64, for Zen 5 and for AArch64): one
  conditional jump each, the round counter, and no indexed address but the round
  constants', at the counter. The strided ones have 26 or 51: the counter and the
  checks of the lanes before the rounds, as they are written back without being
  checked again.
- `tests/trace.rs` has the processor run the best kernels it has one instruction
  after the other, for 1 to 9 states, single inputs, and batches squeezed both ways:
  the same instructions, addresses and flags at conditional jumps for six secrets. On
  a processor with AVX-512 that is every AVX-512 kernel; a branch on a word of the
  states planted in each of them was found (nothing else in this crate had noticed it
  in those for two and four states by themselves). It is for x86-64 Linux, and for
  builds without gather instructions, whose addresses it cannot tell.
- valgrind finds nothing in the scalar, BMI and AVX2 kernels (`tests/memcheck.rs`,
  and `memcheck_every_set` in the library, which runs each set of kernels;
  `tools/memcheck.sh` runs both). valgrind 3.25 has no AVX-512. NEON was not run
  under valgrind (no AArch64 Linux machine).
- AVX-512: `tests/trace.rs`, and the compiled kernels were read, see above. In an
  earlier review the library was also run one instruction at a time outside this
  repository, in four builds on Zen 5 (thin LTO, none, x86-64-v4, and Rust 1.92 for
  that processor with fat LTO), with the same result.
- Built for a processor with AVX-512 (`-C target-cpu`), the copying in and out of
  states has gather and scatter instructions (absorbing, and squeezing state by
  state). Their indices are multiples of a counter, or constants, and not
  secret.
- The kernels that are given a stride and a place put those on the stack, through
  `core::hint::black_box`, after the rounds (`forget_place`). They say where the
  states are, not what is in them.
- Stack: every operation runs as a whole, copying included, in a frame below its
  caller's, and what it needed is wiped once at its end: 4,096 bytes after
  permutations of several states, 2,048 after those of one, and after copying only
  256 for one state and 1,024 for several, but 2,048 for more than three in a build
  for processors with AVX2. There the compiler keeps the addresses for each state in
  the frame, for up to 25 states, and 1,024 was not enough in some builds until 26
  December 2026: seven bytes of a seed stayed (`STACK_OF_COPYING_MORE` in
  `src/permutation.rs`, with what it costs). The deepest kernel, AVX-512 ×8, has a frame of 1.2 kB, and of 1.8 kB
  in a build without LTO; the functions above it have up to about 450 bytes. After
  permutations that does not grow with the number of states: arrays that do are passed by reference, and are
  the caller's, but for one of at most eight slices (128 bytes) where words are
  squeezed word by word.
- `tests/residue.rs` looks for what differs on the stack after the same operation on
  two secrets, and checks that no operation went further down than what it wipes. It
  tries 1 to 17 states, 24, 30, 32 and 56, with inputs shorter than a block, as long
  and longer. It finds nothing in release builds on Zen 3
  (AVX2, and the scalar kernels by themselves), Zen 5 (AVX-512) and a Mac (NEON), with
  thin LTO and without; on the first two also with `opt-level = "s"`, 2 without LTO,
  and for the machine's own processor with fat LTO; and on Zen 5 with Rust 1.92.
  Built for AArch64 Linux and run under qemu-user on the Zen 5 build machine, it
  finds nothing with `-cpu max` (FEAT_SHA3) with thin LTO, without, and with
  `opt-level` `"s"` and `"z"` without LTO, and with `-cpu cortex-a53` (no FEAT_SHA3)
  with thin LTO (25 December 2026, once x18 was cleared, see below).
  `tools/check.sh` runs it with thin LTO and without.
  It says nothing about other compilers or profiles: run it with yours.
- `State::words` and `words_mut` hand out the states themselves. What a caller does with
  them is compiled into the caller, and can leave words of them in its frame; that is
  for the caller to wipe (`secret_bytes::with_clean_stack`).
- Registers: every kernel ends with zeroes in all the registers that it need not
  restore (`src/kernels/clear.rs`). Without that, a signal that comes afterwards, or a
  panic that is caught, writes nearly all of the last states to memory that nobody
  wipes, and from a whole state the input can be computed back. Until 25 December 2026
  that left out x18 on AArch64 everywhere. It belongs to the system on Apple's,
  Windows, Android and some others; elsewhere, on Linux and FreeBSD for example, the
  compiler uses it, the scalar kernel did 27 times, and under qemu-user
  `tests/residue.rs` found words of the states in the frame of a signal (test
  `registers`). It is cleared now wherever the compiler may use it: the list of the
  systems where it may not is that of rustc, compared for all of its 59 targets for
  AArch64, and where one is missing the crate does not compile. On FreeBSD the
  compiled code was read, no test was run. What
  remains: words of the output that were copied after the last permutation, and words
  of the input after `absorb` or `start` with less than a block, are still in
  registers when the function returns. A signal that comes *during* an operation saves
  whatever is in them then; no library can prevent that.

## Speed

Exact instructions for each operation, the difference of two runs under
`perf stat -e instructions:u` of `examples/speed`, built for any x86-64; "before"
is the scalar code of the first commit, "then" the commit before 25 December 2026:

| | before | Zen 3 (AVX2), then | now | Zen 5 (AVX-512), then | now |
|---|---:|---:|---:|---:|---:|
| SHA3-512 of 33 bytes | 6,566 | 5,061 | 4,949 | 3,452 | 3,271 |
| SHA3-256 of 1184 bytes | 57,717 | 42,080 | 41,107 | 28,080 | 26,492 |
| SHAKE256 of 32 and 1088 bytes | 57,882 | 42,138 | 41,163 | 28,138 | 26,550 |
| ML-KEM matrix, 3 entries (504 bytes each) | 60,148 | 19,703 | 19,681 | 11,957 | 12,258 |
| ML-KEM matrix, 4 entries | 79,738 | 19,591 | 18,612 | 11,791 | 10,841 |
| ML-KEM matrix, 8 entries | 159,360 | 38,417 | 37,986 | 13,526 | 12,096 |
| ML-KEM noise, 4 polynomials | 26,424 | 7,250 | 6,966 | 4,519 | 4,244 |
| ML-KEM noise, 7 polynomials | 47,168 | 13,835 | 13,776 | 5,544 | 5,622 |
| ML-DSA mask, 5 polynomials (640 bytes) | 165,494 | 55,137 | 55,038 | 20,826 | 20,525 |
| ML-DSA mask, 8 polynomials | 263,647 | 62,257 | 61,674 | 20,931 | 18,685 |

Groups that are not as wide as the kernel take more instructions than before on Zen
5, for `forget_place`: 3 states, which go to the kernel of four, 2.4 to 2.7% more, 7
states up to 1.4%; they took fewer cycles all the same (see "Neighbours and users").
A first version, which checked the lanes again after the rounds, took 3 to 5% more
for groups of 3, 5, 7 and 9 states on Zen 3, and up to 7.4% more on Zen 5; the
kernels now write the lanes back without that second check (`set_lanes`, unsafe: the
checks before the rounds were of the same lanes).

Instructions in the loop of two rounds, counted in the compiled code by a script (25
December 2026, built for any x86-64): scalar 504 for a state by itself and 496 at a
stride, scalar BMI 359 and 355, AVX2 ×4 438 for four by themselves and 440 or 441 at
a stride, AVX-512 229 by themselves, 227 at a stride with all lanes used and 240 to
254 with some not (×2, ×4 and ×8 alike). Built for Zen 5, AVX2 ×4 has 226 to 240, as
it rotates with `vprolq` there, and the scalar kernel is the BMI one. On AArch64,
read before: NEON ×2 150 and scalar 299. Twelve times that is one permutation of as
many states as the kernel takes.

The tables below are older (before 25 December 2026). Timings are **indicative
only**: shared machines, with `RB_QUIET=1` (8 cores that no other build uses, but
other work on the machine), best of two runs, nanoseconds.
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

On Zen 3, OpenSSL (about 17%) and libcrux's portable code (about 12%) were faster
for a single input then: the scalar kernel was the weak part there (for sha3 and
libcrux no longer, see the next section; OpenSSL was not measured again). The four-way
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

### Against Blood and the originals (25 December 2026)

Cycles of one call, measured with the three-way bench's meter on a dedicated
Zen 5 Linode (8 CPUs, nothing else running): every program a fresh copy in 12
link orders (layouts), the order of the contenders drawn anew for each; the
median over the layouts, [lowest..highest], and the ratio to ours, layout by
layout. "users" is built as its users build it (Rust for any x86-64, Blood for
x86-64-v3), "native" with `-C target-cpu=native` (Blood with `BLOOD_CPU=native`).
Blood is `std.crypto` of Blood 0.0.22, "sha3" RustCrypto sha3 0.12.0 and "shake"
shake 0.1.0 (its SHAKE), libcrux libcrux-sha3 0.0.13; "before" is this crate at
the commit before.

| users | ours | Blood | sha3 / shake | libcrux | before |
|---|---:|---:|---:|---:|---:|
| SHA3-256 of 32 bytes | 886 [884..893] | 914, ×1.030 [1.023..1.076] | 1,036, ×1.170 | 1,179, ×1.330 | 984, ×1.111 |
| SHA3-256 of 1184 bytes | 7,129 [7,123..7,138] | 8,017, ×1.125 [1.122..1.144] | 8,592, ×1.206 | 10,322, ×1.448 | 8,191, ×1.149 |
| SHAKE128, 34 bytes in, 504 out | 2,442 [2,430..2,463] | 2,675, ×1.096 [1.086..1.109] | 2,932, ×1.203 | 3,539, ×1.450 | 2,816, ×1.154 |
| four SHAKE128 at once, the same | 2,660 [2,657..2,685] | | | 10,826, ×4.068 | 3,151, ×1.183 |

| native | ours | Blood | sha3 / shake | libcrux | before |
|---|---:|---:|---:|---:|---:|
| SHA3-256 of 32 bytes | 896 [894..916] | 929, ×1.033 [1.015..1.072] | 1,040, ×1.162 | 1,053, ×1.173 | 1,000, ×1.114 |
| SHA3-256 of 1184 bytes | 7,425 [7,422..7,450] | 8,131, ×1.094 [1.090..1.122] | 8,898, ×1.198 | 8,736, ×1.176 | 8,419, ×1.134 |
| SHAKE128, 34 bytes in, 504 out | 2,528 [2,521..2,567] | 2,702, ×1.068 [1.052..1.075] | 2,993, ×1.184 | 4,902, ×1.940 | 2,958, ×1.171 |
| four SHAKE128 at once, the same | 2,738 [2,730..2,760] | | | 2,840, ×1.038 [1.027..1.051] | 3,286, ×1.200 |

Blood has no four-at-once function. A second run of all of it, in another job,
gave the same medians within 0.5%.

Measured again with the second change (how words are squeezed), 12 layouts: Blood
×1.034 and ×1.030 for 32 bytes, ×1.138 and ×1.094 for 1184, ×1.097 and ×1.070 for
SHAKE128 (users, native). libcrux's four at once, native, in three runs: ×1.033
[1.003..1.043], ×1.030 [0.944..1.034] and ×1.033 [1.011..1.049]. So that lead is about
3%, and in one layout of one run it was not there.

On Zen 3 (EPYC 7713), the shared build machine, with `RB_QUIET=1` (a core of its
own, other work on the machine, load 11 then), the same programs as built for
users, 12 layouts:

| users, Zen 3 | ours | Blood | sha3 / shake | libcrux | before |
|---|---:|---:|---:|---:|---:|
| SHA3-256 of 32 bytes | 1,168 [1,157..1,203] | 1,033, ×0.884 [0.868..0.929] | 1,284, ×1.097 | 1,399, ×1.204 | 1,364, ×1.169 |
| SHA3-256 of 1184 bytes | 9,056 [8,979..9,199] | 9,015, ×0.997 [0.986..1.003] | 10,725, ×1.187 | 11,783, ×1.300 | 11,078, ×1.226 |
| SHAKE128, 34 bytes in, 504 out | 3,714 [3,144..4,119] | 3,503, ×0.949 [0.878..1.068] | 4,203, ×1.137 | 4,734, ×1.316 | 4,366, ×1.221 |
| four SHAKE128 at once, the same | 4,895 [4,634..6,315] | | | 12,789, ×2.615 | 5,471, ×1.121 |

A second run gave the same ratios within 0.6% (Blood ×0.887, ×0.999 and ×0.952).
So on Zen 3 Blood stays ahead for one short input: by 12% for 32 bytes and 5% for
SHAKE128, level for 1184 bytes; see the paragraph on what a single input costs, above, for why.
The originals are behind everywhere. Built for Zen 3 itself (`-C target-cpu`) it
was not measured, nor libcrux's four at once in such a build.

### Neighbours and users (25 December 2026)

The commit before ("then") against this one, one build of each, built for any
x86-64 unless said otherwise; medians of runs in turn, [lowest..highest] where
given.

- `examples/speed` of this crate (24 rows: single inputs, and 1, 3, 4, 5, 7, 8
  and 9 states for the matrix and noise of ML-KEM and the mask of ML-DSA), 10
  runs on the Zen 5 Linode: every row faster, ×0.808 to ×0.978 (×0.812 to ×0.927
  built for Zen 5). On Zen 3, the shared machine with `RB_QUIET=1`, 20 runs:
  every row faster, ×0.791 to ×0.975 (3 states the least), the fastest runs
  ×0.801 to ×0.984; an earlier run of 10, while the machine was busier, had 3, 5,
  7, 8 and 9 states up to 11% slower and the rest faster, and another of 10 every
  row faster.
- Batches of SHAKE128 (840 bytes each) of 1, 2, 3, 5 to 11, 13, 17 and 30
  states, three runs on the Zen 5 Linode: ×0.809 to ×0.927.
- Squeezing 8 to 136 bytes a call and one-shot SHAKE256 of 33 bytes to 32, 64 and
  136, for 1 to 9, 16 and 32 states, as it is now (words copied one way or the other
  by the size of a call, see above): 6 layouts, 3 rounds on the Zen 5 Linode, every one
  of 231 cases faster, ×0.73 to ×0.98, and built for Zen 5 as well, ×0.75 to ×0.98;
  so were calls of 192 bytes to 8 kB, and outputs 128 bytes to 4 kB apart (3
  layouts, ×0.70 to ×0.91). On Zen 3 (shared, 24 runs, the lowest quarter) ×0.80 to
  ×0.98.
- With this second change, 6 layouts and 3 rounds on the Zen 5 Linode: ML-KEM-768
  ×0.900 to ×0.913 for all that hashes but encapsulating again with the expanded key,
  ×0.948; ML-DSA-65 ×0.967 to ×0.984. The figures below are of the first version
  (431c2d6), one build each.
- ML-KEM-768 (`ml-kem-simd`, its `examples/speed`), 10 runs on the Zen 5 Linode:
  generating 4,878 → 4,464 ns (×0.915), encapsulating 4,200 → 3,938 (×0.938),
  decapsulating 3,222 → 2,990 (×0.928), reading a key ×0.909, encapsulating again
  with the expanded key ×0.997, the two sides of an exchange ×0.956 and ×0.928;
  writing and checking a key, which do not hash, level. A build before the last
  change, with the same kernels for these (ML-KEM uses `State<8>` and
  `State<1>`, whose code did not change), had 2 to 6% more of a gain: as much is
  in where a build puts the code. On Zen 3 (shared, 10 runs, the spread up to
  40%): ×0.762 to ×0.870 for the operations that hash, writing ×0.983 and
  checking ×1.026 (96 against 98 ns, within that spread).
- ML-DSA-65 (`ml-dsa-simd`), the same: a key from a seed 48,045 → 46,898 ns
  (×0.976), signing 75,132 → 72,894 (×0.970), a public key from its bytes
  ×0.966, verifying ×0.983. On Zen 3: ×0.912 to ×0.996.
- `slh-dsa-simd` does not use this crate (its `Cargo.toml` has no dependency on
  it), so it gains nothing.

## Checks

- NIST CAVP and ACVP vectors, see `tests/vectors.rs` and `tests/data/SOURCES.md`.
- Every kernel, for each number of states it may be given and at every place
  among other states, against FIPS 202 as written (`permutation::reference`); each
  kernel also on states stored by themselves, a lone state where it takes one and as
  many as it is wide, as `State` calls them (`every_kernel_by_itself_like_the_reference`,
  and under valgrind in `memcheck_every_set`); every
  set of kernels for 1 to 25 states; batches against single inputs, also after other
  inputs and with output taken from the middle of a word.
- That the best kernels a processor has are the ones that are used.
- `tests/trace.rs`, `tests/memcheck.rs` and `tests/residue.rs`: see "Secrets".
- The kernels write their lanes back without checking the range again
  (`set_lanes`); in the debug build of the tests the standard library checks it
  all the same (its checks of `get_unchecked_mut`).
- The same outputs as OpenSSL 4.1 (701 messages, 0 to 700 bytes, all four
  functions, 333 bytes of SHAKE output), RustCrypto sha3 0.10.9 and libcrux-sha3
  0.0.13, portable and four-way (2,844 comparisons), on Zen 3 and on Zen 5.
- `cargo test --release -p keccak-simd --lib -- --ignored --nocapture` times each
  kernel by itself.
