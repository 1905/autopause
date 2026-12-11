#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="Autopause.app"
OUT_DIR="${ROOT_DIR}/dist"
APP_DIR="${OUT_DIR}/${APP_NAME}"
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"

export MACOSX_DEPLOYMENT_TARGET="14.0"

echo "Building release binary (MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET})..."
cargo build --release --manifest-path "${ROOT_DIR}/Cargo.toml"

BIN_PATH="${TARGET_DIR}/release/autopause"
if [[ ! -x "${BIN_PATH}" ]]; then
    echo "error: release binary not found at ${BIN_PATH}" >&2
    exit 1
fi

# Generate multi-resolution macOS .icns icon from assets/AppIcon.svg
TMP_ICON_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_ICON_DIR}"' EXIT
ICONSET_DIR="${TMP_ICON_DIR}/AppIcon.iconset"
mkdir -p "${ICONSET_DIR}"

echo "Generating AppIcon.icns from assets/AppIcon.svg..."
render_icon() {
    local size="$1"
    local filename="$2"
    rsvg-convert -w "${size}" -h "${size}" "${ROOT_DIR}/assets/AppIcon.svg" -o "${ICONSET_DIR}/${filename}"
}
render_icon 16   "icon_16x16.png"
render_icon 32   "icon_16x16@2x.png"
render_icon 32   "icon_32x32.png"
render_icon 64   "icon_32x32@2x.png"
render_icon 128  "icon_128x128.png"
render_icon 256  "icon_128x128@2x.png"
render_icon 256  "icon_256x256.png"
render_icon 512  "icon_256x256@2x.png"
render_icon 512  "icon_512x512.png"
render_icon 1024 "icon_512x512@2x.png"

ICNS_PATH="${TMP_ICON_DIR}/AppIcon.icns"
iconutil -c icns "${ICONSET_DIR}" -o "${ICNS_PATH}"

rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

cp -X "${BIN_PATH}" "${APP_DIR}/Contents/MacOS/autopause"
cp -X "${ROOT_DIR}/assets/Info.plist" "${APP_DIR}/Contents/Info.plist"
cp -X "${ICNS_PATH}" "${APP_DIR}/Contents/Resources/AppIcon.icns"
chmod +x "${APP_DIR}/Contents/MacOS/autopause"

# Strip extended attributes/provenance before signing so codesign never rejects detritus.
xattr -cr "${APP_DIR}"

# Ad-hoc code sign the bundle (without deprecated --deep).
if command -v codesign >/dev/null 2>&1; then
    codesign --force --sign - "${APP_DIR}"
    codesign --verify --strict "${APP_DIR}"
fi

echo "Built ${APP_DIR}"
echo "Launch with: open \"${APP_DIR}\""
