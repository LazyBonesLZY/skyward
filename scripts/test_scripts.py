#!/usr/bin/env python3
"""Unit tests for scripts/avb_sign_recovery.py and scripts/stage_marble66_modules.py."""

from __future__ import annotations

import contextlib
import io
import os
import struct
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa

import avb_sign_recovery as avb
import stage_marble66_modules as stager


def make_boot_v4(kernel_size: int = 0, ramdisk_size: int = 4096, sig_size: int = 0, reserved1: int = 0) -> bytes:
    page = 4096
    hdr = bytearray(page)
    hdr[0:8] = b"ANDROID!"
    struct.pack_into("<I", hdr, 8, kernel_size)
    struct.pack_into("<I", hdr, 12, ramdisk_size)
    struct.pack_into("<I", hdr, 20, 1584)
    struct.pack_into("<I", hdr, 28, reserved1)
    struct.pack_into("<I", hdr, 40, 4)
    struct.pack_into("<I", hdr, 1580, sig_size)
    kernel = b"K" * avb.round_up(kernel_size, page)
    ramdisk = b"R" * avb.round_up(ramdisk_size, page)
    sig = b"S" * avb.round_up(sig_size, page)
    return bytes(hdr) + kernel + ramdisk + sig


def make_ko(
    vermagic: str = "6.6.144-4k-marble SMP preempt mod_unload modversions aarch64",
    *,
    e_type: int = stager.ET_REL,
    e_machine: int = stager.EM_AARCH64,
    signed: bool = True,
    id_type: int = stager.PKEY_ID_PKCS7,
    sig_len: int = 32,
) -> bytes:
    buf = bytearray(64)
    buf[0:4] = b"\x7fELF"
    buf[4] = stager.ELFCLASS64
    buf[5] = stager.ELFDATA2LSB
    struct.pack_into("<HH", buf, 16, e_type, e_machine)
    buf.extend(b"\x00vermagic=" + vermagic.encode("utf-8") + b"\x00")
    if signed:
        buf.extend(b"\xab" * sig_len)
        buf.extend(struct.pack(">5B3xI", 0, 0, id_type, 0, 0, sig_len))
        buf.extend(stager.SIG_MAGIC)
    return bytes(buf)


