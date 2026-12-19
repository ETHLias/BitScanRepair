# BitScanRepair — Design Document

*Status: draft v0.1 · 2026-12-16*

A cross-platform desktop app (Windows `.exe`/`.msi`, Linux AppImage/`.deb`) that detects and repairs silent data corruption ("bit rot") and periodically refreshes stored data to extend its lifespan on HDDs and SSDs.

---

## 1. Goals and non-goals

### Goals
- **Detect** silent corruption at the bit level, using cryptographic hashes.
- **Repair** corrupted files from redundant copies and/or parity data.
- **Refresh** data (rewrite it to the medium) safely, with verification, to counter magnetic or charge decay.
- **Warn early** about failing drives (SMART, slow reads).
- **Never make things worse.** No repair or refresh can lose data, even if the power fails mid-operation.
- Run on Windows and Linux with both a GUI and a headless CLI.

### Non-goals (for v1)
- Replacing a backup solution or sync tool. BitScanRepair guards copies; it does not decide what to back up.
- Block-device-level work (raw sectors). Everything works at the file level.
- macOS (possible later; the core should stay portable).

---

## 2. Background: where corruption actually comes from

| Source | Typical symptom | How we handle it |
|---|---|---|
| Weak magnetic sectors (HDD) | The drive's ECC fails → read error, or slow reads from retries | Read scans, SMART, refresh |
| Charge leakage (SSD, especially when unpowered) | Read errors or slow reads after long storage | Periodic power-on read scan, selective rewrite |
| RAM errors (non-ECC) | Silent bit flips written to disk | Verify on a different drive; recommend ECC RAM |
| Cables or controllers | CRC errors, silent corruption | SMART CRC counter, hash verification |
| Firmware or filesystem bugs | Silent corruption, truncation | Hash verification |
| Ransomware or user error | Many files changing at once | Mass-change circuit breaker (§6.3) |

Key insight: true "silent" on-disk bit flips are rare, because drives have ECC. Most corruption shows up either as a **read error** or comes from **outside the platter** (RAM, cables). The app must handle both.

---

## 3. Core concepts

- **Protected set:** a named group of folders the user wants guarded (e.g., "Photos").
- **Replica:** one physical copy of a protected set (e.g., `D:\Photos`, `/mnt/backup/Photos`). Replicas **must** be on different physical drives; the app warns if they are not.
- **Manifest:** the record of the expected state of every file (hashes, sizes, times).
- **Parity:** optional Reed-Solomon recovery data that can rebuild damaged blocks without a full copy.
- **Scrub:** a full read-and-verify pass.
- **Refresh:** a verified rewrite of a file to new physical locations.

### Protection tiers

| Tier | Contents | Can survive |
|---|---|---|
| **Basic** | 1 replica + manifest + parity (~10%) | Small scattered rot |
| **Safe** (default, see §17) | 2 replicas on different drives + manifest + parity | One drive failing, plus rot on the other |
| **Paranoid** | 3 replicas (one offsite or offline) + manifest + parity | Drive loss, rot, a local disaster |

---

## 4. Manifest ("records") and the "record of record"

### 4.1 Per-file entry
```
path            relative to the protected set root
size            bytes
mtime           last modification time (ns precision where available)
file_id         inode / NTFS file ID (detects renames)
hash_algo       blake3
file_hash       256-bit hash of the whole file
block_size      e.g. 1 MiB
block_hashes[]  hash of each block
parity_ref      pointer to parity data (optional)
last_verified   timestamp of last successful scrub
last_refreshed  timestamp of last successful refresh
entry_crc       CRC32C of this entry itself
```

### 4.2 Hash choice
- **BLAKE3** as the default: multiple GB/s per core, cryptographically strong, parallelizable.
- Offer SHA-256 as an alternative for interoperability.
- Store the algorithm name with each entry so it can be changed later.

### 4.3 Protecting the manifest itself
1. **Per-entry checksum (`entry_crc`):** damage to one entry is detected and isolated.
2. **Manifest header** containing a hash of the full manifest body, a version counter and a timestamp.
3. **Multiple locations:**
   - a central SQLite database (app data folder)
   - a portable manifest file at the root of **every replica** (`.bitscanrepair/manifest.bsr`)
   - (optional) an extra export to a user-chosen location
