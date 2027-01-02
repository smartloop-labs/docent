#!/usr/bin/env bash
# Put the pinned Lantern build for a target into a folder.
#
#   packaging/lantern/fetch.sh x86_64-unknown-linux-gnu dist/docent-...
#
# SHA256SUMS, as published with the version, pins both the version and what
# its builds hold. To move to another:
#   curl -fsSL https://dl.smartloop.ai/lantern/<version>/SHA256SUMS -o packaging/lantern/SHA256SUMS
set -euo pipefail

TARGET=$1 INTO=$2
SUMS="$(cd "$(dirname "$0")" && pwd)/SHA256SUMS"
read -r WANT ARCHIVE < <(tr -d '*\r' < "$SUMS" | grep -- "-$TARGET\.") || { echo "no Lantern for $TARGET" >&2; exit 1; }
NAME=${ARCHIVE%.tar.gz}; NAME=${NAME%.zip}
VERSION=${NAME#lantern-}; VERSION=${VERSION%"-$TARGET"}

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
curl -fsSL --retry 3 "https://dl.smartloop.ai/lantern/$VERSION/$ARCHIVE" -o "$TMP/$ARCHIVE"
if command -v sha256sum >/dev/null; then GOT=$(sha256sum < "$TMP/$ARCHIVE"); else GOT=$(shasum -a 256 < "$TMP/$ARCHIVE"); fi
[ "${GOT%% *}" = "$WANT" ] || { echo "checksum mismatch for $ARCHIVE" >&2; exit 1; }

EXE=lantern
case "$ARCHIVE" in
  *.zip) EXE=lantern.exe; unzip -q "$TMP/$ARCHIVE" -d "$TMP" ;;
  *) tar -xzf "$TMP/$ARCHIVE" -C "$TMP" ;;
esac
mkdir -p "$INTO"
# Its libraries are the ones docent ships already.
cp "$TMP/$NAME/$EXE" "$INTO/"
[ "$("$INTO/$EXE" --version | tr -d '\r')" = "lantern $VERSION" ]
echo "Lantern $VERSION ($TARGET)"
