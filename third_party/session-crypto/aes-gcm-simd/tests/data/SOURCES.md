# Vector files

Excerpts of published test vectors, made by `scripts/extract_vectors.py` from
the original files. Each file names its source in its first lines. They are part
of the tests, not of the library. Copied unchanged from the two versions this
crate started from (wavey-rt `wip/cipher-stack` e054991 and the crate of
24ecc18), where they are byte for byte the same; the AES-128 files of the crate
were left out with AES-128.

| File | Source | Licence | Kept |
|---|---|---|---|
| `nist_cavp_gcm_encrypt_ext_iv_256.txt` | NIST CAVP, `gcmEncryptExtIV256.rsp` in `gcmtestvectors.zip`, <https://csrc.nist.gov/projects/cryptographic-algorithm-validation-program/cavp-testing-block-cipher-modes#GCMVS> | a work of the United States government, not subject to copyright in the United States | every case with Keylen 256, IVlen 96, Taglen 128: 375 of 7875 |
| `nist_cavp_gcm_decrypt_256.txt` | NIST CAVP, `gcmDecrypt256.rsp`, same archive | as above | the same selection: 375 of 7875, 184 genuine and 191 to be refused |
| `wycheproof_aes_gcm_256.txt` | Project Wycheproof, `testvectors_v1/aes_gcm_test.json`, <https://github.com/C2SP/wycheproof> | Apache License 2.0, text in `LICENSE-APACHE-2.0` | every case with keySize 256, ivSize 96, tagSize 128: 66 of 316, 39 valid and 27 invalid |

SHA-256 of the excerpts as they are here:

```text
59816a1b6e25797e5ddc7148b5a8998979017e067b0974012270bdb849ad375f  nist_cavp_gcm_encrypt_ext_iv_256.txt
f57a74c6595836f60fd4e6a575316cdc5999ff8d958209dc547f2aa54b58c3a6  nist_cavp_gcm_decrypt_256.txt
f564f11839bc20458ad4b11b9d07b47f7d08c7e2d5790d78a037b5b5c168e33a  wycheproof_aes_gcm_256.txt
```

**Not recorded**: the date on which the originals were downloaded, the
Wycheproof commit, and the SHA-256 of the original archive and JSON file. The
two versions this crate started from did not note them, and this work had no
network to fetch them again. Whoever has the originals can check the excerpts by
running `scripts/extract_vectors.py <dir> <out>` and comparing.

The test cases of the GCM specification (McGrew and Viega, "The Galois/Counter
Mode of Operation", 2005, test cases 13 to 16) are written into
`src/self_test.rs` and `src/tests.rs`, and FIPS 197 appendices A.3 and C.3 into
`src/soft/mod.rs`.
