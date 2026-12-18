#!/bin/sh
# Build a .deb from a release build. Usage: packaging/build-deb.sh
set -eu
cd "$(dirname "$0")/.."
. packaging/clean-paths.sh
cargo build --release $FEATURES
license_files
VER=$(tr -d ' \r\n' < VERSION)
# Debian versions must start with a digit: V2026-12-17-01 -> 2026.12.17.01
DEBVER=$(echo "$VER" | sed 's/^V//; s/-/./g')
ARCH=$(dpkg --print-architecture)
D=target/deb/bitscanrepair_${DEBVER}_${ARCH}
rm -rf target/deb
rm -rf "$D"; mkdir -p "$D/DEBIAN" "$D/usr/bin" "$D/usr/share/applications" "$D/usr/share/icons/hicolor/256x256/apps"
install -m644 packaging/bitscanrepair.png "$D/usr/share/icons/hicolor/256x256/apps/"
install -m755 target/release/bitscanrepair target/release/bsr "$D/usr/bin/"
install -m644 packaging/bitscanrepair.desktop "$D/usr/share/applications/"
mkdir -p "$D/usr/share/doc/bitscanrepair"
install -m644 $LICENSE_FILES README.md CHANGELOG.md "$D/usr/share/doc/bitscanrepair/"
install -Dm644 docs/GUIDE.md "$D/usr/share/doc/bitscanrepair/docs/GUIDE.md"
cp LICENSE "$D/usr/share/doc/bitscanrepair/copyright"
cat > "$D/DEBIAN/control" <<CTL
Package: bitscanrepair
Version: $DEBVER
Architecture: $ARCH
Maintainer: ETHLias
Depends: libc6, libgl1, libxkbcommon0
Recommends: xdg-desktop-portal
Section: utils
Priority: optional
Description: Bit rot detection, repair and verified mirroring
 Keeps folders on two drives as hash-verified mirrors, repairs damaged
 files block by block, and rewrites data (bit refresh) with verification.
CTL
dpkg-deb --root-owner-group --build "$D" >/dev/null
echo "$D.deb"
