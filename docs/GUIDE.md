# BitScanRepair: user guide

BitScanRepair is a standalone app that keeps **two copies of your files on two different drives** and makes sure both stay healthy.

As hard drives age, bits can silently "rot": a photo that opened fine ten years ago suddenly shows a grey stripe, or an archive refuses to unpack. You usually only notice when it's too late, and by then your backup may have copied the damaged file too.

BitScanRepair prevents that:

- **Every file is hashed**, so damage is detected, never silently copied.
- **Damaged files are repaired** block by block from the healthy copy on the other drive.
- **Every copy is verified** by reading it back from the disk before it counts as safe.
- **Bit refresh** rewrites the data on a drive (with verification) so the stored bits are renewed as the drive ages.
- **Changes are mirrored live**: edit, add or delete files on one drive and the other follows within seconds.

It runs on **Windows 10/11** and **Linux**, has a desktop app and a command-line tool, and is free and open source.

---

## Download

Get the latest version from the Releases page of the project:

| System | File | How to run |
|---|---|---|
| Linux (any distribution) | `BitScanRepair-x86_64.AppImage` | Make it executable (`chmod +x BitScanRepair-x86_64.AppImage`), then double-click it |
| Debian / Ubuntu | `bitscanrepair_<version>_amd64.deb` | `sudo apt install ./bitscanrepair_<version>_amd64.deb` |
| Windows 10/11 (64-bit) | `BitScanRepair-<version>-windows-x64.zip` | Unzip, then run `BitScanRepair.exe`. No installer, no extra files needed |

The zip also contains `bsr.exe`, the command-line tool. On Linux it is installed as `bsr`.

## Getting started

1. **New pool…**: choose the folder you want to protect (for example `D:\Photos`). BitScanRepair hashes every file. Nothing is moved or changed. Files are now marked **Secured ×1**.
2. **Link a drive…**: choose a folder on a *second* drive. Files are copied there and verified. Files are now **Secured ×2**.
3. That's it. While the app runs (also minimized to the tray), changes on either drive are mirrored to the other.

Every now and then:

- **🔍 Hash check & repair** reads every copy on both drives, compares it with its hash and repairs anything damaged.
- **♻ Refresh…** next to a drive starts a bit refresh of that drive. It rewrites the drive's files to renew the stored bits; the other drives are not touched. In the dialog you choose the **drive**, the **pool** on it (or all the pools that have a folder on that disk), and the **folder**: the whole pool, a sub-pool, or the files and folders you selected. A drive is a disk: when two pools both keep a copy on one disk, they share its free space, and the dialog lists them together. Bit refresh is recommended for hard disks every 1–3 years. For SSDs a regular hash check is usually enough. The app never starts a bit refresh by itself.
- **Only secured files are refreshed.** A bit refresh needs a second drive of the pool connected, and it rewrites only secured files: hashed, not damaged, with a good copy on another connected drive. Each file is checked against its hash before it is rewritten. A rotten file is not rewritten as it is: it is written back from the good copy on the other drive. Files that are not secured (damaged, not hashed yet, or not on another connected drive) are left out and listed in the log; run **Scan & sync** or **Hash check & repair** first.
- **Bit age on each drive.** The file browser has one **Age** column per connected drive (**Age · Drive A**, **Age · Drive B**): how long ago each file was last written or bit refreshed on that drive, counted from its last bit refresh or, before the first one, from when it was written onto the drive. Files the app copies or repairs onto a drive count as freshly written there. A folder shows its oldest file, so you can follow the oldest data down the tree. Ages over 3 years are shown in amber. To refresh only some files or folders, select them and click **♻ Bit refresh…** in the bar above the list, or right-click › **♻ Bit refresh…**. Chosen this way, all of them are rewritten, however recently. With more than three drives connected, the ages are folded into one **▶ Bit age** column with the oldest age over all drives. Click its header to show one column per drive, and **◀** to fold them again. Drag the lines between column headers to resize the columns (the widths are kept after a restart); when they are wider than the window, scroll sideways with the bar under the list or Shift + mouse wheel.
- **A bit refresh never fills a drive.** It works one file at a time, also when several refreshes run (for example of two pools on one disk): each file is written once more next to itself, checked, and then swapped in, so the extra space needed is only that one file's size. On top of that, a refresh always leaves 2% of the drive free (at least 1 GB, at most 20 GB). A file too big for the space left is skipped, the others go on, and the log lists what was skipped and how much room it needs. The dialog shows the drive's free space before you start.

If a drive fails, connect a new one and click **Link a drive…**. Everything is copied back from the healthy drive. Then click **Remove from pool…** next to the failed drive, so the pool stops waiting for it.

