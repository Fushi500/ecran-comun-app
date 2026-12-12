#!/usr/bin/env python3
"""Collect Rust license metadata and bundled notices for a target platform."""

import collections
import json
import pathlib
import subprocess
import sys

root = pathlib.Path(__file__).resolve().parents[1]
if len(sys.argv) > 2:
    sys.exit("usage: scripts/dependency-notices.py [TARGET_TRIPLE] > THIRD_PARTY.txt")
if len(sys.argv) == 2:
    target = sys.argv[1]
else:
    rust = subprocess.check_output(["rustc", "-vV"], text=True)
    target = next(line.split()[1] for line in rust.splitlines() if line.startswith("host:"))

metadata = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target],
    cwd=root,
))
print(f"Ecran comun — Rust workspace dependencies for {target}")
print("Includes tools and test dependencies. See NOTICE for native dependencies.\n")
texts = collections.defaultdict(list)
for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
    if not package["source"]:
        continue
    name = f'{package["name"]} {package["version"]}'
    print(f'{name}   {package["license"] or "see license file"}')
    directory = pathlib.Path(package["manifest_path"]).parent
    files = {f for f in directory.iterdir() if f.is_file() and f.name.lower().startswith(
        ("license", "licence", "copying", "notice", "copyright"))}
    if package["license_file"]:
        license_file = directory / package["license_file"]
        if license_file.is_file():
            files.add(license_file)
    if not files:
        print(f'  https://crates.io/crates/{package["name"]}/{package["version"]}')
    for file in sorted(files):
        texts[file.read_text(errors="replace").strip()].append(f"{name} ({file.name})")
for text, sources in texts.items():
    print("\n" + "=" * 72)
    print("\n".join(sources))
    print("=" * 72 + "\n")
    print(text)
