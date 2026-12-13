#!/usr/bin/env bash
# Stops and removes the JankyKVM LaunchAgent and binary. Re-enables any external display it disabled first.
set -u
"$HOME/.local/bin/jankykvm" disable 2>/dev/null || true
launchctl bootout "gui/$(id -u)/com.jankykvm" 2>/dev/null || true
"$HOME/.local/bin/jankykvm" restore 2>/dev/null || true
rm -f "$HOME/Library/LaunchAgents/com.jankykvm.plist" "$HOME/.local/bin/jankykvm"
echo "removed (settings in ~/Library/Application Support/JankyKVM kept)"
