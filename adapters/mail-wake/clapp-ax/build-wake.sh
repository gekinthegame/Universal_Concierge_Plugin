#!/bin/sh
# Runs the rule tests, then builds ClappAXWake.app beside this file: the helper
# that writes the wake line into Clapp's chat and presses Send. An app of its
# own, so that macOS can be asked to give Accessibility to it alone. Signed
# "ad hoc" (no certificate on this Mac): every rebuild is a new program to
# macOS, and an earlier grant no longer applies to it.
#
# Building changes nothing in the Claude app and needs no permission.
set -eu
cd "$(dirname "$0")"
tests="$(mktemp -d)"
trap 'rm -rf "$tests"' EXIT
swiftc -o "$tests/rules-tests" wake/rules.swift wake-tests/main.swift
"$tests/rules-tests"
app="ClappAXWake.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
swiftc -O -o "$app/Contents/MacOS/clapp-ax-wake" wake/rules.swift wake/main.swift
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key><string>com.concierge.clapp-ax-wake</string>
	<key>CFBundleName</key><string>ClappAXWake</string>
	<key>CFBundleExecutable</key><string>clapp-ax-wake</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleVersion</key><string>1</string>
	<key>CFBundleShortVersionString</key><string>0.1</string>
	<key>LSUIElement</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$app"
codesign --verify --strict "$app"
echo "built $(pwd)/$app"
shasum -a 256 "$app/Contents/MacOS/clapp-ax-wake"
