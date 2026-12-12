#!/bin/sh
# Runs the host in its own delegated user scope, so it can follow its watchers (no root):
# normal CPU priority while a station watches it, the lowest while nobody does.
#
#   scripts/linux/run-host.sh [--timeout 3h] [host arguments...]
#
# Example:  scripts/linux/run-host.sh --output HDMI-A-2
#
# The host has no time limit: it runs until it is quit (Ctrl+C, or stop the scope with
# `systemctl --user stop <unit>`) or the machine shuts down. --timeout is a test-only
# option, off by default.
#
# Use this instead of `nice -n 10 ecran-comun host ...`. A user cannot lower a nice value
# again (RLIMIT_NICE is 0), so nice cannot give the priority back to a watched host. The
# scope is a cgroup that systemd hands to the user (Delegate=yes); the host writes its
# `cpu.idle` knob. The host logs "host priority: active" and "host priority: idle" on each
# change, and "host priority: unchanged (...)" when it could not take the cgroup over.
#
# When the host already runs from its autostart unit (scripts/linux/install-autostart.sh),
# this script says so and exits 0 without starting a second one.
#
# The binary is $ECRAN_COMUN, else ecran-comun next to this repository's release build
# ($CARGO_TARGET_DIR/release or target/release), else ecran-comun on PATH. For tests,
# --timeout N ends the scope after N (systemd time, e.g. 3h or 90min).
set -eu
repo=$(cd "$(dirname "$0")/../.." && pwd)

timeout=
if [ "${1:-}" = "--timeout" ]; then
  [ $# -ge 2 ] || { echo "--timeout needs a time such as 3h" >&2; exit 2; }
  timeout=$2
  shift 2
fi

if systemctl --user is-active --quiet ecran-comun-host.service 2>/dev/null; then
  echo "the host already runs from its autostart unit: left as it is"
  echo "(stop it with: systemctl --user stop ecran-comun-host; logs: journalctl --user -u ecran-comun-host)"
  exit 0
fi

binary=${ECRAN_COMUN:-}
if [ -z "$binary" ]; then
  for candidate in "${CARGO_TARGET_DIR:-$repo/target}/release/ecran-comun" "$repo/target/release/ecran-comun"; do
    if [ -x "$candidate" ]; then binary=$candidate; break; fi
  done
fi
[ -n "$binary" ] || binary=$(command -v ecran-comun) || { echo "no ecran-comun binary: set ECRAN_COMUN" >&2; exit 1; }

# --scope runs the command as this very process, inside the new scope: nothing else shares
# the cgroup, which the host checks before it touches the knob.
if [ -n "$timeout" ]; then
  exec systemd-run --user --scope --quiet --unit="ecran-comun-host-$$" -p Delegate=yes \
    -p "RuntimeMaxSec=$timeout" --collect -- "$binary" host "$@"
fi
exec systemd-run --user --scope --quiet --unit="ecran-comun-host-$$" -p Delegate=yes \
  --collect -- "$binary" host "$@"
