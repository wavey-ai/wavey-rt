# Vector files

## RFC 7748

`rfc7748.rsp` has the test vectors of RFC 7748, "Elliptic Curves for Security"
(A. Langley, M. Hamburg, S. Turner, January 2016), sections 5.2 and 6.1, written
out as `name = value` lines: the two single vectors, the iterations after 1, 1000 and
1,000,000 steps, and the keys and the shared secret of section 6.1.

All 14 values were compared with the text of the RFC on 25 December 2026 and are in it,
digit for digit: <https://www.rfc-editor.org/rfc/rfc7748.txt>, SHA-256
`279ca0ecc5e92e2962e27b846986aeb74729d9dd34bd4a04a362f80dcb596ad3`. OpenSSL 4.1.0
computes the same ones (EVP_PKEY_derive, through ctypes, on a build machine).

Licence: the RFC is © IETF Trust and the persons identified as its authors,
under the IETF Trust's Legal Provisions Relating to IETF Documents; its code
components, which test vectors are taken to be, are under the Revised (3-clause)
BSD licence of those provisions.

## Wycheproof

`wycheproof-x25519_test.json` is `testvectors_v1/x25519_test.json` of
<https://github.com/C2SP/wycheproof> at commit
`cb2308fa39a7451e03405ef4796d62dc9924d82d`, unchanged, all 518 tests. SHA-256
`35c3f5231cf25cc640b524d403461deee9e49441d5d915a3a25b2c8ff5adbe7d`.

Licence: Apache License 2.0, © Google LLC and the Wycheproof authors; see `LICENSE`
in that repository.
