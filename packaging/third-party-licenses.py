#!/usr/bin/env python3
"""Write THIRD-PARTY-LICENSES.txt: the license texts of every library compiled
into the released binaries (required by MIT/Apache/BSD/etc. when distributing).

Usage: python3 -I packaging/third-party-licenses.py OUT.txt [--features pro]
"""
import json, os, re, subprocess, sys

out = sys.argv[1]
extra = sys.argv[2:]
TARGETS = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-gnu", "x86_64-pc-windows-msvc"]
pkgs, root = {}, None
for t in TARGETS:
    m = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1", "--filter-platform", t, *extra]))
    by_id = {p["id"]: p for p in m["packages"]}
    nodes = {n["id"]: n for n in m["resolve"]["nodes"]}
    root = m["resolve"]["root"]
    stack, seen = [root], set()
    while stack:
        i = stack.pop()
        if i in seen:
            continue
        seen.add(i)
        for d in nodes[i]["deps"]:
            if any(k["kind"] is None for k in d["dep_kinds"]):  # normal deps only (shipped code)
                stack.append(d["pkg"])
    for i in seen - {root}:
        pkgs[i] = by_id[i]

PAT = re.compile(r"^(LICEN[SC]E|COPYING|NOTICE|COPYRIGHT|UNLICENSE)", re.I)
lines = [
    "Third-party software in BitScanRepair",
    "=" * 37,
    "",
    "BitScanRepair is built with the open-source libraries listed below. Their",
    "licenses permit use in this program; their copyright notices and license",
    "texts follow. Source code of each library is available at https://crates.io",
    "(name and version as listed).",
    "",
]
for p in sorted(pkgs.values(), key=lambda p: (p["name"], p["version"])):
    d = os.path.dirname(p["manifest_path"])
    lic = p.get("license") or "see license file"
    lines += ["-" * 78, f"{p['name']} {p['version']}  —  {lic}", p.get("repository") or "", "-" * 78, ""]
    files = sorted(f for f in os.listdir(d) if PAT.match(f) and os.path.isfile(os.path.join(d, f)))
    if p.get("license_file"):
        lf = os.path.basename(p["license_file"])
        if lf not in files and os.path.isfile(os.path.join(d, p["license_file"])):
            files.append(p["license_file"])
    if not files:
        auth = ", ".join(p.get("authors") or []) or "the authors"
        lines += [f"Licensed under {lic}. Copyright (c) {auth}.", "(The standard text of this license applies; the package ships no separate license file.)", ""]
    for f in files:
        with open(os.path.join(d, f), encoding="utf-8", errors="replace") as fh:
            lines += [f"[{f}]", fh.read().rstrip(), ""]
with open(out, "w", encoding="utf-8") as fh:
    fh.write("\n".join(lines) + "\n")
print(f"{out}: {len(pkgs)} libraries")
