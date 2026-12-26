# Original libraries, ours, and Blood's: three-way comparison

| Machine | Processor | Rounds | Measured |
|---|---|---|---|
| Zen 3 (g6-dedicated-8) | AMD EPYC 7713 64-Core Processor | 40 | 2026-12-26 09:02 UTC |
| Zen 5 (g8-dedicated-16-8) | AMD EPYC 9845 160-Core Processor | 40 | 2026-12-26 09:00 UTC |

Lines won: original 2, ours 195, blood 5; no winner in 22 of 224.

(An earlier run on the same day is not used. In it our AES code for processors without AES instructions was
set by the benchmark to its slowest form, which no user gets, and Blood won 27 lines because of that.)

## How to read the tables

Each entry is **processor cycles** ± its 95 % interval · instructions · time, for one operation; fewer is better. A winner is named only if it needs at least 1 % fewer cycles than every library of the other sides with 95 % confidence for all 816 comparisons of this report together, and the times do not say the opposite. `not certain`: these rounds do not tell. `2.10× blood` means: Blood's takes 2.10 times the winner's cycles. Where a side has several libraries its best one is shown, the others are listed under the table.

Control: in 228 lines the first original library ran twice, as if it were two. The rule calls 0 of these pairs different; the largest difference between equal programs is 2.5 %.

Builds: **users**: as its users build it; **native**: for this very processor; **noaes**: for a processor without AES instructions, as its users build it; **noaes-v3**: the same with equal flags, Rust for x86-64-v3 too. Details at the end.

## ML-KEM-768

### ML-KEM-768: key generation

From the two seeds (d, z), so no random numbers are drawn; the public and the private key as bytes.

* Original: Wipes its random input, the secret polynomials and the hash output they came from. Parts of it are formally verified.
* Ours: Also decodes the pair for use, and writes it out as bytes here. The key is on the heap. Wipes its secret working memory and the stack.
* Blood: Wipes all secret seeds, polynomials and hash states.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 92 804 ±0.1 % · 217 154 · 30.5 µs | **30 716** ±0.2 % · 109 893 · 10.1 µs | 80 930 ±0.1 % · 279 286 · 26.6 µs | **Ours**: 3.02× original, 2.63× blood |
| Zen 3 (g6-dedicated-8) | native | 49 068 ±0.4 % · 155 712 · 16.2 µs | **30 941** ±0.3 % · 108 948 · 10.2 µs | 78 315 ±0.2 % · 276 969 · 25.8 µs | **Ours**: 1.59× original, 2.53× blood |
| Zen 5 (g8-dedicated-16-8) | users | 81 988 ±0.1 % · 210 299 · 22.3 µs | **16 961** ±0.2 % · 55 083 · 4.62 µs | 74 428 ±0.1 % · 279 247 · 20.3 µs | **Ours**: 4.83× original, 4.39× blood |
| Zen 5 (g8-dedicated-16-8) | native | 36 242 ±0.3 % · 111 391 · 9.86 µs | **16 800** ±0.2 % · 54 414 · 4.57 µs | 68 967 ±0.3 % · 253 836 · 18.8 µs | **Ours**: 2.16× original, 4.11× blood |

### ML-KEM-768: encapsulation, public key checked

From the seed m; takes the public key as bytes and checks it (FIPS 203, 7.2) before use, as for a peer's key.

* Original: The check is a call of its own (validate_public_key), so the key is decoded twice. Wipes as in key generation.
* Ours: The check, then the rest (EncapsulationKey::new, and what encapsulate does once it has its random bytes). Wipes its secret working memory and the stack.
* Blood: Checks while it decodes. Wipes its working memory.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 86 493 ±0.3 % · 226 389 · 28.5 µs | **27 327** ±0.6 % · 96 020 · 8.99 µs | 89 069 ±0.3 % · 303 174 · 29.3 µs | **Ours**: 3.17× original, 3.26× blood |
| Zen 3 (g6-dedicated-8) | native | 55 860 ±0.4 % · 178 723 · 18.3 µs | **27 526** ±0.5 % · 94 823 · 9.08 µs | 86 396 ±0.2 % · 300 728 · 28.4 µs | **Ours**: 2.03× original, 3.14× blood |
| Zen 5 (g8-dedicated-16-8) | users | 75 093 ±0.1 % · 219 042 · 20.4 µs | **14 486** ±0.4 % · 47 240 · 3.95 µs | 67 728 ±0.6 % · 303 174 · 18.4 µs | **Ours**: 5.18× original, 4.68× blood |
| Zen 5 (g8-dedicated-16-8) | native | 40 326 ±0.2 % · 132 562 · 11.0 µs | **14 473** ±0.3 % · 46 739 · 3.94 µs | 59 707 ±0.4 % · 266 645 · 16.2 µs | **Ours**: 2.79× original, 4.13× blood |

### ML-KEM-768: decapsulation, private key checked

Takes the private key as bytes and checks the hash of the public key in it (FIPS 203, 7.3) each time; implicit rejection.

* Original: validate_private_key, then decapsulate. Wipes its secret working memory.
* Ours: DecapsulationKey::from_bytes, which checks and decodes, then decapsulate. The key is on the heap. Wipes its secret working memory and the stack.
* Blood: Also checks that every coefficient of both keys is reduced; this cannot be turned off. Wipes its working memory.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 98 088 ±0.3 % · 282 088 · 32.3 µs | **37 727** ±0.3 % · 134 594 · 12.5 µs | 99 160 ±0.3 % · 368 271 · 32.6 µs | **Ours**: 2.60× original, 2.63× blood |
| Zen 3 (g6-dedicated-8) | native | 66 710 ±0.3 % · 221 940 · 22.0 µs | **37 797** ±0.2 % · 133 260 · 12.5 µs | 96 692 ±0.3 % · 365 274 · 31.9 µs | **Ours**: 1.76× original, 2.56× blood |
| Zen 5 (g8-dedicated-16-8) | users | 85 537 ±0.1 % · 274 781 · 23.3 µs | **22 247** ±0.3 % · 74 709 · 6.07 µs | 81 989 ±0.5 % · 368 207 · 22.3 µs | **Ours**: 3.84× original, 3.69× blood |
| Zen 5 (g8-dedicated-16-8) | native | 49 695 ±0.2 % · 175 701 · 13.5 µs | **22 260** ±0.2 % · 73 693 · 6.07 µs | 70 850 ±0.2 % · 317 934 · 19.3 µs | **Ours**: 2.23× original, 3.18× blood |

### ML-KEM-768: decapsulation, with one's own key kept ready

The private key is one's own, so nothing of it is checked here; implicit rejection. The key is kept in the best form that the library has for that.

* Original: libcrux-ml-kem-unpacked: its documented unpacked key pair, decoded and with its matrix, in the form for AVX2 (the user has to choose it). libcrux-ml-kem: what wavey-rt called until 25 December 2026; keeps the 2400 bytes, and decodes them and makes the matrix again each time. Both wipe their secret working memory.
* Ours: Keeps the key decoded and with its matrix, so that work is in its key generation. Wipes its secret working memory and the stack.
* Blood: The package's typed key, DecapsKey768: checked once, when it is made from bytes. It keeps the 2400 bytes, and decodes them and makes the matrix again each time. Wipes its working memory.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 40 589 ±0.1 % · 132 212 · 13.4 µs (libcrux-ml-kem-unpacked) | **18 107** ±0.2 % · 64 531 · 5.96 µs | 87 375 ±0.1 % · 326 898 · 28.7 µs | **Ours**: 2.24× original, 4.83× blood |
| Zen 3 (g6-dedicated-8) | native | 32 112 ±0.1 % · 107 595 · 10.6 µs (libcrux-ml-kem-unpacked) | **18 164** ±0.1 % · 64 036 · 5.99 µs | 85 499 ±0.2 % · 323 900 · 28.1 µs | **Ours**: 1.77× original, 4.71× blood |
| Zen 5 (g8-dedicated-16-8) | users | 33 232 ±0.2 % · 130 062 · 9.05 µs (libcrux-ml-kem-unpacked) | **11 027** ±0.2 % · 37 854 · 3.00 µs | 73 123 ±0.5 % · 326 834 · 19.9 µs | **Ours**: 3.01× original, 6.63× blood |
| Zen 5 (g8-dedicated-16-8) | native | 23 009 ±0.5 % · 94 608 · 6.26 µs (libcrux-ml-kem-unpacked) | **11 105** ±0.4 % · 37 167 · 3.03 µs | 60 850 ±0.2 % · 276 675 · 16.6 µs | **Ours**: 2.07× original, 5.48× blood |

<details><summary>The other libraries of a side</summary>

* Zen 3 (g6-dedicated-8), users: libcrux-ml-kem 2.09× the cycles of libcrux-ml-kem-unpacked
* Zen 3 (g6-dedicated-8), native: libcrux-ml-kem 1.75× the cycles of libcrux-ml-kem-unpacked
* Zen 5 (g8-dedicated-16-8), users: libcrux-ml-kem 2.24× the cycles of libcrux-ml-kem-unpacked
* Zen 5 (g8-dedicated-16-8), native: libcrux-ml-kem 1.73× the cycles of libcrux-ml-kem-unpacked

</details>

## X25519

### X25519: public key of a private key

From 32 given bytes, so no random numbers are drawn; clamped; constant time as documented.

* Original: Version 2.0.1, which wavey-rt uses. With its precomputed table (default feature). Wipes the private key, not the working memory.
* Ours: public_key, with its own precomputed table. The caller keeps the private key; wipes the working memory and the stack.
* Blood: With the precomputed comb of its Ed25519. Wipes the private key and the working memory.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 64 177 ±0.3 % · 210 340 · 21.1 µs | **29 103** ±1.9 % · 110 031 · 9.59 µs | 38 823 ±0.0 % · 97 355 · 12.8 µs | **Ours**: 2.21× original, 1.33× blood |
| Zen 3 (g6-dedicated-8) | native | 63 978 ±1.1 % · 161 660 · 21.1 µs | **30 096** ±3.2 % · 110 413 · 9.90 µs | 37 980 ±0.1 % · 95 555 · 12.5 µs | **Ours**: 2.13× original, 1.26× blood |
| Zen 5 (g8-dedicated-16-8) | users | 51 408 ±0.2 % · 209 719 · 14.0 µs | **17 377** ±0.2 % · 64 233 · 4.73 µs | 31 062 ±0.1 % · 97 355 · 8.44 µs | **Ours**: 2.96× original, 1.79× blood |
| Zen 5 (g8-dedicated-16-8) | native | 53 607 ±1.0 % · 158 828 · 14.6 µs | **16 026** ±0.0 % · 60 537 · 4.36 µs | 30 603 ±0.2 % · 93 195 · 8.32 µs | **Ours**: 3.35× original, 1.91× blood |

### X25519: shared secret, low-order keys refused

From private and public key as bytes; an all-zero result is refused.

* Original: was_contributory after the call. Wipes the private key and the secret, not the working memory.
* Ours: shared_secret, which returns an error for an all-zero result. The caller keeps the private key; wipes the working memory and the stack.
* Blood: Wipes the private key, its copy of the secret and the working memory.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 202 885 ±0.1 % · 637 038 · 66.8 µs | **101 378** ±2.9 % · 397 589 · 33.4 µs | 126 381 ±0.0 % · 304 315 · 41.6 µs | **Ours**: 2.00× original, 1.25× blood |
| Zen 3 (g6-dedicated-8) | native | 195 965 ±0.4 % · 527 284 · 64.4 µs | **106 129** ±5.3 % · 399 838 · 34.8 µs | 123 496 ±0.0 % · 297 429 · 40.6 µs | **Ours**: 1.85× original, 1.16× blood |
| Zen 5 (g8-dedicated-16-8) | users | 156 334 ±0.1 % · 637 038 · 42.5 µs | **56 265** ±0.0 % · 162 427 · 15.3 µs | 96 853 ±0.0 % · 304 315 · 26.3 µs | **Ours**: 2.78× original, 1.72× blood |
| Zen 5 (g8-dedicated-16-8) | native | 154 691 ±0.2 % · 537 312 · 42.1 µs | **50 222** ±0.1 % · 142 743 · 13.7 µs | 93 726 ±0.0 % · 298 704 · 25.5 µs | **Ours**: 3.08× original, 1.87× blood |

