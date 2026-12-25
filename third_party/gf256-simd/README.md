# gf256-simd

Slice arithmetic over GF(2^8) for erasure codes, in Rust with SIMD: SSSE3,
AVX2, GFNI, AVX-512 and NEON, detected at run time. No C, no assembly, no
dependencies.

```rust
use gf256_simd::mul_sum_copy;

// parity = 7*a + 9*b + 11*c, over the bytes of three packets
let (a, b, c) = ([1u8; 1316], [2u8; 1316], [3u8; 564]); // short ones count as zero-padded
let mut parity = [0u8; 1316];
mul_sum_copy(&mut parity, &[&a, &b, &c], &[7, 9, 11]);
```

The field is the one of RaptorQ (RFC 6330), RAID-6, ISA-L and most Reed-Solomon
libraries: polynomial `0x11D`, generator 2. It is not the AES field.

The crate stops at the arithmetic. It has no matrices and no codec; the example
[`reed_solomon`](examples/reed_solomon.rs) builds a small erasure code from it.

## When to use it, and when not

It is made for codes that produce **one output at a time** from many packet-sized
sources: network coding (RLNC), sliding-window FEC, a fountain code's repair
packets, and the row operations of a decoder. All sources of a sum go through
one or few passes over the output.

Look elsewhere if

- the data is **secret**: keys, shares of a secret, anything whose value must not
  leak through timing. Coefficients 0 and 1 take shortcuts and the portable code
  uses table lookups, so timing depends on the values;
- you compute **several parity rows from the same data**, as a block
  Reed-Solomon encoder does. No kernel here keeps more than one output row in
  registers. Others do, and need fewer instructions in eight of the nine 4-row
  lines below. Which one needs the fewest depends on the CPU and the length:
  `rusty_erasure` on the 7713, and on the M4 up to 1,316 bytes;
  `rustfs-erasure-codec` on the M4 at 65,536 bytes; ISA-L on the 9845 at 188
  bytes and `fgf` at 65,536. `fgf` is a poor choice elsewhere: 1.4 to 23 times
  the instructions of this crate in the other eight lines;
- you mostly multiply **single long sources**: there other crates are level with
  this one or ahead of it (see below);
- you need WebAssembly SIMD, SVE, POWER or RISC-V vectors, which get the portable
  code here, or `no_std`: the crate uses `std` to detect the CPU.

## Comparison

What is compared is the number of **instructions** per call, at each crate's
default level for the CPU, fewest in bold. That is not time. Not measured at all:

- time or throughput on a machine of its own;
- Intel CPUs;
- Arm servers. The only Arm CPU is an Apple M4.

`*`: with coefficient tables prepared before the call, which this crate does not
need. `rlnc-simdx` computes in the AES field, not in this one. Where a library has
an encoder for several rows, the 4-row lines measure that.

AMD EPYC 7713 (Zen 3; this crate runs `avx2`):

| rows x sources x bytes | this crate | fewest of the other Rust crates | ISA-L 2.32.1 |
|---|---:|---:|---:|
| 1 x 1 x 188 | **251** | 315 (fgf*) | 445 |
| 1 x 1 x 1,316 | **579** | 580 (fgf*) | 1,237 |
| 1 x 1 x 65,536 | **19,638** | 19,658 (rlnc-simdx) | 45,366 |
| 1 x 4 x 188 | **482** | 593 (rusty_erasure*) | 737 |
| 1 x 4 x 1,316 | **1,646** | 2,214 (rusty_erasure*) | 3,149 |
| 1 x 4 x 65,536 | **68,838** | 84,578 (tape-reed-solomon) | 137,548 |
| 1 x 16 x 188 | **1,430** | 1,510 (rusty_erasure*) | 1,889 |
| 1 x 16 x 1,316 | **6,292** | 7,883 (rusty_erasure*) | 10,782 |
| 1 x 16 x 65,536 | **285,139** | 338,919 (reedsolomon-rs) | 506,260 |
| 1 x 64 x 188 | 5,174 | **5,122** (rusty_erasure*) | 6,498 |
| 1 x 64 x 1,316 | **24,724** | 30,504 (rusty_erasure*) | 41,310 |
| 1 x 64 x 65,536 | **1,146,127** | 1,342,071 (reedsolomon-rs) | 1,981,108 |
| 4 x 10 x 188 | 3,920 | **2,114** (rusty_erasure*) | 2,455 |
| 4 x 10 x 1,316 | 16,138 | **11,584** (rusty_erasure*) | 14,804 |
| 4 x 10 x 65,536 | 718,246 | **538,970** (rusty_erasure*) | 702,858 |