**More drives, in turn.** A pool keeps up to 2 copies live at the same time (2 drives connected). It can have more drives than that, used in turn: unplug one, connect another and click **Link a drive…**. For example, keep one drive at home and swap the other two between home and the office. Each drive is brought up to date when it is connected again. If a file changed on both sides while a drive was away, the newest change is kept everywhere and the older version goes to the trash (**Trash & quarantine**), never deleted outright. BitScanRepair Pro keeps 3 or more copies live at the same time.

## Pools, sub-pools and protected folders

You don't have to hash a whole drive at once. Start small and add more over time:

- **Choose what to protect.** When you create a pool, pick **Only folders I choose**. Nothing is hashed yet. Then select folders in the file browser (Ctrl/Shift for several) and click **🛡 Protect** above the list, or right-click a folder and choose **Protect this folder**. **➕ Protect folders…** on the left picks folders in a dialog instead. The same row above the list has **Stop protecting…**, **Leave out…**, **Include again** and **Make sub-pool…** for the selected folders. Only that folder is hashed and mirrored. Unprotected folders show greyed out as **Not protected**, and the app never reads, copies or changes them.
- **One rule: a folder belongs to the nearest pool above it.** A **sub-pool** is a named folder inside a pool. It shows as a tree on the left. Select it and **Hash check & repair** and **Scan & sync** work on that folder only; a bit refresh can choose it as its folder. Its files are still kept by the pool at the top, with one set of records, so nothing is ever synced or checked twice.
- **Creating a pool inside a pool** makes it a sub-pool of that pool automatically.
- **Making a sub-pool of a folder that already is a pool** opens the **Join** window instead: join that pool first. The activity log lists the steps. In the explorer, open the folder that holds it, right-click it and choose **Join this pool into this one…**.
- **When you join**, the joined pool's own tree is kept: its sub-pools, its protected folders and its left-out folders, placed under its folder. Its drives are matched to this pool's drives by identity, not by name, and this pool's drive names are the ones kept. A drive called "A" in one pool and "B" in the other is no problem.
- **A pool inside your new pool** (for example you protected `Photos` first and now create a pool on the whole drive) is fenced off: the big pool does not read, copy or change anything in it until you decide. A banner offers two choices:
  - **Join it into this pool**: it becomes a sub-pool. Its hashes are taken over, so nothing is hashed again, and its trash and quarantine move into the big pool's. Its copy on the big pool's other drive is joined too, also later when that drive is plugged in. A copy anywhere else is no longer kept in sync, and the app tells you so.
  - **Leave it out**: both pools stay separate and the big pool never touches that folder.
- **Stop protecting** a folder, or **Leave out** a folder inside a protected one. The files stay on every drive, untouched. They are just no longer checked or mirrored. Protecting them again later keeps both versions of anything that changed in the meantime.
- **Safe with drives that were away.** A folder that was protected while a drive was unplugged is compared like a newly linked drive when the drive returns: files that differ there are kept as conflict copies and never overwritten. A protected folder that was renamed or deleted outside the app is never read as "delete everything in it". It is put back from the other drive, and the app warns you.

## Features