4. **Majority vote at startup:** compare all manifest copies. Whichever version a majority agrees on (by header hash + version) wins; minority copies are rebuilt from it. If there is no majority, stop and ask the user.
5. **Per-entry repair:** if an entry's CRC fails in one copy, take that entry from another copy.
6. The manifest gets its own parity (it is small, so use heavy parity, e.g., 50%).

### 4.4 Optional inline storage
Also store `file_hash` in an extended attribute (Linux xattr `user.bsr.hash`) or an NTFS Alternate Data Stream. This lets files carry their hash with them when copied by other tools. It is an extra, never the source of truth.

---

## 5. Scan & verify

### 5.1 Pipeline
1. **Walk** each replica (parallel per drive, sequential within a drive for HDDs to avoid seek thrashing).
2. For each file, compare `size`/`mtime`/`file_id` with the manifest to classify:
   - **New file:** hash it and add an entry.
   - **Missing file:** flag it (deleted on purpose, or lost?) and check other replicas.
   - **Changed metadata:** see §5.2.
   - **Unchanged metadata:** hash and compare (full scrub), or skip (quick scan).
3. **Hash** in blocks, using streaming reads.
4. **Re-check mtime/size after hashing.** If they changed during the read, the file was modified mid-scan: retry later.
5. **Record results** and the read time per file (§7.2).

### 5.2 Rot vs. edit decision table

| mtime | size | hash | Verdict | Action |
|---|---|---|---|---|
| same | same | same | Healthy | update `last_verified` |
| same | same | **differs** | **Bit rot** | repair (§6) |
| same | differs | differs | Suspicious (truncation or a tool that kept the mtime) | flag, ask the user |
| changed | any | differs | Legitimate edit | update the manifest, propagate to other replicas (if sync mode is on) |
| changed | same | same | Touched only | update mtime |
| — | — | read error | Unreadable sectors | repair + SMART check |

### 5.3 Scan modes
- **Quick:** metadata only, plus hashing of new or changed files.
- **Full scrub:** hash everything.
- **Rolling scrub:** each run verifies the N% of files checked longest ago, so the whole set is covered over a configurable cycle (e.g., 30 days).

---

## 6. Repair

### 6.1 Block-level reconstruction
Compare per-block hashes across all replicas and build the file from good blocks, wherever they are:

```
Replica A: [ok][ok][BAD][ok][ok]
Replica B: [ok][ok][ok][ok][BAD]
Result:    [A ][A ][B ][A ][A ]   → fully recovered
```

Order of sources for each bad block:
1. any replica whose block hash matches the manifest
2. Reed-Solomon reconstruction from parity
3. if neither works: mark the block **unrecoverable**, keep the best available version, and report it

### 6.2 Safe repair procedure
1. Build the repaired file as `name.bsr-tmp` in the same directory.
2. `fsync` the file.
3. **Verify from disk, bypassing the cache** (see §8.3) against the manifest's `file_hash`.
4. Move the damaged original into **quarantine** (`.bitscanrepair/quarantine/<date>/...`) and keep it N days (default 30).
5. Atomically rename the temp file into place, then `fsync` the directory.
6. Restore metadata (mtime, permissions, ACLs, xattrs/ADS).
7. Write the action to the **repair journal** and the audit log.

### 6.3 Safety rules
- **Dry-run mode** is available for every operation.
- **Mass-change circuit breaker:** if more than X% of files (default 5%) are "corrupted" or "changed" in a single scan, stop all repairs and propagation and alert the user. This protects against ransomware, a failing controller, or a wrong mount.
- **Never repair from a source that is not verified against the manifest.** A copy is good only if its hash matches, not because it is "the other copy".
- **Two-replica disagreement without a valid manifest:** do not guess. Ask the user.
- **Undo:** any repair can be reverted from quarantine until the user empties it (nothing is purged automatically).

---

## 7. Health monitoring

### 7.1 SMART
Use `smartctl` (smartmontools; bundled on Windows) to poll each drive:
- Reallocated Sector Count (5), Current Pending Sector (197), Offline Uncorrectable (198), UDMA CRC Error Count (199)
- SSDs: Percentage Used / Wear Leveling, Media Errors, Available Spare
- Alert when any counter **increases**, not only when it crosses a threshold.

### 7.2 Read-latency tracking
Record the throughput per file and per drive region. On an HDD, a sudden drop for specific files suggests the drive is retrying weak sectors. Treat that as a refresh candidate (§8) and an early warning.

### 7.3 Health score
Show a score per drive and per protected set, combining SMART data, the rot rate, unreadable blocks, read latency and the time since the last full scrub.

---