## AES-256-GCM

### AES-256-GCM: seal

The key is set up before; a new nonce for each message, 24 bytes of associated data, from one buffer into another, 16 bytes of tag.

* Original: As wavey-rt calls it: AesGcm<Aes256Enc, U12>, without the zeroize feature, so it wipes nothing.
* Ours: Leaves nothing of the key stream on the stack, and wipes the key when it is dropped. Without the processor's AES it takes a kernel of its own (bitsliced).
* Blood: AesGcmKey keeps the round keys and the hash key only; the powers it needs, and in software the tables, are made for each message. Wipes key stream and working memory after each. std.crypto also has a form that keeps the software tables (AesGcmHoisted); it is not measured.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 48 | 805 ±0.2 % · 1 607 · 265 ns | **112** ±0.2 % · 320 · 36.8 ns | 322 ±0.1 % · 760 · 106 ns | **Ours**: 7.19× original, 2.87× blood |
| Zen 3 (g6-dedicated-8) | users | 188 | 1 058 ±0.1 % · 2 294 · 348 ns | **210** ±0.2 % · 521 · 69.3 ns | 636 ±0.1 % · 1 604 · 209 ns | **Ours**: 5.03× original, 3.02× blood |
| Zen 3 (g6-dedicated-8) | users | 512 | 1 440 ±0.2 % · 3 422 · 473 ns | **288** ±0.1 % · 763 · 94.6 ns | 803 ±0.1 % · 1 945 · 264 ns | **Ours**: 5.00× original, 2.79× blood |
| Zen 3 (g6-dedicated-8) | users | 1316 | 2 751 ±0.2 % · 6 858 · 903 ns | **654** ±0.2 % · 1 710 · 215 ns | 1 645 ±0.1 % · 3 996 · 540 ns | **Ours**: 4.20× original, 2.51× blood |
| Zen 3 (g6-dedicated-8) | users | 1448 | 2 986 ±0.3 % · 7 439 · 981 ns | **740** ±0.2 % · 1 865 · 244 ns | 1 761 ±0.1 % · 4 270 · 579 ns | **Ours**: 4.03× original, 2.38× blood |
| Zen 3 (g6-dedicated-8) | native | 48 | 387 ±0.5 % · 770 · 127 ns | **113** ±0.2 % · 321 · 37.3 ns | 334 ±0.1 % · 818 · 110 ns | **Ours**: 3.42× original, 2.96× blood |
| Zen 3 (g6-dedicated-8) | native | 188 | 611 ±0.2 % · 1 312 · 201 ns | **211** ±0.2 % · 522 · 69.7 ns | 599 ±0.4 % · 1 521 · 197 ns | **Ours**: 2.90× original, 2.84× blood |
| Zen 3 (g6-dedicated-8) | native | 512 | 780 ±0.2 % · 1 666 · 256 ns | **286** ±0.1 % · 763 · 94.1 ns | 798 ±0.1 % · 1 939 · 262 ns | **Ours**: 2.73× original, 2.79× blood |
| Zen 3 (g6-dedicated-8) | native | 1316 | 1 694 ±0.3 % · 3 768 · 556 ns | **650** ±0.1 % · 1 709 · 214 ns | 1 612 ±0.3 % · 3 933 · 530 ns | **Ours**: 2.61× original, 2.48× blood |
| Zen 3 (g6-dedicated-8) | native | 1448 | 1 628 ±0.5 % · 3 564 · 534 ns | **733** ±0.1 % · 1 866 · 242 ns | 1 723 ±0.1 % · 4 209 · 567 ns | **Ours**: 2.22× original, 2.35× blood |
| Zen 3 (g6-dedicated-8) | noaes | 48 | 7 495 ±0.1 % · 27 749 · 2.46 µs | **1 699** ±0.4 % · 5 112 · 560 ns | 2 338 ±0.2 % · 7 505 · 770 ns | **Ours**: 4.41× original, 1.38× blood |
| Zen 3 (g6-dedicated-8) | noaes | 188 | 13 281 ±0.0 % · 50 012 · 4.36 µs | **2 328** ±0.4 % · 7 014 · 766 ns | 3 972 ±0.1 % · 13 247 · 1.31 µs | **Ours**: 5.71× original, 1.71× blood |
| Zen 3 (g6-dedicated-8) | noaes | 512 | 19 214 ±0.1 % · 75 352 · 6.32 µs | **5 399** ±0.2 % · 17 317 · 1.78 µs | 6 515 ±0.2 % · 21 967 · 2.15 µs | **Ours**: 3.56× original, 1.21× blood |
| Zen 3 (g6-dedicated-8) | noaes | 1316 | 48 868 ±0.1 % · 190 826 · 16.1 µs | **11 143** ±0.5 % · 37 105 · 3.67 µs | 12 021 ±0.1 % · 40 109 · 3.95 µs | **Ours**: 4.39× original, 1.08× blood |
| Zen 3 (g6-dedicated-8) | noaes | 1448 | 53 028 ±0.1 % · 207 139 · 17.4 µs | **11 609** ±0.4 % · 38 901 · 3.81 µs | 12 422 ±0.1 % · 41 297 · 4.08 µs | **Ours**: 4.57× original, 1.07× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 48 | 7 201 ±0.1 % · 25 226 · 2.37 µs | **1 707** ±0.4 % · 5 077 · 562 ns | 2 343 ±0.6 % · 7 505 · 772 ns | **Ours**: 4.22× original, 1.37× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 188 | 13 000 ±0.1 % · 45 799 · 4.27 µs | **2 362** ±0.4 % · 6 963 · 776 ns | 3 982 ±0.4 % · 13 247 · 1.31 µs | **Ours**: 5.50× original, 1.69× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 512 | 18 687 ±0.1 % · 67 098 · 6.15 µs | **5 442** ±0.2 % · 17 162 · 1.79 µs | 6 509 ±0.1 % · 21 967 · 2.14 µs | **Ours**: 3.43× original, 1.20× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 1316 | 48 295 ±0.2 % · 172 864 · 15.9 µs | **11 150** ±0.3 % · 36 737 · 3.67 µs | 12 024 ±0.1 % · 40 109 · 3.96 µs | **Ours**: 4.33× original, 1.08× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 1448 | 52 440 ±0.3 % · 187 621 · 17.2 µs | **11 636** ±0.3 % · 38 515 · 3.84 µs | 12 418 ±0.1 % · 41 297 · 4.09 µs | **Ours**: 4.51× original, 1.07× blood |
| Zen 5 (g8-dedicated-16-8) | users | 48 | 799 ±0.5 % · 1 843 · 217 ns | **54.3** ±0.3 % · 204 · 14.8 ns | 400 ±0.0 % · 760 · 109 ns | **Ours**: 14.72× original, 7.37× blood |
| Zen 5 (g8-dedicated-16-8) | users | 188 | 1 037 ±0.2 % · 2 531 · 282 ns | **78.1** ±0.4 % · 286 · 21.3 ns | 607 ±0.2 % · 1 604 · 165 ns | **Ours**: 13.28× original, 7.77× blood |
| Zen 5 (g8-dedicated-16-8) | users | 512 | 1 259 ±0.2 % · 3 522 · 343 ns | **146** ±0.2 % · 485 · 39.7 ns | 728 ±0.1 % · 1 945 · 198 ns | **Ours**: 8.64× original, 4.99× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1316 | 2 276 ±0.1 % · 6 432 · 619 ns | **325** ±0.0 % · 903 · 88.4 ns | 1 572 ±0.1 % · 3 996 · 427 ns | **Ours**: 7.01× original, 4.84× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1448 | 2 451 ±0.2 % · 6 937 · 667 ns | **338** ±0.1 % · 960 · 92.2 ns | 1 685 ±0.1 % · 4 270 · 458 ns | **Ours**: 7.25× original, 4.98× blood |
| Zen 5 (g8-dedicated-16-8) | native | 48 | 377 ±0.5 % · 725 · 102 ns | **55.6** ±0.3 % · 205 · 15.2 ns | 413 ±0.2 % · 783 · 112 ns | **Ours**: 6.77× original, 7.42× blood |
| Zen 5 (g8-dedicated-16-8) | native | 188 | 563 ±0.4 % · 1 193 · 153 ns | **78.4** ±0.4 % · 287 · 21.4 ns | 578 ±0.1 % · 1 425 · 157 ns | **Ours**: 7.18× original, 7.37× blood |
| Zen 5 (g8-dedicated-16-8) | native | 512 | 802 ±0.1 % · 1 827 · 218 ns | **143** ±0.2 % · 487 · 38.9 ns | 708 ±0.0 % · 1 785 · 193 ns | **Ours**: 5.61× original, 4.95× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1316 | 1 387 ±0.2 % · 2 789 · 378 ns | **322** ±0.0 % · 904 · 87.6 ns | 1 545 ±0.0 % · 3 632 · 420 ns | **Ours**: 4.31× original, 4.80× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1448 | 1 542 ±0.3 % · 3 102 · 420 ns | **335** ±0.1 % · 961 · 91.4 ns | 1 660 ±0.0 % · 3 885 · 451 ns | **Ours**: 4.60× original, 4.95× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 48 | 6 308 ±0.0 % · 27 702 · 1.72 µs | **1 851** ±0.3 % · 4 961 · 505 ns | 2 532 ±0.1 % · 7 296 · 689 ns | **Ours**: 3.41× original, 1.37× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 188 | 11 014 ±0.0 % · 49 965 · 2.99 µs | **2 239** ±0.4 % · 6 867 · 610 ns | 4 163 ±0.1 % · 12 934 · 1.13 µs | **Ours**: 4.92× original, 1.86× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 512 | 15 453 ±0.1 % · 75 305 · 4.20 µs | **5 678** ±0.1 % · 17 166 · 1.55 µs | 7 241 ±0.1 % · 21 652 · 1.97 µs | **Ours**: 2.72× original, 1.28× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 1316 | 39 415 ±0.1 % · 190 781 · 10.7 µs | **11 704** ±0.1 % · 36 960 · 3.19 µs | 13 815 ±0.1 % · 39 796 · 3.76 µs | **Ours**: 3.37× original, 1.18× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 1448 | 42 697 ±0.0 % · 207 094 · 11.6 µs | **12 018** ±0.1 % · 38 756 · 3.28 µs | 14 215 ±0.1 % · 40 984 · 3.87 µs | **Ours**: 3.55× original, 1.18× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 48 | 6 248 ±0.0 % · 25 179 · 1.70 µs | **1 875** ±0.3 % · 4 935 · 511 ns | 2 537 ±0.2 % · 7 303 · 690 ns | **Ours**: 3.33× original, 1.35× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 188 | 11 289 ±0.0 % · 45 752 · 3.07 µs | **2 250** ±1.3 % · 6 825 · 613 ns | 4 163 ±0.1 % · 12 934 · 1.13 µs | **Ours**: 5.02× original, 1.85× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 512 | 16 223 ±0.1 % · 67 051 · 4.42 µs | **5 724** ±0.6 % · 17 020 · 1.56 µs | 7 236 ±0.1 % · 21 652 · 1.97 µs | **Ours**: 2.83× original, 1.26× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 1316 | 41 905 ±0.1 % · 172 819 · 11.4 µs | **11 738** ±0.3 % · 36 601 · 3.20 µs | 13 816 ±0.1 % · 39 796 · 3.76 µs | **Ours**: 3.57× original, 1.18× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 1448 | 45 469 ±0.0 % · 187 576 · 12.4 µs | **12 020** ±0.3 % · 38 379 · 3.28 µs | 14 202 ±0.0 % · 40 984 · 3.87 µs | **Ours**: 3.78× original, 1.18× blood |

### AES-256-GCM: open

As seal; valid messages only. That forged ones are refused is checked before anything is measured.