| Feature | What it does |
|---|---|
| **Hashing** | Every file is hashed with BLAKE3, both as a whole and in 1 MiB blocks. |
| **Linking** | A folder on a second drive becomes a mirror. Identical files are adopted, missing ones are copied and verified. Files that differ are kept side by side as `… (conflict <drive> <date>)` copies. |
| **Hash check & repair** | Reads every copy from disk and compares it with the records. A damaged copy is rebuilt from intact blocks of the other copy, even if *both* copies are damaged in different places. A damaged record is repaired from the data when both copies agree. |
| **Bit refresh** | Rewrites the files of one drive while the other stays untouched as the reference. Each file goes through these steps: check source against hash → write temp file → flush to disk → re-read *from disk* (cache bypassed) → check again → swap in atomically. Needs a second drive connected; only secured files are rewritten, and a rotten one is written back from the other drive's good copy. Choose "not refreshed in N days" (counted from the last refresh, or from when the file was written onto the drive) or all files. The date of the last finished bit refresh is kept on the drive and shown in the pool list and in `bsr status`. |
| **Synced explorer** | The window shows the pool like a file manager: new folder, add files (button, drag & drop, or on Linux paste files copied in your file manager), copy, cut, paste, rename (F2), delete (Del). Every action is applied to both drives and verified. |
| **Live mirroring** | Changes made *outside* the app (in your file manager, by other programs) are mirrored to the other drive within about 2 seconds. |
| **Drive detection** | Plug a drive in and the app finds its pools automatically. Changes made while it was away are applied in both directions. |
| **Jobs** | Every operation (creating a pool, linking, scan & sync, hash check, bit refresh, explorer actions) runs as a job in the **Jobs** list at the bottom, with its own progress bar, speed and time left. The window stays usable while jobs run. Each pool runs one job at a time (others wait their turn); different pools run in parallel. |
| **Pause & resume** | Scans, hash checks, bit refreshes and protecting a folder can be **paused**. A paused job, or one interrupted because a drive was unplugged or the app was closed, stays in the list (also after a restart) and shows **Resume** (continue where it stopped) or **Restart** (start over) once its drive is connected. Nothing resumes by itself: while a scan waits to be resumed, the automatic sync of that pool waits too. |
| **Job log** | **📜 Log** next to a job shows file by file what it did (hashed, copied, checked, repaired). The log is saved on the pool's drives. |
| **Speed** | All drives of a pool are read at the same time, and each drive reads several files at once ("Files read at once per drive", bottom left: 1–2 for hard disks, 4–8 for SSDs). |
| **Sizes** | **UI size** (bottom left) scales the whole window and **Text** only the text. Ctrl + / Ctrl − change the UI size, and Ctrl 0 resets it. |
| **Chinese, Japanese, Korean** | Names in these scripts are shown with a CJK font installed on the system (Noto Sans CJK or WenQuanYi on Linux, Microsoft YaHei on Windows). If none is found, install one (Debian/Ubuntu: `fonts-noto-cjk`), or set `BITSCANREPAIR_CJK_FONT` to a font file. |
| **System tray** | Close the window to keep protecting your files in the background, or exit. The tray icon shows a running job's progress (green ring) and a red **!** when a pool needs attention; its tooltip says what. Only one copy of the app runs at a time: starting it again shows the running window. |
| **SMART health** | **⚕ SMART** next to a connected drive shows the drive's own health report: health, temperature, hours powered on, power cycles, unsafe shutdowns, wear, data written, bad sectors and errors, plus the full SMART table for hard disks and SATA SSDs. It only reads. Windows gives most counters only to administrators: **🔑 Read all values** asks for administrator rights once. On Linux the disk service (UDisks) needs no admin rights for internal drives; for USB drives, **Read all values** asks for your password once (pkexec) and reads the drive's own SMART data, with no extra software (smartctl is used too if installed). |
| **Rename** | ✏ next to a pool or drive name renames it. A drive that is offline gets the new names when it is connected again. |
| **Command line** | Everything also works headless with `bsr` (see below). |

## Safety rules

BitScanRepair is built so it can't make things worse:

- **Nothing is deleted outright.** Replaced or deleted files go to `.bitscanrepair/trash/` on that drive, and damaged ones to `.bitscanrepair/quarantine/`. Both are kept until you empty them with **🗑 Trash & quarantine…** (per drive, after a confirmation): nothing is removed automatically.
- **Nothing is trusted until it's verified.** Every copy is re-read from disk before it replaces anything. Writes are atomic, so a power cut can't leave a half-written file behind.
- **Mass-change brake.** If a sync would delete or overwrite more than max(50, 10 %) of the files within 10 minutes, mirroring pauses and the app asks you first. This happens with ransomware, the wrong drive, or a failing disk.
- **Rot vs. edit.** A file whose content changed while its size and modification time did not is treated as damage and repaired. A file with a new modification time is a real edit and is mirrored.
- **Records are protected.** The hash records carry their own checksums, the previous version is kept, and each drive holds a full copy.
- **Same-drive warning.** The app warns if both "copies" are on the same physical drive (Linux).
- **System folders are skipped.** The OS trash, `System Volume Information`, `lost+found` and similar are never mirrored, so a pool can be a whole drive.

## Command line

```text
bsr create  --name NAME [--label L] FOLDER       Make FOLDER a new pool and hash it
bsr link    [--label L] MEMBER NEW_FOLDER        Add NEW_FOLDER as the mirror of MEMBER's pool
bsr sync    [--force] MEMBER...                  Mirror changes between connected drives
bsr verify  MEMBER...                            Hash check every copy, repair damage
bsr refresh [--days N] [--at REL]... MEMBER [OTHER...]
                                                 Bit refresh MEMBER (first folder); others = reference
bsr status  MEMBER...                            Show pool state
bsr watch   MEMBER...                            Monitor and mirror changes live (Ctrl+C to stop)
bsr unlink  --label L MEMBER...                  Remove a disconnected (failed) drive from the pool
bsr tree      MEMBER...                          Show what the pool protects (sub-pools, pools inside)
bsr protect   --path REL MEMBER...               Protect a folder ("" = the whole pool folder) and hash it
bsr unprotect --path REL MEMBER...               Stop protecting a folder (its files are not touched)
bsr leave-out --path REL MEMBER...               Leave a folder inside a protected one out
bsr include   --path REL MEMBER...               Take a left-out folder back in
bsr subpool   --path REL --name N MEMBER...      Make a folder a sub-pool (--remove: undo)
bsr join      --path REL MEMBER...               Join the pool whose folder is REL into this pool
bsr rename    --name N MEMBER...                 Rename the pool
bsr rename-drive --label OLD --name NEW MEMBER...  Rename a drive of the pool (connected or not)
bsr smart     [--admin] FOLDER...                SMART health of the drive holding FOLDER (read only;
                                                 --admin: ask for administrator rights to read all values)
```

