#!/bin/sh
# Builds ClappAXProbe.app beside this file: a small app of its own, so that
# macOS can be asked to give Accessibility to it alone (not to Terminal and
# not to python). Signed "ad hoc" (no certificate on this Mac): every rebuild
# is a new program to macOS, and an earlier grant no longer applies to it.
set -eu
cd "$(dirname "$0")"
app="ClappAXProbe.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
swiftc -O -o "$app/Contents/MacOS/clapp-ax-probe" clapp-ax-probe.swift
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key><string>com.concierge.clapp-ax-probe</string>
	<key>CFBundleName</key><string>ClappAXProbe</string>
	<key>CFBundleExecutable</key><string>clapp-ax-probe</string>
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
shasum -a 256 "$app/Contents/MacOS/clapp-ax-probe"