AMD EPYC 9845 (Zen 5; this crate runs `gfni512`):

| rows x sources x bytes | this crate | fewest of the other Rust crates | ISA-L 2.32.1 |
|---|---:|---:|---:|
| 1 x 1 x 188 | **191** | 262 (rusty_erasure*) | 294 |
| 1 x 1 x 1,316 | **270** | 308 (rlnc-simdx) | 600 |
| 1 x 1 x 65,536 | 4,036 | **3,018** (rlnc-simdx) | 17,652 |
| 1 x 4 x 188 | **247** | 358 (rusty_erasure*) | 397 |
| 1 x 4 x 1,316 | **482** | 769 (reed-solomon-turbo) | 1,189 |
| 1 x 4 x 65,536 | **13,018** | 14,230 (reed-solomon-turbo) | 45,322 |
| 1 x 16 x 188 | **481** | 871 (tape-reed-solomon*) | 793 |
| 1 x 16 x 1,316 | **1,335** | 2,282 (reed-solomon-turbo) | 3,529 |
| 1 x 16 x 65,536 | **46,464** | 63,470 (fgf*) | 155,986 |
| 1 x 64 x 188 | **1,387** | 2,207 (reed-solomon-turbo) | 2,377 |
| 1 x 64 x 1,316 | **4,804** | 7,248 (reed-solomon-turbo) | 12,890 |
| 1 x 64 x 65,536 | **185,311** | 241,488 (fgf*) | 598,643 |
| 4 x 10 x 188 | 1,488 | 1,218 (rusty_erasure*) | **908** |
| 4 x 10 x 1,316 | **3,752** | 3,787 (tape-reed-solomon*) | 4,400 |
| 4 x 10 x 65,536 | 124,086 | **100,510** (fgf*) | 198,984 |

Apple M4 (this crate runs `neon-clmul`; ISA-L not measured):

| rows x sources x bytes | this crate | fewest of the other Rust crates |
|---|---:|---:|
| 1 x 1 x 188 | **267** | 325 (rustfs-erasure-codec) |
| 1 x 1 x 1,316 | 813 | **732** (rustfs-erasure-codec) |
| 1 x 1 x 65,536 | 29,904 | **25,816** (rustfs-erasure-codec) |
| 1 x 4 x 188 | **539** | 720 (rusty_erasure*) |
| 1 x 4 x 1,316 | **2,548** | 2,749 (rustfs-erasure-codec) |
| 1 x 4 x 65,536 | **108,792** | 108,955 (rustfs-erasure-codec) |
| 1 x 16 x 188 | **1,934** | 2,081 (rusty_erasure*) |
| 1 x 16 x 1,316 | **10,132** | 10,796 (rustfs-erasure-codec) |
| 1 x 16 x 65,536 | **440,964** | 441,487 (rustfs-erasure-codec) |
| 1 x 64 x 188 | **7,228** | 7,543 (rusty_erasure*) |
| 1 x 64 x 1,316 | **31,061** | 42,860 (rustfs-erasure-codec) |
| 1 x 64 x 65,536 | **1,405,276** | 1,771,660 (rustfs-erasure-codec) |
| 4 x 10 x 188 | 5,007 | **3,000** (rusty_erasure*) |
| 4 x 10 x 1,316 | 25,826 | **18,379** (rusty_erasure*) |
| 4 x 10 x 65,536 | 1,123,936 | **824,865** (rustfs-erasure-codec*) |