`bsr create --chosen` makes a pool that protects nothing yet. `bsr sync`, `bsr verify` and `bsr refresh` take `--at REL` to work on one sub-pool or folder. `bsr refresh` also takes a file, and `--at` several times for several files and folders.

Example:

```bash
bsr create --name Photos --label DiskA /media/me/DiskA/Photos
bsr link   --label DiskB /media/me/DiskA/Photos /media/me/DiskB/Photos
bsr verify /media/me/DiskA/Photos /media/me/DiskB/Photos
bsr refresh --days 365 /media/me/DiskB/Photos /media/me/DiskA/Photos
```

Run either the desktop app **or** `bsr watch` on a pool, not both at once.

## Where things are stored

- **On the drives:** everything important about a pool (its identity, the hashes, trash and quarantine) lives in a hidden `.bitscanrepair/` folder on each drive. Your files themselves stay normal files in normal folders, readable without BitScanRepair.
- **Jobs:** `.bitscanrepair/jobs/` holds each job's record and log (kept 60 days after the job finished). `.bitscanrepair/hashcache.jsonl` holds hashes of a scan that has not finished yet, so a paused or interrupted scan does not hash those files again. It is removed once the scan completes.
- **On your computer:** the app only remembers which pools it has seen and your preferences.
  - Linux: `~/.config/bitscanrepair/`
  - Windows: `%APPDATA%\bitscanrepair\`

  Deleting this folder is harmless: the app finds the pools again when the drives are connected.
- **Portable AppImage:** create a folder named `BitScanRepair-x86_64.AppImage.config` next to the AppImage, and settings are stored there instead.

## Known limitations

- The Windows version is new and has had little testing on real Windows PCs yet. The app needs OpenGL 2 or newer, so very old graphics cards or virtual machines without graphics drivers may not open the window.
- With only one drive connected, damage is *detected* but can only be repaired once the other drive is back.
- If the same file is edited on both drives while they were apart, the newest version wins and the older one goes to the trash.
- Renaming a folder while the other drive is disconnected is replayed as copy + delete when it returns.
- Symbolic links are skipped.
- V2026-12-17-02 and earlier don't know protected folders or sub-pools. They treat every pool as "protect the whole folder". Don't open a pool that uses these features with one of those versions.
- SMART is checked when you click the button. There are no scheduled checks, background SMART monitoring or notifications yet. Many USB enclosures and memory sticks don't pass SMART data through.
- A folder copied out of a pool with a file manager is a plain folder. The pool doesn't follow it. Make it a pool of its own if you want it protected. Linked to a drive laid out differently, both drives end up with both trees: nothing is deleted, and files that differ at the same path are kept side by side as conflict copies.

## Build from source

You need [Rust](https://rustup.rs) (stable).

```bash
cargo run --release              # desktop app
cargo run --release --bin bsr    # command line
cargo test --test pool           # tests
```

Packages:

| Target | Command | Output |
|---|---|---|
| Linux `.deb` | `packaging/build-deb.sh` | `target/deb/bitscanrepair_<ver>_amd64.deb` |
| Linux AppImage | `packaging/build-appimage.sh` (downloads appimagetool) | `target/BitScanRepair-x86_64.AppImage` |
| Windows `.exe` | `packaging/build-windows.sh` on Linux (needs `gcc-mingw-w64-x86-64`), or `cargo build --release` on Windows | `target/BitScanRepair-<ver>-windows-x64.zip` |

The technical design is described in [DESIGN.md](DESIGN.md).

## Support the project

BitScanRepair is free. If it saved your files, or you just want to see it grow, you can support its development with a donation:

**[☕ Support BitScanRepair](https://ETHLias.gumroad.com/l/bitscanrepair)**

Bug reports and ideas are welcome in the project's Issues.

## License

Copyright (c) 2026 ETHLias.

BitScanRepair is free software, licensed under the [GNU General Public License v3.0](../LICENSE). You may use, share and modify it. If you distribute a modified version, you must share its source code under the same license.
The libraries it is built with are listed with their licenses in `THIRD-PARTY-LICENSES.txt`, included with every download.

BitScanRepair checks and repairs copies of your data. It is not a replacement for a backup: keep an additional copy of anything you can't afford to lose. The software comes without warranty (see the license).
