# x25519-simd

X25519 (RFC 7748): Diffie-Hellman on Curve25519, in Rust, with no code of anybody
else's. Part of [session-crypto](..).

**Not audited.** Nobody outside has looked at this. Do not rely on it for anything
that matters until somebody has.

```rust
use x25519_simd::SecretKey;

let (alice, alice_public) = SecretKey::generate()?;   // random bytes of the system
let (bob, bob_public) = SecretKey::from_bytes(&[7; 32]);
let mut shared = [0; 32];
alice.shared_secret(&bob_public, &mut shared)?;      // Err(AllZero): low order
```

| Function | What |
|---|---|
| `public_key(secret, &mut public)` | X25519(secret, 9), from a table of multiples of the base point |
| `shared_secret(secret, peer, &mut shared)` | X25519(secret, peer), the Montgomery ladder; `Err(AllZero)` if the result is all zero |
| `SecretKey::generate()`, `from_bytes(&[u8; 32])` | a key on the heap, wiped when dropped, and its public key |

Any 32 bytes are taken, as RFC 7748 says: the scalar is clamped, the top bit of u is
ignored, and u of p or more stands for u - p. The only error is `AllZero`, when the
peer's u has a low order (on the curve or its twist); whether that happens depends on
the peer's key alone, so the answer is public. wavey-rt stops the handshake then, as
it does today with `was_contributory()`. `kernel` (hidden from the documentation) picks
the kernel by hand, for the ladder and the public key, for tests and measurements; it
is not part of the interface.

## How

Which kernel runs is decided at each call by what the processor has, for the ladder
and for the public key alike:

| Processor | Kernel | Numbers | File |
|---|---|---|---|
| x86-64 with AVX-512 IFMA | four numbers side by side, 52-bit multiplications | 5 × 51 bits | `src/fives.rs` |
| x86-64 with AVX2 | four numbers side by side, 32-bit multiplications | 10 × 25.5 bits | `src/tens.rs` |
| everything else, the Apple M4 too | one number, 64-bit multiplications | 5 × 51 bits | `src/field.rs` |

The ladder (`src/ladder.rs`) is RFC 7748's. In the vector versions the four lanes hold
(x2, z2, x3, z3), and a step is two multiplications of four numbers each plus one
that is half squarings, half the multiplication by 121666: `src/four.rs`. Ladders of this
kind are published: H. Hisil, B. Egrice and M. Yassi, "Fast 4 way vectorized ladder for
the complete set of Montgomery curves" (2022; ePrint 2020/388), and K. Nath and P. Sarkar,
"Efficient 4-way vectorizations of the Montgomery ladder" (2022; ePrint 2020/378). How
the step here compares is said in `src/ladder.rs`; of the second paper only the abstract
could be had.

The public key does not use the ladder but the Edwards form of the curve and a table of
32 × 8 multiples of the base point, one of which is read in constant time for each of 64
signed digits: 63 additions and 4 doublings (`src/edwards.rs`). The compiler makes the
table from the base point. It holds words below p, 24 KiB or 384 lines of 64 bytes, and
every kernel reads all of it, twice, a row at a time (with AVX2 in the vector kernels,
SSE2 in the scalar one on x86-64); Blood's Ed25519 has a table of the same shape. In
the vector kernels a point is (Y, X, Z, T) in the four lanes, and an addition or a
doubling is two multiplications of four numbers. The inversion at the end of the public
key and of the ladder is by the division steps of Bernstein and Yang, with δ from 1/2
(`src/inverse.rs`, 10 rounds of 59, laid out after libsecp256k1), in place of Fermat's
little theorem (254 squarings and 11 multiplications), on every processor.

### Measured

On a dedicated Zen 5 (Linode, AMD EPYC 9845, 8 CPUs), with the meter of wavey-rt's
three-way benchmark: cycles and instructions a call, median of 12 rounds and [lowest ..
highest] of the rounds' medians; each round starts fresh copies of all programs, in an
order drawn anew. 25 December 2026. Builds as their users get them (this crate for
x86-64, Blood 0.0.22 for x86-64-v3), unless it says native.

