#!/bin/bash
# Undoes scripts/macos/install-autostart.sh: boots out the host, menu app and update agents
# (which stops what they run) and removes their plists from ~/Library/LaunchAgents.
# device.toml and the app bundle stay. scripts/macos/run-host.sh still starts the host by
# hand afterwards.
#
#   scripts/macos/uninstall-autostart.sh [--keep-running]
#
# --keep-running  remove the plists but leave loaded agents running; they end when they are
#                 quit or at logout, and do not start again at the next login.
set -euo pipefail

boot_out=1
case "${1:-}" in
  "") ;;
  --keep-running) boot_out=0 ;;
  *) echo "usage: $0 [--keep-running]" >&2; exit 2 ;;
esac

AGENTS="$HOME/Library/LaunchAgents"
DOMAIN="gui/$(id -u)"
removed=0
for label in app.ecrancomun.host app.ecrancomun.app app.ecrancomun.update; do
  plist="$AGENTS/$label.plist"
  [[ -e "$plist" ]] || continue
  # Only an agent loaded from this plist; a manual run from run-host.sh is left alone.
  if ((boot_out)) && launchctl print "$DOMAIN/$label" 2>/dev/null | grep -Fq "path = $plist"; then
    launchctl bootout "$DOMAIN/$label" || true
    echo "--- stopped $label"
  fi
  rm "$plist"
  echo "--- removed $plist"
  removed=1
done
if ((removed == 0)); then echo "--- no Ecran comun agents in $AGENTS: nothing to remove"; fi
echo "--- kept: $HOME/Library/Application Support/ecran-comun/device.toml"
