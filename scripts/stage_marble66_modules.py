#!/usr/bin/env python3
"""Stage and verify recovery-essential Linux 6.6 .ko modules for Marble.

Reads compiled & CMS-signed modules from a Marble-6.6-Porting build tree
(e.g. $RUNNER_TEMP/marble/artifacts/modules or an extracted modules.tar.zst),
collects all modules required by profiles/run6/{modules.load,modules.dep}
plus their transitive dependencies from the kernel build's own depmod output,
verifies ELF64 + 6.6 vermagic + module signature footer, and writes a flat
driver directory ready for `skyward-pack marble-66 --modules-66 <out>`.
"""

from __future__ import annotations

import argparse
import shutil
import struct
import sys
from pathlib import Path

SIG_MAGIC = b"~Module signature appended~\n"
SIG_INFO_LEN = 12
PKEY_ID_PKCS7 = 2
ELFCLASS64 = 2
ELFDATA2LSB = 1
ET_REL = 1
EM_AARCH64 = 183


def parse_dep_file(path: Path) -> dict[str, list[str]]:
    deps: dict[str, list[str]] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or ":" not in line:
            continue
        lhs, rhs = line.split(":", 1)
        mod = Path(lhs.strip()).name
        if not mod.endswith(".ko"):
            continue
        deps[mod] = [Path(tok).name for tok in rhs.split() if tok.strip()]
    return deps


def discover_kernel_dep(kernel_modules: Path) -> Path | None:
    direct_candidates = [
        kernel_modules / "metadata" / "modules.dep",
        kernel_modules / "modules.dep",
    ]
    for candidate in direct_candidates:
        if candidate.is_file():
            return candidate
    for candidate in sorted(kernel_modules.glob("lib/modules/*/modules.dep")):
        if candidate.is_file():
            return candidate
    for candidate in sorted(kernel_modules.rglob("modules.dep")):
        if candidate.is_file():
            return candidate
    return None


def validate_elf64_aarch64_ko(blob: bytes, src: Path) -> None:
    if len(blob) < 64 or blob[:4] != b"\x7fELF":
        raise SystemExit(f"{src} is not a valid ELF binary")
    if blob[4] != ELFCLASS64 or blob[5] != ELFDATA2LSB:
        raise SystemExit(f"{src} is not a 64-bit little-endian ELF binary")
    e_type, e_machine = struct.unpack_from("<HH", blob, 16)
    if e_type != ET_REL:
        raise SystemExit(f"{src} is not an ELF relocatable kernel module (e_type={e_type}, expected {ET_REL})")
    if e_machine != EM_AARCH64:
        raise SystemExit(f"{src} is not an AArch64 ELF module (e_machine={e_machine}, expected {EM_AARCH64})")


def extract_vermagic(data: bytes) -> str | None:
    needle = b"vermagic="
    start = 0
    while True:
        idx = data.find(needle, start)
        if idx < 0:
            return None
        if idx > 0 and data[idx - 1] != 0:
            start = idx + 1
            continue
        end = data.find(b"\x00", idx)
        if end < 0:
            end = len(data)
        val = data[idx + len(needle) : end].decode("utf-8", "replace").strip()
        if val:
            return val
        start = idx + len(needle)


def validate_module_signature(blob: bytes, mod: str) -> None:
    if not blob.endswith(SIG_MAGIC):
        raise SystemExit(f"{mod} lacks kernel module signature trailer")
    trailer_overhead = len(SIG_MAGIC) + SIG_INFO_LEN
    if len(blob) <= trailer_overhead:
        raise SystemExit(f"{mod} has truncated module signature metadata")
    info_off = len(blob) - trailer_overhead
    _algo, _hash_algo, id_type, signer_len, key_id_len, sig_len = struct.unpack_from(
        ">5B3xI", blob, info_off
    )
    if id_type != PKEY_ID_PKCS7:
        raise SystemExit(f"{mod} has unsupported signature id_type={id_type} (expected CMS/PKCS#7={PKEY_ID_PKCS7})")
    if sig_len == 0 or signer_len + key_id_len + sig_len >= info_off:
        raise SystemExit(f"{mod} has invalid module signature length sig_len={sig_len}")


def transitive_closure(roots: list[str], dep_graph: dict[str, list[str]]) -> list[str]:
    ordered: list[str] = []
    seen: set[str] = set()

    def visit(mod: str) -> None:
        if mod in seen:
            return
        seen.add(mod)
        for dep in dep_graph.get(mod, []):
            visit(dep)
        ordered.append(mod)

    for root in roots:
        visit(root)
    return ordered


def _paths_overlap(a: Path, b: Path) -> bool:
    return a == b or a in b.parents or b in a.parents


