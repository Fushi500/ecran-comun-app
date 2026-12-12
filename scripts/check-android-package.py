#!/usr/bin/env python3
"""Check the libraries inside an APK using Linux binutils and Android build tools. Works before signing."""

import os
import pathlib
import re
import subprocess
import sys
import tempfile
import zipfile

root = pathlib.Path(__file__).resolve().parents[1]
if len(sys.argv) != 2:
    sys.exit("usage: scripts/check-android-package.py FILE.apk")
bridge = (root / "android/app/src/main/java/app/ecrancomun/Native.kt").read_text()
methods = set(re.findall(r"\bexternal\s+fun\s+(\w+)\s*\(", bridge))
if not methods:
    sys.exit("Missing Kotlin native declarations")
expected = {"Java_app_ecrancomun_Native_" + name.replace("_", "_1") for name in methods}
placeholder = (root / "assets/release-key.pub").read_bytes()
if not placeholder.startswith(b"# placeholder:") or len(placeholder.splitlines()) != 1:
    sys.exit("Expected a public build with manual updates")

# Inspect the merged manifest so a dependency cannot silently restore the
# in-app installer in the public download-only variant.
aapt2 = pathlib.Path(os.environ["ANDROID_HOME"]) / "build-tools/36.0.0/aapt2"
permissions = subprocess.check_output([aapt2, "dump", "permissions", sys.argv[1]], text=True)
if "android.permission.INTERNET" not in permissions:
    sys.exit("Android network permission is missing")
if "android.permission.REQUEST_INSTALL_PACKAGES" in permissions:
    sys.exit("The download-only build should not request package installation")

# ELF e_machine, Android 64-bit little-endian ABIs.
with zipfile.ZipFile(sys.argv[1]) as apk, tempfile.TemporaryDirectory() as temp:
    for name in ("NOTICE", "LICENSE"):
        if apk.read(f"assets/licenses/{name}") != (root / name).read_bytes():
            sys.exit(f"Packaged {name} differs from the release source")
    if b"The LibYuv Project Authors" not in apk.read("assets/licenses/NOTICE"):
        sys.exit("Missing libyuv notice for the CameraX native libraries")
    if not apk.read("assets/licenses/THIRD_PARTY.txt").strip():
        sys.exit("Missing dependency notices")
    for abi, machine in (("arm64-v8a", 183), ("x86_64", 62)):
        blob = apk.read(f"lib/{abi}/libec_android.so")
        if blob[:6] != b"\x7fELF\x02\x01" or int.from_bytes(blob[18:20], "little") != machine:
            sys.exit(f"{abi} library has the wrong ELF architecture")
        if placeholder.strip() not in blob:
            sys.exit(f"{abi} library is missing the public update placeholder")
        file = pathlib.Path(temp) / "libec_android.so"
        file.write_bytes(blob)
        symbols = subprocess.check_output(["nm", "-D", "--defined-only", file], text=True)
        missing = expected - {line.split()[-1] for line in symbols.splitlines() if line.strip()}
        if missing:
            sys.exit(f"{abi} is missing native methods: {sorted(missing)}")
        headers = subprocess.check_output(["readelf", "-Wl", file], text=True)
        alignment = [int(line.split()[-1], 16) for line in headers.splitlines() if line.lstrip().startswith("LOAD ")]
        if not alignment or min(alignment) < 16384:
            sys.exit(f"{abi} ELF segments need 16 KiB alignment")
        print(f"{abi} verified with {len(expected)} JNI exports, 16 KiB alignment and manual updates")