* Original: Checks the tag, then decrypts: two passes.
* Ours: One pass; takes the text back if the tag is wrong.
* Blood: Checks the tag before it releases any text.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 48 | 799 ±0.3 % · 1 643 · 263 ns | **102** ±0.3 % · 345 · 33.8 ns | 318 ±0.1 % · 810 · 105 ns | **Ours**: 7.80× original, 3.11× blood |
| Zen 3 (g6-dedicated-8) | users | 188 | 1 069 ±0.2 % · 2 330 · 351 ns | **193** ±0.1 % · 562 · 63.7 ns | 649 ±0.2 % · 1 702 · 213 ns | **Ours**: 5.54× original, 3.36× blood |
| Zen 3 (g6-dedicated-8) | users | 512 | 1 432 ±0.2 % · 3 458 · 471 ns | **292** ±0.2 % · 794 · 95.9 ns | 803 ±0.1 % · 2 015 · 264 ns | **Ours**: 4.91× original, 2.75× blood |
| Zen 3 (g6-dedicated-8) | users | 1316 | 2 761 ±0.1 % · 6 894 · 907 ns | **642** ±0.2 % · 1 743 · 211 ns | 1 667 ±0.1 % · 4 094 · 547 ns | **Ours**: 4.30× original, 2.60× blood |
| Zen 3 (g6-dedicated-8) | users | 1448 | 2 998 ±0.3 % · 7 475 · 985 ns | **713** ±0.2 % · 1 898 · 235 ns | 1 768 ±0.1 % · 4 368 · 580 ns | **Ours**: 4.21× original, 2.48× blood |
| Zen 3 (g6-dedicated-8) | native | 48 | 374 ±0.1 % · 786 · 123 ns | **102** ±0.1 % · 347 · 33.6 ns | 328 ±0.1 % · 840 · 108 ns | **Ours**: 3.66× original, 3.21× blood |
| Zen 3 (g6-dedicated-8) | native | 188 | 605 ±0.3 % · 1 328 · 199 ns | **188** ±0.2 % · 551 · 62.0 ns | 615 ±0.3 % · 1 613 · 202 ns | **Ours**: 3.22× original, 3.27× blood |
| Zen 3 (g6-dedicated-8) | native | 512 | 740 ±0.5 % · 1 682 · 243 ns | **289** ±0.2 % · 792 · 95.1 ns | 795 ±0.2 % · 1 961 · 261 ns | **Ours**: 2.56× original, 2.75× blood |
| Zen 3 (g6-dedicated-8) | native | 1316 | 1 694 ±0.4 % · 3 784 · 556 ns | **636** ±0.4 % · 1 740 · 210 ns | 1 636 ±0.1 % · 4 025 · 537 ns | **Ours**: 2.67× original, 2.57× blood |
| Zen 3 (g6-dedicated-8) | native | 1448 | 1 619 ±0.5 % · 3 580 · 532 ns | **706** ±0.3 % · 1 898 · 232 ns | 1 737 ±0.1 % · 4 301 · 570 ns | **Ours**: 2.29× original, 2.46× blood |
| Zen 3 (g6-dedicated-8) | noaes | 48 | 7 482 ±0.1 % · 27 769 · 2.46 µs | **1 690** ±0.5 % · 5 112 · 556 ns | 2 336 ±0.1 % · 7 531 · 770 ns | **Ours**: 4.43× original, 1.38× blood |
| Zen 3 (g6-dedicated-8) | noaes | 188 | 13 301 ±0.0 % · 50 032 · 4.37 µs | **2 333** ±0.4 % · 7 010 · 770 ns | 3 981 ±0.2 % · 13 273 · 1.31 µs | **Ours**: 5.70× original, 1.71× blood |
| Zen 3 (g6-dedicated-8) | noaes | 512 | 19 205 ±0.1 % · 75 372 · 6.32 µs | **5 469** ±0.1 % · 17 315 · 1.80 µs | 6 522 ±0.1 % · 21 993 · 2.15 µs | **Ours**: 3.51× original, 1.19× blood |
| Zen 3 (g6-dedicated-8) | noaes | 1316 | 48 854 ±0.1 % · 190 846 · 16.1 µs | **11 214** ±0.4 % · 37 096 · 3.69 µs | 12 034 ±0.1 % · 40 135 · 3.96 µs | **Ours**: 4.36× original, 1.07× blood |
| Zen 3 (g6-dedicated-8) | noaes | 1448 | 53 015 ±0.1 % · 207 159 · 17.4 µs | **11 630** ±0.3 % · 38 892 · 3.83 µs | 12 419 ±0.0 % · 41 323 · 4.09 µs | **Ours**: 4.56× original, 1.07× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 48 | 7 209 ±0.1 % · 25 245 · 2.37 µs | **1 717** ±0.4 % · 5 081 · 565 ns | 2 340 ±0.2 % · 7 531 · 771 ns | **Ours**: 4.20× original, 1.36× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 188 | 13 003 ±0.1 % · 45 818 · 4.27 µs | **2 364** ±0.5 % · 6 962 · 777 ns | 3 980 ±0.1 % · 13 273 · 1.31 µs | **Ours**: 5.50× original, 1.68× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 512 | 18 695 ±0.1 % · 67 117 · 6.14 µs | **5 526** ±0.1 % · 17 167 · 1.82 µs | 6 513 ±0.0 % · 21 993 · 2.15 µs | **Ours**: 3.38× original, 1.18× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 1316 | 48 258 ±0.1 % · 172 883 · 15.9 µs | **11 287** ±0.3 % · 36 738 · 3.72 µs | 12 036 ±0.1 % · 40 135 · 3.96 µs | **Ours**: 4.28× original, 1.07× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 1448 | 52 391 ±0.1 % · 187 640 · 17.2 µs | **11 742** ±0.4 % · 38 515 · 3.86 µs | 12 426 ±0.1 % · 41 323 · 4.09 µs | **Ours**: 4.46× original, 1.06× blood |
| Zen 5 (g8-dedicated-16-8) | users | 48 | 798 ±0.3 % · 1 879 · 217 ns | **54.9** ±6.9 % · 232 · 15.0 ns | 392 ±0.2 % · 810 · 107 ns | **Ours**: 14.52× original, 7.13× blood |
| Zen 5 (g8-dedicated-16-8) | users | 188 | 1 042 ±0.4 % · 2 567 · 283 ns | **69.8** ±0.4 % · 315 · 19.0 ns | 599 ±0.2 % · 1 702 · 163 ns | **Ours**: 14.92× original, 8.57× blood |
| Zen 5 (g8-dedicated-16-8) | users | 512 | 1 261 ±0.2 % · 3 558 · 343 ns | **137** ±0.3 % · 523 · 37.2 ns | 735 ±0.1 % · 2 015 · 200 ns | **Ours**: 9.22× original, 5.38× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1316 | 2 277 ±0.1 % · 6 468 · 619 ns | **263** ±0.1 % · 944 · 71.8 ns | 1 562 ±0.1 % · 4 094 · 425 ns | **Ours**: 8.64× original, 5.93× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1448 | 2 450 ±0.2 % · 6 973 · 667 ns | **285** ±0.1 % · 1 003 · 77.6 ns | 1 667 ±0.0 % · 4 368 · 453 ns | **Ours**: 8.61× original, 5.86× blood |
| Zen 5 (g8-dedicated-16-8) | native | 48 | 352 ±0.5 % · 743 · 95.8 ns | **49.3** ±0.4 % · 227 · 13.5 ns | 401 ±0.1 % · 809 · 109 ns | **Ours**: 7.14× original, 8.13× blood |
| Zen 5 (g8-dedicated-16-8) | native | 188 | 545 ±0.1 % · 1 211 · 148 ns | **69.0** ±0.2 % · 310 · 18.8 ns | 555 ±0.1 % · 1 512 · 151 ns | **Ours**: 7.90× original, 8.05× blood |
| Zen 5 (g8-dedicated-16-8) | native | 512 | 780 ±0.2 % · 1 845 · 212 ns | **135** ±0.1 % · 518 · 36.9 ns | 704 ±0.0 % · 1 802 · 192 ns | **Ours**: 5.76× original, 5.20× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1316 | 1 369 ±0.1 % · 2 807 · 373 ns | **270** ±0.0 % · 938 · 73.6 ns | 1 528 ±0.1 % · 3 719 · 416 ns | **Ours**: 5.07× original, 5.66× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1448 | 1 528 ±0.2 % · 3 120 · 416 ns | **290** ±0.1 % · 997 · 79.0 ns | 1 636 ±0.1 % · 3 972 · 445 ns | **Ours**: 5.27× original, 5.65× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 48 | 6 285 ±0.0 % · 27 722 · 1.71 µs | **1 837** ±0.4 % · 4 961 · 500 ns | 2 541 ±0.2 % · 7 322 · 692 ns | **Ours**: 3.42× original, 1.38× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 188 | 11 006 ±0.0 % · 49 985 · 2.99 µs | **2 253** ±0.3 % · 6 863 · 614 ns | 4 152 ±0.1 % · 12 960 · 1.13 µs | **Ours**: 4.89× original, 1.84× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 512 | 15 456 ±0.0 % · 75 325 · 4.19 µs | **5 716** ±0.1 % · 17 164 · 1.56 µs | 7 222 ±0.1 % · 21 678 · 1.97 µs | **Ours**: 2.70× original, 1.26× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 1316 | 39 408 ±0.0 % · 190 801 · 10.7 µs | **11 728** ±0.1 % · 36 951 · 3.20 µs | 13 803 ±0.1 % · 39 822 · 3.76 µs | **Ours**: 3.36× original, 1.18× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 1448 | 42 689 ±0.0 % · 207 114 · 11.6 µs | **12 045** ±0.1 % · 38 747 · 3.29 µs | 14 210 ±0.1 % · 41 010 · 3.87 µs | **Ours**: 3.54× original, 1.18× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 48 | 6 255 ±0.1 % · 25 198 · 1.70 µs | **1 846** ±0.2 % · 4 939 · 503 ns | 2 542 ±0.2 % · 7 322 · 692 ns | **Ours**: 3.39× original, 1.38× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 188 | 11 300 ±0.1 % · 45 771 · 3.07 µs | **2 261** ±1.2 % · 6 824 · 616 ns | 4 156 ±0.2 % · 12 960 · 1.13 µs | **Ours**: 5.00× original, 1.84× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 512 | 16 229 ±0.1 % · 67 070 · 4.42 µs | **5 749** ±0.5 % · 17 025 · 1.57 µs | 7 229 ±0.1 % · 21 678 · 1.97 µs | **Ours**: 2.82× original, 1.26× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 1316 | 41 924 ±0.1 % · 172 838 · 11.4 µs | **11 753** ±0.2 % · 36 602 · 3.20 µs | 13 808 ±0.1 % · 39 822 · 3.76 µs | **Ours**: 3.57× original, 1.17× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 1448 | 45 482 ±0.1 % · 187 595 · 12.4 µs | **12 066** ±0.2 % · 38 379 · 3.29 µs | 14 224 ±0.1 % · 41 010 · 3.87 µs | **Ours**: 3.77× original, 1.18× blood |

### AES-256-GCM: new key, then seal 48 bytes

The key set-up, as a server meets it with many peers of few packets: key schedule, hash key, one message.

