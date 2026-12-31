#!/usr/bin/env python3
"""Build the encoded-file fixtures with tools that share no code with
KrustDB: Python's zlib, the zstd command, OpenSSL for AES-256-CBC and key
files, Python's hmac for footer tags, and hand-assembled LZ4, Snappy and q
blocks holding only literals. Containers are assembled here from q's
footer layout (see engine/src/encoded.rs).

Every fixture holds the q file of `til 2000` (a flat long vector, 16016
bytes) in 4096-byte logical blocks: three full blocks and a short one.

Run from this directory: python3 make.py
"""
import hashlib, hmac, os, struct, subprocess, zlib

BLOCK = 1 << 12
LOGICAL = bytes([0xFE, 0x20, 7, 0]) + bytes(12) + b"".join(struct.pack("<q", i) for i in range(2000))
BLOCKS = [LOGICAL[i:i + BLOCK] for i in range(0, len(LOGICAL), BLOCK)]
MASTER = bytes(range(32))            # the key inside kek.key
WRONG = bytes(range(100, 132))       # the key inside wrong.key
DATA = bytes(range(200, 232))        # the per-file key of encrypted.kxz
PASSWORD = "mypassword"


def footer(codec, level, entries, payload_end, encrypted=False):
    flags = codec | (16 if encrypted else 0)
    head = struct.pack("<I", 4 if encrypted else 3) + bytes([flags, level & 0xFF, 0, 0])
    head += struct.pack("<QQQ", len(LOGICAL), payload_end, BLOCK)
    return head + b"".join(struct.pack("<Q", n | tag << 32) for tag, n in entries) + struct.pack("<Q", len(entries))


def container(codec, level, payloads):
    """payloads: (block codec, bytes) per block."""
    body = b"".join(p for _, p in payloads)
    entries = [(tag, len(p)) for tag, p in payloads]
    return b"kxzipped" + body + footer(codec, level, entries, 8 + len(body))


def lz4_literals(data):
    n = len(data)
    out = bytearray([min(n, 15) << 4])
    if n >= 15:
        rest = n - 15
        while rest >= 255:
            out.append(255)
            rest -= 255
        out.append(rest)
    return bytes(out) + data


def snappy_literals(data):
    out, n = bytearray(), len(data)
    while True:
        out.append(n & 0x7F | (0x80 if n > 0x7F else 0))
        n >>= 7
        if not n:
            break
    for at in range(0, len(data), 65536):
        chunk = data[at:at + 65536]
        out += bytes([61 << 2]) + struct.pack("<H", len(chunk) - 1) + chunk
    return bytes(out)


def q_literals(data):
    groups = b"".join(b"\0" + data[i:i + 8] for i in range(0, len(data), 8))
    total = 12 + len(groups)
    return bytes([1, 0, 1, 0]) + struct.pack("<II", total, len(data) + 8) + groups


def zstd(data):
    return subprocess.run(["zstd", "-q", "-c", "-3", "--no-check"], input=data, capture_output=True, check=True).stdout


def aes(key, iv, data):
    return subprocess.run(["openssl", "enc", "-aes-256-cbc", "-K", key.hex(), "-iv", iv.hex()],
                          input=data, capture_output=True, check=True).stdout


def key_file(name, raw):
    subprocess.run(["openssl", "enc", "-aes-256-cbc", "-md", "sha256", "-pbkdf2", "-iter", "50000", "-salt",
                    "-pass", "pass:" + PASSWORD, "-out", name], input=raw, check=True)


def write(name, data):
    with open(name, "wb") as f:
        f.write(data)


write("zlib.kxz", container(2, 6, [(2, zlib.compress(b, 6)) for b in BLOCKS]))
# The third block stored raw, as a writer does when a block will not shrink.
write("mixed.kxz", container(2, 6, [(0, b) if i == 2 else (2, zlib.compress(b, 6)) for i, b in enumerate(BLOCKS)]))
write("zstd.kxz", container(5, 3, [(5, zstd(b)) for b in BLOCKS]))
write("lz4.kxz", container(4, 9, [(4, lz4_literals(b)) for b in BLOCKS]))
write("snappy.kxz", container(3, 0, [(3, snappy_literals(b)) for b in BLOCKS]))
write("q.kxz", container(1, 0, [(1, q_literals(b)) for b in BLOCKS]))

key_file("kek.key", MASTER)
key_file("wrong.key", WRONG)
sealed = [aes(DATA, bytes([i]) * 16, zlib.compress(b, 6)) + bytes([i]) * 16 for i, b in enumerate(BLOCKS)]
body = b"".join(sealed)
plain = footer(2, 6, [(2 | 16, len(s)) for s in sealed], 8 + len(body), encrypted=True) + DATA
iv = bytes([0xA5]) * 16
envelope = aes(MASTER, iv, plain) + iv
envelope += hmac.new(MASTER, envelope, hashlib.sha256).digest()
write("encrypted.kxz", b"kxzippEd" + body + envelope + struct.pack("<Q", len(envelope)))
write("logical.bin", LOGICAL)
