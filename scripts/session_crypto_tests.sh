#!/bin/sh
# Runs the tests of our own cryptography, third_party/session-crypto, from the copy that
# wavey-rt builds. Takes some minutes of a release build. `cargo test` here does not run
# them: that is another workspace.
#
#   scripts/session_crypto_tests.sh [arguments of cargo test]
#
# Left out are the tests that read the large vector files, which the copy does not have
# (third_party/session-crypto.files): those of SHA-3, ML-KEM, ML-DSA and SLH-DSA. They run
# in the repository session-crypto. AES-GCM, X25519 and BLAKE3 have all of theirs here.
#
# The target directory is CARGO_TARGET_DIR/session-crypto, or else target/session-crypto:
# nothing is written into the copy.
set -eu
cd "$(dirname "$0")/.."
root=${CARGO_TARGET_DIR:-$PWD/target}
export CARGO_TARGET_DIR="$root/session-crypto"
cd third_party/session-crypto
cargo test --release --locked --no-fail-fast \
    -p secret-bytes -p test-support -p x25519-simd -p aes-gcm-simd -p blake3-simd "$@"
cargo test --release --locked --no-fail-fast \
    -p keccak-simd -p ml-kem-simd -p ml-dsa-simd -p slh-dsa-simd "$@" -- \
    --skip acvp --skip cavp --skip standard_tests:: --skip files_for_the_ \
    --skip coefficients_that_are_too_large --skip wycheproof --skip nist
echo "SESSION-CRYPTO TESTS: OK"
