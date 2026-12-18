#!/bin/sh
# Cross-compile the Windows 10/11 (x64) .exe files on Linux and zip them.
# Needs: sudo apt install gcc-mingw-w64-x86-64 ; rustup target add x86_64-pc-windows-gnu
set -eu
cd "$(dirname "$0")/.."
EXTRA_RUSTFLAGS="-C target-feature=+crt-static"
. packaging/clean-paths.sh
cargo build --release --target x86_64-pc-windows-gnu $FEATURES
license_files
VER=$(tr -d ' \r\n' < VERSION)
OUT=target/BitScanRepair-${VER}-windows-x64.zip
python3 -I - "$OUT" $LICENSE_FILES <<'PY'
import os, sys, zipfile
out = sys.argv[1]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
    z.write("target/x86_64-pc-windows-gnu/release/bitscanrepair.exe", "BitScanRepair/BitScanRepair.exe")
    z.write("target/x86_64-pc-windows-gnu/release/bsr.exe", "BitScanRepair/bsr.exe")
    z.write("README.md", "BitScanRepair/README.md")
    z.write("CHANGELOG.md", "BitScanRepair/CHANGELOG.md")
    z.write("docs/GUIDE.md", "BitScanRepair/docs/GUIDE.md")
    for f in sys.argv[2:]:
        z.write(f, "BitScanRepair/" + os.path.basename(f))
PY
echo "$OUT"