* Original: Does not wipe the key when it is dropped (wavey-rt wipes it itself).
* Ours: Wipes the key when it is dropped.
* Blood: Does not wipe the key when it is dropped, unless asked.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 1 149 ±0.5 % · 2 369 · 378 ns | **568** ±0.6 % · 1 537 · 187 ns | 1 421 ±0.2 % · 3 559 · 466 ns | **Ours**: 2.03× original, 2.50× blood |
| Zen 3 (g6-dedicated-8) | native | 609 ±0.4 % · 1 163 · 200 ns | **548** ±0.5 % · 1 496 · 181 ns | 1 428 ±0.2 % · 3 556 · 469 ns | **Ours**: 1.11× original, 2.61× blood |
| Zen 3 (g6-dedicated-8) | noaes | 10 664 ±0.0 % · 39 624 · 3.51 µs | **3 278** ±0.2 % · 10 348 · 1.08 µs | 4 678 ±0.2 % · 14 371 · 1.54 µs | **Ours**: 3.25× original, 1.43× blood |
| Zen 3 (g6-dedicated-8) | noaes-v3 | 10 426 ±0.1 % · 36 893 · 3.43 µs | **3 235** ±0.5 % · 9 704 · 1.07 µs | 4 674 ±0.1 % · 14 371 · 1.54 µs | **Ours**: 3.22× original, 1.45× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1 141 ±0.3 % · 2 706 · 311 ns | **459** ±0.2 % · 1 250 · 125 ns | 1 598 ±0.3 % · 3 511 · 435 ns | **Ours**: 2.49× original, 3.48× blood |
| Zen 5 (g8-dedicated-16-8) | native | 505 ±0.4 % · 1 058 · 138 ns | **450** ±0.2 % · 1 196 · 123 ns | 1 409 ±0.2 % · 2 657 · 383 ns | **Ours**: 1.12× original, 3.13× blood |
| Zen 5 (g8-dedicated-16-8) | noaes | 9 029 ±0.1 % · 39 559 · 2.45 µs | **3 358** ±0.4 % · 9 961 · 915 ns | 5 225 ±0.2 % · 13 903 · 1.42 µs | **Ours**: 2.69× original, 1.56× blood |
| Zen 5 (g8-dedicated-16-8) | noaes-v3 | 8 993 ±0.0 % · 36 846 · 2.44 µs | **3 243** ±0.4 % · 9 326 · 885 ns | 5 223 ±0.2 % · 13 910 · 1.42 µs | **Ours**: 2.77× original, 1.61× blood |

## SHA-3

### SHA-3: SHA3-256

One message at a time, in one call. 1184 bytes is an ML-KEM-768 public key.

* Original: sha3 in its current release, 0.12. wavey-rt has 0.10.9, an older line, only through fips204 and fips205; it needs a third more instructions on Zen 3 and twice as many on Zen 5. libcrux-sha3 wipes the state, sha3 does not (its zeroize feature is off by default).
* Ours: Wipes the state and the stack.
* Blood: What ml-kem-blood uses. Wipes the state.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 32 | 1 266 ±0.2 % · 4 811 · 416 ns (sha3) | 1 157 ±0.3 % · 4 953 · 382 ns | **1 025** ±0.3 % · 4 696 · 338 ns | **Blood**: 1.24× original, 1.13× ours |
| Zen 3 (g6-dedicated-8) | users | 1184 | 10 696 ±0.1 % · 41 953 · 3.53 µs (sha3) | 8 969 ±0.0 % · 41 148 · 2.95 µs | 8 943 ±0.0 % · 41 433 · 2.94 µs | – (less than 2 % apart) |
| Zen 3 (g6-dedicated-8) | native | 32 | 1 194 ±0.5 % · 5 048 · 393 ns (libcrux-sha3) | 1 157 ±0.3 % · 4 963 · 381 ns | **1 005** ±0.4 % · 4 696 · 331 ns | **Blood**: 1.19× original, 1.15× ours |
| Zen 3 (g6-dedicated-8) | native | 1184 | 10 072 ±0.1 % · 44 100 · 3.32 µs (libcrux-sha3) | 8 988 ±0.2 % · 41 247 · 2.97 µs | **8 747** ±0.2 % · 41 433 · 2.89 µs | **Blood**: 1.15× original, 1.03× ours |
| Zen 5 (g8-dedicated-16-8) | users | 32 | 1 039 ±0.1 % · 3 121 · 283 ns (sha3) | **886** ±0.2 % · 3 276 · 241 ns | 914 ±0.1 % · 4 696 · 249 ns | **Ours**: 1.17× original, 1.03× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1184 | 8 594 ±0.0 % · 26 879 · 2.34 µs (sha3) | **7 134** ±0.0 % · 26 534 · 1.94 µs | 8 023 ±0.1 % · 41 433 · 2.18 µs | **Ours**: 1.20× original, 1.12× blood |
| Zen 5 (g8-dedicated-16-8) | native | 32 | 1 043 ±0.3 % · 3 067 · 284 ns (sha3) | **898** ±0.2 % · 3 262 · 245 ns | 925 ±0.1 % · 4 690 · 252 ns | **Ours**: 1.16× original, 1.03× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1184 | 8 753 ±0.2 % · 44 093 · 2.38 µs (libcrux-sha3) | **7 428** ±0.0 % · 26 500 · 2.02 µs | 8 125 ±0.2 % · 41 379 · 2.21 µs | **Ours**: 1.18× original, 1.09× blood |

<details><summary>The other libraries of a side</summary>

* Zen 3 (g6-dedicated-8), users, 32: libcrux-sha3 1.10× the cycles of sha3
* Zen 3 (g6-dedicated-8), users, 1184: libcrux-sha3 1.09× the cycles of sha3
* Zen 3 (g6-dedicated-8), native, 32: sha3 1.00× the cycles of libcrux-sha3
* Zen 3 (g6-dedicated-8), native, 1184: sha3 1.01× the cycles of libcrux-sha3
* Zen 5 (g8-dedicated-16-8), users, 32: libcrux-sha3 1.14× the cycles of sha3
* Zen 5 (g8-dedicated-16-8), users, 1184: libcrux-sha3 1.20× the cycles of sha3
* Zen 5 (g8-dedicated-16-8), native, 32: libcrux-sha3 1.01× the cycles of sha3
* Zen 5 (g8-dedicated-16-8), native, 1184: sha3 1.02× the cycles of libcrux-sha3

</details>

### SHA-3: SHAKE128, 34 bytes in, 504 out

What ML-KEM needs for one entry of its matrix, one at a time, in one call.

* Original: shake is where the authors of sha3 have moved SHAKE128. libcrux-sha3 wipes the state, shake does not.
* Ours: Wipes the state and the stack.
* Blood: Wipes the state.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 3 640 ±0.2 % · 14 143 · 1.20 µs (shake) | 3 139 ±0.1 % · 14 184 · 1.03 µs | **2 992** ±0.1 % · 13 928 · 985 ns | **Blood**: 1.22× original, 1.05× ours |
| Zen 3 (g6-dedicated-8) | native | 3 331 ±0.3 % · 14 876 · 1.10 µs (libcrux-sha3) | 3 144 ±0.1 % · 14 254 · 1.04 µs | **2 927** ±0.1 % · 13 928 · 966 ns | **Blood**: 1.14× original, 1.07× ours |
| Zen 5 (g8-dedicated-16-8) | users | 2 939 ±0.1 % · 9 099 · 799 ns (shake) | **2 443** ±0.1 % · 9 273 · 665 ns | 2 676 ±0.1 % · 13 928 · 727 ns | **Ours**: 1.20× original, 1.10× blood |
| Zen 5 (g8-dedicated-16-8) | native | 2 996 ±0.1 % · 9 009 · 816 ns (shake) | **2 535** ±0.2 % · 9 589 · 691 ns | 2 708 ±0.1 % · 13 910 · 737 ns | **Ours**: 1.18× original, 1.07× blood |

<details><summary>The other libraries of a side</summary>

* Zen 3 (g6-dedicated-8), users: libcrux-sha3 1.12× the cycles of shake
* Zen 3 (g6-dedicated-8), native: shake 1.03× the cycles of libcrux-sha3
* Zen 5 (g8-dedicated-16-8), users: libcrux-sha3 1.21× the cycles of shake
* Zen 5 (g8-dedicated-16-8), native: libcrux-sha3 1.64× the cycles of shake

</details>

### SHA-3: SHAKE128, four at once

Four messages of 34 bytes to 504 bytes each: how ML-KEM is fast with AVX2. One operation is all four.

* Original: libcrux-sha3's avx2::x4 module, which is meant for libcrux's own crates, called as they call it: from a function compiled for AVX2.
* Ours: shake128_batch::<4>. Wipes the states and the stack.
* Blood: **not comparable.** Blood's std.crypto has no four-way SHAKE128 to call; ml-kem-blood's sampling is not public.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 12 416 ±0.1 % · 24 105 · 4.09 µs | **4 789** ±2.9 % · 18 264 · 1.58 µs | not comparable | **Ours** (of two): 2.59× original |
| Zen 3 (g6-dedicated-8) | native | 4 982 ±0.1 % · 19 246 · 1.64 µs | **4 592** ±0.4 % · 18 326 · 1.52 µs | not comparable | **Ours** (of two): 1.09× original |
| Zen 5 (g8-dedicated-16-8) | users | 10 831 ±0.0 % · 24 051 · 2.95 µs | **2 668** ±0.2 % · 10 529 · 728 ns | not comparable | **Ours** (of two): 4.06× original |
| Zen 5 (g8-dedicated-16-8) | native | 2 847 ±0.2 % · 9 759 · 777 ns | **2 746** ±0.1 % · 10 591 · 748 ns | not comparable | **Ours** (of two): 1.04× original |

## ML-DSA-65

### ML-DSA-65: key generation

From the seed, so no random numbers are drawn; both keys as bytes.

* Original: Builds both keys in their unpacked form and packs them again. Wipes the private key, the hash states and, after hashing secrets, 2 KiB of stack.
* Ours: Builds both keys in their unpacked form, on the heap, and writes them out as bytes here. Wipes the private key, the working memory and the stack.
* Blood: Wipes the secret polynomials.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 1.12 M ±0.7 % · 3.90 M · 369 µs | **222 382** ±1.3 % · 773 010 · 73.2 µs | 354 074 ±0.2 % · 1.35 M · 117 µs | **Ours**: 5.03× original, 1.59× blood |
| Zen 3 (g6-dedicated-8) | native | 781 108 ±0.9 % · 2.49 M · 258 µs | **225 510** ±0.5 % · 765 827 · 74.4 µs | 346 382 ±0.1 % · 1.35 M · 114 µs | **Ours**: 3.46× original, 1.54× blood |
| Zen 5 (g8-dedicated-16-8) | users | 916 987 ±0.2 % · 3.83 M · 249 µs | **134 115** ±0.3 % · 551 904 · 36.5 µs | 318 136 ±0.2 % · 1.35 M · 86.5 µs | **Ours**: 6.84× original, 2.37× blood |
| Zen 5 (g8-dedicated-16-8) | native | 758 625 ±0.1 % · 1.91 M · 207 µs | **122 123** ±0.3 % · 441 303 · 33.3 µs | 321 906 ±0.2 % · 1.32 M · 87.5 µs | **Ours**: 6.21× original, 2.64× blood |

### ML-DSA-65: signing, from the key's bytes

The deterministic signature (rnd = 0) of 64 bytes with a 21-byte context; one key and the same 64 messages for all, so the same number of rejected attempts. The key is decoded and expanded each time.

* Original: Portable code, with sha3 0.10.9, which it asks for. Wipes the keys, the hash states and, after hashing secrets, 2 KiB of stack.
* Ours: SigningKey::from_expanded, then sign_deterministic. Reading the key makes the public key again and checks every byte that follows from the others, which is more work than the others do. The next table signs the same messages with the same key without that. Wipes the private key, the working memory and the stack.
* Blood: Wipes its working memory.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 3.11 M ±0.5 % · 9.48 M · 1.02 ms | **610 054** ±0.7 % · 2.01 M · 201 µs | 1.41 M ±0.3 % · 5.80 M · 462 µs | **Ours**: 5.09× original, 2.31× blood |
| Zen 3 (g6-dedicated-8) | native | 2.21 M ±0.6 % · 6.11 M · 729 µs | **609 906** ±0.7 % · 1.98 M · 201 µs | 1.35 M ±0.4 % · 5.73 M · 445 µs | **Ours**: 3.63× original, 2.22× blood |
| Zen 5 (g8-dedicated-16-8) | users | 2.34 M ±0.1 % · 9.35 M · 637 µs | **402 359** ±0.8 % · 1.55 M · 110 µs | 1.12 M ±0.0 % · 5.80 M · 304 µs | **Ours**: 5.82× original, 2.78× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1.85 M ±0.1 % · 4.99 M · 504 µs | **332 717** ±1.2 % · 1.09 M · 90.9 µs | 1.15 M ±0.1 % · 5.56 M · 312 µs | **Ours**: 5.57× original, 3.44× blood |

