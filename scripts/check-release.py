#!/usr/bin/env python3
"""Check that the tag, desktop, Android and Arch builds describe the same release."""

import pathlib
import plistlib
import sys
import tomllib

root = pathlib.Path(__file__).resolve().parents[1]
version = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["package"]["version"]
plist = plistlib.loads((root / "scripts/macos/Info.plist").read_bytes())
gradle = (root / "android/app/build.gradle.kts").read_text()
pkgbuild = (root / "packaging/arch/PKGBUILD").read_text()
key = (root / "assets/release-key.pub").read_text().splitlines()
checks = {
    "release tag": sys.argv[1:] == [f"v{version}"],
    "macOS version": plist["CFBundleShortVersionString"] == version,
    "macOS identifier": plist["CFBundleIdentifier"] == "app.ecrancomun",
    "Android version": f'"{version}+dev"' in gradle and f'"{version}+b$ecVersionCode.' in gradle,
    "Android identifier": 'applicationId = "app.ecrancomun"' in gradle,
    "Arch package": f"pkgver={version}" in pkgbuild.splitlines(),
    "manual updates": len(key) == 1 and key[0].startswith("# placeholder:"),
}
failed = [name for name, valid in checks.items() if not valid]
if failed:
    sys.exit(f"Expected public build v{version}. Check " + ", ".join(failed))
print(f"Verified package versions and identifiers for v{version}.")