## 8. Bit Refresh

### 8.1 Purpose
Rewrite data so it is stored with fresh magnetization or charge, and so the drive can remap weak sectors.

### 8.2 Procedure (per file)
1. Verify the source against the manifest first. **Never refresh a corrupted file.** Repair it first.
2. Copy to `name.bsr-tmp` in the same directory (same filesystem, so the rename stays atomic).
3. `fsync` the file.
4. **Verify the temp file from disk with no cache** against the manifest hash.
5. Atomic rename over the original, then `fsync` the directory.
6. Restore metadata.
7. Update `last_refreshed` and the journal.

The free space needed is only as large as the biggest file being refreshed. Check it first.

### 8.3 Verifying from disk, not RAM (critical)
After a write, the OS keeps the data in its page cache, so a normal read-back only verifies RAM. Use one of these:
- Linux: `O_DIRECT` reads (aligned buffers), or `posix_fadvise(POSIX_FADV_DONTNEED)` after `fsync`
- Windows: `FILE_FLAG_NO_BUFFERING` (sector-aligned buffers)

### 8.4 HDD vs. SSD policy

| | HDD | SSD |
|---|---|---|
| Default action | Rewrite (refresh) | **Read scan only** |
| Rewrite when | Interval reached (default 2–3 years) or slow reads | Slow reads, read errors, or a very long time since the last write |
| Reason | Rewriting renews magnetization; full reads let the drive remap weak sectors | The controller refreshes cells while powered; rewrites cause wear. The real risk is long **unpowered** storage |

Detect the drive type automatically (Linux: `/sys/block/*/queue/rotational`; Windows: `MSFT_PhysicalDisk.MediaType`), and let the user override it.

### 8.5 Copy-on-write filesystems
On Btrfs, ZFS and ReFS (with integrity streams), a rewrite already lands in new locations, and the filesystem checksums data. Detect these filesystems and recommend their native scrub; BitScanRepair runs alongside it rather than duplicating its work.

### 8.6 Interruption safety
The original is untouched until the atomic rename, so a power loss, crash or unplugged drive at any point leaves either the old file or the new one intact. A replace (sync) or repair first moves the old version to the trash or quarantine and then renames the verified copy in. A cut between those two steps leaves the file missing, with its verified copy next to it as `name.bsr-tmp`.