### ML-DSA-65: signing, with a key kept ready

The same key and messages as in the table above, so the difference is the work on the key. How a server signs: the key is kept in the best form that the library has for that.

* Original: PrivateKey: decoded, its matrix made again for each signature.
* Ours: SigningKey: decoded and checked before, and its matrix kept.
* Blood: The package's typed key, SigningKey65. It keeps the 4032 bytes, and decodes and expands them each time: the same work as above.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 2.93 M ±0.6 % · 8.95 M · 963 µs | **379 623** ±0.3 % · 1.31 M · 125 µs | 1.39 M ±0.3 % · 5.80 M · 456 µs | **Ours**: 7.72× original, 3.65× blood |
| Zen 3 (g6-dedicated-8) | native | 2.10 M ±0.6 % · 5.82 M · 692 µs | **382 538** ±0.3 % · 1.29 M · 126 µs | 1.34 M ±0.3 % · 5.73 M · 440 µs | **Ours**: 5.50× original, 3.50× blood |
| Zen 5 (g8-dedicated-16-8) | users | 2.21 M ±0.1 % · 8.84 M · 601 µs | **272 051** ±1.5 % · 1.05 M · 74.2 µs | 1.12 M ±0.0 % · 5.80 M · 304 µs | **Ours**: 8.12× original, 4.11× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1.77 M ±0.1 % · 4.77 M · 481 µs | **210 848** ±0.5 % · 698 091 · 57.6 µs | 1.15 M ±0.1 % · 5.56 M · 312 µs | **Ours**: 8.38× original, 5.44× blood |

### ML-DSA-65: verification, from the key's bytes

Valid signatures only, 16 of those above; the public key is decoded and expanded each time, as for a peer's key.


| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 674 431 ±0.7 % · 2.50 M · 222 µs | **160 827** ±1.8 % · 561 388 · 53.1 µs | 294 444 ±0.8 % · 1.26 M · 97.1 µs | **Ours**: 4.19× original, 1.83× blood |
| Zen 3 (g6-dedicated-8) | native | 498 321 ±0.7 % · 1.76 M · 164 µs | **157 460** ±0.7 % · 549 543 · 52.2 µs | 286 199 ±0.5 % · 1.26 M · 94.4 µs | **Ours**: 3.16× original, 1.82× blood |
| Zen 5 (g8-dedicated-16-8) | users | 530 215 ±0.1 % · 2.46 M · 144 µs | **94 813** ±0.2 % · 351 155 · 25.8 µs | 242 616 ±0.1 % · 1.26 M · 66.0 µs | **Ours**: 5.59× original, 2.56× blood |
| Zen 5 (g8-dedicated-16-8) | native | 505 394 ±0.2 % · 1.38 M · 138 µs | **88 110** ±0.3 % · 283 678 · 24.0 µs | 249 031 ±0.1 % · 1.21 M · 67.8 µs | **Ours**: 5.74× original, 2.83× blood |

### ML-DSA-65: verification, with a key kept ready

The same key and signatures as in the table above; the key is kept in the best form that the library has for that.

* Original: PublicKey: decoded and hashed, its matrix made again for each signature.
* Ours: VerifyingKey: decoded and hashed before, and its matrix kept.
* Blood: The package's typed key, VerifyingKey65. It keeps the 1952 bytes, and decodes, hashes and expands them each time: the same work as above.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 582 057 ±0.6 % · 2.17 M · 192 µs | **40 426** ±0.3 % · 142 279 · 13.4 µs | 292 855 ±0.3 % · 1.26 M · 96.5 µs | **Ours**: 14.40× original, 7.24× blood |
| Zen 3 (g6-dedicated-8) | native | 438 331 ±0.6 % · 1.56 M · 144 µs | **40 072** ±0.8 % · 135 567 · 13.2 µs | 285 331 ±0.3 % · 1.26 M · 93.8 µs | **Ours**: 10.94× original, 7.12× blood |
| Zen 5 (g8-dedicated-16-8) | users | 456 752 ±0.1 % · 2.14 M · 124 µs | **32 380** ±0.7 % · 124 496 · 8.82 µs | 242 506 ±0.1 % · 1.26 M · 66.0 µs | **Ours**: 14.11× original, 7.49× blood |
| Zen 5 (g8-dedicated-16-8) | native | 451 266 ±0.2 % · 1.24 M · 123 µs | **25 112** ±0.2 % · 79 531 · 6.85 µs | 249 037 ±0.1 % · 1.21 M · 67.7 µs | **Ours**: 17.97× original, 9.92× blood |

## SLH-DSA-SHA2-128s

### SLH-DSA-SHA2-128s: key generation

From the three seeds, so no random numbers are drawn.


| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 112.28 M ±0.0 % · 186.04 M · 36.8 ms | **19.97 M** ±0.1 % · 51.69 M · 6.57 ms | 79.38 M ±0.2 % · 154.80 M · 26.1 ms | **Ours**: 5.62× original, 3.98× blood |
| Zen 3 (g6-dedicated-8) | native | 100.84 M ±0.2 % · 146.94 M · 33.1 ms | **20.51 M** ±0.1 % · 43.99 M · 6.76 ms | 73.72 M ±0.2 % · 147.86 M · 24.2 ms | **Ours**: 4.92× original, 3.59× blood |
| Zen 5 (g8-dedicated-16-8) | users | 115.62 M ±0.1 % · 188.63 M · 31.4 ms | **10.88 M** ±0.4 % · 29.82 M · 2.97 ms | 71.05 M ±1.4 % · 155.31 M · 19.3 ms | **Ours**: 10.62× original, 6.53× blood |
| Zen 5 (g8-dedicated-16-8) | native | 121.07 M ±0.8 % · 152.75 M · 32.9 ms | **11.18 M** ±1.7 % · 29.26 M · 3.05 ms | 67.87 M ±0.2 % · 146.97 M · 18.5 ms | **Ours**: 10.83× original, 6.07× blood |

### SLH-DSA-SHA2-128s: signing, with a key kept ready

The deterministic signature of 1968 bytes (a wavey-rt certificate) with a 25-byte context.

* Original: Wipes its copies of the key, and 2 KiB of stack after each pair of secret hashes in its FORS trees, which is part of its time.
* Ours: Verifies every signature that it has made, which is part of its time (the others do not). Wipes its working memory.
* Blood: Wipes its hash states.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 876.76 M ±0.9 % · 1.46 G · 288 ms | **155.26 M** ±0.0 % · 401.38 M · 51.0 ms | 605.79 M ±0.5 % · 1.18 G · 199 ms | **Ours**: 5.65× original, 3.90× blood |
| Zen 3 (g6-dedicated-8) | native | 790.26 M ±0.6 % · 1.16 G · 259 ms | **162.35 M** ±0.1 % · 341.44 M · 53.3 ms | 565.43 M ±0.8 % · 1.13 G · 186 ms | **Ours**: 4.87× original, 3.48× blood |
| Zen 5 (g8-dedicated-16-8) | users | 895.82 M ±0.2 % · 1.47 G · 243 ms | **85.77 M** ±0.4 % · 238.12 M · 23.3 ms | 535.20 M ±1.2 % · 1.19 G · 145 ms | **Ours**: 10.45× original, 6.24× blood |
| Zen 5 (g8-dedicated-16-8) | native | 930.79 M ±0.3 % · 1.20 G · 253 ms | **87.35 M** ±2.1 % · 229.89 M · 23.8 ms | 522.14 M ±1.3 % · 1.12 G · 142 ms | **Ours**: 10.66× original, 5.98× blood |

### SLH-DSA-SHA2-128s: verification

Valid signatures only, of the same certificates.


| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 908 541 ±0.2 % · 1.53 M · 299 µs | **197 695** ±0.0 % · 495 342 · 65.1 µs | 639 524 ±0.7 % · 1.26 M · 211 µs | **Ours**: 4.60× original, 3.23× blood |
| Zen 3 (g6-dedicated-8) | native | 831 781 ±2.0 % · 1.22 M · 273 µs | **201 594** ±0.0 % · 421 156 · 66.4 µs | 593 462 ±0.2 % · 1.20 M · 195 µs | **Ours**: 4.13× original, 2.94× blood |
| Zen 5 (g8-dedicated-16-8) | users | 937 270 ±0.3 % · 1.55 M · 255 µs | **236 623** ±0.0 % · 495 110 · 64.5 µs | 561 337 ±0.4 % · 1.26 M · 153 µs | **Ours**: 3.96× original, 2.37× blood |
| Zen 5 (g8-dedicated-16-8) | native | 964 957 ±0.1 % · 1.26 M · 262 µs | **237 967** ±0.0 % · 404 031 · 64.8 µs | 542 382 ±0.7 % · 1.19 M · 148 µs | **Ours**: 4.05× original, 2.28× blood |

## BLAKE3

### BLAKE3: keyed hash

One call, one thread. 47 and 59 bytes are wavey-rt's cookies for IPv4 and IPv6, 2336 its handshake transcript.

* Original: With its default features, which on x86-64 include assembly for SSE, AVX2 and AVX-512 (built by a C compiler). Wipes nothing.
* Ours: Pure Rust. Overwrites the stack that it used and clears the registers.
* Blood: Wipes the key words and every keyed state.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 47 | 300 ±0.1 % · 659 · 98.9 ns | **279** ±0.1 % · 729 · 92.0 ns | 334 ±0.5 % · 617 · 110 ns | **Ours**: 1.08× original, 1.20× blood |
| Zen 3 (g6-dedicated-8) | users | 59 | 301 ±0.1 % · 659 · 99.1 ns | **279** ±0.2 % · 729 · 91.8 ns | 330 ±0.9 % · 617 · 109 ns | **Ours**: 1.08× original, 1.18× blood |
| Zen 3 (g6-dedicated-8) | users | 512 | 1 876 ±0.2 % · 4 052 · 619 ns | **1 838** ±0.0 % · 4 068 · 606 ns | 1 913 ±0.4 % · 3 430 · 630 ns | **Ours**: 1.02× original, 1.04× blood |
| Zen 3 (g6-dedicated-8) | users | 2336 | 5 358 ±0.0 % · 10 752 · 1.76 µs | **4 633** ±0.2 % · 11 723 · 1.52 µs | 9 760 ±0.1 % · 17 073 · 3.21 µs | **Ours**: 1.16× original, 2.11× blood |
| Zen 3 (g6-dedicated-8) | native | 47 | 320 ±0.8 % · 638 · 105 ns | **285** ±0.1 % · 656 · 93.9 ns | 342 ±0.5 % · 616 · 113 ns | **Ours**: 1.13× original, 1.20× blood |
| Zen 3 (g6-dedicated-8) | native | 59 | 320 ±0.6 % · 638 · 106 ns | **285** ±0.1 % · 656 · 94.0 ns | 337 ±1.6 % · 616 · 111 ns | **Ours**: 1.12× original, 1.18× blood |
| Zen 3 (g6-dedicated-8) | native | 512 | 1 893 ±0.1 % · 4 038 · 625 ns | 1 884 ±0.0 % · 3 506 · 621 ns | 1 940 ±0.1 % · 3 428 · 640 ns | – (less than 2 % apart) |
| Zen 3 (g6-dedicated-8) | native | 2336 | 5 396 ±0.0 % · 10 706 · 1.77 µs | **4 689** ±0.2 % · 11 532 · 1.54 µs | 9 918 ±0.1 % · 17 053 · 3.26 µs | **Ours**: 1.15× original, 2.12× blood |
| Zen 5 (g8-dedicated-16-8) | users | 47 | 412 ±0.0 % · 545 · 112 ns | **257** ±0.2 % · 1 144 · 70.0 ns | 510 ±0.3 % · 617 · 139 ns | **Ours**: 1.60× original, 1.98× blood |
| Zen 5 (g8-dedicated-16-8) | users | 59 | 412 ±0.0 % · 545 · 112 ns | **258** ±0.1 % · 1 144 · 70.2 ns | 510 ±0.3 % · 617 · 138 ns | **Ours**: 1.60× original, 1.98× blood |
| Zen 5 (g8-dedicated-16-8) | users | 512 | 2 711 ±0.0 % · 3 203 · 737 ns | **1 724** ±0.1 % · 7 322 · 469 ns | 3 439 ±0.0 % · 3 430 · 934 ns | **Ours**: 1.57× original, 1.99× blood |
| Zen 5 (g8-dedicated-16-8) | users | 2336 | 7 687 ±0.0 % · 9 145 · 2.09 µs | **6 171** ±0.0 % · 8 843 · 1.68 µs | 17 201 ±0.0 % · 16 967 · 4.67 µs | **Ours**: 1.25× original, 2.79× blood |
| Zen 5 (g8-dedicated-16-8) | native | 47 | 415 ±0.0 % · 522 · 113 ns | **264** ±0.6 % · 1 140 · 71.8 ns | 446 ±0.7 % · 534 · 121 ns | **Ours**: 1.58× original, 1.69× blood |
| Zen 5 (g8-dedicated-16-8) | native | 59 | 415 ±0.0 % · 522 · 113 ns | **264** ±0.4 % · 1 140 · 71.8 ns | 444 ±0.3 % · 534 · 121 ns | **Ours**: 1.58× original, 1.68× blood |
| Zen 5 (g8-dedicated-16-8) | native | 512 | 2 711 ±0.0 % · 3 187 · 737 ns | **1 926** ±0.1 % · 7 452 · 525 ns | 2 900 ±0.3 % · 2 772 · 789 ns | **Ours**: 1.41× original, 1.51× blood |
| Zen 5 (g8-dedicated-16-8) | native | 2336 | 7 698 ±0.0 % · 9 080 · 2.09 µs | **6 190** ±0.0 % · 8 806 · 1.68 µs | 14 629 ±0.0 % · 13 610 · 3.98 µs | **Ours**: 1.24× original, 2.36× blood |

