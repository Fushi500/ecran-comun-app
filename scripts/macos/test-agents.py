"""Verify the manual and login agents in a temporary home without loading them."""
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile


here = Path(__file__).resolve().parent
info = plistlib.loads((here / "Info.plist").read_bytes())
bundle = info["CFBundleIdentifier"]
assert info["NSLocalNetworkUsageDescription"].strip()


def check(path, role, args):
    agent = plistlib.loads(path.read_bytes())
    assert agent["Label"] == f"{bundle}.{role}"
    assert agent["AssociatedBundleIdentifiers"] == [bundle]
    exe = "ecran-comun-app" if role == "app" else info["CFBundleExecutable"]
    program, *actual = agent["ProgramArguments"]
    assert program.endswith(f"/Ecran comun.app/Contents/MacOS/{exe}")
    assert actual == args


check(here / f"{bundle}.host.plist", "host", ["host"])
with tempfile.TemporaryDirectory() as temp:
    home = Path(temp) / "Test & Review"
    binaries = home / "ecran-comun/Ecran comun.app/Contents/MacOS"
    binaries.mkdir(parents=True)
    # plistlib validates the actual output even on Linux, where plutil may be absent.
    for program in ["plutil", "launchctl", "ecran-comun", "ecran-comun-app"]:
        stub = binaries / program
        stub.write_text("#!/bin/sh\nexit 1\n" if program == "launchctl" else "#!/bin/sh\nexit 0\n")
        stub.chmod(0o700)
    subprocess.run(
        ["bash", here / "install-autostart.sh", "--app", "--update-url", "https://example.invalid/"],
        env=dict(os.environ, HOME=str(home), PATH=f"{binaries}:{os.environ['PATH']}"),
        check=True, stdout=subprocess.DEVNULL,
    )
    agents = home / "Library/LaunchAgents"
    check(agents / f"{bundle}.host.plist", "host", ["autostart-run", "host"])
    check(agents / f"{bundle}.app.plist", "app", ["--tray"])
    check(agents / f"{bundle}.update.plist", "update", ["update", "apply"])
print("Mac network description and all four agent associations verified")
