#!/bin/sh
# Start a new release: sets VERSION to today's date, VYYYY-MM-DD-01, or the
# next number when there was already a release today, and adds a section for
# it at the top of CHANGELOG.md to fill in. Usage: packaging/new-version.sh
set -eu
cd "$(dirname "$0")/.."
TODAY=$(date +%Y-%m-%d)
OLD=$(tr -d ' \r\n' < VERSION 2>/dev/null || true)
N=1
case "$OLD" in
    "V$TODAY-"*) N=$(( $(echo "$OLD" | sed 's/.*-0*//') + 1 )) ;;
esac
VER=$(printf 'V%s-%02d' "$TODAY" "$N")
printf '%s\n' "$VER" > VERSION
if ! grep -q "^## $VER" CHANGELOG.md; then
    python3 -I - "$VER" "$TODAY" <<'PY'
import sys
ver, day = sys.argv[1], sys.argv[2]
s = open("CHANGELOG.md", encoding="utf-8").read()
i = s.find("\n## ")
entry = f"## {ver} ({day})\n\n### Added\n\n### Changed\n\n### Fixed\n\n"
s = s.rstrip("\n") + "\n\n" + entry if i < 0 else s[:i + 1] + entry + s[i + 1:]
open("CHANGELOG.md", "w", encoding="utf-8").write(s)
PY
fi
echo "$VER: now describe the changes in CHANGELOG.md, then run packaging/build-release.sh"
