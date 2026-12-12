#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "${ROOT_DIR}/Cargo.toml" | head -n 1)"
if [[ -z "${VERSION}" ]]; then
    echo "error: failed to read version from Cargo.toml" >&2
    exit 1
fi
BUILD_NUMBER="${AUTOPAUSE_BUILD_NUMBER:-$(git -C "${ROOT_DIR}" rev-list --count HEAD 2>/dev/null || echo 1)}"

APP_NAME="Autopause.app"
OUT_DIR="${ROOT_DIR}/dist"
APP_DIR="${OUT_DIR}/${APP_NAME}"
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
ENTITLEMENTS_PATH="${ROOT_DIR}/assets/Autopause.entitlements"

export MACOSX_DEPLOYMENT_TARGET="14.2"

echo "Building release binary v${VERSION} (build ${BUILD_NUMBER}, MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET})..."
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

# Keep Info.plist version metadata synchronized with Cargo.toml.
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString ${VERSION}" "${APP_DIR}/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion ${BUILD_NUMBER}" "${APP_DIR}/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :LSMinimumSystemVersion ${MACOSX_DEPLOYMENT_TARGET}" "${APP_DIR}/Contents/Info.plist"

# Strip extended attributes/provenance before signing so codesign never rejects detritus.
xattr -cr "${APP_DIR}"

# Sign with Developer ID + hardened runtime when CODESIGN_IDENTITY is provided;
# otherwise fall back to ad-hoc signing for local installs.
if command -v codesign >/dev/null 2>&1; then
    if [[ -n "${CODESIGN_IDENTITY:-}" ]]; then
        echo "Signing ${APP_DIR} with Developer ID (${CODESIGN_IDENTITY}) and hardened runtime..."
        codesign --force --options runtime --timestamp \
            --entitlements "${ENTITLEMENTS_PATH}" \
            --sign "${CODESIGN_IDENTITY}" \
            "${APP_DIR}"
    else
        echo "Ad-hoc signing ${APP_DIR} (set CODESIGN_IDENTITY for Developer ID distribution)..."
        codesign --force --sign - "${APP_DIR}"
    fi
    codesign --verify --strict "${APP_DIR}"
fi

echo "Built ${APP_DIR} (v${VERSION}, build ${BUILD_NUMBER})"
echo "Launch with: open \"${APP_DIR}\""
