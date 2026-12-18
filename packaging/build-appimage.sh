#!/bin/sh
# Build an AppImage from a release build (downloads appimagetool). Usage: packaging/build-appimage.sh
set -eu
cd "$(dirname "$0")/.."
. packaging/clean-paths.sh
cargo build --release $FEATURES
license_files
VER=$(tr -d ' \r\n' < VERSION)
A=target/AppDir
rm -rf "$A"; mkdir -p "$A/usr/bin"
install -m755 target/release/bitscanrepair target/release/bsr "$A/usr/bin/"
cp packaging/bitscanrepair.desktop packaging/bitscanrepair.png "$A/"
mkdir -p "$A/usr/share/doc/bitscanrepair"
cp $LICENSE_FILES README.md CHANGELOG.md "$A/usr/share/doc/bitscanrepair/"
install -Dm644 docs/GUIDE.md "$A/usr/share/doc/bitscanrepair/docs/GUIDE.md"
ln -sf usr/bin/bitscanrepair "$A/AppRun"
[ -x target/appimagetool ] || { curl -L -o target/appimagetool https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage; chmod +x target/appimagetool; }
OUT=target/BitScanRepair-${VER}-x86_64.AppImage
rm -f target/BitScanRepair-*-x86_64.AppImage
ARCH=x86_64 VERSION=$VER target/appimagetool --appimage-extract-and-run "$A" "$OUT"
echo "$OUT"
