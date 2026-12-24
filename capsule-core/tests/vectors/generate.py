# /// script
# requires-python = ">=3.11"
# dependencies = ["cryptography>=43"]
# ///
"""Independent test vectors for the hash, the key derivations, the blob format and canonical CBOR.

Written from the specification alone (design/cryptography/encryption, primitives and keys, and
design/metadata for CBOR), with Python's hashlib and hmac and OpenSSL's AES-GCM: nothing here comes from the Rust code, so a defect
the Rust writer and reader share still differs from these values. Regenerate `vectors.json` with
`mise run crypto-vectors`; the Rust and the browser tests read the committed file.
"""

import hashlib
import hmac
import json
import math
import pathlib
import struct
import sys

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

PLAINTEXT_CHUNK = 65_520
CIPHERTEXT_CHUNK = 65_536


def sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def hkdf_sha512(ikm: bytes, salt: bytes, info: bytes, length: int = 32) -> bytes:
    """RFC 5869 with SHA-512."""
    prk = hmac.new(salt, ikm, hashlib.sha512).digest()
    out, block, counter = b"", b"", 1
    while len(out) < length:
        block = hmac.new(prk, block + info + bytes([counter]), hashlib.sha512).digest()
        out += block
        counter += 1
    return out[:length]


def header(key: bytes, kind: int, epoch: int, nonce: bytes) -> bytes:
    salt = (
        b"\x89CPB"
        + bytes([1, kind])
        + (1).to_bytes(2, "big")
        + epoch.to_bytes(4, "big")
        + nonce
    )
    assert len(salt) == 24
    return salt + hkdf_sha512(key, salt, b"blob-commit/v1")


def aead(key: bytes, head: bytes) -> AESGCM:
    return AESGCM(hkdf_sha512(key, head[:24], b"blob-aead/v1"))


def stream(key: bytes, epoch: int, prefix: bytes, plaintext: bytes) -> tuple[bytes, list[bytes]]:
    """The blob and its ciphertext chunks."""
    head = header(key, 1, epoch, prefix + bytes(5))
    cipher = aead(key, head)
    parts = [
        plaintext[i : i + PLAINTEXT_CHUNK] for i in range(0, len(plaintext), PLAINTEXT_CHUNK)
    ] or [b""]
    chunks = []
    for index, part in enumerate(parts):
        last = index == len(parts) - 1
        nonce = prefix + index.to_bytes(4, "big") + bytes([last])
        chunks.append(cipher.encrypt(nonce, part, head))
    return head + b"".join(chunks), chunks


def single_shot(key: bytes, epoch: int, nonce: bytes, plaintext: bytes) -> bytes:
    head = header(key, 2, epoch, nonce)
    return head + aead(key, head).encrypt(nonce, plaintext, head)


def merkle(leaves: list[bytes]) -> bytes:
    """The Merkle Tree Hash of RFC 9162 section 2.1.1 over leaf hashes, as it is defined there."""
    if not leaves:
        return sha256(b"")
    if len(leaves) == 1:
        return leaves[0]
    split = 1
    while split * 2 < len(leaves):
        split *= 2
    return sha256(b"\x01" + merkle(leaves[:split]) + merkle(leaves[split:]))


def patterned(length: int) -> bytes:
    return bytes(i % 251 for i in range(length))


def master_seal(master: bytes, label: str, context: bytes, nonce: bytes, plaintext: bytes) -> bytes:
    """A secret sealed under a subkey of the account master key."""
    key = hkdf_sha512(master, context, label.encode())
    return nonce + AESGCM(key).encrypt(nonce, plaintext, label.encode() + context)


class Tag:
    """A CBOR tag over a value."""

    def __init__(self, number: int, value: object) -> None:
        self.number, self.value = number, value


class Map(list):
    """A CBOR map, as its pairs in the order written."""


def head(major: int, argument: int) -> bytes:
    """An initial byte and its argument, in the shortest form."""
    if argument < 24:
        return bytes([major << 5 | argument])
    for info, size in [(24, 1), (25, 2), (26, 4), (27, 8)]:
        if argument < 1 << (8 * size):
            return bytes([major << 5 | info]) + argument.to_bytes(size, "big")
    raise ValueError("argument over 64 bits")


def float_shortest(value: float) -> bytes:
    if math.isnan(value):
        return b"\xf9\x7e\x00"
    for initial, code in [(b"\xf9", ">e"), (b"\xfa", ">f")]:
        try:
            packed = struct.pack(code, value)
        except OverflowError:
            continue
        if struct.unpack(code, packed)[0] == value:
            return initial + packed
    return b"\xfb" + struct.pack(">d", value)