| Zen 5, cycles | `public_key` | `shared_secret` |
|---|---|---|
| this crate | 17,337 [17,323 .. 17,356] | 56,265 [56,257 .. 56,297] |
| this crate before (e91f511) | 36,368 [36,312 .. 37,374] | 58,764 [58,759 .. 59,720] |
| Blood 0.0.22, std.crypto | 30,998 [30,977 .. 31,139] | 96,934 [96,805 .. 97,214] |
| this crate, native | 16,029 [16,020 .. 16,047] | 50,202 [50,184 .. 50,241] |
| this crate before, native | 32,864 [32,795 .. 34,214] | 53,055 [53,047 .. 53,876] |

Instructions: `public_key` 64,230 (before 184,094, Blood 97,355; native 60,534, before
138,164); `shared_secret` 162,424 (before 171,410, Blood 304,315; native 142,740, before
144,000). Three more builds of the old and of the new code, with the sections of the
code shuffled by lld (seeds 1 to 3), measured in the same rounds: the new code's medians
within 7 cycles of these, the old code's within 442.
Blood's native build could not be made here (its standard library refused that
configuration); the rehearsal of the benchmark had it at 31,688 cycles for the public
key, ±16 %.

A cold table, as a server that makes a key now and then has it: 64 MiB written before
each call push the table and the code out of every cache. 12 runs of 300 calls, old and
new in turns, each run from fresh copies; median of the runs' medians and their range:
8.24 µs [7.39 .. 8.67] against 16.83 µs [14.56 .. 19.43] before; warm in the same runs
4.76 µs [4.75 .. 4.78] against 9.77 µs. In two earlier sessions, with earlier versions
of these changes, the new code took 8.0 µs cold both times and the old 12.1 and 16.4 µs:
the cold figures vary from session to session. Blood was not measured cold. Fetching
rows ahead of their use (prefetch) changed nothing cold and cost 30 ns warm, so it is
not here.

Zen 3 (AMD EPYC 7713) was at hand only as a shared build machine, on cores kept for
quiet use, which is for steering and not a result; and an older version of these
changes was measured there (744 division steps, 117,652 instructions for the public
key). With the machine at its quietest that day, `public_key` took 31,255 cycles
[31,136 .. 40,512] against Blood's 38,798 [38,781 .. 38,880] and 47,486 before (15
rounds). With it busy (load 40 to 67 on 32 cores), ours took 53,000 to 60,000 cycles and
Blood's 47,900 to 48,700: the vector code suffers far more than Blood's scalar code from
what runs beside it there. The shared secret varied as much (ours 110,000 to 214,000,
Blood's 127,000 to 160,000; the rehearsal of the benchmark, on a dedicated Zen 3, had
110,796 against 132,993, not certain). Whether this crate is ahead on a Zen 3 of its
own, and by how much, is therefore not known. Instructions there (`perf stat`, exact):
`public_key` 110,024 with AVX2 (Blood 97,355, before 184,303), `shared_secret` 397,582
with AVX2 (Blood 304,315, before 406,543).

