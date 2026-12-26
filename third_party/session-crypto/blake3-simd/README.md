# blake3-simd

BLAKE3: the hash, the keyed hash and the derivation of keys, for short inputs above all:
a tag over a few dozen bytes, and the two or three kilobytes of a handshake.
**Not audited.** Nobody outside has looked at this code.

Written from the BLAKE3 paper ("BLAKE3: one function, fast everywhere", O'Connor, Aumasson,
Neves, Wilcox-O'Hearn). It began as the BLAKE3 of wavey-rt-core, which followed the design
of the reference implementation. No code is copied; where an idea is from the crate
`blake3`, the comment at that place says so.

| Function | What |
|---|---|
| `hash(input, &mut out)` | the hash, 32 bytes |
| `keyed_hash(&key, input, &mut out)` | the hash under a key of 32 bytes: a MAC, and a pseudorandom function |
| `DeriveKey::new(context)` | a context for deriving keys; a `const fn`, so that the compiler hashes the context |
| `.derive(material, &mut key)` | a key of 32 bytes |
| `.derive_parts(&[a, b, ..], &mut keys)` | from material in several parts, keys of any length |
| `.derive_two([a, b], [&mut x, &mut y])` | two keys from two pieces of material of 64 bytes, at once |
| `Hasher::{new, keyed}`, `DeriveKey::hasher` | input in pieces: `update`, `finalize` with output of any length |

There is no seeking in the output, no threads, and no reading of files. To check a tag, compare in
constant time, with `secret_bytes::Mask::equal_bytes`. Like its neighbours the crate needs `std`,
for the detection of what the processor can do; it allocates only when it looks for that.

## Kernels

BLAKE3 cuts its input into chunks of 1024 bytes and those into blocks of 64. The blocks of a
chunk depend on each other, one after the other. Chunks do not, and neither do the nodes of
the tree over them. So there are two kinds of kernel: for a chain of blocks, and for several
chunks side by side. Which ones the processor has is found out once, at run time.

| Kernel | A chain of blocks | Side by side |
|---|---|---|
| portable | general registers, any processor | - |
| scalar | general registers of x86-64 | - |
| SSE4.1 | the state as four rows in 128 bits | 3 or 4 in columns |
| AVX2 | the same | 2 to 4 in rows, two in each register; 5 to 8 in columns |
| AVX-512 | the same with `vprord` (F and VL) | 2 to 8 in rows, four in each register; 9 to 16 in columns |
| AVX-512, scalar | general registers | the same |
| NEON | as portable | 3 or 4 in columns |

`derive_two` has a kernel of its own for its two blocks, in rows, two in each register, with AVX2
and with AVX-512.

"Rows" and "columns" are the two ways to put states into vectors: a row of four words of each
state in a register, or one word of each of many states. Rows need no transposing and have
room for the 2 or 3 chunks of a handshake; columns do 16 at once.

The best one is the last that the processor can run, but for one thing: **on AMD's family 1Ah
(Zen 5) a chain is in general registers.** The simplest operations take one cycle there and
two in a vector, and a block is a single chain of 168 of them. That gives vectors of any width at
least 336 cycles a block, however few instructions they need. The kernel in general registers
needs about 200, with twice the instructions. On Zen 3 an operation takes one cycle in both, and
vectors are better; there a block takes about 224 cycles, as long as in the crate `blake3`. Zen 6
is of the same family as Zen 5 and was not measured.

SSE4.1 and AVX2 have 16 registers, which the 16 words of a state in columns fill. Two of the words
are kept in memory by hand (`kernels/columns.rs`).

Ternary logic (`vpternlogd`) is not used: BLAKE3 has no two boolean operations in a row that it
could join, only an exclusive or, an addition and a rotation in turn.

What a call does with its input:

- Up to 1024 bytes and 32 of output: one chain, in a path without detours.
- Two chunks to 16: the chunks side by side, then the nodes of each level.
- More: 64 chunks at a time, and what is left.
- Two chunks of which the second is short: one after the other, where a chain is in general
  registers and that is faster.
- `derive_parts` copies parts of up to 4096 bytes together, which costs much less than it saves.
- `Hasher::update` takes chunks side by side if a piece has whole ones, up to 64 at a time. Small
  pieces are hashed block by block, and so is what comes after the last whole chunk.
- Output of more than 64 bytes is made block by block, not side by side: see the last table under
  "Speed" for what that costs.

## Secrets

- No branch, index, address or division depends on the key, the input or the output. Lengths are
  public, and so is which kernel it is.
- valgrind finds nothing in the kernels that it can run (portable, scalar, SSE4.1, AVX2), each
  forced, with the key and the input marked as secret: `tests/memcheck.rs`, and a test of every kernel
  in the library. valgrind 3.25 has no AVX-512.
- `tests/trace.rs` runs the compiled code one instruction after the other with four secrets,
  AVX-512 included: 86 operations on Zen 5 and 58 on Zen 3 took the same way and the same addresses.
- Stack: every function overwrites what it needed when it is done: 1 kB after a chain, after
  `derive_two` and after a small piece for a `Hasher`, 2 to 18 kB after more. A build for size needs
  up to twice as much as one for speed, and that is what is wiped.
- The wipe has to begin where the kernel's part of the stack began. Until 26 December 2026 it did not
  if the compiler made `hash`, `keyed_hash`, `derive`, `derive_two` or `finalize` a part of a caller
  with a large frame, and the call was the last thing in it: the frame was given up first, and the
  zeroes came as much too far up. With a table of 4 kB in the caller, 1 to 17 words of 64 bits that
  depend on the key or the input stayed, with both compilers, in builds with fat LTO, and on AArch64
  with thin LTO too. Now these functions are never made a part of a caller. In your own code
  `secret_bytes::with_clean_stack` and `wipe_stack` take care of the same thing by themselves.
- For the same reason kernels and wipes have to be functions of their own in the machine code. Until
  26 December 2026 they were not in every build: Rust 1.92 loses `#[inline(never)]` on a function that
  also has `#[target_feature]`, and with `-C target-cpu=x86-64-v3`, `x86-64-v4` or `native` it put wipes into
  their callers, and in one codegen unit the kernel of `derive_two` too. Then 3 to 23 words of 64 bits
  that depend on the key or the input stayed on the stack after a hash of up to 130 bytes, and 40
  after `derive_two` (these counted when the wipes were repaired and the kernel was not). Now the
  attribute is on functions without features, which call the others: see "Frames" in
  `src/kernels/mod.rs`. The compiler of this repository, the nightly of 23 December 2026,
  does not have this fault.
- What both changes cost: a call of a kernel and one of a wipe are a jump longer each where the
  program is built for any x86-64, and there is always a call of the function itself. That is up to 5
  cycles (Zen 5, EPYC 9845, 26 December 2026, core cycles, medians of 40 runs in four layouts of the
  program). With the nightly, `keyed_hash` of 47 bytes took 250.6 [249.7, 252.0] before and 254.4
  [253.1, 259.0] after, of 59 bytes 250.9 and 255.4, `derive` from 32 bytes 248.6 and 251.5,
  `derive_two` 267.1 and 268.3. With Rust 1.92 and `target-cpu=native` it was 262.8 and 265.6, 260.8
  and 265.1, 259.5 and 261.4, 270.6 and 271.9. A `Hasher` that is made, fed 47 bytes and asked once
  took the same: 293.4 and 293.8. Longer inputs were not measured with the second change.
- Registers: every kernel ends with zeroes in all registers that it need not restore, `x18` of
  AArch64 Linux included. The C library's `memcpy` leaves data in the vector registers from 16 on
  where there is AVX-512; so the functions that use it end with `secret_bytes::wipe_registers`.
  What the *caller* had in the registers from 16 on, or in the upper parts of the others, is still
  there after a chain in general registers. A caller that wants them empty has to say so itself.
- `tests/residue.rs` looks for what differs on the stack and in the registers after the same call
  with two secrets, and whether a call went deeper than it wipes. That includes a `Hasher` with a key
  that is a secret, when it has just been made and when it has been dropped. It finds nothing in release
  builds with thin LTO, without LTO, with `opt-level` `s` and `z`, and for the machine's own processor
  with thin and with fat LTO, on Zen 3 and Zen 5; nor under qemu for AArch64 in the first four.
  `tests/residue_in_callers.rs` does the first of that for every function at the end of a caller with a
  table of 16 kB. On 26 December 2026 both found nothing in 80 builds for x86-64, run on Zen 5: Rust
  1.92 and the nightly, `x86-64`, `x86-64-v3`, `x86-64-v4` and `native`, and for each ten combinations
  of thin, fat and no LTO, 1 and 16 codegen units and `opt-level` 2, 3, `s` and `z`; nor in 36 for
  AArch64 under qemu: the same compilers, `generic`, `neoverse-n1` and `apple-m1`, and six
  combinations of the same kind.
  It says nothing about other compilers or profiles: run it with yours.
- An unoptimised build leaves secrets on the stack. A program that has debug builds with keys that
  matter needs this in its `Cargo.toml`:

  ```toml
  [profile.dev.package.blake3-simd]
  opt-level = 3
  [profile.dev.package.secret-bytes]
  opt-level = 3
  ```

- A `Hasher` is wiped when it is dropped. Moving one leaves a copy where it was.

## Speed

Cycles for one `keyed_hash`, the call and the wiping included. The median of 13 rounds, in brackets
the lowest and highest round; each round with fresh copies of the programs, all contenders in turn,
and the layouts of the programs changing from round to round. "blake3" is the crate 1.8.9 with its
assembly; it does not wipe its stack or registers. "Blood" is the BLAKE3 in the standard library
of the language Blood.

Zen 5 (EPYC 9845), a machine of its own, a build for x86-64 with detection at run time:

| Bytes | blake3-simd | blake3 | Blood |
|---:|---:|---:|---:|
| 47 | 256 [254, 257] | 412 [411, 412] | 514 [506, 554] |
| 59 | 256 [255, 258] | 412 [412, 412] | 514 [505, 585] |
| 512 | 1,723 [1,720, 1,730] | 2,712 [2,710, 2,722] | 3,438 [3,437, 3,440] |
| 1,024 | 3,403 [3,401, 3,408] | 5,489 [5,487, 5,490] | 6,926 [6,925, 6,929] |
| 1,312 | 4,818 [4,814, 4,845] | 7,359 [7,358, 7,363] | 9,432 [9,431, 9,434] |
| 2,336 | 6,166 [6,157, 6,200] | 7,688 [7,684, 7,692] | 17,206 [17,189, 17,264] |
| 4,096 | 6,273 [6,269, 6,305] | **6,107** [6,105, 6,110] | 9,192 [9,188, 9,213] |
| 16,384 | 8,070 [8,035, 8,166] | **7,721** [7,714, 7,782] | 18,280 [18,274, 18,351] |
| 65,536 | 29,223 [29,153, 29,313] | **27,689** [27,649, 28,090] | 79,426 [79,320, 80,111] |

**From 4,096 bytes on the crate `blake3` is faster on Zen 5**, by 3% to 6%, and by 4% at 2,048 bytes:
see the last table. Two ways to catch up
with its assembly for 16 chunks gained less than 1% and were left out: loading the next block between
the rounds, and keeping the message in registers.

Built with `-C target-cpu=native` this crate needs 263 cycles for 47 bytes and 1,926 for 512: the
compiler then rotates with `rorx`, which is a little slower in this place.

Zen 3 (EPYC 7713, AVX2), 16 rounds. **Indicative only**: other programs were running on the machine,
which the ranges show.

| Bytes | blake3-simd | blake3 | Blood |
|---:|---:|---:|---:|
| 47 | 280 [277, 345] | 301 [300, 321] | 340 [331, 350] |
| 59 | 285 [277, 333] | 304 [300, 320] | 334 [323, 379] |
| 512 | 1,838 [1,834, 1,908] | 1,877 [1,874, 2,008] | 1,922 [1,901, 2,001] |
| 1,024 | 3,641 [3,626, 3,751] | 3,761 [3,754, 3,864] | 3,820 [3,803, 3,918] |
| 1,312 | 4,099 [4,089, 4,380] | 5,075 [5,070, 5,220] | 5,289 [5,269, 5,430] |
| 2,336 | 4,656 [4,617, 5,968] | 5,372 [5,359, 5,516] | 9,806 [9,748, 10,252] |
| 4,096 | 5,091 [5,027, 7,228] | **4,839** [4,826, 5,596] | 7,010 [6,933, 9,930] |
| 16,384 | 14,822 [14,734, 24,825] | **12,891** [12,764, 21,228] | 15,125 [14,951, 24,888] |
| 65,536 | 60,454 [56,331, 106,188] | **52,863** [49,833, 91,432] | 68,108 [64,056, 109,220] |

A single chain cannot be much faster there: 28 times eight instructions, each of which has to wait
for the one before, are the 224 cycles that a block takes in both. **From 4,096 bytes on the crate
`blake3` is faster**, by 5%, and by 14% to 15% from 16 kB, with 8% to 9% fewer instructions: the
compiler moves more of the 16 words of the state to and from memory than its assembly does. **It is
also faster from 65 to 192 bytes**, by 5% at 128 and 2% at 192, for no input at all, by 2%, and at
2,048 bytes, by 5%. At 256 bytes the two are level.

Other lengths, longer output, and a `Hasher` that is made with a key, fed, asked for 32 bytes and
dropped. This is from another program than the tables above and without Blood; 15 rounds on Zen 5
(the same kind of machine of its own) and 16 on Zen 3 (shared, but quiet), medians. What is faster
in the crate `blake3` is in bold.

| Bytes | Zen 5: blake3-simd | blake3 | Zen 3: blake3-simd | blake3 |
|---|---:|---:|---:|---:|
| `keyed_hash` of 92 | 466 | 634 | 503 | **482** |
| `keyed_hash` of 128 | 464 | 627 | 495 | **469** |
| `keyed_hash` of 2,047 | 5,980 | 11,228 | 4,095 | 7,677 |
| `keyed_hash` of 2,048 | 5,966 | **5,758** | 4,088 | **3,910** |
| `keyed_hash` of 2,049 | 6,243 | 6,456 | 4,431 | 4,477 |
| 1,024 bytes of output from 47 | 4,135 | **533** | 3,608 | **3,568** |
| `Hasher`, 47 in one piece | 300 | 414 | 336 | **323** |
| `Hasher`, 512 by 64 | 2,203 | 2,842 | 2,330 | **1,973** |
| `Hasher`, 2,336 by 64 | 10,784 | 13,494 | 11,344 | **9,432** |
| `Hasher`, 2,336 in one piece | 7,526 | 7,725 | 5,629 | **5,411** |
| `Hasher`, 4,096 in one piece | 6,601 | **6,366** | 5,244 | **4,912** |
| `Hasher`, 8,192 in one piece | 7,637 | **7,331** | 8,136 | **6,740** |
| `Hasher`, 16,384 by 1,024 | 59,442 | 91,733 | 62,621 | 63,879 |
| `Hasher`, 16,384 in one piece | 8,766 | **8,031** | 15,026 | **12,956** |
| `Hasher`, 65,536 in one piece | 30,158 | **28,222** | 56,531 | **49,858** |

- **For large pieces of input the crate `blake3` is faster**, on Zen 5 by 4% to 9%, on Zen 3 by 4% to
  21%; on Zen 3 also for small ones, by up to 20%. Every `update` ends with the wiping of the stack and
  the registers, which `blake3` does not do. That costs the most where there is least to hash.
- **Long output takes 7.8 times as long as in `blake3` on Zen 5**, which makes 16 blocks of it at once.
  On Zen 3 it is level.

Not measured: AArch64. The NEON kernel was run under qemu, which shows that it is right and
nothing about its speed. Processors of Intel, and Zen 4 and Zen 6, were not measured either.

`cargo run --release --example speed` prints times for the machine it runs on.

## Checks

- The official test vectors: 35 inputs of 0 to 102,400 bytes, all three modes, 131 bytes of output,
  as one piece and in pieces of six sizes; `tests/data/SOURCES.md`.
- A second implementation, `src/tests/reference.rs`, written for this from the paper, simple and slow:
  every length around the limits of blocks, chunks and the tree, with every kernel forced, every
  number of lanes that a kernel may be given, output of any length, blocks of output far behind,
  input in pieces of random sizes, and in two that begin and end around every chunk up to 70.
- The crate `blake3` 1.8.9, in a throw-away program outside of this repository: every length up to
  20,000 bytes, the bytes around each chunk limit up to 300 chunks, and 1,500 random lengths up to
  2 MB, with random keys and inputs, every kernel, all the functions above, and pieces of many
  sizes with the hash asked for after each; six seeds each on Zen 3 and Zen 5. No difference.
- That the kernel which should be used is the one that is. Which of the two with AVX-512 it should
  be, the test takes from what Linux says about the processor.
- Constant time and what is left behind: see "Secrets".
- The tests for AArch64 under qemu, in four profiles.

## What was not done

- No audit and no formal proof.
- No kernel in assembly, and no SSE2 or AVX without AVX2: such processors run the scalar or
  the SSE4.1 kernel.
- No measurement on AArch64, see above. NEON for a chain was not tried: the crate `blake3` has none
  either.
- A stream of instructions with one chunk in general registers and two in vectors would bring 2,336
  bytes on Zen 5 from about 6,150 to between 4,600 and 4,900 cycles, by calculation. It was not
  written: a kernel of its own for one length on one processor, once in a handshake.
