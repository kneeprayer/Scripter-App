#!/bin/bash
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here"

cargo build --release

app="${SCRIPTER_APP_OUT:-$here/Scripter.app}"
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
  <string>14.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>Scripter가 실시간 자막 및 번역을 위해 마이크 음성을 인식합니다.</string>
  <key>NSAudioCaptureUsageDescription</key>
  <string>Scripter가 화상회의 및 동영상 재생 음성을 실시간 자막·번역하기 위해 시스템 오디오를 캡처합니다.</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>Scripter가 선택한 화면 영역의 글자를 실시간 OCR 인식하여 번역하기 위해 화면 캡처 권한이 필요합니다.</string>
</dict>
</plist>
PLIST
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Contents/Info.plist"

SIGN_KC="$HOME/Library/Keychains/scripter-signing.keychain-db"
# The signing keychain's random password is kept in the login keychain, never in this file.
SIGN_KC_SERVICE="scripter-signing-keychain"
SIGN_KC_PASS=""
CERT_NAME="Scripter Local Signer"

ensure_local_signer() {
  SIGN_KC_PASS="$(security find-generic-password -a "$USER" -s "$SIGN_KC_SERVICE" -w 2>/dev/null || true)"
  if [ -z "$SIGN_KC_PASS" ]; then
    if [ -f "$SIGN_KC" ]; then
      echo "error: no password for $SIGN_KC in the login keychain (item '$SIGN_KC_SERVICE')." >&2
      echo "Delete that file to create a new signing identity; macOS will then ask for permissions again." >&2
      exit 1
    fi
    SIGN_KC_PASS="$(openssl rand -hex 32)"
    security add-generic-password -a "$USER" -s "$SIGN_KC_SERVICE" -w "$SIGN_KC_PASS"
  fi
  if [ ! -f "$SIGN_KC" ]; then
    security create-keychain -p "$SIGN_KC_PASS" "$SIGN_KC"
    security set-keychain-settings "$SIGN_KC"
  fi
  security unlock-keychain -p "$SIGN_KC_PASS" "$SIGN_KC"

  if ! security find-identity -p codesigning "$SIGN_KC" 2>/dev/null | grep -q "$CERT_NAME"; then
    local tmp legacy=()
    tmp="$(mktemp -d)"
    # The unencrypted private key lives here: remove it even when a step below fails.
    # Expanded now, because the local is gone by the time an EXIT trap runs.
    trap "rm -rf '$tmp'" EXIT
    # OpenSSL 3+ needs -legacy for a .p12 that `security` can read; LibreSSL does not know the flag.
    case "$(openssl version)" in
      LibreSSL*|"OpenSSL 1."*) ;;
      *) legacy=(-legacy) ;;
    esac
    cat > "$tmp/cert.cfg" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = req_dn
x509_extensions    = v3_codesign
prompt             = no

[ req_dn ]
CN = $CERT_NAME

[ v3_codesign ]
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
subjectKeyIdentifier = hash
EOF
    openssl req -x509 -newkey rsa:2048 -nodes \
      -keyout "$tmp/key.pem" -out "$tmp/cert.pem" -days 3650 -config "$tmp/cert.cfg"
    openssl pkcs12 -export ${legacy[@]+"${legacy[@]}"} -out "$tmp/cert.p12" \
      -inkey "$tmp/key.pem" -in "$tmp/cert.pem" -passout pass:"$SIGN_KC_PASS"
    security import "$tmp/cert.p12" -k "$SIGN_KC" -P "$SIGN_KC_PASS" -T /usr/bin/codesign >/dev/null
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$SIGN_KC_PASS" "$SIGN_KC" >/dev/null
    rm -rf "$tmp"
    trap - EXIT
  fi
}

ensure_local_signer
codesign --keychain "$SIGN_KC" --force --deep --sign "$CERT_NAME" "$app"
security lock-keychain "$SIGN_KC"
touch "$app"
echo "Built: $app (signed with stable local identity: $CERT_NAME)"
