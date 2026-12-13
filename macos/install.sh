#!/usr/bin/env bash
# Builds JankyKVM and installs it as a per-user LaunchAgent (no sudo).
# Needs Xcode Command Line Tools:  xcode-select --install
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
bin="$HOME/.local/bin"
plist="$HOME/Library/LaunchAgents/com.jankykvm.plist"
label="com.jankykvm"

mkdir -p "$bin" "$HOME/Library/LaunchAgents"
swiftc -O "$here/JankyKVM.swift" -o "$bin/jankykvm"

cat > "$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$bin/jankykvm</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict></plist>
EOF

launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$plist"
echo "installed. Menu-bar icon should appear. CLI: jankykvm status|toggle|enable|disable|apply"