def stage_modules(
    kernel_modules: Path,
    profile_run6: Path,
    out: Path,
    allow_unsigned: bool = False,
) -> tuple[str, int, int]:
    run6_load_path = profile_run6 / "modules.load"
    run6_dep_path = profile_run6 / "modules.dep"
    if not run6_load_path.is_file() or not run6_dep_path.is_file():
        raise SystemExit(f"Missing modules.load or modules.dep in {profile_run6}")

    out_resolved = out.resolve()
    if out_resolved == Path(out_resolved.anchor):
        raise SystemExit(f"Refusing to overwrite root directory {out_resolved}")
    for protected in (kernel_modules.resolve(), profile_run6.resolve()):
        if _paths_overlap(out_resolved, protected):
            raise SystemExit(f"Output directory {out_resolved} overlaps input directory {protected}")

    run6_deps = parse_dep_file(run6_dep_path)
    load_roots = [
        f"{line.strip().removesuffix('.ko')}.ko"
        for line in run6_load_path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]
    # Union all roots from profiles/run6/modules.load and profiles/run6/modules.dep
    # (covering display, touch, PMIC, USB/OTG/fastbootd, ADSP remoteproc, KeyMint/TEE,
    # battery charger, and haptics).
    seed_modules: list[str] = []
    for name in load_roots + list(run6_deps.keys()):
        if name not in seed_modules:
            seed_modules.append(name)

    by_name: dict[str, Path] = {}
    for ko in sorted(kernel_modules.rglob("*.ko")):
        if ko.is_file():
            if ko.name in by_name and by_name[ko.name].read_bytes() != ko.read_bytes():
                raise SystemExit(f"Conflicting duplicate module {ko.name}: {by_name[ko.name]} vs {ko}")
            by_name[ko.name] = ko

    meta_dep = discover_kernel_dep(kernel_modules)
    merged_deps: dict[str, list[str]] = dict(run6_deps)
    if meta_dep is not None:
        merged_deps.update(parse_dep_file(meta_dep))
    else:
        print(
            f"WARNING: No modules.dep found under {kernel_modules}; falling back to {run6_dep_path}",
            file=sys.stderr,
        )

    missing_seeds = [m for m in seed_modules if m not in by_name]
    if missing_seeds:
        raise SystemExit(f"Kernel module build is missing {len(missing_seeds)} required Marble 6.6 modules: {missing_seeds}")

    needed = transitive_closure(seed_modules, merged_deps)
    missing_closure = [m for m in needed if m not in by_name]
    if missing_closure:
        raise SystemExit(f"Missing transitive dependency modules: {missing_closure}")

    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True, exist_ok=True)

    full_vermagics: set[str] = set()
    total_bytes = 0
    for mod in sorted(needed):
        src = by_name[mod]
        blob = src.read_bytes()
        validate_elf64_aarch64_ko(blob, src)
        vm = extract_vermagic(blob)
        if not vm or not vm.startswith("6.6.") or len(vm) <= 4 or not vm[4].isdigit():
            raise SystemExit(f"{mod} has unexpected vermagic {vm!r} (expected 6.6.<digit>*)")
        if not allow_unsigned:
            validate_module_signature(blob, mod)
        full_vermagics.add(vm)
        shutil.copyfile(src, out / mod)
        total_bytes += len(blob)

    if len(full_vermagics) != 1:
        raise SystemExit(f"Inconsistent vermagic across staged modules: {sorted(full_vermagics)}")

    dep_lines: list[str] = []
    needed_set = set(needed)
    for mod in needed:
        ds = [d for d in merged_deps.get(mod, []) if d in needed_set]
        if ds:
            dep_lines.append(f"{mod}: {' '.join(ds)}")
        else:
            dep_lines.append(f"{mod}: ")
    (out / "modules.dep").write_text("\n".join(dep_lines) + "\n", encoding="utf-8", newline="\n")
    shutil.copyfile(run6_load_path, out / "modules.load")

    release = next(iter(full_vermagics)).split()[0]
    return release, len(needed), total_bytes


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--kernel-modules", required=True, type=Path, help="Path to Marble-6.6-Porting artifacts/modules directory")
    ap.add_argument("--profile-run6", required=True, type=Path, help="Path to skyward profiles/run6 directory")
    ap.add_argument("--out", required=True, type=Path, help="Flat destination directory for staged 6.6 modules")
    ap.add_argument("--allow-unsigned", action="store_true", help="Skip CMS signature trailer check (unit tests only)")
    args = ap.parse_args()

    release, count, total_bytes = stage_modules(
        args.kernel_modules,
        args.profile_run6,
        args.out,
        allow_unsigned=args.allow_unsigned,
    )
    print(
        f"Staged {count} signed Marble {release} modules "
        f"({total_bytes / (1024 * 1024):.2f} MiB) into {args.out}"
    )


if __name__ == "__main__":
    main()
