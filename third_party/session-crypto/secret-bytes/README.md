# secret-bytes

What every crate of this workspace needs to handle secrets:

- `Mask`: comparing, selecting, swapping and looking up without a branch or an
  index on a secret, also after the optimiser has been over it;
- `wipe`, `wipe_slice`, `Secret`, `Wiping`, `with_clean_stack`, `wipe_registers`:
  overwriting secrets that are no longer needed;
- `fill_random`: random bytes from the operating system, or an error. No other
  source. Where Linux has no `getrandom(2)` or a sandbox forbids it, the kernel's
  generator is read from `/dev/urandom`;
- `memcheck`: marks memory as secret, so that valgrind reports a branch or an
  index on it. Empty in normal builds.

Comparing, selecting and looking up need no stack of their own, so they leave nothing
there: `tests/residue.rs`. That is a property of the build, and two builds are known
where it does not hold. Both are without LTO (`lto = "off"`, which is not Cargo's
default): for size with Rust 1.92, `Mask::look_up` leaves its index; with
`codegen-units = 16` written out, `Mask::equal_bytes` leaves the XOR of two words. So
call them inside `with_clean_stack` when what they work on is secret.

No dependencies, not even `libc`: the few functions of the operating system are
declared here. **Not audited.**

What has been looked at, and how to do it again, is in the
[README of the workspace](../README.md).
