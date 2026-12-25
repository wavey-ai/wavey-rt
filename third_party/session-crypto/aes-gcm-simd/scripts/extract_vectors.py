#!/usr/bin/env python3
"""Writes tests/data/*.txt from the published AES-GCM test vectors.

    extract_vectors.py <dir> [output dir]

<dir> holds the .rsp files of NIST's gcmtestvectors.zip and Wycheproof's
testvectors_v1/aes_gcm_test.json (the headers below give the addresses). Kept
are all cases with a 96-bit nonce and a 128-bit tag, unchanged.
"""
import json
import pathlib
import re
import sys

NIST = """\
# NIST CAVP GCM test vectors, file {name} from gcmtestvectors.zip
# (https://csrc.nist.gov/projects/cryptographic-algorithm-validation-program/cavp-testing-block-cipher-modes#GCMVS):
# every case with Keylen = {bits}, IVlen = 96 and Taglen = 128 ({kept} of {total}), unchanged.
# Columns: key nonce aad plaintext ciphertext tag result
# Hexadecimal; "-" is the empty string. result is "ok" (the tag is genuine) or
# "bad" (it must be rejected; plaintext is then "-").
"""
WYCHEPROOF = """\
# Project Wycheproof, testvectors_v1/aes_gcm_test.json
# (https://github.com/C2SP/wycheproof, Apache-2.0): every case with keySize = {bits},
# ivSize = 96 and tagSize = 128 ({kept} of {total}), unchanged.
# Columns: key nonce aad plaintext ciphertext tag result tcId
# Hexadecimal; "-" is the empty string. result is "ok" (valid: sealing must give
# this ciphertext and tag, and opening must succeed) or "bad" (invalid: opening
# must fail; plaintext is what the forger started from).
"""


def nist(path, bits):
    total, lines, section = 0, [], {}
    for block in re.split(r"\n\s*\n", path.read_text().replace("\r", "")):
        header = dict(re.findall(r"^\[(\w+) = (\d+)\]$", block, re.M))
        if header:
            section = header
            continue
        if not re.search(r"^Count = ", block, re.M):
            continue
        total += 1
        if (section["Keylen"], section["IVlen"], section["Taglen"]) != (str(bits), "96", "128"):
            continue
        f = dict(re.findall(r"^(Key|IV|CT|AAD|Tag|PT) =[ ]?([0-9a-f]*)$", block, re.M))
        bad = re.search(r"^FAIL$", block, re.M)
        row = [f["Key"], f["IV"], f["AAD"], "" if bad else f["PT"], f["CT"], f["Tag"]]
        lines.append(" ".join(v or "-" for v in row) + (" bad" if bad else " ok"))
    return NIST.format(name=path.name, bits=bits, kept=len(lines), total=total), lines


def wycheproof(path, bits):
    d = json.loads(path.read_text())
    lines = []
    for g in d["testGroups"]:
        if (g["keySize"], g["ivSize"], g["tagSize"]) != (bits, 96, 128):
            continue
        for t in g["tests"]:
            result = {"valid": "ok", "invalid": "bad"}[t["result"]]
            row = [t[k] or "-" for k in ("key", "iv", "aad", "msg", "ct", "tag")]
            lines.append(" ".join(row + [result, str(t["tcId"])]))
    return WYCHEPROOF.format(bits=bits, kept=len(lines), total=d["numberOfTests"]), lines


def main():
    source = pathlib.Path(sys.argv[1])
    here = pathlib.Path(__file__).resolve().parent
    out = pathlib.Path(sys.argv[2]) if len(sys.argv) > 2 else here.parent / "tests" / "data"
    find = lambda name: next(source.rglob(name))
    for bits in (256,):
        for name, target in (
            (f"gcmEncryptExtIV{bits}.rsp", f"nist_cavp_gcm_encrypt_ext_iv_{bits}.txt"),
            (f"gcmDecrypt{bits}.rsp", f"nist_cavp_gcm_decrypt_{bits}.txt"),
        ):
            header, lines = nist(find(name), bits)
            (out / target).write_text(header + "\n".join(lines) + "\n")
        header, lines = wycheproof(find("aes_gcm_test.json"), bits)
        (out / f"wycheproof_aes_gcm_{bits}.txt").write_text(header + "\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
