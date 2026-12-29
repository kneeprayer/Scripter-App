#!/bin/bash
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here"

cargo build --release

app="$here/Scripter.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

cp "$here/target/release/scripter-desktop" "$app/Contents/MacOS/scripter-desktop"
cp "$here/icons/Scripter.icns" "$app/Contents/Resources/Scripter.icns"

cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>ko</string>
  <key>CFBundleExecutable</key>
  <string>scripter-desktop</string>
  <key>CFBundleIconFile</key>
  <string>Scripter</string>
  <key>CFBundleIdentifier</key>
  <string>local.scripter.desktop</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Scripter</string>
  <key>CFBundleDisplayName</key>
  <string>Scripter</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>Scripter가 실시간 자막 및 번역을 위해 마이크 음성을 인식합니다.</string>
  <key>NSAudioCaptureUsageDescription</key>
  <string>Scripter가 화상회의 및 동영상 재생 음성을 실시간 자막·번역하기 위해 시스템 오디오를 캡처합니다.</string>
</dict>
</plist>
PLIST

codesign --force --sign - "$app"
touch "$app"
echo "Built: $app"
