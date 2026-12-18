#!/bin/sh
# Make the public (GPL-3.0, free edition) copy of the source code.
# Leaves out the proprietary Pro code, the key generator and the signing key.
# Usage: packaging/export-public-source.sh [OUT_DIR]   (default: target/public-source)
set -eu
cd "$(dirname "$0")/.."
OUT=${1:-target/public-source}
# Keep OUT/target (build cache), replace everything else.
mkdir -p "$OUT"
find "$OUT" -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +
tar --exclude=./target --exclude=./dist --exclude=./private --exclude=./src/pro \
    --exclude=./tools --exclude=./test-build --exclude=./releases --exclude=./publish --exclude=./.git --exclude=./.claude --exclude=./tests/pro.rs \
    --exclude=./LICENSING.md --exclude=./LICENSE-PRO.txt --exclude=./packaging/build-release.sh \
    --exclude='*.key' -cf - . | tar -xf - -C "$OUT"
# Safety checks: nothing secret or proprietary may be in the public copy.
if grep -rIl --exclude-dir=target -e 'BSRPRO1-' -e 'PUBLIC_KEY' -e 'pro-signing' "$OUT" --exclude=export-public-source.sh; then
    echo "ERROR: proprietary content found in the files above" >&2; exit 1
fi
[ ! -e "$OUT/src/pro" ] && [ ! -e "$OUT/private" ] && [ ! -e "$OUT/tools" ] || { echo "ERROR: private folder exported" >&2; exit 1; }
echo "$OUT"
