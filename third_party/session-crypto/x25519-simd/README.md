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
a ladder by hand, for tests and measurements; it is not part of the interface.

## How

Which ladder runs is decided at each call by what the processor has:

| Processor | Ladder | Numbers | File |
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
could be had. The public
key does not use the ladder but the Edwards form of the curve and a table of 32 × 8
multiples of the base point, read in constant time for each of 64 signed digits
(`src/edwards.rs`); the compiler makes the table from the base point.
Which was chosen, and why, was measured:

| Indicative, best of 500 × 10 calls | Zen 3 (EPYC 7713) | Zen 5 (EPYC 9845) |
|---|---|---|
| `public_key` | 15.3 µs | 9.7 µs |
| x25519-dalek 2.0.1, `PublicKey::from` | 20.6 µs | 13.8 µs |
| `shared_secret`, IFMA | | 15.7 µs |
| `shared_secret`, AVX2 | 31.5 to 35.4 µs | 23.3 µs |
| `shared_secret`, scalar | 42.1 µs | 26.4 µs |
| x25519-dalek 2.0.1, `diffie_hellman` | 65.4 µs | 41.6 µs |

Shared machines, `RB_QUIET=1`, 25 December 2026: steering numbers, not results. dalek
ran in a throw-away folder on the build machines, in the same process, in turns with
these. The registers have been wiped after each call since then, which is about a hundred
instructions. Instruction counts on x86-64 (`perf stat`, Zen 5): `public_key` 184,116,
dalek 209,804; `shared_secret` IFMA 171,400, AVX2 406,328, scalar 517,429, dalek
636,418. On the Apple M4: `public_key` 118,460 and the scalar `shared_secret` 314,790
instructions retired (`/usr/bin/time -l`, to about 20). dalek was **not** measured on the M4: the
rules of this workspace keep outside crates off that machine, and its timings are not
taken on a shared Mac. That this crate is as fast there too is an inference: both run
64-bit scalar code there, and on x86-64, where both were measured with the same
compiler, this one has 12% fewer instructions for the public key and 19% fewer for
the scalar ladder. NEON, tried for the ladder on the M4, was slower than the scalar
code and is not here.

## What was checked

- **Vectors**, with every ladder the processor has: RFC 7748, section 5.2 (with
  the iterations to 1,000,000, release builds) and 6.1; all 518 tests of Wycheproof's
  `x25519_test.json`, 31 of them all zero, among them low-order, non-canonical and twist
  points; and the public key of each of its private keys against X25519(k, 9). Where
  the files come from: `tests/data/SOURCES.md`. The RFC vectors have been compared with
  the text of the RFC.
- **OpenSSL 4.1.0**: 10,000,000 random pairs (`tools/openssl.py`, through ctypes, no C
  built), 2 + 4 million on Zen 5 with all three ladders and 4 million on Zen 3 with
  AVX2 and scalar: public keys and shared secrets equal, the ladders equal to each
  other. A third of the u are public keys, a third random (curve or twist), a third
  random with the top bit set. None of them came out all zero; Wycheproof covers that.
  After the last changes to the code, 1,000,000 pairs again on each of the two.
- **x25519-dalek 2.0.1**: 2000 keys equal, all ladders, in the throw-away comparison.
- **Limits of the arithmetic, proved**: `src/ranges.rs` has integers that are ranges.
  The arithmetic of `field.rs` is a macro, compiled once for `u64` and once for the
  ranges; `tens.rs` and `fives.rs` are generic over their lanes, and the ranges are one
  more kind of lane, which checks also that each factor of a 32-bit (AVX2) or 52-bit
  (IFMA) multiplication is short enough. Given the largest values that the types
  allow, each operation is shown to overflow nowhere, never go below zero and give
  what its type promises; for the vector ladders a whole step is shown to keep the
  points within their limits, which proves it for every step. The type system does
  the rest: a sum of sums does not compile. What enters from elsewhere (the table,
  the conversion from bytes, the constants) is checked in
  `field/tests.rs::limits_of_what_comes_from_elsewhere`.
- **Results at the limits**: every operation against a plain reference (`src/reference.rs`,
  four words and the school method), at all limbs at their limit and near it, and
  random; `to_words` for every number from p - 51 to p + 8211 with what is more than p in
  limb 0, which is as far as the type goes, and from 2^255 - 60 to 2^255 + 199, those from
  2^255 on with the excess in each limb in turn; the inversion; the table entry by entry
  against the ladder; the signed digits; and all ladders against each other for scalars
  that are not clamped, where the last swap matters.