class TestAvbSignRecovery(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.key = rsa.generate_private_key(public_exponent=65537, key_size=2048)

    def test_extract_original_image_size_v4_and_v0_rejection(self) -> None:
        raw_v4 = make_boot_v4(kernel_size=0, ramdisk_size=4096, sig_size=4096, reserved1=0x12345678)
        self.assertEqual(avb.extract_original_image_size(raw_v4), 4096 + 4096 + 4096)

        raw_v0 = bytearray(16384)
        raw_v0[0:8] = b"ANDROID!"
        struct.pack_into("<I", raw_v0, 8, 4096)
        struct.pack_into("<I", raw_v0, 12, 0x1000)  # kernel_addr, not ramdisk_size
        struct.pack_into("<I", raw_v0, 16, 8192)
        struct.pack_into("<I", raw_v0, 28, 0)       # second_addr = 0
        struct.pack_into("<I", raw_v0, 40, 0)       # header_version = 0
        with self.assertRaises(ValueError):
            avb.extract_original_image_size(bytes(raw_v0))

    def test_sign_verify_roundtrip_and_resign(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            img = Path(tmp) / "recovery.img"
            img.write_bytes(make_boot_v4(ramdisk_size=4096))
            avb.sign_recovery_image(img, "recovery", 65536, 1, self.key)
            avb.verify_recovery_image(img, "recovery", 65536, 1)

            # Re-signing an already-footed image extracts orig_size from AVBf cleanly.
            avb.sign_recovery_image(img, "recovery", 65536, 2, self.key)
            avb.verify_recovery_image(img, "recovery", 65536, 2)

            with self.assertRaises(ValueError):
                avb.verify_recovery_image(img, "recovery", 65536, 3)

    def test_rejects_bad_partition_alignment_and_negative_rollback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            img = Path(tmp) / "recovery.img"
            img.write_bytes(make_boot_v4())
            with self.assertRaises(ValueError):
                avb.sign_recovery_image(img, "recovery", 65535, 1, self.key)
            with self.assertRaises(ValueError):
                avb.sign_recovery_image(img, "recovery", 4096, 1, self.key)
            with self.assertRaises(ValueError):
                avb.sign_recovery_image(img, "recovery", 65536, -1, self.key)

    def test_verify_rejects_tampered_payload_and_out_of_bounds_footer(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            img = Path(tmp) / "recovery.img"
            img.write_bytes(make_boot_v4())
            avb.sign_recovery_image(img, "recovery", 65536, 1, self.key)

            good = bytearray(img.read_bytes())

            # Tamper payload byte
            bad_payload = bytearray(good)
            bad_payload[4096] ^= 0xFF
            img.write_bytes(bad_payload)
            with self.assertRaises(ValueError):
                avb.verify_recovery_image(img, "recovery", 65536, 1)

            # Corrupt footer vbmeta_offset past end of partition
            bad_off = bytearray(good)
            struct.pack_into(">Q", bad_off, len(bad_off) - 64 + 20, len(bad_off) - 4096)
            struct.pack_into(">Q", bad_off, len(bad_off) - 64 + 28, 8192)
            img.write_bytes(bad_off)
            with self.assertRaises(ValueError):
                avb.verify_recovery_image(img, "recovery", 65536, 1)

            # Corrupt footer so payload overlaps vbmeta
            bad_overlap = bytearray(good)
            struct.pack_into(">Q", bad_overlap, len(bad_overlap) - 64 + 12, 12288)
            struct.pack_into(">Q", bad_overlap, len(bad_overlap) - 64 + 20, 8192)
            img.write_bytes(bad_overlap)
            with self.assertRaises(ValueError):
                avb.verify_recovery_image(img, "recovery", 65536, 1)

    def test_load_or_generate_key_sources_and_warning(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pem_path = Path(tmp) / "key.pem"
            pem_bytes = self.key.private_bytes(
                encoding=serialization.Encoding.PEM,
                format=serialization.PrivateFormat.PKCS8,
                encryption_algorithm=serialization.NoEncryption(),
            )
            pem_path.write_bytes(pem_bytes)
            _, src = avb.load_or_generate_key(pem_path, None)
            self.assertEqual(src, f"file:{pem_path}")

            env_name = "TEST_SKYWARD_AVB_EMPTY_KEY_VAR"
            os.environ.pop(env_name, None)
            with self.assertRaises(ValueError):
                avb.load_or_generate_key(None, env_name, require_key=True)

            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                _, src = avb.load_or_generate_key(None, env_name, require_key=False)
            self.assertEqual(src, "ephemeral")
            self.assertIn("WARNING:", stderr.getvalue())


class TestStageMarble66Modules(unittest.TestCase):
    def _build_fixture(self, root: Path, dep_relpath: str = "metadata/modules.dep") -> tuple[Path, Path, Path]:
        kmods = root / "kmods"
        run6 = root / "run6"
        out = root / "out"
        (kmods / "sub").mkdir(parents=True)
        run6.mkdir(parents=True)

        # Include a .ko suffix in modules.load to guard against .ko.ko bug.
        (run6 / "modules.load").write_text("a\nb.ko\n", encoding="utf-8")
        (run6 / "modules.dep").write_text("a.ko: c.ko\nb.ko: \nc.ko: \n", encoding="utf-8")

        dep_file = kmods / dep_relpath
        dep_file.parent.mkdir(parents=True, exist_ok=True)
        # Kernel build adds a new transitive dep d.ko for a.ko, while omitting b.ko (tests merge).
        dep_file.write_text("sub/a.ko: sub/c.ko sub/d.ko\nsub/c.ko: \nsub/d.ko: \n", encoding="utf-8")

        for mod in ("a.ko", "b.ko", "c.ko", "d.ko"):
            (kmods / "sub" / mod).write_bytes(make_ko())
        return kmods, run6, out

    def test_stages_from_metadata_root_or_lib_modules_dep(self) -> None:
        for dep_rel in ("metadata/modules.dep", "modules.dep", "lib/modules/6.6.144/modules.dep"):
            with tempfile.TemporaryDirectory() as tmp:
                kmods, run6, out = self._build_fixture(Path(tmp), dep_relpath=dep_rel)
                release, count, _ = stager.stage_modules(kmods, run6, out)
                self.assertEqual(release, "6.6.144-4k-marble")
                self.assertEqual(count, 4)
                for mod in ("a.ko", "b.ko", "c.ko", "d.ko", "modules.dep", "modules.load"):
                    self.assertTrue((out / mod).is_file(), f"missing {mod} for {dep_rel}")
                dep_text = (out / "modules.dep").read_text(encoding="utf-8")
                self.assertIn("a.ko: c.ko d.ko", dep_text)

    def test_rejects_bad_elf_vermagic_signature_and_overlapping_out(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            kmods, run6, out = self._build_fixture(Path(tmp))

            # Overlapping --out with input directory
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, kmods)
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, kmods / "nested")

            # Wrong architecture (x86_64 = 62)
            (kmods / "sub" / "d.ko").write_bytes(make_ko(e_machine=62))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)

            # Wrong ELF type (ET_EXEC = 2)
            (kmods / "sub" / "d.ko").write_bytes(make_ko(e_type=2))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)

            # Mismatched vermagic ABI flags across modules
            (kmods / "sub" / "d.ko").write_bytes(make_ko("6.6.144-4k-marble SMP preempt aarch64"))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)

            # Invalid 6.6.fake vermagic
            (kmods / "sub" / "d.ko").write_bytes(make_ko("6.6.fake SMP"))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)

            # Zero-length CMS signature trailer
            (kmods / "sub" / "d.ko").write_bytes(make_ko(sig_len=0))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)

            # Wrong signature id_type
            (kmods / "sub" / "d.ko").write_bytes(make_ko(id_type=1))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)

            # Unsigned module rejected unless allow_unsigned=True
            (kmods / "sub" / "d.ko").write_bytes(make_ko(signed=False))
            with self.assertRaises(SystemExit):
                stager.stage_modules(kmods, run6, out)
            release, count, _ = stager.stage_modules(kmods, run6, out, allow_unsigned=True)
            self.assertEqual((release, count), ("6.6.144-4k-marble", 4))

    def test_repo_marble_66_profiles_include_qrtr_and_pd_mapper_before_adsp(self) -> None:
        repo = Path(__file__).resolve().parent.parent
        cfg = tomllib.loads((repo / "devices" / "marble.toml").read_text(encoding="utf-8"))
        toml_load = cfg["modules"]["load"]
        run6_load = [
            line.strip()
            for line in (repo / "profiles" / "run6" / "modules.load").read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.strip().startswith("#")
        ]
        self.assertEqual(toml_load, run6_load)
        run6_deps = stager.parse_dep_file(repo / "profiles" / "run6" / "modules.dep")

        for mod in ("qrtr", "qrtr-smd", "qcom_pd_mapper"):
            self.assertIn(mod, run6_load)
            self.assertIn(f"{mod}.ko", run6_deps)
            self.assertLess(run6_load.index(mod), run6_load.index("pdr_interface"))
            self.assertLess(run6_load.index(mod), run6_load.index("qcom_q6v5_pas"))
            self.assertLess(run6_load.index(mod), run6_load.index("qti_pmic_glink"))
        self.assertLess(run6_load.index("qrtr"), run6_load.index("qrtr-smd"))
        self.assertIn("qrtr.ko", run6_deps["qrtr-smd.ko"])
        self.assertIn("qcom_glink.ko", run6_deps["qrtr-smd.ko"])
        self.assertIn("qcom_pdr_msg.ko", run6_deps["qcom_pd_mapper.ko"])
        self.assertIn("qmi_helpers.ko", run6_deps["qcom_pd_mapper.ko"])

        for wlan in ("qrtr-mhi", "cnss2", "qca_cld3_kiwi_v2"):
            self.assertNotIn(wlan, run6_load)
            self.assertNotIn(f"{wlan}.ko", run6_deps)


class TestBuildNtfs3gScript(unittest.TestCase):
    def test_script_syntax_and_pinned_source_flags(self) -> None:
        repo = Path(__file__).resolve().parent.parent
        script = repo / "scripts" / "build_ntfs3g_android.sh"
        self.assertTrue(script.is_file())
        subprocess.run(["bash", "-n", str(script)], check=True)
        text = script.read_text(encoding="utf-8")
        for expected in (
            'NTFS3G_VERSION="2022.10.3"',
            'NTFS3G_SHA256="f20e36ee68074b845e3629e6bced4706ad053804cbaf062fbae60738f854170c"',
            "--with-fuse=internal",
            "--disable-mtab",
            "--disable-plugins",
            "--enable-really-static",
        ):
            self.assertIn(expected, text)


if __name__ == "__main__":
    unittest.main()
