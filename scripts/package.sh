#!/bin/bash
# Build a universal FioTransfer.app and package it in dist/ as
# FioTransfer-<version>.dmg, FioTransfer-<version>-macOS.zip and SHA256SUMS.txt.
# The same script CI uses.
#
#   scripts/package.sh [version]
#
# The zip keeps the Go releases' name: the Go app's updater (v1.3.0 and older)
# and scripts/install.sh look for "-macOS.zip" and its line in SHA256SUMS.txt.
#
# Optional signing/notarization (all must be set to notarize):
#   MACOS_SIGN_IDENTITY   "Developer ID Application: Name (TEAMID)"; ad-hoc signed if unset
#   APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD   for notarytool (CI), or
#   NOTARY_PROFILE        a profile saved with `xcrun notarytool store-credentials`
#                         (a maintainer's Mac: the password stays in the keychain)
#   REQUIRE_NOTARIZATION=1  fail instead of building an app Gatekeeper blocks (CI, for a release)
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="${1:-dev}"
NAME="FioTransfer-${VERSION}"
APP="build/bin/FioTransfer.app"
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)

export FIO_VERSION="$VERSION"
export MACOSX_DEPLOYMENT_TARGET=13.0
for t in "${TARGETS[@]}"; do
  cargo build --release --locked --target "$t" -p fiotransfer-egui --bin fiotransfer-egui
  cargo build --release --locked --target "$t" -p fiotransfer --bin fio
done
OUT=target/universal-apple-darwin/release
mkdir -p "$OUT"
for b in fiotransfer-egui fio; do
  lipo -create -output "$OUT/$b" "target/${TARGETS[0]}/release/$b" "target/${TARGETS[1]}/release/$b"
done

# The bundle ships THIRD_PARTY_NOTICES.txt; it has to list what this build
# compiled in.
if ! python3 scripts/notices.py --check; then
  echo "::warning::THIRD_PARTY_NOTICES.txt is out of date; run scripts/notices.py > THIRD_PARTY_NOTICES.txt"
fi

mkdir -p build/bin
BIN="$OUT/fiotransfer-egui" CLI="$OUT/fio" APP="$APP" VERSION="$VERSION" NO_SIGN=1 scripts/bundle.sh

NOTARIZE=false
NOTARY_AUTH=()
if [[ -n "${MACOS_SIGN_IDENTITY:-}" ]]; then
  if [[ -n "${NOTARY_PROFILE:-}" ]]; then
    NOTARIZE=true
    NOTARY_AUTH=(--keychain-profile "$NOTARY_PROFILE")
  elif [[ -n "${APPLE_ID:-}" && -n "${APPLE_TEAM_ID:-}" && -n "${APPLE_APP_PASSWORD:-}" ]]; then
    NOTARIZE=true
    NOTARY_AUTH=(--apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD")
  else
    echo "::warning title=Not notarized::signed with $MACOS_SIGN_IDENTITY but not notarized, so Gatekeeper still blocks the first launch"
  fi
fi
if [[ -n "${REQUIRE_NOTARIZATION:-}" ]] && ! $NOTARIZE; then
  echo "::error title=Not notarized::REQUIRE_NOTARIZATION is set, but MACOS_SIGN_IDENTITY and the notarytool credentials aren't"
  exit 1
fi

# Submit to Apple's notary service; print the log and fail unless Accepted.
notarize() {
  local out id status
  out="$(xcrun notarytool submit "$1" "${NOTARY_AUTH[@]}" --wait --output-format json)"
  id="$(plutil -extract id raw -o - - <<<"$out")"
  status="$(plutil -extract status raw -o - - <<<"$out")"
  echo "notarization $id: $status"
  if [[ "$status" != "Accepted" ]]; then
    xcrun notarytool log "$id" "${NOTARY_AUTH[@]}"
    exit 1
  fi
}

if [[ -n "${MACOS_SIGN_IDENTITY:-}" ]]; then
  # Inside out, no --deep: the notary service refuses any executable in the
  # bundle that lacks the hardened runtime or a secure timestamp, `fio` included.
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$APP/Contents/MacOS/fio"
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$APP"
else
  codesign --force --deep --sign - "$APP"
fi
codesign --verify --deep --strict "$APP"

# Notarize and staple the app itself first, so the copy in the .dmg and the
# .zip both carry the ticket and open without an online check.
if $NOTARIZE; then
  rm -rf build/notarize && mkdir -p build/notarize
  ditto -c -k --keepParent "$APP" build/notarize/FioTransfer.zip
  notarize build/notarize/FioTransfer.zip
  xcrun stapler staple "$APP"
  rm -rf build/notarize
fi

rm -rf dist && mkdir -p dist/dmg
ditto "$APP" "dist/dmg/FioTransfer.app"
ln -s /Applications dist/dmg/Applications
hdiutil create -quiet -volname "FioTransfer" -srcfolder dist/dmg -ov -format UDZO "dist/${NAME}.dmg"
rm -rf dist/dmg
ditto -c -k --keepParent "$APP" "dist/${NAME}-macOS.zip"

if $NOTARIZE; then
  codesign --force --sign "$MACOS_SIGN_IDENTITY" --timestamp "dist/${NAME}.dmg"
  notarize "dist/${NAME}.dmg"
  xcrun stapler staple "dist/${NAME}.dmg"
  spctl -a -vv -t exec "$APP"
  spctl -a -vv -t open --context context:primary-signature "dist/${NAME}.dmg"
fi

(cd dist && shasum -a 256 * > SHA256SUMS.txt)
ls -lh dist