## GF(2^8)

### GF(2^8): sum of k sources times k coefficients

One repair symbol of k packets, polynomial 0x11D, new coefficients every time; whatever tables a library wants it builds each time.

* Original: Six crates, each by its quickest documented call for one row; reed-solomon-erasure without its C kernels, as it comes. rlnc-simdx is left out: its field is another one (0x11B), so its sums differ.
* Blood: Grouped by fours, as wavey-rt-blood's fec.blood does it.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 1x1316 | 119 ±2.1 % · 601 · 39.2 ns (fgf) | **95.0** ±0.5 % · 521 · 31.3 ns | 126 ±0.5 % · 559 · 41.5 ns | **Ours**: 1.26× original, 1.33× blood |
| Zen 3 (g6-dedicated-8) | users | 4x1316 | 492 ±0.6 % · 2 392 · 162 ns (rusty_erasure) | **365** ±0.6 % · 1 587 · 121 ns | 481 ±0.3 % · 2 139 · 158 ns | **Ours**: 1.35× original, 1.32× blood |
| Zen 3 (g6-dedicated-8) | users | 16x1316 | 1 686 ±0.4 % · 8 181 · 557 ns (rusty_erasure) | **1 446** ±0.4 % · 6 231 · 476 ns | 2 055 ±0.3 % · 8 544 · 677 ns | **Ours**: 1.17× original, 1.42× blood |
| Zen 3 (g6-dedicated-8) | users | 64x1316 | 7 865 ±0.7 % · 40 461 · 2.59 µs (fgf) | **6 218** ±0.2 % · 24 663 · 2.05 µs | 8 575 ±0.3 % · 34 164 · 2.82 µs | **Ours**: 1.26× original, 1.38× blood |
| Zen 3 (g6-dedicated-8) | users | 16x188 | 406 ±0.3 % · 1 809 · 134 ns (rusty_erasure) | **307** ±1.2 % · 1 370 · 101 ns | 1 300 ±0.3 % · 4 715 · 427 ns | **Ours**: 1.32× original, 4.23× blood |
| Zen 3 (g6-dedicated-8) | native | 1x1316 | 120 ±1.9 % · 576 · 39.5 ns (rustfs-erasure-codec) | **95.8** ±0.3 % · 486 · 31.6 ns | 126 ±1.4 % · 554 · 41.5 ns | **Ours**: 1.25× original, 1.32× blood |
| Zen 3 (g6-dedicated-8) | native | 4x1316 | 487 ±1.9 % · 2 177 · 160 ns (rustfs-erasure-codec) | **363** ±0.8 % · 1 586 · 120 ns | 484 ±0.2 % · 2 171 · 160 ns | **Ours**: 1.34× original, 1.33× blood |
| Zen 3 (g6-dedicated-8) | native | 16x1316 | 1 672 ±0.6 % · 7 893 · 551 ns (rusty_erasure) | **1 466** ±0.3 % · 6 261 · 483 ns | 2 124 ±0.2 % · 8 672 · 699 ns | **Ours**: 1.14× original, 1.45× blood |
| Zen 3 (g6-dedicated-8) | native | 64x1316 | 7 681 ±0.4 % · 33 758 · 2.53 µs (fgf) | **6 419** ±0.3 % · 24 777 · 2.11 µs | 8 734 ±0.2 % · 34 676 · 2.87 µs | **Ours**: 1.20× original, 1.36× blood |
| Zen 3 (g6-dedicated-8) | native | 16x188 | 400 ±0.4 % · 1 683 · 132 ns (rusty_erasure) | **331** ±0.6 % · 1 400 · 109 ns | 1 278 ±0.4 % · 4 826 · 420 ns | **Ours**: 1.21× original, 3.86× blood |
| Zen 5 (g8-dedicated-16-8) | users | 1x1316 | 69.7 ±1.6 % · 345 · 19.0 ns (fgf) | **58.5** ±1.8 % · 217 · 15.9 ns | 94.0 ±0.7 % · 559 · 25.6 ns | **Ours**: 1.19× original, 1.61× blood |
| Zen 5 (g8-dedicated-16-8) | users | 4x1316 | 211 ±2.4 % · 985 · 57.4 ns (rusty_erasure) | **159** ±2.6 % · 423 · 43.0 ns | 381 ±0.3 % · 2 139 · 104 ns | **Ours**: 1.33× original, 2.40× blood |
| Zen 5 (g8-dedicated-16-8) | users | 16x1316 | 692 ±0.4 % · 2 250 · 188 ns (reed-solomon-turbo) | **473** ±0.5 % · 1 275 · 128 ns | 1 592 ±0.1 % · 8 544 · 433 ns | **Ours**: 1.46× original, 3.37× blood |
| Zen 5 (g8-dedicated-16-8) | users | 64x1316 | 3 064 ±0.3 % · 7 215 · 832 ns (reed-solomon-turbo) | **2 856** ±0.1 % · 4 743 · 775 ns | 6 457 ±0.1 % · 34 164 · 1.76 µs | **Ours**: 1.07× original, 2.26× blood |
| Zen 5 (g8-dedicated-16-8) | users | 16x188 | 195 ±0.4 % · 1 078 · 53.2 ns (rusty_erasure) | **124** ±0.8 % · 421 · 33.6 ns | 865 ±0.5 % · 4 715 · 235 ns | **Ours**: 1.58× original, 6.99× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1x1316 | 66.9 ±2.0 % · 341 · 18.2 ns (fgf) | **56.0** ±0.9 % · 215 · 15.3 ns | 86.7 ±1.7 % · 516 · 23.6 ns | **Ours**: 1.19× original, 1.55× blood |
| Zen 5 (g8-dedicated-16-8) | native | 4x1316 | 201 ±2.0 % · 687 · 54.5 ns (reed-solomon-turbo) | **160** ±1.6 % · 437 · 43.3 ns | 339 ±0.2 % · 1 886 · 92.5 ns | **Ours**: 1.26× original, 2.12× blood |
| Zen 5 (g8-dedicated-16-8) | native | 16x1316 | 718 ±0.3 % · 2 054 · 194 ns (reed-solomon-turbo) | **482** ±0.6 % · 1 254 · 131 ns | 1 375 ±0.4 % · 7 406 · 375 ns | **Ours**: 1.49× original, 2.85× blood |
| Zen 5 (g8-dedicated-16-8) | native | 64x1316 | 3 144 ±0.3 % · 6 481 · 851 ns (reed-solomon-turbo) | **2 800** ±0.4 % · 4 656 · 757 ns | 5 568 ±0.0 % · 29 486 · 1.52 µs | **Ours**: 1.12× original, 1.99× blood |
| Zen 5 (g8-dedicated-16-8) | native | 16x188 | 206 ±2.0 % · 848 · 56.1 ns (reed-solomon-turbo) | **125** ±0.5 % · 410 · 34.0 ns | 878 ±0.2 % · 4 629 · 239 ns | **Ours**: 1.65× original, 7.02× blood |

<details><summary>The other libraries of a side</summary>

* Zen 3 (g6-dedicated-8), users, 1x1316: rustfs-erasure-codec 1.00×, reedsolomon-rs 1.34×, rusty_erasure 1.48×, reed-solomon-turbo 2.05×, reed-solomon-erasure 13.37× the cycles of fgf
* Zen 3 (g6-dedicated-8), users, 4x1316: rustfs-erasure-codec 1.00×, fgf 1.02×, reedsolomon-rs 1.07×, reed-solomon-turbo 1.16×, reed-solomon-erasure 12.59× the cycles of rusty_erasure
* Zen 3 (g6-dedicated-8), users, 16x1316: fgf 1.16×, reedsolomon-rs 1.17×, rustfs-erasure-codec 1.21×, reed-solomon-turbo 1.33×, reed-solomon-erasure 14.57× the cycles of rusty_erasure
* Zen 3 (g6-dedicated-8), users, 64x1316: reedsolomon-rs 1.02×, rustfs-erasure-codec 1.03×, rusty_erasure 1.11×, reed-solomon-turbo 1.30×, reed-solomon-erasure 12.48× the cycles of fgf
* Zen 3 (g6-dedicated-8), users, 16x188: fgf 2.36×, rustfs-erasure-codec 2.64×, reedsolomon-rs 3.07×, reed-solomon-turbo 3.23×, reed-solomon-erasure 9.26× the cycles of rusty_erasure
* Zen 3 (g6-dedicated-8), native, 1x1316: fgf 1.28×, reedsolomon-rs 1.34×, rusty_erasure 1.59×, reed-solomon-turbo 1.90×, reed-solomon-erasure 9.72× the cycles of rustfs-erasure-codec
* Zen 3 (g6-dedicated-8), native, 4x1316: rusty_erasure 1.07×, reedsolomon-rs 1.08×, fgf 1.10×, reed-solomon-turbo 1.23×, reed-solomon-erasure 10.12× the cycles of rustfs-erasure-codec
* Zen 3 (g6-dedicated-8), native, 16x1316: reedsolomon-rs 1.13×, fgf 1.15×, rustfs-erasure-codec 1.18×, reed-solomon-turbo 1.36×, reed-solomon-erasure 11.80× the cycles of rusty_erasure
* Zen 3 (g6-dedicated-8), native, 64x1316: rustfs-erasure-codec 1.03×, reedsolomon-rs 1.03×, rusty_erasure 1.06×, reed-solomon-turbo 1.30×, reed-solomon-erasure 10.29× the cycles of fgf
* Zen 3 (g6-dedicated-8), native, 16x188: fgf 2.63×, rustfs-erasure-codec 2.67×, reedsolomon-rs 2.99×, reed-solomon-turbo 3.39×, reed-solomon-erasure 8.30× the cycles of rusty_erasure
* Zen 5 (g8-dedicated-16-8), users, 1x1316: rustfs-erasure-codec 1.35×, rusty_erasure 1.51×, reedsolomon-rs 1.85×, reed-solomon-turbo 3.01×, reed-solomon-erasure 16.11× the cycles of fgf
* Zen 5 (g8-dedicated-16-8), users, 4x1316: reed-solomon-turbo 1.02×, reedsolomon-rs 1.37×, fgf 1.58×, rustfs-erasure-codec 2.00×, reed-solomon-erasure 21.30× the cycles of rusty_erasure
* Zen 5 (g8-dedicated-16-8), users, 16x1316: rusty_erasure 1.04×, reedsolomon-rs 1.36×, fgf 1.39×, rustfs-erasure-codec 2.10×, reed-solomon-erasure 25.84× the cycles of reed-solomon-turbo
* Zen 5 (g8-dedicated-16-8), users, 64x1316: rusty_erasure 1.06×, reedsolomon-rs 1.49×, fgf 1.49×, rustfs-erasure-codec 2.11×, reed-solomon-erasure 23.43× the cycles of reed-solomon-turbo
* Zen 5 (g8-dedicated-16-8), users, 16x188: reed-solomon-turbo 1.05×, reedsolomon-rs 3.99×, fgf 4.03×, rustfs-erasure-codec 6.29×, reed-solomon-erasure 13.80× the cycles of rusty_erasure
* Zen 5 (g8-dedicated-16-8), native, 1x1316: rustfs-erasure-codec 1.44×, rusty_erasure 1.67×, reedsolomon-rs 1.80×, reed-solomon-turbo 2.87×, reed-solomon-erasure 15.65× the cycles of fgf
* Zen 5 (g8-dedicated-16-8), native, 4x1316: rusty_erasure 1.10×, reedsolomon-rs 1.45×, fgf 1.66×, rustfs-erasure-codec 1.92×, reed-solomon-erasure 27.88× the cycles of reed-solomon-turbo
* Zen 5 (g8-dedicated-16-8), native, 16x1316: rusty_erasure 1.01×, reedsolomon-rs 1.31×, fgf 1.34×, rustfs-erasure-codec 1.82×, reed-solomon-erasure 32.81× the cycles of reed-solomon-turbo
* Zen 5 (g8-dedicated-16-8), native, 64x1316: rusty_erasure 1.04×, reedsolomon-rs 1.45×, fgf 1.48×, rustfs-erasure-codec 1.78×, reed-solomon-erasure 30.33× the cycles of reed-solomon-turbo
* Zen 5 (g8-dedicated-16-8), native, 16x188: rusty_erasure 1.00×, reedsolomon-rs 3.17×, fgf 3.73×, rustfs-erasure-codec 4.98×, reed-solomon-erasure 16.13× the cycles of reed-solomon-turbo

