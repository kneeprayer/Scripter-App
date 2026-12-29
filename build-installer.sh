#!/bin/bash
# Builds dist/Scripter-<version>.pkg, which installs Scripter.app into /Applications.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here"

work="$(mktemp -d)"
trap "rm -rf '$work'" EXIT
mkdir -p "$work/root" "$work/scripts" "$work/resources" "$here/dist"

app="$work/root/Scripter.app"
SCRIPTER_APP_OUT="$app" "$here/build-app.sh"
codesign --verify --deep --strict "$app"

plist="$app/Contents/Info.plist"
version="$(plutil -extract CFBundleShortVersionString raw "$plist")"
bundle_id="$(plutil -extract CFBundleIdentifier raw "$plist")"
min_os="$(plutil -extract LSMinimumSystemVersion raw "$plist")"
arch="$(lipo -archs "$app/Contents/MacOS/scripter-desktop")"

# Without this, Installer "upgrades" any other Scripter.app it finds (such as the one in this
# folder) instead of installing into /Applications.
pkgbuild --analyze --root "$work/root" "$work/component.plist" >/dev/null
plutil -replace 0.BundleIsRelocatable -bool false "$work/component.plist"
# Always replace, so reinstalling a rebuilt app with the same version works.
plutil -replace 0.BundleIsVersionChecked -bool false "$work/component.plist"

cat > "$work/scripts/preinstall" <<'EOF'
#!/bin/bash
# Quit a running Scripter so its files are not replaced underneath it.
pkill -x -U "$(stat -f %u /dev/console)" scripter-desktop
exit 0
EOF
chmod +x "$work/scripts/preinstall"

pkgbuild --root "$work/root" --component-plist "$work/component.plist" \
  --scripts "$work/scripts" --identifier "$bundle_id.pkg" --version "$version" \
  --install-location /Applications "$work/Scripter-app.pkg" >/dev/null

cat > "$work/resources/readme.txt" <<'EOF'
Scripter는 메뉴 막대에서 실행됩니다. 설치 후 응용 프로그램 폴더에서 Scripter를 열어 주세요.

처음 실행하면 화면 녹음과 마이크 권한을 요청합니다.

음성인식과 번역 모델은 용량이 커서 포함되어 있지 않습니다. 따로 준비해 주세요.
 - 음성인식: ~/local_llm/models/whisper/ 폴더의 Whisper GGML 모델 (.bin)
 - 번역: mlx-lm이 설치된 Python 환경과 로컬 MLX 모델
자세한 내용: https://github.com/kneeprayer/Scripter-App

화면 OCR은 macOS 15 이상에서 동작합니다.
EOF

cat > "$work/distribution.xml" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
  <title>Scripter $version</title>
  <options customize="never" require-scripts="false" hostArchitectures="$arch"/>
  <domains enable_localSystem="true" enable_currentUserHome="false" enable_anywhere="false"/>
  <volume-check><allowed-os-versions><os-version min="$min_os"/></allowed-os-versions></volume-check>
  <readme file="readme.txt" mime-type="text/plain"/>
  <choices-outline><line choice="app"/></choices-outline>
  <choice id="app" title="Scripter"><pkg-ref id="$bundle_id.pkg"/></choice>
  <pkg-ref id="$bundle_id.pkg" version="$version">Scripter-app.pkg</pkg-ref>
</installer-gui-script>
EOF

out="$here/dist/Scripter-$version.pkg"
productbuild --distribution "$work/distribution.xml" --package-path "$work" \
  --resources "$work/resources" "$out" >/dev/null
echo "Built installer: $out"