SIMPLE = {False: b"\xf4", True: b"\xf5", None: b"\xf6"}


def canonical(value: object) -> bytes:
    """RFC 8949 section 4.2.1, deterministic encoding."""
    if value is None or isinstance(value, bool):
        return SIMPLE[value]
    if isinstance(value, int):
        negative = value < 0
        size = -1 - value if negative else value
        if size < 1 << 64:
            return head(int(negative), size)
        digits = size.to_bytes((size.bit_length() + 7) // 8, "big")
        return head(6, 2 + negative) + head(2, len(digits)) + digits
    if isinstance(value, float):
        return float_shortest(value)
    if isinstance(value, bytes):
        return head(2, len(value)) + value
    if isinstance(value, str):
        return head(3, len(value.encode())) + value.encode()
    if isinstance(value, Tag):
        return head(6, value.number) + canonical(value.value)
    if isinstance(value, Map):
        pairs = sorted((canonical(k), canonical(v)) for k, v in value)
        return head(5, len(pairs)) + b"".join(k + v for k, v in pairs)
    return head(4, len(value)) + b"".join(canonical(item) for item in value)


def loose(value: object) -> bytes:
    """The same value, well-formed and as far from canonical as the format lets it be: arguments of
    eight bytes, strings and containers of indefinite length, map keys as they come."""

    def wide(major: int, argument: int) -> bytes:
        return bytes([major << 5 | 27]) + argument.to_bytes(8, "big")

    if value is None or isinstance(value, bool):
        return SIMPLE[value]
    if isinstance(value, int):
        negative = value < 0
        size = -1 - value if negative else value
        if size < 1 << 64:
            return wide(int(negative), size)
        digits = bytes(2) + size.to_bytes((size.bit_length() + 7) // 8, "big")
        return wide(6, 2 + negative) + wide(2, len(digits)) + digits
    if isinstance(value, float):
        if math.isnan(value):
            return b"\xfb\x7f\xf8\x00\x00\x00\x00\x00\x01"
        return b"\xfb" + struct.pack(">d", value)
    if isinstance(value, (bytes, str)):
        major, raw = (2, value) if isinstance(value, bytes) else (3, value.encode())
        # An ASCII string may be cut anywhere, and only ASCII ones are longer than one character.
        pieces = [raw[:1], raw[1:]] if raw.isascii() else [raw]
        body = b"".join(wide(major, len(piece)) + piece for piece in pieces)
        return bytes([major << 5 | 31]) + body + b"\xff"
    if isinstance(value, Tag):
        return wide(6, value.number) + loose(value.value)
    if isinstance(value, Map):
        return b"\xbf" + b"".join(loose(k) + loose(v) for k, v in value) + b"\xff"
    return b"\x9f" + b"".join(loose(item) for item in value) + b"\xff"


CBOR_VALUES = [
    *[n for size in (8, 16, 32, 64) for n in ((1 << size) - 1, 1 << size)],
    *[-1 - n for size in (8, 16, 32, 64) for n in ((1 << size) - 1, 1 << size)],
    0,
    23,
    24,
    -1,
    -24,
    -25,
    (1 << 130) + 7,
    0.0,
    -0.0,
    1.5,
    65504.0,
    65505.0,
    2.0**-24,
    2.0**-25,
    3.4028234663852886e38,
    1.1,
    float("inf"),
    float("-inf"),
    float("nan"),
    b"",
    b"\x00\xff",
    bytes(300),
    "",
    "capsule",
    "\u00fc",
    "\u6c34",
    [],
    [1, [2, [3, None]], True, False],
    Map(),
    # Sorted by encoded bytes: small integers, then negative ones, byte strings, short text, long
    # text, arrays.
    Map(
        [
            ("zz", 1),
            ("aaa", 2),
            ("b", 3),
            ([1], 4),
            (b"\x01", 5),
            (-1, 6),
            (1000, 7),
            (24, 8),
            (10, 9),
            (False, 10),
        ]
    ),
    Map([("outer", Map([("b", Tag(37, bytes(16))), ("a", [1.0, 0.5])])), ("id", bytes(range(32)))]),
]


# Every HKDF-SHA512 label, with the salt its derivation uses: the fields and their lengths.
AMK_SCOPED = [
    ("asset-file/v1", 7),
    ("metadata-blob/v1", 12),
    ("asset-keywrap/v1", 12),
    ("album-doc/v1", 12),
    ("stack-doc/v1", 12),
    ("group-assertion/v1", 12),
]
OTHER_LABELS = [
    "blob-aead/v1",
    "blob-commit/v1",
    "default-album-id/v1",
    "capsule-recovery-verify/v1",
    "master-seal/account-identity/v1",
    "master-seal/identity-escrow/v1",
    "master-seal/device-signing/v1",
    "master-seal/device-encryption/v1",
    "master-seal/device-signer-seed/v1",
    "master-seal/album-store/v1",
    "master-seal/album-escrow/v1",
    "master-seal/drop-key/v1",
    "drop-key-wrap/v1",
    "share-scope-wrap/v2",
    "share-metadata/v2",
    "backup-ledger-seal/v1",
    "backup-manifest-mac/v1",
    "capsule/software-signer/ed25519/v1",
    "recovery-anchor/v1",
    "enrollment-key-transfer/v1",
]


def vectors() -> dict:
    ikm = bytes(range(32))
    file_id = bytes(range(0x10, 0x20))
    hashes = [
        {"length": n, "sha256": sha256(patterned(n)).hex()}
        # Around SHA-256's block and padding boundaries, and the sizes the readers use.
        for n in [0, 1, 3, 55, 56, 63, 64, 65, 119, 120, 127, 128, 4096, 65_535, 65_536, 200_003]
    ]
    scoped = [
        {
            "label": label,
            "ikm": ikm.hex(),
            "id": file_id.hex(),
            "fold": bytes(range(0xA0, 0xA0 + fold)).hex(),
            "okm": hkdf_sha512(
                ikm, file_id + bytes(range(0xA0, 0xA0 + fold)), label.encode()
            ).hex(),
        }
        for label, fold in AMK_SCOPED
    ]
    salt = bytes(range(0x40, 0x58))
    labels = [
        {
            "label": label,
            "ikm": ikm.hex(),
            "salt": used.hex(),
            "okm": hkdf_sha512(ikm, used, label.encode()).hex(),
        }
        for label in OTHER_LABELS
        for used in (salt, b"")
    ]
    prefix = bytes(range(0xA0, 0xA7))
    streams = []
    for epoch, length in [
        (0, 0),
        (1, 7),
        (1, PLAINTEXT_CHUNK - 1),
        (3, PLAINTEXT_CHUNK),
        (0x01020304, PLAINTEXT_CHUNK + 1),
        (2, 3 * PLAINTEXT_CHUNK + 100),
    ]:
        blob, chunks = stream(ikm, epoch, prefix, patterned(length))
        leaves = [sha256(b"\x00" + chunk) for chunk in chunks]
        case = {
            "key": ikm.hex(),
            "key_epoch": epoch,
            "nonce_prefix": prefix.hex(),
            "plaintext_length": length,
            "header": blob[:56].hex(),
            "blob_length": len(blob),
            "ciphertext_hash": sha256(blob).hex(),
            "chunk_hashes": [leaf.hex() for leaf in leaves],
            "chunk_root": merkle(leaves).hex(),
            "last_tag": blob[-16:].hex(),
        }
        if length < 64:
            case["blob"] = blob.hex()
        streams.append(case)
    nonce = bytes(range(0xB0, 0xBC))
    seals = [
        {
            "label": label,
            "master": ikm.hex(),
            "context": file_id.hex(),
            "plaintext": b"a device secret".hex(),
            "sealed": master_seal(ikm, label, file_id, nonce, b"a device secret").hex(),
        }
        for label in OTHER_LABELS
        if label.startswith("master-seal/")
    ]
    records = [
        {
            "key": ikm.hex(),
            "key_epoch": epoch,
            "nonce": nonce.hex(),
            "plaintext": text.hex(),
            "blob": single_shot(ikm, epoch, nonce, text).hex(),
        }
        for epoch, text in [(0, b""), (7, b"canonical sidecar bytes")]
    ]
    roots = [
        {"leaves": n, "root": merkle([sha256(b"\x00" + bytes([i])) for i in range(n)]).hex()}
        for n in range(1, 18)
    ]
    return {
        "sha256": hashes,
        "amk_scoped_hkdf_sha512": scoped,
        "hkdf_sha512": labels,
        "stream_blobs": streams,
        "single_shot_blobs": records,
        "chunk_roots": roots,
        "master_seals": seals,
        "canonical_cbor": [
            {"input": loose(value).hex(), "canonical": canonical(value).hex()}
            for value in CBOR_VALUES
        ],
    }


if __name__ == "__main__":
    path = pathlib.Path(__file__).with_name("vectors.json")
    text = json.dumps(vectors(), indent=2) + "\n"
    if "--check" in sys.argv:
        sys.exit(0 if path.read_text() == text else "vectors.json is not what this script writes")
    path.write_text(text)
