#!/usr/bin/env python3
"""Emit rsim's license and locked release dependency notices after cargo fetch --locked."""

import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
)
NOTICE_NAMES = ("license", "licence", "copying", "copyright", "notice")


def cargo(command, *args):
    return subprocess.check_output(
        ["cargo", command, "--offline", "--locked", *args], cwd=ROOT, encoding="utf-8"
    )


def release_dependencies():
    selected = set()
    for target in TARGETS:
        packages = ["-p", "rsim"]
        if target == "x86_64-unknown-linux-musl":
            packages.extend(["-p", "rsim-runner"])
        tree = cargo(
            "tree",
            *packages,
            "--target",
            target,
            "--edges",
            "normal",
            "--prefix",
            "none",
        )
        if not tree.strip():
            raise SystemExit(f"Empty dependency tree for {target}")
        for line in tree.splitlines():
            if line.strip():
                name, version, *_ = line.split()
                selected.add((name, version.removeprefix("v")))

    metadata = json.loads(cargo("metadata", "--format-version", "1"))
    by_version = {}
    for package in metadata["packages"]:
        key = (package["name"], package["version"])
        if key in by_version:
            raise SystemExit(f"Ambiguous package: {key}")
        by_version[key] = package
    for key in sorted(selected):
        package = by_version[key]
        if package["id"] not in metadata["workspace_members"]:
            yield package


def collect_notices(package, groups):
    root = Path(package["manifest_path"]).resolve().parent
    paths = {
        path
        for path in root.rglob("*")
        if path.name.lower().startswith(NOTICE_NAMES) and path.is_file()
    }
    if package["license_file"]:
        paths.add(root / package["license_file"])
    license_id = package["license"] or "see license file"
    label = f"{package['name']} {package['version']} ({license_id})"
    if not paths:
        raise SystemExit(f"Missing notices for {label}")
    for path in sorted(paths):
        source = path.resolve().relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        if not text.strip():
            raise SystemExit(f"Empty notice for {label}: {source}")
        groups.setdefault(text, []).append(f"{label}: {source}")


def main():
    license_text = (ROOT / "LICENSE").read_text(encoding="utf-8")
    if not license_text.strip():
        raise SystemExit("Empty rsim LICENSE")
    packages = list(release_dependencies())
    if not packages:
        raise SystemExit("No release dependencies found")
    groups = {}
    for package in packages:
        collect_notices(package, groups)

    print(license_text)
    print("rsim — third-party Rust crate notices")
    print(
        f"Includes {len(packages)} locked dependencies. Identical notices are grouped."
    )
    for text, labels in groups.items():
        print("\n" + "=" * 72)
        print("\n".join(labels))
        print("\n" + text, end="" if text.endswith("\n") else "\n")


if __name__ == "__main__":
    main()
