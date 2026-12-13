#!/usr/bin/env python3
"""Mechanical architecture boundary checks for tex-packer."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run_cargo_tree(package: str, extra_args: list[str]) -> list[str]:
    cmd = ["cargo", "tree", "-p", package, "--prefix", "none", *extra_args]
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed:\n{proc.stderr}")
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def package_names(lines: list[str]) -> set[str]:
    names = set()
    for line in lines:
        token = line.split()[0]
        names.add(token)
    return names


def check_layout_zero_deps() -> list[str]:
    errors: list[str] = []
    for label, extra in (
        ("--no-default-features", ["--no-default-features", "--edges", "normal"]),
        ("default features", ["--edges", "normal"]),
    ):
        lines = run_cargo_tree("tex-packer-layout", extra)
        pkgs = package_names(lines) - {"tex-packer-layout"}
        if pkgs:
            errors.append(
                f"tex-packer-layout ({label}) must have 0 runtime dependencies, found: {sorted(pkgs)}"
            )
    lib_rs = ROOT / "crates" / "tex-packer-layout" / "src" / "lib.rs"
    if not lib_rs.exists() or "#![no_std]" not in lib_rs.read_text(encoding="utf-8"):
        errors.append("crates/tex-packer-layout/src/lib.rs must declare #![no_std]")
    return errors


def check_core_minimal_deps() -> list[str]:
    errors: list[str] = []
    lines = run_cargo_tree("tex-packer-core", ["--no-default-features", "--edges", "normal"])
    pkgs = package_names(lines)
    forbidden = {"image", "serde", "serde_json", "rayon", "jagua-rs", "handlebars"}
    leaked = sorted(pkgs & forbidden)
    if leaked:
        errors.append(
            f"tex-packer-core (--no-default-features) leaked optional dependencies: {leaked}"
        )
    default_lines = run_cargo_tree("tex-packer-core", ["--edges", "normal"])
    default_pkgs = package_names(default_lines)
    if "jagua-rs" in default_pkgs:
        errors.append(
            "tex-packer-core default features must not pull MPL-2.0 jagua-rs (keep behind opt-in polygon-jagua feature)"
        )
    return errors


def check_cli_gui_boundaries() -> list[str]:
    errors: list[str] = []
    meta_proc = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if meta_proc.returncode != 0:
        return [f"cargo metadata failed:\n{meta_proc.stderr}"]
    meta = json.loads(meta_proc.stdout)
    pkgs = {pkg["name"]: pkg for pkg in meta["packages"]}

    for frontend in ("tex-packer-cli", "tex-packer-gui"):
        if frontend not in pkgs:
            errors.append(f"missing expected workspace member: {frontend}")
            continue
        dep_names = {d["name"] for d in pkgs[frontend]["dependencies"] if d["kind"] is None}
        if "tex-packer-pipeline" not in dep_names:
            errors.append(f"{frontend} must depend on tex-packer-pipeline")
        if "handlebars" in dep_names:
            errors.append(f"{frontend} must not depend on removed handlebars crate")
    return errors


def main() -> int:
    errors: list[str] = []
    errors.extend(check_layout_zero_deps())
    errors.extend(check_core_minimal_deps())
    errors.extend(check_cli_gui_boundaries())
    if errors:
        print("Boundary check FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1
    print("Boundary check PASSED (layout=0-dep no_std, core minimal clean, CLI/GUI via pipeline).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
