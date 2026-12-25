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
- instructions against e10c8b7, counted through wavey-rt-core on Zen 3 and Zen 5
  with thin LTO, as wavey-rt builds. Not more than there, except:
  - these two XORs at short lengths, of 38 from 0 to 1472 bytes: `xor_slice` at 0,
    33 and 48 bytes by 1 to 3, `mul_add` with coefficient 1 at ten lengths from 1
    to 96 bytes by 1 to 9
  - `mul_sum_copy` and `mul_sum_add` called directly with 5 to 8 sources that all
    have the length of `dst`, by up to 7 (0.3% at 1316 bytes on Zen 3, 1.1% on
    Zen 5); no other number of sources up to 64, at seven lengths from 1 to 1472
- without LTO, wavey-rt's `encode_repair` and its recovery of one lost packet take
  up to 4 instructions more per source than at e10c8b7 (2.1% at most), or about 2
  fewer, depending on the closure they are compiled with: the compiler now expands
  `mul_sum_copy` in them, and the loop that collects the sources may run out of
  registers. Out of line, that function costs 11 to 20 more per call instead
- the environment variable `WAVEY_RT_GF256` is gone; use `set_level`
- `mul_add_4` and `mul_copy_4` are gone; use `mul_sum_add` and `mul_sum_copy`
- `Level` is `#[non_exhaustive]` and `Level::ALL` a slice, so that a level can be
  added without breaking anyone
- x86 targets without SSE2 (soft-float kernels) use the portable level
