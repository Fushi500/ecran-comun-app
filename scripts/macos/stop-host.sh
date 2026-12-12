#!/bin/bash
# Stops the host.
#
#   scripts/macos/stop-host.sh
#
# The host from the autostart agent (scripts/macos/install-autostart.sh) gets SIGTERM
# (`launchctl kill`): it quits cleanly, exit 0, so launchd does not start it again. The
# agent stays installed: the host starts again at the next login or with run-host.sh
# (scripts/macos/uninstall-autostart.sh removes the agent).
#
# The host of a manual run (scripts/macos/run-host.sh without autostart) is booted out,
# which ends the process, and the plist copy run-host.sh wrote to ~/ecran-comun/launchd is
# removed. This script never removes the autostart plist in ~/Library/LaunchAgents.
# If nothing is loaded it says so and exits 0.
set -euo pipefail

LABEL="app.ecrancomun.host"
DOMAIN="gui/$(id -u)"
PLIST="$HOME/ecran-comun/launchd/$LABEL.plist"
AUTOSTART_PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

if LOADED="$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null)"; then
  if grep -Fq "path = $AUTOSTART_PLIST" <<<"$LOADED"; then
    if grep -Eq '^[[:space:]]*state = running$' <<<"$LOADED"; then
      launchctl kill SIGTERM "$DOMAIN/$LABEL"
      echo "--- stopped $LABEL (autostart stays installed: it starts again at the next login)"
    else
      echo "--- $LABEL is not running: nothing to stop (autostart stays installed)"
    fi
  else
    launchctl bootout "$DOMAIN/$LABEL"
    echo "--- stopped $LABEL"
  fi
else
  echo "--- $LABEL is not loaded: nothing to stop"
fi
if [[ -e "$PLIST" ]]; then rm "$PLIST"; fi
