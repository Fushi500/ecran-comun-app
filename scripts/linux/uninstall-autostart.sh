#!/bin/sh
# Undoes scripts/linux/install-autostart.sh: stops and disables the Ecran comun user units
# (host, station, menu app, update timer) and removes them. device.toml stays (it starts
# nothing by itself); the program in ~/.local/bin stays too.
#
#   scripts/linux/uninstall-autostart.sh [--keep-running]
#
# --keep-running  disable and remove the units but leave running roles alone; they end
#                 when they are quit or the session ends.
set -eu

now=--now
case ${1:-} in
  '') ;;
  --keep-running) now= ;;
  *) echo "usage: $0 [--keep-running]" >&2; exit 2 ;;
esac

units=$HOME/.config/systemd/user
removed=
for unit in ecran-comun-host.service ecran-comun-station.service ecran-comun-app.service \
  ecran-comun-update.timer ecran-comun-update.service; do
  [ -e "$units/$unit" ] || continue
  # shellcheck disable=SC2086 # $now is one option or nothing
  systemctl --user disable $now "$unit" 2>/dev/null || true
  rm -f "$units/$unit"
  removed="$removed $unit"
done
if [ -z "$removed" ]; then
  echo "no Ecran comun units in $units: nothing to remove"
  exit 0
fi
systemctl --user daemon-reload
echo "removed:$removed"
echo "kept: ${XDG_CONFIG_HOME:-$HOME/.config}/ecran-comun/device.toml"
