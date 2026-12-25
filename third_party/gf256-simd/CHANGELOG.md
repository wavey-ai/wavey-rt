# Changelog

## 0.1.0 (unreleased)

First version as a crate of its own. The code comes from `wavey-rt-core` of
wavey-rt, `src/gf256.rs`: imported at 8ebbca0, with every later change to that
file up to e10c8b7 (830a234, ac6da38 and 054af4f).

Different from that module:

- split into files; builds on Rust 1.89; no features, `std` is required
- `xor_slice`, and `mul_add` with coefficient 1, use a kernel of the active
  level from 128 bytes on instead of a 16-byte loop, and need no loop over
  single bytes
- counted in instructions through wavey-rt-core against e10c8b7, at 38 lengths
  from 0 to 1472 bytes: nothing above it but these two XORs at short lengths,
  `xor_slice` at 0, 33 and 48 bytes by 1 to 3, `mul_add` with coefficient 1 at
  ten lengths from 1 to 96 bytes by 1 to 9
- the environment variable `WAVEY_RT_GF256` is gone; use `set_level`
- `mul_add_4` and `mul_copy_4` are gone; use `mul_sum_add` and `mul_sum_copy`
- `Level` is `#[non_exhaustive]` and `Level::ALL` a slice, so that a level can be
  added without breaking anyone
- x86 targets without SSE2 (soft-float kernels) use the portable level