So, in instructions:

- **one output row, four or more sources**: fewest here, except for 64 sources of
  188 bytes on the 7713. On the M4 the lead at 65,536 bytes is below 1% up to 16
  sources;
- **a single source**: fewest at 188 bytes. On the 7713 others are level from
  1,316 bytes on; on the 9845 `rlnc-simdx` needs a quarter fewer at 65,536 bytes;
  on the M4 `rustfs-erasure-codec` needs 10% and 14% fewer at 1,316 and 65,536;
- **four output rows**: others need up to 46% fewer. Only for 1,316 bytes on the
  9845 is this crate level with them.

8 and 32 sources were measured too and fit the first line. All counts are in the
folder `compare/results` of the crate's repository; the packaged crate, and the
copies other repositories keep, come without the folder `compare`. Those files
also hold core cycles, but from machines that others were using, so they are no
result. As far as they go, on the two EPYCs, they are less kind to this crate than
the instructions: for four rows the best of the others took 1.2 to 2.7 times fewer
cycles, and for one row it was ahead by more than 2% in 19 of 72 cases (18 shapes,
two machines, two runs each) and behind by more than 2% in 38.

Versions, options and the check each contender had to pass first are in `compare`
too. To run it:

```text
cd compare && cargo run --release -- --json out.json
```

and set `ISAL_SO` to the path of `libisal.so.2` to include ISA-L.

## Which kernel runs

| level | what | chosen by itself |
|---|---|---|
| `gfni512` | GFNI, 512-bit | AMD Zen 5 (family 1Ah) |
| `gfni-vl` | GFNI, 256-bit, AVX-512VL encodings | where available |
| `gfni` | GFNI, 256-bit, no AVX-512 | where available |
| `avx2`, `ssse3` | split-nibble tables | where available |
| `neon-clmul` | NEON tables; carry-less multiply for 20 or more sources | Apple |
| `neon` | NEON tables | other aarch64 |
| `scalar` | portable tables | otherwise |

The GFNI kernels have been run and tuned on one CPU, the EPYC 9845. 512-bit
vectors are left to its family, because some Intel parts lower their clock for
them; `set_level(Level::Gfni512)` opts in elsewhere. All other levels, `gfni-vl`
included, stay off 512-bit registers, unless the whole program is compiled for a
CPU with AVX-512 (`-C target-cpu`): then the compiler decides.

XORs of fewer than 128 bytes (`xor_slice`, and `mul_add` with coefficient 1) do
without the level's kernel.

A level is only used after it has reproduced a fixed set of results on the
running CPU. The program can choose with `set_level`; the crate reads no
environment variable. That check runs on the first call: call `level()` at
start-up if the latency of the first real call matters.

## Testing

- in release builds, every coefficient against a log/exp reference at every
  length up to 1472 bytes, with the buffers touching an inaccessible page;
- on request (`cargo test --release -- --ignored`), every coefficient, length
  and source alignment: 24 million cases for each of three kernels and each level;
- under Miri on x86-64, every level there with the 25 tests that are short enough
  for it; nine long ones are not. The `neon-clmul` kernel cannot be: Miri does
  not implement its multiply instruction;
- no allocation, and first use racing with level changes on several threads;
- the choice of level for CPUs that were not at hand, and for levels that fail
  their check;
- on x86-64 Linux with `objdump`, that the machine code of the levels below
  `gfni512` has no 512-bit instruction.

`unsafe` is confined to the kernels and the calls into them; the public API is
safe, and each block states why it is sound.

## Requirements

Rust 1.89, for the AVX-512 and GFNI intrinsics, and `std`. The crate does not
allocate.

## License

MIT
