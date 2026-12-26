#!/usr/bin/env python3
"""Sign and cryptographically verify an Android AVB v1.0 recovery partition image.

Produces a byte-accurate `AVB0` (`SHA256_RSA2048`, algorithm=1) vbmeta block
and 64-byte `AVBf` partition footer matching `avbtool add_hash_footer`, and
verifies image size, salted SHA-256 payload digest, Montgomery RSA header
constants (`n0inv`, `rr`), and PKCS#1 v1.5 RSA-2048 signature.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import struct
import sys
import tempfile
from pathlib import Path

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding, rsa

BLOCK = 4096
HEADER_LEN = 256
FOOTER_LEN = 64
TAG_HASH = 2
ALGO_SHA256_RSA2048 = 1
RELEASE_STR = b"avbtool 1.2.0"


def round_up(value: int, multiple: int) -> int:
    rem = value % multiple
    return value if rem == 0 else value + (multiple - rem)


def encode_avb_rsa_pubkey(pub: rsa.RSAPublicKey) -> bytes:
    nums = pub.public_numbers()
    key_bits = pub.key_size
    if key_bits != 2048:
        raise ValueError(f"Expected 2048-bit RSA key for SHA256_RSA2048, got {key_bits}")
    if nums.e != 65537:
        raise ValueError(f"Expected RSA public exponent 65537, got {nums.e}")
    n = nums.n
    n_len = key_bits // 8
    n0inv = (2**32 - pow(n, -1, 2**32)) % (2**32)
    rr = pow(2, 2 * key_bits, n)
    return (
        struct.pack(">II", key_bits, n0inv)
        + n.to_bytes(n_len, "big")
        + rr.to_bytes(n_len, "big")
    )


def build_hash_descriptor(image_size: int, partition: str, salt: bytes, digest: bytes) -> bytes:
    part_bytes = partition.encode("utf-8")
    algo_field = b"sha256".ljust(32, b"\x00")
    body = (
        struct.pack(">Q", image_size)
        + algo_field
        + struct.pack(">IIII", len(part_bytes), len(salt), len(digest), 0)
        + (b"\x00" * 60)
        + part_bytes
        + salt
        + digest
    )
    padded_len = round_up(16 + len(body), 8)
    following = padded_len - 16
    return struct.pack(">QQ", TAG_HASH, following) + body.ljust(following, b"\x00")


def load_or_generate_key(
    key_pem: Path | None,
    key_env: str | None,
    require_key: bool = False,
) -> tuple[rsa.RSAPrivateKey, str]:
    pem_bytes: bytes | None = None
    source = "ephemeral"
    if key_pem is not None:
        pem_bytes = key_pem.read_bytes()
        source = f"file:{key_pem}"
    elif key_env and os.environ.get(key_env, "").strip():
        pem_bytes = os.environ[key_env].encode("utf-8")
        source = f"env:{key_env}"

    if pem_bytes:
        key = serialization.load_pem_private_key(pem_bytes, password=None)
        if not isinstance(key, rsa.RSAPrivateKey) or key.key_size != 2048:
            raise ValueError("AVB key must be a 2048-bit RSA private key")
        if key.public_key().public_numbers().e != 65537:
            raise ValueError("AVB key must have RSA public exponent 65537")
        return key, source

    if require_key:
        raise ValueError(
            f"Persistent AVB key required (provide --key or set non-empty {key_env})"
        )
    print(
        f"WARNING: No persistent AVB signing key provided (neither --key nor non-empty env {key_env}); "
        "generating an ephemeral RSA-2048 key for this build.",
        file=sys.stderr,
    )
    return rsa.generate_private_key(public_exponent=65537, key_size=2048), source


def extract_original_image_size(raw: bytes) -> int:
    if len(raw) >= FOOTER_LEN and raw[-FOOTER_LEN : -FOOTER_LEN + 4] == b"AVBf":
        ver_maj, ver_min, orig_size, vbmeta_off, vbmeta_size = struct.unpack(
            ">IIQQQ", raw[-FOOTER_LEN + 4 : -FOOTER_LEN + 36]
        )
        if (
            (ver_maj, ver_min) == (1, 0)
            and 0 < orig_size <= vbmeta_off
            and vbmeta_size >= HEADER_LEN
            and vbmeta_off + vbmeta_size <= len(raw) - FOOTER_LEN
        ):
            return int(orig_size)
    # Raw boot image v3/v4 fallback: header_version is at byte offset 40 across all versions.
    # For v3/v4: kernel_size at 8..12, ramdisk_size at 12..16, fixed 4096-byte page size,
    # and v4 boot signature_size at 1580..1584.
    if len(raw) >= 4096 and raw[:8] == b"ANDROID!":
        hver = struct.unpack_from("<I", raw, 40)[0]
        if hver in (3, 4):
            ksize, rsize = struct.unpack_from("<2I", raw, 8)
            page = 4096
            calc = page + round_up(ksize, page) + round_up(rsize, page)
            if hver == 4:
                sig_size = struct.unpack_from("<I", raw, 1580)[0]
                calc += round_up(sig_size, page)
            if calc <= len(raw):
                return calc
        else:
            raise ValueError(
                f"Unsupported raw boot image header version {hver}; expected v3 or v4 (or AVBf footer)"
            )
    raise ValueError("Cannot determine boot image payload size (neither AVBf footer nor v3/v4 ANDROID! header)")


def _atomic_write_bytes(target: Path, data: bytes | bytearray) -> None:
    parent = target.parent if target.parent != Path("") else Path(".")
    fd, tmp_name = tempfile.mkstemp(prefix=f".{target.name}.", suffix=".tmp", dir=parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, target)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def sign_recovery_image(
    image_path: Path,
    partition: str,
    partition_size: int,
    rollback_index: int,
    key: rsa.RSAPrivateKey,
    salt: bytes | None = None,
) -> None:
    if partition_size < 2 * BLOCK or partition_size % BLOCK != 0:
        raise ValueError(
            f"Partition size ({partition_size} B) must be a multiple of {BLOCK} B (at least {2 * BLOCK} B)"
        )
    if rollback_index < 0:
        raise ValueError(f"Rollback index must be non-negative, got {rollback_index}")

    raw = image_path.read_bytes()
    orig_size = extract_original_image_size(raw)
    payload = raw[:orig_size]
    if salt is None:
        salt = hashlib.sha256(payload).digest()

    digest = hashlib.sha256(salt + payload).digest()
    desc = build_hash_descriptor(orig_size, partition, salt, digest)
    pubkey_blob = encode_avb_rsa_pubkey(key.public_key())

    desc_offset = 0
    desc_size = len(desc)
    pk_offset = desc_size
    pk_size = len(pubkey_blob)
    pkm_offset = pk_offset + pk_size
    pkm_size = 0

    aux_raw = desc + pubkey_blob
    aux_size = round_up(len(aux_raw), 64)
    aux_block = aux_raw.ljust(aux_size, b"\x00")

    hash_offset = 0
    hash_size = 32
    sig_offset = 32
    sig_size = 256
    auth_size = round_up(hash_size + sig_size, 64)

    header = bytearray()
    header.extend(b"AVB0")
    header.extend(struct.pack(">IIQQI", 1, 0, auth_size, aux_size, ALGO_SHA256_RSA2048))
    header.extend(
        struct.pack(
            ">11Q",
            hash_offset,
            hash_size,
            sig_offset,
            sig_size,
            pk_offset,
            pk_size,
            pkm_offset,
            pkm_size,
            desc_offset,
            desc_size,
            rollback_index,
        )
    )
    header.extend(struct.pack(">II", 0, 0))
    header.extend(RELEASE_STR.ljust(48, b"\x00"))
    if len(header) > HEADER_LEN:
        raise AssertionError("AVB0 header overflow")
    header.extend(b"\x00" * (HEADER_LEN - len(header)))
    header_bytes = bytes(header)

    to_sign = header_bytes + aux_block
    auth_hash = hashlib.sha256(to_sign).digest()
    signature = key.sign(to_sign, padding.PKCS1v15(), hashes.SHA256())
    auth_block = (auth_hash + signature).ljust(auth_size, b"\x00")

    vbmeta = header_bytes + auth_block + aux_block
    vbmeta_offset = round_up(orig_size, BLOCK)
    vbmeta_end = vbmeta_offset + round_up(len(vbmeta), BLOCK)
    if vbmeta_end + BLOCK > partition_size:
        raise ValueError(
            f"Boot payload ({orig_size} B) + vbmeta ({len(vbmeta)} B) exceeds partition ({partition_size} B)"
        )

    out = bytearray(partition_size)
    out[:orig_size] = payload
    out[vbmeta_offset : vbmeta_offset + len(vbmeta)] = vbmeta

    footer_off = partition_size - FOOTER_LEN
    footer = (
        b"AVBf"
        + struct.pack(">IIQQQ", 1, 0, orig_size, vbmeta_offset, len(vbmeta))
    ).ljust(FOOTER_LEN, b"\x00")
    out[footer_off:] = footer
    _atomic_write_bytes(image_path, out)


def verify_recovery_image(image_path: Path, expected_partition: str, expected_size: int, min_rollback: int) -> None:
    if expected_size < 2 * BLOCK or expected_size % BLOCK != 0:
        raise ValueError(
            f"Expected partition size ({expected_size} B) must be a multiple of {BLOCK} B (at least {2 * BLOCK} B)"
        )
    data = image_path.read_bytes()
    if len(data) != expected_size:
        raise ValueError(f"Expected {expected_size}-byte partition image, got {len(data)}")
    footer = data[-FOOTER_LEN:]
    if footer[:4] != b"AVBf":
        raise ValueError("Missing AVBf footer magic")
    f_maj, f_min, orig_size, vbmeta_off, vbmeta_size = struct.unpack(">IIQQQ", footer[4:36])
    if (f_maj, f_min) != (1, 0):
        raise ValueError(f"Unexpected AVBf version {f_maj}.{f_min}")
    if orig_size == 0 or orig_size > vbmeta_off:
        raise ValueError(f"Invalid AVBf payload range orig_size={orig_size} vbmeta_off={vbmeta_off}")
    if vbmeta_off % BLOCK != 0:
        raise ValueError(f"AVBf vbmeta_offset {vbmeta_off} is not {BLOCK}-byte aligned")
    if vbmeta_size < HEADER_LEN or vbmeta_off + vbmeta_size > len(data) - FOOTER_LEN:
        raise ValueError(
            f"AVBf vbmeta region [{vbmeta_off}, {vbmeta_off + vbmeta_size}) exceeds partition body ({len(data) - FOOTER_LEN} B)"
        )
    if data[:8] != b"ANDROID!":
        raise ValueError("Missing ANDROID! boot header")

    vb = data[vbmeta_off : vbmeta_off + vbmeta_size]
    if len(vb) != vbmeta_size:
        raise ValueError(f"Truncated AVB0 block: got {len(vb)} B, expected {vbmeta_size} B")
    if vb[:4] != b"AVB0":
        raise ValueError("Missing AVB0 vbmeta magic")
    v_maj, v_min, auth_size, aux_size, algo = struct.unpack(">IIQQI", vb[4:32])
    if (v_maj, v_min) != (1, 0) or algo != ALGO_SHA256_RSA2048:
        raise ValueError(f"Unexpected AVB0 header ver={v_maj}.{v_min} algo={algo}")
    if auth_size % 64 != 0 or aux_size % 64 != 0:
        raise ValueError(f"AVB0 auth_size={auth_size} and aux_size={aux_size} must be 64-byte aligned")
    (
        hash_off,
        hash_size,
        sig_off,
        sig_size,
        pk_off,
        pk_size,
        _pkm_off,
        _pkm_size,
        desc_off,
        desc_size,
        rollback_idx,
    ) = struct.unpack(">11Q", vb[32:120])
    if rollback_idx < min_rollback:
        raise ValueError(f"Rollback index {rollback_idx} < required {min_rollback}")
    if HEADER_LEN + auth_size + aux_size != vbmeta_size:
        raise ValueError("AVB0 block lengths do not sum to vbmeta_size")
    if hash_size != 32 or hash_off + hash_size > auth_size:
        raise ValueError(f"Invalid AVB0 auth hash range offset={hash_off} size={hash_size} auth_size={auth_size}")
    if sig_size != 256 or sig_off + sig_size > auth_size:
        raise ValueError(f"Invalid AVB0 signature range offset={sig_off} size={sig_size} auth_size={auth_size}")
    if pk_size != 8 + 2 * 256 or pk_off + pk_size > aux_size:
        raise ValueError(f"Invalid AVB0 public key range offset={pk_off} size={pk_size} aux_size={aux_size}")
    if desc_size < 132 or desc_size % 8 != 0 or desc_off + desc_size > aux_size:
        raise ValueError(f"Invalid AVB0 descriptor range offset={desc_off} size={desc_size} aux_size={aux_size}")

    header = vb[:HEADER_LEN]
    auth = vb[HEADER_LEN : HEADER_LEN + auth_size]
    aux = vb[HEADER_LEN + auth_size : HEADER_LEN + auth_size + aux_size]

    if hashlib.sha256(header + aux).digest() != auth[hash_off : hash_off + hash_size]:
        raise ValueError("AVB0 header+aux SHA-256 mismatch")

    pk = aux[pk_off : pk_off + pk_size]
    key_bits, n0inv = struct.unpack(">II", pk[:8])
    if key_bits != 2048:
        raise ValueError(f"Unexpected RSA key size {key_bits}")
    n_len = key_bits // 8
    n = int.from_bytes(pk[8 : 8 + n_len], "big")
    rr = int.from_bytes(pk[8 + n_len : 8 + 2 * n_len], "big")
    if n0inv != (2**32 - pow(n, -1, 2**32)) % (2**32):
        raise ValueError("AvbRSAPublicKeyHeader n0inv mismatch")
    if rr != pow(2, 2 * key_bits, n):
        raise ValueError("AvbRSAPublicKeyHeader rr mismatch")

    pub = rsa.RSAPublicNumbers(65537, n).public_key()
    pub.verify(auth[sig_off : sig_off + sig_size], header + aux, padding.PKCS1v15(), hashes.SHA256())

    desc = aux[desc_off : desc_off + desc_size]
    tag, following, d_img_size = struct.unpack(">QQQ", desc[:24])
    if tag != TAG_HASH or 16 + following != len(desc) or d_img_size != orig_size:
        raise ValueError("Invalid AvbHashDescriptor header")
    algo_name = desc[24:56].split(b"\x00", 1)[0].decode("ascii")
    part_len, salt_len, dig_len, _flags = struct.unpack(">IIII", desc[56:72])
    if dig_len != 32 or 132 + part_len + salt_len + dig_len > len(desc):
        raise ValueError(
            f"Invalid AvbHashDescriptor lengths part={part_len} salt={salt_len} digest={dig_len} desc={len(desc)}"
        )
    cursor = 132
    part_name = desc[cursor : cursor + part_len].decode("utf-8")
    cursor += part_len
    salt = desc[cursor : cursor + salt_len]
    cursor += salt_len
    expected_digest = desc[cursor : cursor + dig_len]

    if algo_name != "sha256" or part_name != expected_partition:
        raise ValueError(f"Unexpected hash descriptor algo={algo_name} partition={part_name}")
    actual_digest = hashlib.sha256(salt + data[:orig_size]).digest()
    if actual_digest != expected_digest:
        raise ValueError("Salted payload SHA-256 mismatch in AvbHashDescriptor")

    print(
        f"Verified {image_path}: {len(data)} B ({orig_size} B payload, "
        f"AVB0 SHA256_RSA2048 at {vbmeta_off}, rollback_index={rollback_idx})"
    )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", required=True, type=Path, help="Path to recovery.img")
    ap.add_argument("--partition", default="recovery", help="AVB partition name (default: recovery)")
    ap.add_argument("--partition-size", type=int, default=104_857_600, help="Partition size in bytes (default: 100 MiB)")
    ap.add_argument("--rollback-index", type=int, default=1, help="AVB rollback index (default: 1)")
    ap.add_argument("--key", type=Path, default=None, help="Optional RSA-2048 PEM private key path")
    ap.add_argument("--key-env", default="MARBLE_AVB_KEY_PEM", help="Optional env var holding RSA-2048 PEM private key")
    ap.add_argument("--require-key", action="store_true", help="Fail instead of generating an ephemeral RSA-2048 key")
    ap.add_argument("--verify-only", action="store_true", help="Only verify an existing signed image")
    args = ap.parse_args()

    if not args.verify_only:
        key, key_source = load_or_generate_key(args.key, args.key_env, require_key=args.require_key)
        sign_recovery_image(
            args.image,
            partition=args.partition,
            partition_size=args.partition_size,
            rollback_index=args.rollback_index,
            key=key,
        )
        print(f"Signed {args.image} using {key_source} RSA-2048 key")

    verify_recovery_image(
        args.image,
        expected_partition=args.partition,
        expected_size=args.partition_size,
        min_rollback=args.rollback_index,
    )


if __name__ == "__main__":
    main()
