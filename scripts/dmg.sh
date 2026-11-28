#!/bin/sh
# Builds rsup, wraps it in rsup.app and packs that into a disk image.
#   scripts/dmg.sh  →  target/release/bundle/osx/rsup-<version>.dmg
set -eu
cd "$(dirname "$0")/.."

cargo bundle --release
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
image=target/release/bundle/osx/rsup-"$version".dmg
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT

cp -R target/release/bundle/osx/rsup.app "$staging/"
ln -s /Applications "$staging/Applications"
hdiutil create -quiet -volname rsup -fs HFS+ -srcfolder "$staging" -format UDZO -ov "$image"
echo "$image"