- **All zero or not is public**: why is said in `src/lib.rs`, and the orders of the curve
  and its twist that it rests on are tested in `src/ladder.rs`, but for being prime.
- **Constant time**, in the compiled code:
  - `tests/trace.rs` has the processor run `public_key` and every ladder, one instruction
    after the other, and compares four secrets: all zeroes, all ones and two random ones.
    Every instruction and every address of memory is the same, and so are the flags at
    every conditional jump, which shows a jump on a secret also if it never goes the other
    way. No division is among them. It finds four counter-examples: a branch, a branch
    that is not taken, an address and a division. This is part of `cargo test --release`
    on x86-64 Linux, and says so if the processor cannot run a ladder. It is the check of
    the IFMA ladder, for which valgrind has no instructions. It passed on Zen 5 with all
    three ladders in 12 builds: optimisation levels 1, 2, 3, s and z, no, thin and fat
    LTO, for x86-64, v3, v4 and that processor, and three of them with Rust 1.92; and on
    Zen 3 without IFMA. Run it again with every new compiler.
  - valgrind (`tools/memcheck.sh x25519-simd`) follows the secret itself and not a few
    values of it: no branch and no address depends on it in `public_key` and in the
    scalar and AVX2 ladders, and the counter-example is found.
  - `tools/no_division.sh`: no division, on x86-64 and AArch64.
  - On AArch64 the compiled code (the M4 build) was read: the only conditional branches
    are loops and the choice of ladder, the only indexed loads read scalar bytes and
    digits by their public positions, and `csetm` makes the masks of the look-up.
- **Stack and registers**, in optimised builds: `tests/residue.rs` and
  `tests/secret_key.rs` find nothing of the secret or of the shared secret on the stack
  or in a register after `public_key`, after each ladder, with a peer's key that is taken
  and with four that are refused, and after the life of a `SecretKey`; counter-examples are
  found. They passed in the 12 builds above. The stack is wiped 8 KiB deep; the deepest
  that the work went was 3.6 KiB, in fourteen builds from level 1 up. A `SecretKey` is zeroes
  when its memory is given back, also after a panic (`tests/secret_key.rs`).
- `tools/check.sh x25519-simd` passed on Zen 3 and on Zen 5, with `cargo +1.92.0 check`
  on Zen 5. The release tests also passed on the Apple M4 (macOS), those of the stack and
  the registers included. AddressSanitizer with checks for undefined behaviour and for
  overflow found nothing, in all three ladders. Type-checked with warnings as errors
  for i686, x86-64 gnu and musl Linux; no other standard libraries were at hand.

## What was not done

- Not audited, not fuzzed. The stack, the registers and the compiled code were looked at
  for the builds named, not for every compiler or processor.
- **Without optimisation, secrets stay on the stack**: at `opt-level = 0` the AVX2 ladder
  goes 257 KiB deep and the public key 47, and 8 are wiped. Cargo does not take the
  `opt-level = 2` of this workspace's `dev` profile along to a workspace that depends on
  this crate; that one has to say so itself:

  ```toml
  [profile.dev.package.x25519-simd]
  opt-level = 2
  [profile.dev.package.secret-bytes]
  opt-level = 2
  ```

- Registers are wiped on x86-64 and AArch64 only. A signal that comes *while* the work is
  being done has the kernel put them on the stack, wherever that is; if the program has not
  given signals a stack of their own, the wipe at the end goes over 8 KiB of it.
- The IFMA ladder has not been run under a tool that follows a secret as valgrind does;
  see above for what was done instead. Nor has anything on AArch64.
- dalek was not compared on the Apple M4 (see above); no AArch64 machine but the Mac
  was available, and the scalar code was not run on AArch64 Linux.
- The inversion is Fermat's (254 squarings, 11 multiplications), about a fifth of the
  public key. A constant-time binary GCD (Bernstein and Yang, 2019) would be faster;
  it would need its own proof of the number of steps.
- No vector code for the fixed base.
- On AArch64, PSTATE.DIT is not set. Arm promises data-independent timing of
  instructions only with it set. On Apple's M3 it also turns off the prefetcher that takes
  values in memory for addresses (the GoFetch attack, 2024); on the M1 and M2 it does
  not, say the authors of the attack (<https://gofetch.fail>), who do not mention the M4,
  and we have not looked. Setting it takes an instruction, which the rules of this
  workspace allow only as an intrinsic, and `core::arch` has none for it. This holds for
  every crate here, not only this one.
- The choice of AVX2 over the scalar ladder was measured on AMD only; on Intel it is
  assumed.
