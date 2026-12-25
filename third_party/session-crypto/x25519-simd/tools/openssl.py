#!/usr/bin/env python3
"""Compares x25519-simd with OpenSSL's libcrypto, through ctypes: no C is built.

    tools/openssl.py <pairs binary> <count> [workers] [seed]

Runs `examples/pairs` in `workers` processes, each with its own seed and count/workers
pairs, and checks every line: the public key against EVP_PKEY_get_raw_public_key of
the secret, and the shared secret against EVP_PKEY_derive, which fails where the result
is all zero (then the line must say `zero`). Linux, with libcrypto.so.3 or later.
"""
import ctypes
import ctypes.util
import multiprocessing
import subprocess
import sys

EVP_PKEY_X25519 = 1034  # NID_X25519


def load():
    name = ctypes.util.find_library("crypto") or "libcrypto.so"
    c = ctypes.CDLL(name)
    v = ctypes.c_void_p
    c.EVP_PKEY_new_raw_private_key.restype = v
    c.EVP_PKEY_new_raw_private_key.argtypes = [ctypes.c_int, v, ctypes.c_char_p, ctypes.c_size_t]
    c.EVP_PKEY_new_raw_public_key.restype = v
    c.EVP_PKEY_new_raw_public_key.argtypes = [ctypes.c_int, v, ctypes.c_char_p, ctypes.c_size_t]
    c.EVP_PKEY_get_raw_public_key.argtypes = [v, ctypes.c_char_p, ctypes.POINTER(ctypes.c_size_t)]
    c.EVP_PKEY_CTX_new.restype = v
    c.EVP_PKEY_CTX_new.argtypes = [v, v]
    c.EVP_PKEY_derive_init.argtypes = [v]
    c.EVP_PKEY_derive_set_peer.argtypes = [v, v]
    c.EVP_PKEY_derive.argtypes = [v, ctypes.c_char_p, ctypes.POINTER(ctypes.c_size_t)]
    c.EVP_PKEY_CTX_free.argtypes = [v]
    c.EVP_PKEY_free.argtypes = [v]
    c.ERR_clear_error.argtypes = []
    c.OpenSSL_version.restype = ctypes.c_char_p
    c.OpenSSL_version.argtypes = [ctypes.c_int]
    return c


def check(job):
    binary, count, seed = job
    c = load()
    lines = subprocess.run([binary, str(count), str(seed)], check=True, capture_output=True, text=True).stdout.split("\n")
    n = zero = 0
    buf = ctypes.create_string_buffer(32)
    size = ctypes.c_size_t(32)
    for line in lines:
        if not line:
            continue
        secret, u, public, shared = line.split()
        key = c.EVP_PKEY_new_raw_private_key(EVP_PKEY_X25519, None, bytes.fromhex(secret), 32)
        peer = c.EVP_PKEY_new_raw_public_key(EVP_PKEY_X25519, None, bytes.fromhex(u), 32)
        assert key and peer, line
        size.value = 32
        assert c.EVP_PKEY_get_raw_public_key(key, buf, ctypes.byref(size)) == 1
        assert buf.raw.hex() == public, "public key: " + line
        ctx = c.EVP_PKEY_CTX_new(key, None)
        assert c.EVP_PKEY_derive_init(ctx) == 1
        size.value = 32
        ok = c.EVP_PKEY_derive_set_peer(ctx, peer) == 1 and c.EVP_PKEY_derive(ctx, buf, ctypes.byref(size)) == 1
        if ok:
            assert size.value == 32 and buf.raw.hex() == shared, "shared secret: " + line
        else:
            c.ERR_clear_error()
            assert shared == "zero", "OpenSSL refused: " + line
            zero += 1
        c.EVP_PKEY_CTX_free(ctx)
        c.EVP_PKEY_free(peer)
        c.EVP_PKEY_free(key)
        n += 1
    assert n == count, (n, count)
    return n, zero


def main():
    binary, count = sys.argv[1], int(sys.argv[2])
    workers = int(sys.argv[3]) if len(sys.argv) > 3 else 8
    seed = int(sys.argv[4]) if len(sys.argv) > 4 else 1
    print(load().OpenSSL_version(0).decode())
    jobs = [(binary, count // workers, seed * 1000 + w) for w in range(workers)]
    with multiprocessing.Pool(workers) as pool:
        results = pool.map(check, jobs)
    n, zero = sum(r[0] for r in results), sum(r[1] for r in results)
    print(f"{n} pairs equal to OpenSSL's: public keys and shared secrets ({zero} all zero)")


if __name__ == "__main__":
    main()