Every scan settles the leftover `.bsr-tmp` files it passes, after hashing and before anything is compared, so a missing file is never read as deleted:
- **The file is there:** the copy never replaced it. The temp file is deleted.
- **The file is missing and the temp copy is a version the pool knows** (recorded on a drive, or just hashed on one): the rename is finished.
- **The file is missing and the temp copy is unknown** (a new file's first copy, cut off halfway): it is moved to the drive's trash under its temp name. It is never deleted, because nothing proves it is only a copy.
- **It cannot be settled** (unreadable, or the rename fails): nothing is decided for that path in this scan.

Manifests are written to a temp file, fsynced and renamed, and the previous version is kept as `manifest.prev.jsonl` in case the current one is damaged. Job records on the drives let an interrupted job be resumed.

---

## 9. Parity (Reed-Solomon)

- Per file or per group of small files; the user picks a redundancy % (default 10%).
- Stored in `.bitscanrepair/parity/` on each replica, or on a separate drive.
- Small files (under ~64 KiB) are bundled so parity stays efficient.
- Parity data is itself hashed and listed in the manifest.
- Reference: the PAR2 format. Consider compatibility so users can repair with MultiPar or `par2cmdline` even without this app.

---

## 10. Scheduling & operation

- **Scheduler:** rolling scrub (daily or weekly), refresh checks (monthly), SMART polling (hourly).
- **I/O throttling:** limit MB/s, pause while the user is active or on battery, and lower the I/O priority (`ionice` on Linux, background priority on Windows).
- **Resumable:** checkpoint progress every N files, so long scans survive a reboot.
- **Sequential reads on HDDs:** sort files by physical location where possible (on-disk extent order), otherwise by path.
- **Notifications:** desktop notifications, email, ntfy or webhooks.
- **Logs:** a human-readable audit log plus a structured JSON log.

---

## 11. Edge cases

- Windows: long paths (`\\?\` prefix), locked files (retry, VSS snapshot option), case-insensitive names, reserved names, Alternate Data Streams.
- Linux: symlinks (default: don't follow), hardlinks (hash once), sparse files (keep them sparse when refreshing), special files (skip).
- Files modified during a scan (§5.1 step 4).
- Removable or offline replicas: identify drives by volume UUID or serial, not drive letter or mount path.
- Renamed or moved files: match by `file_id` + hash to avoid "missing + new" false alarms.
- Clock changes or DST: compare mtimes with tolerance and in UTC.
- Very large files (over 100 GB): block hashes make partial verification and repair possible.

---

## 12. Architecture

```
┌──────────────────────────┐   ┌────────────────────┐
│ GUI (Tauri or egui)      │   │ CLI (headless/NAS) │
└────────────┬─────────────┘   └─────────┬──────────┘
             └────────────┬──────────────┘
                   ┌──────▼──────┐
                   │  core lib   │  (Rust crate)
                   └──────┬──────┘
   ┌─────────┬─────────┬──┴─────┬──────────┬──────────┐
 scanner   hasher   manifest  repair    refresh   health
 (walk,    (BLAKE3, (SQLite + (block    (journal, (SMART,
 classify) blocks)  portable) recon,    no-cache  latency)
                              parity)   verify)
                   ┌──────────────┐
                   │ platform I/O │  O_DIRECT / NO_BUFFERING,
                   │ abstraction  │  xattr / ADS, file IDs
                   └──────────────┘
```

### Tech stack
- **Language:** Rust (memory safety, speed, good cross-compilation).
- **Crates:** `blake3`, `reed-solomon-erasure` (or `reed-solomon-simd`), `rusqlite`, `walkdir`/`jwalk`, `tokio` or `rayon`, `serde`.
- **GUI:** Tauri (web UI, small binaries) or egui (pure Rust).
- **Packaging:** the Tauri bundler or `cargo-packager` → `.msi`/`.exe`, `.deb` and AppImage from one codebase. CI builds on GitHub Actions for both operating systems.

---

## 13. Testing strategy

- **Fault injector (built-in test mode):** flips random bits, truncates files, zeroes blocks in a test folder, and confirms detection and repair.
- **Linux `dm-flakey` / `dm-error`:** simulates unreadable sectors.
- **Power-loss simulation:** leave a drive in each state an interrupted copy, repair or refresh can leave (`tests/power_loss.rs`) and check that the next scan loses and deletes nothing.
- **Property-based tests:** for any damage pattern within the parity budget, repair must return the exact original.
- **Cross-platform CI:** Windows and Linux runners, plus NTFS, ext4, Btrfs and exFAT filesystems.

---

## 14. Prior art

| Tool | What it does | Gap we fill |
|---|---|---|
| SnapRAID | Parity across disks + scrub | Complex setup, no refresh, no GUI |
| PAR2 / MultiPar | Parity files | Manual, per-archive, no monitoring |
| ZFS / Btrfs scrub | Filesystem checksums + repair | Requires that filesystem; not on Windows NTFS |
| DiskFresh | Sector refresh on Windows | No verification against hashes, Windows only |
| chkbit / hashdeep | Hash verification | Detection only, no repair |

**Our edge:** all-in-one (detect + repair + refresh + monitor), cross-platform, friendly GUI, and HDD/SSD-aware refresh.

---

## 15. Roadmap

| Milestone | Scope |
|---|---|
| **M1: Verify** ✅ prototype built (see README) | Two-drive pools, BLAKE3 block hashes, per-drive JSONL manifests with per-line CRC, rot/edit classification, block-level repair, verified bit refresh, synced explorer GUI, live mirroring, mass-change brake |
| **M2: Repair** | Multiple replicas, block-level reconstruction, quarantine, journal, dry-run, circuit breaker |
| **M3: Protected manifest** | Portable manifest copies, per-entry CRC, majority vote |
| **M4: Refresh** | Verified rewrite, no-cache verification, HDD/SSD policy |
| **M5: Parity** | Reed-Solomon, PAR2 compatibility |
| **M6: Health** | SMART integration, latency tracking, health score |
| **M7: GUI & packaging** | Tauri GUI, scheduler, notifications, `.msi`/`.deb`/AppImage |

---

## 16. Open questions

- Should replicas be kept in sync (propagate legitimate edits), or should the app only verify and repair?
- PAR2 compatibility vs. a custom, simpler parity format?
- How should offline or cold-storage replicas be handled: a reminder to plug them in?
- What are the default refresh intervals per media type? (Needs research on HDD retention data.)
- Licensing: open source (GPL/MIT) or not?

---

## 17. Default workflow: the two-drive pool

Most users have exactly two drives with the same files. This is the primary use case and must be simple.

### 17.1 Pools
- A **pool** is a protected set with a **Pool UUID**. The user picks folders (or a whole drive) on drive A and creates the pool.
- The app hashes everything (whole-file + block hashes), marks each file **Secured (1 copy)**, and writes `.bitscanrepair/` at the root of each member folder:
  ```
  .bitscanrepair/
    pool.json        pool UUID, name, member list (volume UUID/serial + relative root path)
    manifest.bsr     hashes for the whole pool (see §4)
    manifest.bsr.sum self-hash of the manifest + version counter
    parity/          optional parity data (§9)
    journal/  quarantine/  log/
  ```
- **Linking a second drive:** the user connects drive B, chooses "Add to pool", and points to the matching folder (paths can differ: `D:\Photos` ↔ `E:\Backup\Photos`). The app hashes B, compares it with the pool manifest, reports differences, and the user resolves them (copy A→B, B→A, or keep both). The result is a pool with two members carrying the same UUID.
- **Auto-detect:** when a drive is connected (udev on Linux, `WM_DEVICECHANGE` on Windows), the app looks for `pool.json`, recognises the pool, and offers to (or automatically) verify and sync.
- Granularity: a **member** is a drive + root folder; **selection** is per folder; **status and hashes** are per file (with block hashes inside).

### 17.2 File status
| Status | Meaning |
|---|---|
| Secured ×2 | Both copies match each other and the manifest |
| Secured ×1 | Only one copy exists or was verified (partner drive offline) |
| Pending | New or changed, not yet hashed or copied |
| Corrupted | A copy does not match the manifest; repair queued |
| Repaired | Fixed; original in quarantine |
| Unrecoverable | No valid source for one or more blocks |

### 17.3 Hashes are treated like files
Each drive carries the **full manifest for the whole pool**, so with two drives there are two manifests. Each manifest has a per-entry CRC and a self-hash. Together with the two data copies, there are effectively **four independent witnesses** for every file:

| Data A | Data B | Manifest entry | Conclusion | Action |
|---|---|---|---|---|
| = hash | = hash | valid | Healthy | — |
| = hash | ≠ hash | valid | B rotted | Repair B from A |
| = B | = A | corrupt (CRC fails) or ≠ both | Manifest entry rotted | Repair entry from the other drive's manifest, or recompute from the agreeing data |
| ≠ hash | ≠ hash, ≠ A | valid | Both damaged | Block-level reconstruction (§6.1), then parity |
| same block bad in both | | | Unrecoverable without parity | Parity, else mark Unrecoverable |

When the two manifests disagree, the data decides: the manifest entry that matches the data copies wins.

### 17.4 Refresh with two drives
- Refresh **one drive at a time**. The other drive is the untouched reference.
- Each refreshed file is verified against **both** the manifest hash **and** the partner copy before the atomic rename.
- Only after drive A's refresh pass has completed and been verified does drive B become eligible (e.g., refresh A this year, B next year).

### 17.5 When one drive dies (degraded mode)
The ground truth is **not** lost: the surviving drive still has its own manifest, so the app can keep **detecting** rot on it. What is lost is the ability to **repair** from a second copy. Therefore:
- The pool goes into **Degraded** status with a prominent warning: "Only 1 copy left; replace the drive."
- Scrubbing on the survivor becomes more frequent.
- **Parity on each drive** (default 5–10% of space) keeps self-repair possible on the survivor. This is why parity is enabled by default in two-drive pools: it gives much of a third copy's protection for a fraction of the space.
- A replacement drive is added via "Add to pool" → rebuilt from the survivor, verified against the manifest.

### 17.6 Drives not connected at the same time
- A single connected drive can still be verified against its own manifest (status Secured ×1).
- Edits made while the partner is offline: on reconnect, a file with a newer mtime **and** a valid new hash is treated as a legitimate edit and propagated (if sync is enabled). If both sides were edited → **Conflict**: keep both, ask the user.
- The mass-change circuit breaker (§6.3) applies before any propagation.

### 17.7 Do you need a third copy?
For bit rot alone: **no**. Two copies + per-block hashes + two manifests + parity handle everything except the same block failing on both drives *and* in parity at the same time, which is extremely unlikely.

A third copy protects against **other** risks: fire, theft, a power surge killing both drives, ransomware reaching both drives, user mistakes. The app supports an optional third member (ideally offsite or offline) but does not require it.