On AArch64 only instructions could be counted, under qemu-user on x86-64 (one line a
guest instruction, aarch64-unknown-linux-gnu, varying by a few hundred from run to run):
`public_key` about 151,300 against 158,000 before, `shared_secret` about 459,950 against
462,300. Counted again later, exactly, by a plugin of qemu that adds up the instructions
of each block that runs, with addresses not randomised (`setarch -R`) and a loop that
does nothing else (the scalar kernel): `public_key` 151,366 and `shared_secret` 459,926,
of which one is the zeroing of x18 (151,365 and 459,925 without it); now and then a run
takes some 8,700 more in all, from outside the calls. With Fermat's inversion kept there, the public key took 154,760, and the shared
secret 463,350, more than before, as the compiler gave the ladder's function one more
slot on the stack. On the Apple M4, before these changes: `public_key` 118,460 and the
scalar `shared_secret` 314,790 instructions retired (`/usr/bin/time -l`, to about 20).
Nothing was run on the M4 after them. x25519-dalek 2.0.1, measured earlier on x86-64:
209,804 instructions for the public key (this crate's scalar kernel now 163,301) and
636,418 for the shared secret (the scalar ladder now 511,519); dalek was not measured on
the M4, as the rules of this workspace keep outside crates off that machine. NEON, tried
for the ladder on the M4, was slower than the scalar code and is not here.

## What was checked

The code changed a great deal on 25 December 2026 (the fixed base in vector code, the
table in words, the inversion by division steps). What was checked after that says so;
the rest is older and was not repeated.

- **Vectors**, with every kernel the processor has, for the ladder and for the public
  key: RFC 7748, section 5.2 (with the iterations to 1,000,000, release builds) and 6.1;
  all 518 tests of Wycheproof's `x25519_test.json`, 31 of them all zero, among them
  low-order, non-canonical and twist points; and the public key of each of its private
  keys, with each kernel, against X25519(k, 9). Where the files come from:
  `tests/data/SOURCES.md`. The RFC vectors have been compared with the text of the RFC.
  After the changes too.
- **OpenSSL 4.1.0**: 10,000,000 random pairs (`tools/openssl.py`, through ctypes, no C
  built), 2 + 4 million on Zen 5 with all three ladders and 4 million on Zen 3 with
  AVX2 and scalar: public keys and shared secrets equal, the ladders equal to each
  other. A third of the u are public keys, a third random (curve or twist), a third
  random with the top bit set. None of them came out all zero; Wycheproof covers that.
  After the changes: 1,000,000 pairs on each of Zen 5 (three kernels)
  and Zen 3 (two), with every kernel's public key compared too: all equal, none all zero.
- **x25519-dalek 2.0.1**: 2000 keys equal, all ladders, in a throw-away comparison
  before the changes; not repeated.
- **Limits of the arithmetic, proved**: `src/ranges.rs` has integers that are ranges.
  The arithmetic of `field.rs` is a macro, compiled once for `u64` and once for the
  ranges; `tens.rs` and `fives.rs` are generic over their lanes, and the ranges are one
  more kind of lane, which checks also that each factor of a 32-bit (AVX2) or 52-bit
  (IFMA) multiplication is short enough. Given the largest values that the types
  allow, each operation is shown to overflow nowhere, never go below zero and give
  what its type promises; for the vector ladders a whole step, and for the vector fixed
  base an addition of any entry and a doubling, are shown to keep the points within
  their limits, which proves it for every step. The type system does the rest: a sum
  of sums does not compile. What enters from elsewhere (the table, the conversion from
  bytes, the constants) is checked in
  `field/tests.rs::limits_of_what_comes_from_elsewhere`. The division steps are not
  proved this way: their bounds are argued in `src/inverse.rs`, at `steps`,
  `apply_to_de` and `normalize`, and tested where they are tight: `normalize` over the
  whole range from -2·p to p, `apply_to_de` with d and e at both ends and matrices with
  |u| + |v| = 2^62, and three rare inputs, one of which ends below -p before the last
  round (one of 225 million random inputs in the review) and two that need all ten
  rounds. Those tests came after a review that planted faults: without the first
  addition of p in `normalize` and without the sign correction for e in `apply_to_de`,
  all tests of the crate passed, in release builds too (checked again here), and with
  nine rounds instead of ten only the RFC's million iterations in release builds failed
  (as the review found). Each of those three, and two more (the sign correction for d,
  the last addition of p), now makes at least one of the new tests fail, in release and
  in dev builds. The number of steps is not proved here (see below).
- **Results at the limits**: every operation against a plain reference (`src/reference.rs`,
  four words and the school method), at all limbs at their limit and near it, and
  random; `to_words` for every number from p - 51 to p + 8211 with what is more than p in
  limb 0, which is as far as the type goes, and from 2^255 - 60 to 2^255 + 199, those from
  2^255 on with the excess in each limb in turn; the inversion by division steps against
  Fermat's for 100,000 random numbers and for numbers near 0, p and every power of two,
  with x·(1/x) = 1; the table entry by entry against the ladder, every number in it below
  p; the look-up of every digit of every row, its negative and zero; the signed digits;
  the fixed base of each kernel against the scalar one for 2,008 scalars, and the scalar
  one against the ladder for 300; and all ladders against each other for scalars that
  are not clamped, where the last swap matters.
- **All zero or not is public**: why is said in `src/lib.rs`, and the orders of the curve
  and its twist that it rests on are tested in `src/ladder.rs`, but for being prime.
- **Constant time**, in the compiled code:
  - `tests/trace.rs` has the processor run `public_key` with every kernel and every
    ladder, one instruction after the other, and compares four secrets: all zeroes, all
    ones and two random ones. Every instruction and every address of memory is the same,
    and so are the flags at every conditional jump, which shows a jump on a secret also if
    it never goes the other way. No division is among them. It finds four
    counter-examples: a branch, a branch that is not taken, an address and a division.
    This is part of `cargo test --release` on x86-64 Linux, and says so if the processor
    cannot run a kernel. It is the check of the IFMA kernel, for which valgrind has no
    instructions. After the changes it passed on Zen 5 with all three kernels in 13 builds:
    the profile, optimisation levels 1, 2, s and z without LTO, level 3 with fat and
    without LTO, for x86-64-v3, x86-64-v4 and that processor (native), and with Rust 1.92
    in the profile, at level s and native; and on Zen 3 with AVX2 and scalar in 7 builds:
    the profile, levels 1, s and z, fat LTO, x86-64-v3 and native. Run it again with every
    new compiler.
  - valgrind (`tools/memcheck.sh x25519-simd`) follows the secret itself and not a few
    values of it: no branch and no address depends on it in `public_key` with the scalar
    and the AVX2 kernel and in the scalar and AVX2 ladders, and the counter-example is
    found. After the changes too, on both machines, and with Rust 1.92 on Zen 5.
  - `tools/no_division.sh`: no division in the library, for x86-64 and for AArch64,
    after the changes too.
  - On AArch64 the compiled code (the M4 build) was read before the changes: the only
    conditional branches were loops and the choice of ladder, the only indexed loads read
    scalar bytes and digits by their public positions, and `csetm` made the masks of the
    look-up. It was **not** read again after them, which brought the table in words, its
    look-up and the division steps to AArch64.
- **Stack and registers**, in optimised builds: `tests/residue.rs` and
  `tests/secret_key.rs` find nothing of the secret or of the shared secret on the stack
  or in a register after `public_key` (with every kernel), after each ladder, with a
  peer's key that is taken and with four that are refused, and after the life of a
  `SecretKey`; counter-examples are found. After the changes they passed in the builds
  named above for the trace. On the way, a first version of the SSE2 look-up left a mask
  in k0 in the builds for AVX-512 (`x86-64-v4` and native): the compiler had made its
  comparison in a mask register, which `wipe_registers` cannot reach. The masks are made
  in general registers now, in the AVX2 look-up as well, and `tools/check.sh` runs the
  residue tests of every crate once more in a build for `x86-64-v4` where the processor
  has AVX-512: with the comparison put back, that step fails and the others pass.
  Before the changes: the stack is
  wiped 8 KiB deep; the deepest that the work went was 3.6 KiB, in fourteen builds from
  level 1 up. A `SecretKey` is zeroes when its memory is given back, also after a panic
  (`tests/secret_key.rs`).
- `tools/check.sh x25519-simd` passed on Zen 3 and on Zen 5 after the changes, with Rust
  1.92 on Zen 5 (not installed on the Zen 3). Before them, the release tests also passed
  on the Apple M4 (macOS), those of the stack and the registers included, and
  AddressSanitizer with checks for undefined behaviour and for overflow found nothing,
  in all three ladders; neither was repeated. After the changes, for
  aarch64-unknown-linux-gnu under qemu-user on the Zen 5, all tests pass. The two that
  look at the registers first found 4 words after `public_key` and after the life of a
  `SecretKey`, also with the code from before (e91f511). That was the code and not qemu:
  on Linux, x18 is a scratch register that the compiler used for a limb of the last
  multiplication, and `wipe_registers` did not zero it (it does now, on every target
  where Rust lets a program name it; Apple, Android and Windows keep it for the system,
  and no function there uses it). The register tests of secret-bytes and of keccak-simd
  failed for the same reason, and pass now too. `tools/check.sh` runs the tests of the
  stack and the registers of every crate for that target under qemu-user, where qemu and
  the cross linker are installed (the Zen 5 build machine; on the Zen 3 it says
  SKIPPED). Type-checked after the changes,
  without warnings, for x86-64, i686 and AArch64 Linux (gnu and musl where there is one),
  RISC-V, LoongArch and POWER Linux, Android on AArch64, macOS and iOS, FreeBSD on
  x86-64, and Windows (msvc and gnu on x86-64, msvc on i686); five other targets had no
  standard library at hand.

## What was not done

- Not audited, not fuzzed. The stack, the registers and the compiled code were looked at
  for the builds named, not for every compiler or processor.
- **Nothing was run on an ARM processor after the changes of 25 December 2026**: the
  table in words, its look-up and the division steps are new on AArch64, and were tested
  under qemu-user only. Whether they are faster there, only an ARM processor can show:
  they take fewer instructions (above).
- The number of division steps rests on the bound of 590 for 256-bit inputs that
  libsecp256k1's `doc/safegcd_implementation.md` gives; it was not proved or checked
  here, and the paper of Bernstein and Yang was not read (it could not be fetched).
  The tests would not find an input that needs more steps.
- Zen 3 was only measured on a shared machine; see above.
- **Without optimisation, secrets stay on the stack, and much of it is needed**: at
  `opt-level = 0` the smallest stack of a thread in which a call works (Zen 5, in steps
  of 4 KiB, 25 December 2026) is 682 KiB for `public_key` with AVX2, 347 KiB with IFMA
  and 75 KiB with the scalar kernel, against 107 KiB before the changes, when it had one
  kernel; for `shared_secret`, 283 KiB with AVX2 (before 291), 147 KiB with IFMA (175),
  and the least that was tried, 11 KiB, with the scalar ladder (55). Only 8 KiB are
  wiped. So an unoptimised build that makes a public key on a thread of 512 KiB worked
  before and now overflows its stack on a processor with AVX2 but without IFMA, a Zen 3
  say. Cargo does not take the `opt-level = 2` of this workspace's `dev` profile along to
  a workspace that depends on this crate; that one has to say so itself, which also
  takes every one of those calls down to the least that was tried, 11 KiB:

  ```toml
  [profile.dev.package.x25519-simd]
  opt-level = 2
  [profile.dev.package.secret-bytes]
  opt-level = 2
  ```

- Registers are wiped on x86-64 and AArch64 only. A signal that comes *while* the work is
  being done has the kernel put them on the stack, wherever that is; if the program has not
  given signals a stack of their own, the wipe at the end goes over 8 KiB of it. In k0,
  the mask register that `wipe_registers` cannot reach, the tests found nothing of the
  secret in the builds named above (and `tools/check.sh` looks in a build for
  `x86-64-v4`), but nothing stops another compiler from putting something there.
- The IFMA kernel has not been run under a tool that follows a secret as valgrind does;
  see above for what was done instead. Nor has anything on AArch64.
- dalek was not compared on the Apple M4 (see above).
- On AArch64, PSTATE.DIT is not set. Arm promises data-independent timing of
  instructions only with it set. On Apple's M3 it also turns off the prefetcher that takes
  values in memory for addresses (the GoFetch attack, 2024); on the M1 and M2 it does
  not, say the authors of the attack (<https://gofetch.fail>), who do not mention the M4,
  and we have not looked. Setting it takes an instruction, which the rules of this
  workspace allow only as an intrinsic, and `core::arch` has none for it. This holds for
  every crate here, not only this one.
- The choice of the vector kernels over the scalar one was measured on AMD only; on
  Intel it is assumed.
