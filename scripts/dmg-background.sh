#!/usr/bin/env bash
# Regenerates packaging/icons/dmg-background.tiff, the macOS installer window background (1x and 2x in
# one file so Finder picks the sharp one on Retina). Needs macOS (swift, tiffutil); the fonts are the app's own (crates/streamgg-app/assets/fonts).
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
swift scripts/dmg-background.swift "$tmp"
tiffutil -cathidpicheck "$tmp/dmg-background.png" "$tmp/dmg-background@2x.png" \
  -out packaging/icons/dmg-background.tiff
