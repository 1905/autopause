#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "${ROOT_DIR}/Cargo.toml" | head -n 1)"
if [[ -z "${VERSION}" ]]; then
    echo "error: failed to read version from Cargo.toml" >&2
    exit 1
fi
APP_NAME="Autopause.app"
VOL_NAME="Autopause"
OUT_DIR="${ROOT_DIR}/dist"
APP_DIR="${OUT_DIR}/${APP_NAME}"
DMG_FINAL="${OUT_DIR}/Autopause-${VERSION}.dmg"

# Build the fresh signed .app bundle unless --skip-build was passed and bundle exists.
if [[ "${1:-}" != "--skip-build" || ! -d "${APP_DIR}" ]]; then
    "${ROOT_DIR}/scripts/bundle-app.sh"
fi

# Always validate the bundle (especially when --skip-build is used) so we never package
# a stale version, missing executable, or broken signature.
if [[ ! -x "${APP_DIR}/Contents/MacOS/autopause" ]]; then
    echo "error: bundle executable missing at ${APP_DIR}/Contents/MacOS/autopause" >&2
    exit 1
fi
BUNDLE_VERSION="$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "${APP_DIR}/Contents/Info.plist" 2>/dev/null || true)"
if [[ "${BUNDLE_VERSION}" != "${VERSION}" ]]; then
    echo "error: bundle version (${BUNDLE_VERSION:-unknown}) does not match Cargo.toml (${VERSION}); re-run without --skip-build" >&2
    exit 1
fi
codesign --verify --strict "${APP_DIR}"

TMP_DIR="$(mktemp -d)"
MOUNT_POINT=""
cleanup() {
    if [[ -n "${MOUNT_POINT}" && -d "${MOUNT_POINT}" ]]; then
        hdiutil detach "${MOUNT_POINT}" -quiet || hdiutil detach "${MOUNT_POINT}" -force -quiet || true
    fi
    rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

STAGE_DIR="${TMP_DIR}/stage"
mkdir -p "${STAGE_DIR}/.background"

# Copy the signed app bundle and create the /Applications drop target symlink.
ditto "${APP_DIR}" "${STAGE_DIR}/${APP_NAME}"
ln -s /Applications "${STAGE_DIR}/Applications"

# Render 1x (660x420) and 2x Retina (1320x840) background combined into a multi-rep TIFF
# so Finder renders crisp HiDPI graphics at the exact 660x420 window point size.
rsvg-convert -w 660  -h 420 "${ROOT_DIR}/assets/dmg-background.svg" -o "${TMP_DIR}/bg-1x.png"
rsvg-convert -w 1320 -h 840 "${ROOT_DIR}/assets/dmg-background.svg" -o "${TMP_DIR}/bg-2x.png"
tiffutil -cathidpicheck "${TMP_DIR}/bg-1x.png" "${TMP_DIR}/bg-2x.png" -out "${STAGE_DIR}/.background/background.tiff"

# Custom volume icon matching the app icon.
cp "${APP_DIR}/Contents/Resources/AppIcon.icns" "${STAGE_DIR}/.VolumeIcon.icns"

# Create a read-write HFS+ image with modest headroom for Finder metadata (.DS_Store).
APP_SIZE_KB="$(du -sk "${STAGE_DIR}" | awk '{print $1}')"
DMG_SIZE_KB=$(( APP_SIZE_KB + 16384 ))
RW_DMG="${TMP_DIR}/Autopause-rw.dmg"

echo "Creating staging disk image (${DMG_SIZE_KB} KB)..."
hdiutil create \
    -volname "${VOL_NAME}" \
    -srcfolder "${STAGE_DIR}" \
    -size "${DMG_SIZE_KB}k" \
    -fs HFS+ \
    -fsargs "-c c=64,a=16,e=16" \
    -format UDRW \
    -ov \
    "${RW_DMG}" >/dev/null

# Attach the writable image so Finder can write icon positions and background metadata.
MOUNT_OUTPUT="$(hdiutil attach -readwrite -noverify -noautoopen "${RW_DMG}")"
MOUNT_POINT="$(echo "${MOUNT_OUTPUT}" | awk -F'\t' '/\/Volumes\// {print $NF; exit}')"
if [[ -z "${MOUNT_POINT}" ]]; then
    echo "error: failed to mount ${RW_DMG}" >&2
    exit 1
fi
MOUNT_VOL_NAME="$(basename "${MOUNT_POINT}")"

# Mark custom volume icon attribute if SetFile is available (Xcode CLT).
if command -v SetFile >/dev/null 2>&1; then
    SetFile -a C "${MOUNT_POINT}" || true
fi
SetFile -a V "${MOUNT_POINT}/.background" 2>/dev/null || true

echo "Styling Finder DMG window layout for ${MOUNT_VOL_NAME}..."
osascript <<EOF
tell application "Finder"
    tell disk "${MOUNT_VOL_NAME}"
        open
        delay 0.5
        set current view of container window to icon view
        set toolbar visible of container window to false
        set statusbar visible of container window to false
        -- 660x420 content area + 28px macOS titlebar = 660x448 frame
        set the bounds of container window to {200, 120, 860, 568}
        set opts to the icon view options of container window
        set arrangement of opts to not arranged
        set icon size of opts to 128
        set text size of opts to 13
        set background picture of opts to file ".background:background.tiff"
        set position of item "${APP_NAME}" of container window to {175, 220}
        set position of item "Applications" of container window to {485, 220}
        update without registering applications
        delay 1.0
        close
        open
        delay 0.6
        close
    end tell
end tell
EOF

sync
sleep 0.5

hdiutil detach "${MOUNT_POINT}" -quiet
MOUNT_POINT=""

rm -f "${DMG_FINAL}"
echo "Compressing final DMG to ${DMG_FINAL}..."
hdiutil convert "${RW_DMG}" -format UDZO -imagekey zlib-level=9 -o "${DMG_FINAL}" >/dev/null

if [[ -n "${CODESIGN_IDENTITY:-}" ]]; then
    echo "Signing DMG with ${CODESIGN_IDENTITY}..."
    codesign --force --timestamp --sign "${CODESIGN_IDENTITY}" "${DMG_FINAL}"
fi

if [[ -n "${NOTARY_PROFILE:-}" ]]; then
    echo "Submitting ${DMG_FINAL} for Apple notarization (profile: ${NOTARY_PROFILE})..."
    xcrun notarytool submit "${DMG_FINAL}" --keychain-profile "${NOTARY_PROFILE}" --wait
    xcrun stapler staple "${DMG_FINAL}"
    xcrun stapler validate "${DMG_FINAL}"
    spctl -a -vv "${APP_DIR}"
fi

echo "Verifying DMG integrity..."
hdiutil verify "${DMG_FINAL}" >/dev/null

DMG_SIZE_HUMAN="$(du -h "${DMG_FINAL}" | awk '{print $1}')"
echo "Built ${DMG_FINAL} (${DMG_SIZE_HUMAN})"
