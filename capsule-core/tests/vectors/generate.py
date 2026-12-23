# /// script
# requires-python = ">=3.11"
# dependencies = ["cryptography>=43"]
# ///
"""Independent test vectors for the hash, the key derivations and the blob format.

Written from the specification alone (design/cryptography/encryption and primitives), with
Python's hashlib and hmac and OpenSSL's AES-GCM: nothing here comes from the Rust code, so a defect
the Rust writer and reader share still differs from these values. Regenerate `vectors.json` with
`mise run crypto-vectors`; the Rust and the browser tests read the committed file.
"""

import hashlib
import hmac
import json
import pathlib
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
    "share-scope-wrap/v1",
    "share-metadata/v1",
    "backup-ledger-seal/v1",
    "backup-manifest-mac/v1",
    "capsule/software-signer/ed25519/v1",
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
    }


if __name__ == "__main__":
    path = pathlib.Path(__file__).with_name("vectors.json")
    text = json.dumps(vectors(), indent=2) + "\n"
    if "--check" in sys.argv:
        sys.exit(0 if path.read_text() == text else "vectors.json is not what this script writes")
    path.write_text(text)
