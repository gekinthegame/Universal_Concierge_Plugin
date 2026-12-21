#!/bin/sh
# Puts the bridge where a background service may read it, and its keep-running file in
# place. It starts nothing: the owner loads it with the command printed at the end.
#
# Why a copy: macOS does not let a background service read files under ~/Desktop, where
# this source lives ("Operation not permitted"). The copy is checked against the source.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
home_copy="$HOME/.local/share/concierge/telegram-bridge"
agents="$HOME/Library/LaunchAgents"
plist="com.concierge.telegram-bridge.plist"

if [ ! -x "$HOME/.local/bin/concierge-plugin" ]; then
  echo "install: $HOME/.local/bin/concierge-plugin is missing; install Concierge there first" >&2
  exit 1
fi
if ! grep -q "<string>$home_copy/bridge.py</string>" "$here/$plist"; then
  echo "install: $plist was written for another account's home folder; correct its paths first" >&2
  exit 1
fi
mkdir -p "$home_copy" "$agents"
cp "$here/bridge.py" "$home_copy/bridge.py"
cp "$here/$plist" "$agents/$plist"
if ! cmp -s "$here/bridge.py" "$home_copy/bridge.py" || ! cmp -s "$here/$plist" "$agents/$plist"; then
  echo "install: a copy does not match its source" >&2
  exit 1
fi
echo "Installed. Nothing was started. If the bridge is already running, stop it first:"
echo "  launchctl bootout gui/$(id -u)/com.concierge.telegram-bridge"
echo "To start it and keep it running:"
echo "  launchctl bootstrap gui/$(id -u) '$agents/$plist'"
