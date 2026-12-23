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
from pathlib import Path

SIG_MAGIC = b"~Module signature appended~\n"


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


def extract_vermagic(data: bytes) -> str | None:
    needle = b"vermagic="
    start = 0
    while True:
        idx = data.find(needle, start)
        if idx < 0:
            return None
        end = data.find(b"\x00", idx)
        if end < 0:
            end = len(data)
        val = data[idx + len(needle) : end].decode("utf-8", "replace").strip()
        if val:
            return val
        start = idx + len(needle)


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


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--kernel-modules", required=True, type=Path, help="Path to Marble-6.6-Porting artifacts/modules directory")
    ap.add_argument("--profile-run6", required=True, type=Path, help="Path to skyward profiles/run6 directory")
    ap.add_argument("--out", required=True, type=Path, help="Flat destination directory for staged 6.6 modules")
    ap.add_argument("--allow-unsigned", action="store_true", help="Skip CMS signature trailer check (unit tests only)")
    args = ap.parse_args()

    run6_load_path = args.profile_run6 / "modules.load"
    run6_dep_path = args.profile_run6 / "modules.dep"
    if not run6_load_path.is_file() or not run6_dep_path.is_file():
        raise SystemExit(f"Missing modules.load or modules.dep in {args.profile_run6}")

    run6_deps = parse_dep_file(run6_dep_path)
    load_roots = [
        f"{line.strip()}.ko"
        for line in run6_load_path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]
    # Union all roots from profiles/run6/modules.load and profiles/run6/modules.dep
    # (covering display, touch, PMIC, USB/fastbootd, KeyMint/TEE, Wi-Fi/CNSS,
    # battery charger, and haptics).
    seed_modules: list[str] = []
    for name in load_roots + list(run6_deps.keys()):
        if name not in seed_modules:
            seed_modules.append(name)

    by_name: dict[str, Path] = {}
    for ko in sorted(args.kernel_modules.rglob("*.ko")):
        if ko.is_file():
            if ko.name in by_name and by_name[ko.name].read_bytes() != ko.read_bytes():
                raise SystemExit(f"Conflicting duplicate module {ko.name}: {by_name[ko.name]} vs {ko}")
            by_name[ko.name] = ko

    meta_dep = args.kernel_modules / "metadata" / "modules.dep"
    kernel_deps = parse_dep_file(meta_dep) if meta_dep.is_file() else run6_deps

    missing_seeds = [m for m in seed_modules if m not in by_name]
    if missing_seeds:
        raise SystemExit(f"Kernel module build is missing {len(missing_seeds)} required Marble 6.6 modules: {missing_seeds}")

    needed = transitive_closure(seed_modules, kernel_deps)
    missing_closure = [m for m in needed if m not in by_name]
    if missing_closure:
        raise SystemExit(f"Missing transitive dependency modules: {missing_closure}")

    if args.out.exists():
        shutil.rmtree(args.out)
    args.out.mkdir(parents=True, exist_ok=True)

    vermagics: set[str] = set()
    total_bytes = 0
    for mod in sorted(needed):
        src = by_name[mod]
        blob = src.read_bytes()
        if len(blob) < 64 or blob[:4] != b"\x7fELF":
            raise SystemExit(f"{src} is not a valid ELF binary")
        vm = extract_vermagic(blob)
        if not vm or not vm.startswith("6.6."):
            raise SystemExit(f"{mod} has unexpected vermagic {vm!r} (expected 6.6.*)")
        if not args.allow_unsigned and not blob.endswith(SIG_MAGIC):
            raise SystemExit(f"{mod} lacks kernel module signature trailer")
        vermagics.add(vm.split()[0])
        shutil.copyfile(src, args.out / mod)
        total_bytes += len(blob)

    if len(vermagics) != 1:
        raise SystemExit(f"Inconsistent kernel releases across staged modules: {sorted(vermagics)}")

    dep_lines: list[str] = []
    needed_set = set(needed)
    for mod in needed:
        ds = [d for d in kernel_deps.get(mod, run6_deps.get(mod, [])) if d in needed_set]
        if ds:
            dep_lines.append(f"{mod}: {' '.join(ds)}")
        else:
            dep_lines.append(f"{mod}: ")
    (args.out / "modules.dep").write_text("\n".join(dep_lines) + "\n", encoding="utf-8", newline="\n")
    shutil.copyfile(run6_load_path, args.out / "modules.load")

    release = next(iter(vermagics))
    print(
        f"Staged {len(needed)} signed Marble {release} modules "
        f"({total_bytes / (1024 * 1024):.2f} MiB) into {args.out}"
    )


if __name__ == "__main__":
    main()
