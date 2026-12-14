#!/usr/bin/env bash
# Installs dongle-display for the current user only (no sudo, nothing system-wide).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
install -Dm755 "$here/dongle_display.py" "$HOME/.local/bin/dongle-display"
install -Dm644 "$here/dongle-display.service" "$HOME/.config/systemd/user/dongle-display.service"
systemctl --user daemon-reload
systemctl --user enable dongle-display.service
systemctl --user restart dongle-display.service  # restart (not just --now) so an upgrade really loads the new code
echo "installed. tray icon should appear; CLI: dongle-display status|toggle|enable|disable"