</details>

## UDP and poller

### UDP and poller: send 64 datagrams of 1200 bytes

To so many peers, so many each, on a virtual device that drops them; the kernel's share is counted too, and it is most of it. Every sending socket forbids fragmentation (IP_PMTUDISC_PROBE), which quinn-udp does by itself and which saves the kernel the numbering of the packets. One operation is all 64.

* Original: nix: one sendmmsg, with trains (GSO) where a peer gets more than one. quinn-udp: a call for each peer, trains too.
* Ours: udp-batch finds the trains itself, in a list of datagrams. wavey-rt's own sender is part of its engine and cannot be called alone; udp-batch is that code as a crate.
* Blood: send_to_gso for each peer where one gets more than one, as wavey-rt-blood does; else UdpBatch.push_to and sendmmsg. push_to copies the datagrams into the batch (76 800 bytes for 64 of them), which no other side has to do; all it does outside the kernel, that copy included, is 4 % of its instructions. wavey-rt-blood itself avoids the copy by building them in the batch.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 1x64 | **29 453** ±0.9 % · 18 103 · 9.87 µs (nix) | 30 253 ±0.9 % · 21 232 · 10.1 µs | 30 472 ±0.8 % · 17 691 · 10.2 µs | **Original**: 1.03× ours, 1.03× blood |
| Zen 3 (g6-dedicated-8) | users | 8x8 | 82 881 ±0.7 % · 59 963 · 27.8 µs (nix) | 83 298 ±0.4 % · 63 030 · 27.8 µs | 87 707 ±0.5 % · 61 680 · 29.3 µs | – (less than 2 % apart) |
| Zen 3 (g6-dedicated-8) | users | 64x1 | 601 595 ±1.1 % · 436 838 · 202 µs (nix) | 600 331 ±1.0 % · 442 655 · 201 µs | 607 194 ±1.2 % · 451 492 · 203 µs | – (less than 2 % apart) |
| Zen 3 (g6-dedicated-8) | native | 1x64 | **29 507** ±1.0 % · 17 912 · 9.88 µs (nix) | 30 260 ±0.8 % · 20 813 · 10.1 µs | 30 555 ±0.5 % · 17 690 · 10.3 µs | **Original**: 1.03× ours, 1.04× blood |
| Zen 3 (g6-dedicated-8) | native | 8x8 | 83 021 ±0.6 % · 59 767 · 27.9 µs (nix) | 84 032 ±1.0 % · 62 584 · 28.1 µs | 87 952 ±0.5 % · 61 683 · 29.5 µs | – (not certain) |
| Zen 3 (g6-dedicated-8) | native | 64x1 | 594 662 ±0.8 % · 436 357 · 200 µs (nix) | 596 114 ±1.0 % · 441 973 · 199 µs | 604 460 ±1.0 % · 451 062 · 202 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | users | 1x64 | 10 907 ±0.2 % · 16 853 · 2.99 µs (nix) | 11 309 ±0.2 % · 19 877 · 3.10 µs | 10 885 ±0.1 % · 16 450 · 2.98 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | users | 8x8 | 25 630 ±0.1 % · 55 609 · 7.03 µs (nix) | 25 617 ±0.1 % · 58 573 · 7.04 µs | 26 533 ±0.3 % · 57 229 · 7.28 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | users | 64x1 | 170 254 ±0.1 % · 403 638 · 46.8 µs (nix) | **166 807** ±0.1 % · 409 344 · 45.9 µs | 170 673 ±0.1 % · 418 332 · 46.9 µs | **Ours**: 1.02× original, 1.02× blood |
| Zen 5 (g8-dedicated-16-8) | native | 1x64 | 10 876 ±0.2 % · 16 659 · 2.99 µs (nix) | 11 313 ±0.2 % · 19 465 · 3.10 µs | 10 882 ±0.2 % · 16 446 · 2.99 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | native | 8x8 | 25 579 ±0.1 % · 55 410 · 7.02 µs (nix) | 25 626 ±0.2 % · 58 123 · 7.04 µs | 26 572 ±0.2 % · 57 217 · 7.29 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | native | 64x1 | 170 125 ±0.1 % · 403 232 · 46.7 µs (nix) | **166 642** ±0.1 % · 408 723 · 45.8 µs | 170 573 ±0.1 % · 417 484 · 46.8 µs | **Ours**: 1.02× original, 1.02× blood |

<details><summary>The other libraries of a side</summary>

* Zen 3 (g6-dedicated-8), users, 1x64: quinn-udp 1.05× the cycles of nix
* Zen 3 (g6-dedicated-8), users, 8x8: quinn-udp 1.11× the cycles of nix
* Zen 3 (g6-dedicated-8), users, 64x1: quinn-udp 1.08× the cycles of nix
* Zen 3 (g6-dedicated-8), native, 1x64: quinn-udp 1.05× the cycles of nix
* Zen 3 (g6-dedicated-8), native, 8x8: quinn-udp 1.11× the cycles of nix
* Zen 3 (g6-dedicated-8), native, 64x1: quinn-udp 1.09× the cycles of nix
* Zen 5 (g8-dedicated-16-8), users, 1x64: quinn-udp 1.03× the cycles of nix
* Zen 5 (g8-dedicated-16-8), users, 8x8: quinn-udp 1.09× the cycles of nix
* Zen 5 (g8-dedicated-16-8), users, 64x1: quinn-udp 1.08× the cycles of nix
* Zen 5 (g8-dedicated-16-8), native, 1x64: quinn-udp 1.04× the cycles of nix
* Zen 5 (g8-dedicated-16-8), native, 8x8: quinn-udp 1.10× the cycles of nix
* Zen 5 (g8-dedicated-16-8), native, 64x1: quinn-udp 1.09× the cycles of nix

</details>

### UDP and poller: receive 64 waiting datagrams of 1200 bytes

They were sent over the loopback device before, in trains of 32 or one by one; the last 8 bytes of each are read. One operation is all 64.

* Original: quinn-udp takes joined datagrams (GRO), nix as set up here does not.
* Ours: udp-batch with GRO for trains, without for singles.
* Blood: UdpBatch.recv_from (recvmmsg), without GRO: it has none.

| Machine | Build | Size | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | trains | 22 696 ±1.1 % · 6 791 · 7.56 µs (quinn-udp) | **21 507** ±1.6 % · 7 231 · 7.20 µs | 127 176 ±1.2 % · 93 249 · 52.3 µs | **Ours**: 1.06× original, 5.91× blood |
| Zen 3 (g6-dedicated-8) | users | singles | 128 556 ±2.4 % · 83 855 · 53.4 µs (nix) | 129 711 ±2.3 % · 84 412 · 53.8 µs | 128 573 ±2.2 % · 86 374 · 53.4 µs | – (not certain) |
| Zen 3 (g6-dedicated-8) | native | trains | 22 647 ±1.2 % · 6 778 · 7.57 µs (quinn-udp) | **21 547** ±1.7 % · 7 228 · 7.24 µs | 127 423 ±1.4 % · 93 248 · 53.2 µs | **Ours**: 1.05× original, 5.91× blood |
| Zen 3 (g6-dedicated-8) | native | singles | 127 309 ±1.9 % · 83 672 · 53.1 µs (nix) | 129 428 ±2.5 % · 84 351 · 53.4 µs | 128 966 ±2.4 % · 86 373 · 53.3 µs | – (not certain) |
| Zen 5 (g8-dedicated-16-8) | users | trains | 8 100 ±1.0 % · 6 448 · 2.22 µs (quinn-udp) | **7 854** ±1.2 % · 6 960 · 2.16 µs | 42 379 ±0.3 % · 86 777 · 18.6 µs | **Ours**: 1.03× original, 5.40× blood |
| Zen 5 (g8-dedicated-16-8) | users | singles | 38 970 ±0.6 % · 77 537 · 17.8 µs (nix) | 38 496 ±0.6 % · 78 172 · 17.6 µs | 39 237 ±0.6 % · 80 138 · 17.9 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | native | trains | 8 164 ±1.1 % · 6 440 · 2.23 µs (quinn-udp) | **7 908** ±1.2 % · 6 958 · 2.16 µs | 42 385 ±0.3 % · 86 639 · 18.7 µs | **Ours**: 1.03× original, 5.36× blood |
| Zen 5 (g8-dedicated-16-8) | native | singles | 39 388 ±1.1 % · 77 407 · 17.9 µs (nix) | 38 871 ±1.8 % · 78 114 · 17.7 µs | 39 502 ±1.2 % · 80 004 · 17.9 µs | – (not certain) |

<details><summary>The other libraries of a side</summary>

* Zen 3 (g6-dedicated-8), users, trains: nix 5.52× the cycles of quinn-udp
* Zen 3 (g6-dedicated-8), users, singles: quinn-udp 1.50× the cycles of nix
* Zen 3 (g6-dedicated-8), native, trains: nix 5.60× the cycles of quinn-udp
* Zen 3 (g6-dedicated-8), native, singles: quinn-udp 1.52× the cycles of nix
* Zen 5 (g8-dedicated-16-8), users, trains: nix 5.20× the cycles of quinn-udp
* Zen 5 (g8-dedicated-16-8), users, singles: quinn-udp 1.36× the cycles of nix
* Zen 5 (g8-dedicated-16-8), native, trains: nix 5.18× the cycles of quinn-udp
* Zen 5 (g8-dedicated-16-8), native, singles: quinn-udp 1.35× the cycles of nix

</details>

### UDP and poller: one turn of the poller

Send one datagram to a socket of our own, wait for it with the poller, receive it. The kernel's share is counted too.

* Original: Edge-triggered, so it reads until nothing is left: one receive call more.
* Ours: wavey-rt's system layer: edge-triggered, so one receive call more, as with mio.
* Blood: Level-triggered: one receive call.

| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 16 234 ±0.2 % · 11 304 · 5.45 µs | 16 238 ±0.2 % · 11 305 · 5.45 µs | 16 862 ±0.1 % · 11 983 · 5.65 µs | – (less than 2 % apart) |
| Zen 3 (g6-dedicated-8) | native | 16 175 ±0.7 % · 11 303 · 5.41 µs | 16 156 ±0.6 % · 11 302 · 5.41 µs | 16 786 ±0.5 % · 11 984 · 5.61 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | users | 5 112 ±0.2 % · 10 416 · 1.40 µs | 5 122 ±0.2 % · 10 416 · 1.41 µs | 5 377 ±0.2 % · 10 880 · 1.47 µs | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | native | 5 126 ±0.2 % · 10 418 · 1.41 µs | 5 123 ±0.2 % · 10 418 · 1.41 µs | 5 385 ±0.2 % · 10 877 · 1.48 µs | – (less than 2 % apart) |

### UDP and poller: ask the poller, nothing there

One registered socket, no waiting time. The kernel's share is counted too.


| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 552 ±0.5 % · 454 · 183 ns | 552 ±0.5 % · 448 · 183 ns | 861 ±0.5 % · 1 074 · 285 ns | – (less than 2 % apart) |
| Zen 3 (g6-dedicated-8) | native | 548 ±0.6 % · 454 · 182 ns | 550 ±0.6 % · 448 · 183 ns | 857 ±0.5 % · 1 066 · 284 ns | – (less than 2 % apart) |
| Zen 5 (g8-dedicated-16-8) | users | 225 ±0.5 % · 432 · 61.5 ns | 223 ±0.4 % · 426 · 60.8 ns | 388 ±0.9 % · 824 · 106 ns | – (not certain) |
| Zen 5 (g8-dedicated-16-8) | native | 227 ±1.1 % · 433 · 61.9 ns | 223 ±0.6 % · 427 · 60.8 ns | 397 ±1.0 % · 823 · 108 ns | – (not certain) |

## The benchmark itself

### The benchmark itself: an operation that does nothing

Eight bytes copied: the loop around the call, the record handed over, the answer mixed in. Every number above has this in it, for its side.


| Machine | Build | Original | Ours | Blood | Winner |
|---|---|---|---|---|---|
| Zen 3 (g6-dedicated-8) | users | 19.4 ±0.1 % · 50.0 · 6.39 ns | 21.3 ±0.9 % · 51.0 · 7.04 ns | 17.7 ±0.1 % · 55.0 · 5.83 ns | – (in every number above) |
| Zen 3 (g6-dedicated-8) | native | 19.4 ±0.4 % · 50.0 · 6.38 ns | 21.2 ±0.8 % · 51.0 · 6.99 ns | 17.5 ±0.1 % · 55.0 · 5.78 ns | – (in every number above) |
| Zen 5 (g8-dedicated-16-8) | users | 16.8 ±6.3 % · 52.0 · 4.58 ns | 17.8 ±1.1 % · 53.0 · 4.86 ns | 15.4 ±0.2 % · 55.0 · 4.20 ns | – (in every number above) |
| Zen 5 (g8-dedicated-16-8) | native | 16.6 ±0.4 % · 53.0 · 4.55 ns | 17.8 ±1.3 % · 54.0 · 4.85 ns | 15.8 ±0.6 % · 55.0 · 4.31 ns | – (in every number above) |

## What is not comparable

* SHA-3, SHAKE128, four at once: Blood: Blood's std.crypto has no four-way SHAKE128 to call; ml-kem-blood's sampling is not public.
* Safety is not measured. Which side is constant-time, audited or formally verified (libcrux-ml-kem is, in part) is not in these numbers; what each side wipes is said above each table.
* Time in the tables is time on this core. Nothing here says how the libraries do on many cores at once, on ARM or on Intel.

## What was checked first

Every program had to give the same bytes as the others for every input above, refuse what must be refused, and answer the official vectors:

* NIST ACVP ML-KEM-keyGen-FIPS203: origin, libcrux-ml-kem (50), ours, ml-kem-simd (50), blood, ml_kem (50)
* NIST ACVP ML-KEM-encapDecap-FIPS203: origin, libcrux-ml-kem (50), ours, ml-kem-simd (50), blood, ml_kem (50)
* NIST ACVP ML-KEM-encapDecap-FIPS203 (valid and modified ciphertexts): origin, libcrux-ml-kem (90), ours, ml-kem-simd (90), blood, ml_kem (90), origin, libcrux-ml-kem-unpacked (20)
* NIST ACVP ML-DSA-keyGen-FIPS204: origin, fips204 (50), ours, ml-dsa-simd (50), blood, ml_dsa (50)
* NIST ACVP ML-DSA-sigGen-FIPS204 (deterministic, with context): origin, fips204 (6), ours, ml-dsa-simd (6), blood, ml_dsa (6)
* NIST ACVP SLH-DSA-sigGen-FIPS205 (deterministic, with context): origin, fips205 (14), ours, slh-dsa-simd (14), blood, slh_dsa (14)
* NIST ACVP SLH-DSA-keyGen-FIPS205: origin, fips205 (20), ours, slh-dsa-simd (20), blood, slh_dsa (20)
* NIST CAVS gcmEncryptExtIV256: origin, aes-gcm (540), ours, aes-gcm-simd (540), blood, std.crypto (540)
* NIST CAVP SHA3_256ShortMsg: origin, libcrux-sha3 (18), origin, sha3 (18), ours, keccak-simd (18), blood, std.crypto (18)
* BLAKE3 test_vectors.json: origin, blake3 (68), ours, blake3-simd (68), blood, std.hash (68)
* RFC 7748, 5.2: origin, x25519-dalek (4), ours, x25519-simd (4), blood, std.crypto (4)
* RFC 7748, 5.2 (first iteration): origin, x25519-dalek (2), ours, x25519-simd (2), blood, std.crypto (2)

The vectors for signatures are deterministic ones; the messages of the measured cells are our own, and there all sides had to agree.

## Builds and sources

* **users**: Rust: cargo build --release, thin LTO, for any x86-64; the libraries look for the processor's features when they run. Blood: blood build --release --opt 3 --lto thin, for Blood's default processor (x86-64-v3: AVX2 without asking).
* **native**: Rust: the same with -C target-cpu=native. Blood: the same with BLOOD_CPU=native.
* **noaes**: Rust: aes-gcm with its software backends (--cfg aes_backend="soft", --cfg polyval_backend="soft"), ours with the kernel that it chooses at run time on such a processor if that has AVX2, both compiled for any x86-64. So the original may not use AVX2 and BMI2 here and Blood may: noaes-v3 is the comparison with equal flags. Blood: for x86-64-v3, with the two calls of the AES and carry-less multiplication instructions in std/crypto/aes_gcm.blood answering "not here", as they do on such a processor: Blood's constant-time software path.
* **noaes-v3**: Rust: as noaes, with -C target-cpu=x86-64-v3 (AVX2, BMI2), which is what Blood builds for. Blood: the program of noaes, measured again beside these.

The outside crates, in the versions of Cargo.lock (what else they pull in is there too): libcrux-ml-kem 0.0.13; libcrux-sha3 0.0.13; x25519-dalek 2.0.1 (**3.0.0 exists**: 2.0.1 is what wavey-rt uses; in a trial on 25 December 2026, 3.0.0 needed 0 to 2 % fewer instructions); aes-gcm 0.11.1; sha3 0.12.0; shake 0.1.0; fips204 0.5.2; fips205 0.5.0; blake3 1.8.9; reed-solomon-erasure 6.0.0; rustfs-erasure-codec 9.2.1; reedsolomon-rs 0.6.1; rusty_erasure 0.4.5; fgf 4.5.1 (**4.5.2 exists**: 4.5.2 came out on 25 December 2026, the day this was written, and was not tried); reed-solomon-turbo 0.1.2; mio 1.2.6; nix 0.31.4 (**0.32.0 exists**: 0.31.4 is the later upload, three days after 0.32.0; 0.32.0 was not tried); quinn-udp 0.6.3; socket2 0.6.7.

* bench: this benchmark at `126df35b1785`
* gf256-simd: f287d339b4b1f350f1e9e73e200ed3b6174cf99f at `f287d339b4b1` (2026-12-25 README and changelog: which crate for several rows, and counts that go up)
* udp-batch: 23ac9dd at `23ac9dd777be` (2026-12-25 Look for neighbours only where a message does not start apart)
* ml-kem-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* x25519-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* aes-gcm-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* blake3-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* keccak-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* ml-dsa-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* slh-dsa-simd: 0047ce460853316124fd59d6319777b269bc2d8a at `0047ce460853` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* wavey-rt-sys: b6bb6da at `b6bb6da1a345` (2026-12-26 stack_moves.sh finds the kernels without AES instructions in every build)
* ml-kem-blood: v0.2.0 at `662797d5d674` (2026-12-23 feat: full FIPS 203 (ML-KEM-512/768/1024), linear Secret<T> API, CT hardening, and NIST ACVP + 10k KAT suite (v0.2.0))
* ml-dsa-blood: v0.1.0 at `432d7cb8f20f` (2026-12-23 feat: pure Blood NIST FIPS 204 ML-DSA (44/65/87), HashML-DSA, linear Secret<T> API, and 615-vector ACVP + 30k C2SP KAT verification (v0.1.0))
* slh-dsa-blood: v0.1.0 at `65d5ff41b76b` (2026-12-23 feat: pure Blood NIST FIPS 205 SLH-DSA (all 12 SHA2 & SHAKE sets), HashSLH-DSA, linear Secret<T> API, and 1,248-vector ACVP verification (v0.1.0))
* wavey-rt-blood: wip/integrate at `a88f52c4f515` (2026-12-25 style: rustfmt for three files that were formatted before)
* blood-std: HEAD at `559b4d3ce32a` (2026-12-23 std: add unconnected UDP GSO, self/thread rusage, and PoolTasks-safe Uring timeout waits)

Zen 3 (g6-dedicated-8): rustc 1.103.0-nightly (7e1da703d 2026-12-22); blood 0.0.22 (#22a8a91f, store vintage #97d9c993); clang version 23.1.7; LLD 23.1.7 (compatible with GNU linkers)
Code paths our libraries chose: aes256gcm.new-key-seal, native: vaes-vpclmulqdq-avx2; aes256gcm.new-key-seal, noaes: bitsliced-avx2; aes256gcm.new-key-seal, noaes-v3: bitsliced-avx2; aes256gcm.new-key-seal, users: vaes-vpclmulqdq-avx2; aes256gcm.open, native: vaes-vpclmulqdq-avx2; aes256gcm.open, noaes: bitsliced-avx2; aes256gcm.open, noaes-v3: bitsliced-avx2; aes256gcm.open, users: vaes-vpclmulqdq-avx2; aes256gcm.seal, native: vaes-vpclmulqdq-avx2; aes256gcm.seal, noaes: bitsliced-avx2; aes256gcm.seal, noaes-v3: bitsliced-avx2; aes256gcm.seal, users: vaes-vpclmulqdq-avx2; gf256.sum, native: avx2; gf256.sum, users: avx2.

Zen 5 (g8-dedicated-16-8): rustc 1.103.0-nightly (7e1da703d 2026-12-22); blood 0.0.22 (#22a8a91f, store vintage #97d9c993); clang version 23.1.7; LLD 23.1.7 (compatible with GNU linkers)
Code paths our libraries chose: aes256gcm.new-key-seal, native: vaes-vpclmulqdq-avx512; aes256gcm.new-key-seal, noaes: bitsliced-avx2; aes256gcm.new-key-seal, noaes-v3: bitsliced-avx2; aes256gcm.new-key-seal, users: vaes-vpclmulqdq-avx512; aes256gcm.open, native: vaes-vpclmulqdq-avx512; aes256gcm.open, noaes: bitsliced-avx2; aes256gcm.open, noaes-v3: bitsliced-avx2; aes256gcm.open, users: vaes-vpclmulqdq-avx512; aes256gcm.seal, native: vaes-vpclmulqdq-avx512; aes256gcm.seal, noaes: bitsliced-avx2; aes256gcm.seal, noaes-v3: bitsliced-avx2; aes256gcm.seal, users: vaes-vpclmulqdq-avx512; gf256.sum, native: gfni512; gf256.sum, users: gfni512.
