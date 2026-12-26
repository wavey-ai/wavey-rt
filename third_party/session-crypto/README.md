# session-crypto

The cryptography of wavey-rt, in Rust and without anybody else's code: one small
crate for each algorithm, in one place, so that one audit can cover it all.

**Not audited.** Nobody outside has looked at any of this. Do not rely on it for
anything that matters until somebody has.

| Crate | What | State |
|---|---|---|
| [secret-bytes](secret-bytes) | constant-time comparison and selection, wiping, random bytes | done |
| [keccak-simd](keccak-simd) | SHA3-256, SHA3-512, SHAKE128, SHAKE256 (FIPS 202), one input or many at a time | done |
| [ml-kem-simd](ml-kem-simd) | ML-KEM-768 (FIPS 203) | done |
| [x25519-simd](x25519-simd) | X25519 (RFC 7748) | done |
| [aes-gcm-simd](aes-gcm-simd) | AES-256-GCM (FIPS 197, SP 800-38D) | done |
| [ml-dsa-simd](ml-dsa-simd) | ML-DSA-65 (FIPS 204) | done |
| [slh-dsa-simd](slh-dsa-simd) | SLH-DSA-SHA2-128s (FIPS 205) | done |
| [blake3-simd](blake3-simd) | BLAKE3: hash, keyed hash, derivation of keys | done |
| [test-support](test-support) | vector files, what is left on the stack; for tests only | done |

"Done" means written, tested against the official vectors, and reviewed by us; not
audited. The names are working names. Nothing here is on crates.io.

## Rules

- **No dependencies** outside this workspace: normal, build or development. No
  build scripts, no procedural macros, no C. No assembly instructions, but
  `core::arch` intrinsics; an empty `asm!` block may keep the optimiser from
  knowing something (`secret_bytes::opaque`, `secret_bytes::wipe`). The one
  exception is `secret_bytes::memcheck`, which is not in normal builds.
- **No copied code** from other libraries. Written from the standards, and from
  papers that are named where they are used.
- **Constant time**: no branch, no address and no division depends on a secret, in
  the compiled code. Lengths are public.
- **Nothing is left**: secrets are wiped, also on the stack of functions that have
  returned. Not everywhere in the processor's registers: after a call, `aes-gcm-simd`
  leaves 12 to 160 words there that depend on the key, and `ml-kem-simd` some too, the
  shared secret among them (measured on 26 December 2026). They last until something
  else uses the registers. A signal or a panic at that moment can write them to memory.
  A program that minds calls `secret_bytes::wipe_registers()` after its last call.
- Inputs from the network are checked as the standard says. What fails, fails
  closed.
- Rust 1.92, no nightly features, though the pinned compiler is the nightly of
  wavey-rt.
- Vector files are in `tests/data` of each crate, with a `SOURCES.md` that says
  where they are from, their licence, and what was left out.

## How a crate handles secrets

- Functions write secrets through a reference, `out: &mut [u8; 32]`, and do not
  return them: every move of a value may leave a copy behind. The same goes for
  values that own secrets, until they are where they stay: `Box<Secret<T>>`, filled
  after it was made.
- Buffers of secrets are `Secret<[T; N]>`, which is wiped when it goes out of
  scope, whichever way that happens.
- The work of a public function that handles secrets goes into
  `with_clean_stack::<N, _>(|| ...)`, with `N` a little more than the deepest that it
  gets. `tests/residue.rs` shows whether that is enough, for the build it runs in.
- Where something that was made from a secret becomes public (a public key, a
  ciphertext, the answer to "start again?"), `memcheck::mark_public` or
  `Mask::declassify` says so, and a comment says why that is all right.
- Randomness is an argument of the function that does the work, so that vectors can
  be tested; the function for everybody calls `fill_random` and passes its error on.

## Checks

    tools/check.sh [crate...]        all of the following, on Linux
    tools/memcheck.sh <crate>        tests/memcheck.rs under valgrind: branches and
                                     addresses that depend on a secret
    tools/no_division.sh <crate>     divisions in the compiled code
    tools/targets.sh                 type-checks for other systems and processors
    tools/acvp_subset.py             takes the usable tests out of a vector file

`tests/residue.rs` of a crate looks for what is left on the stack; it counts in a
release build, `cargo test --release`. `test_support::registers` does the same for the
registers, where `secret_bytes::wipe_registers` is used. `tools/check.sh` runs those
tests once more in a build for `x86-64-v4` where the processor has AVX-512, and for
`aarch64-unknown-linux-gnu` under qemu-user where qemu, the cross linker and that
standard library are installed; elsewhere it says SKIPPED. Each of the two found
something that no other build showed (25 December 2026).

memcheck sees only code that valgrind can run, and valgrind (3.25) has no AVX-512,
SHA-NI, VAES or GFNI. It says nothing if one is left out: a test has to look at which
kernels have run. For those there is `test_support::trace`, which has the processor run
the compiled code one instruction after the other and compares the way it takes, the
addresses and the flags at conditional jumps for a few secrets: see
`x25519-simd/tests/trace.rs`. x86-64 Linux.

What these do not show: all of it is about one build, by one compiler, for one
processor; and a trace sees only the secrets that it is given.

## Licence

MIT, see [LICENSE](LICENSE). The vector files have their own, see the `SOURCES.md`
next to them.
