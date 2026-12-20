# Changelog

All notable changes to BitScanRepair. Versions are named after the release
date: `VYYYY-MM-DD-NN`, where `NN` counts the releases of that day.

## V2026-12-19-03 (2026-12-19)

### Added

- **Resizable columns in the file browser.** Drag the line between two
  column headers to make a column wider or narrower. The widths are kept
  after a restart (separately for each number of "Bit age" columns).
- **Sideways scrolling in the file browser.** When the columns are wider
  than the window, a scroll bar appears under the list (or use
  Shift + mouse wheel).
- **One "Bit age" column for many drives.** With up to three drives
  connected, there is one **Age** column per drive, as before. With more,
  a single **▶ Bit age** column shows the oldest age over all drives
  (hover it for each drive's age). Click its header to open one column
  per drive, and **◀** to close them again. The choice is kept.
- **Chinese, Japanese and Korean text.** File, folder, pool and drive
  names in these scripts were shown as empty boxes. The app now uses a
  CJK font installed on the system (Noto Sans CJK, WenQuanYi or Droid
  Sans Fallback on Linux, Microsoft YaHei or SimHei on Windows). To pick
  another one, set `BITSCANREPAIR_CJK_FONT` to the font file
  (`file.ttc:2` for the third font in a collection).
- **Interface and text size.** Under the pool list: **UI size** scales the
  whole window and **Text** scales only the text. Ctrl + and Ctrl − also
  change the UI size, and Ctrl 0 resets it. Both sizes are kept.

### Fixed

- The pool actions and the pool list now scroll when they do not fit,
  instead of running under the settings at the bottom of the left panel.
- The file browser's toolbar wraps onto a second line in a narrow window.

## V2026-12-19-02 (2026-12-19)

### Fixed

- **Safe after a power loss or an unplugged drive in the middle of a
  replace or repair.** A sync that replaces a file, or a repair, first
  moves the old version to the trash or quarantine and then puts the
  verified new copy in place. If it was cut off between those two steps,
  the next scan read the file as deleted on that drive and moved the
  good copies on the other drives to their trash. Now every scan finishes
  such a copy, or sets it aside, before it compares anything.
- **Leftover temp files are cleaned up.** Copies cut off halfway left
  `name.bsr-tmp` files that were never removed and kept using space on
  the drive. A scan now deletes them when the file itself is intact. It
  moves them to the drive's trash when it cannot tell what they are.

## V2026-12-19-01 (2026-12-19)

### Fixed

- **Faster bit refresh on hard disks.** The new copy of each file is on the
  same disk as the old one. The refresh now reads and writes in 32 MiB
  chunks, and each chunk is written out before the next one is read.
  Before, it went in 1 MiB steps, the head moved between the old file and
  the new copy for almost every MiB, and USB hard disks slowed down to a
  few MB/s. The read-back check also reads in larger pieces, and refreshed
  files no longer fill the system's file cache. Hashes are unchanged.
  SMR drives (most 2.5" portable drives) still slow down during long
  refreshes once their own write cache is full.

## V2026-12-18-01 (2026-12-18)

### Added

- **Bit age of every file on each drive.** One **Age** column per
  connected drive in the file browser shows how long ago each file was
  last written or bit refreshed there. A folder shows its oldest file.
  Ages over 3 years are shown in amber.
- **Bit refresh per drive.** **♻ Refresh…** next to each drive: choose the
  drive, the pool on it (or all pools on that disk) and the folder (whole
  pool, a sub-pool, or the selected files and folders). Select files or
  folders and click **♻ Bit refresh…** (or right-click) to start from
  them. Command line: `bsr refresh` takes a file for `--at`, and `--at`
  several times.
- **Bit refresh only rewrites secured files.** It needs a second drive of
  the pool connected. Each file is checked against its hash first; a
  rotten one is written back from the good copy on the other drive, and
  files that are not secured are left out and listed in the log.
- **Folder sizes in the file browser**: the Size column shows how much
  each folder holds, counting its subfolders, with the number of files on
  hover. It comes from the pool's records, so the drives are not read;
  folders that are not protected show no size.
- **SMART drive health.** A **⚕ SMART** button next to each connected
  drive shows the drive's own health report: health, temperature, hours
  powered on, power cycles, unsafe shutdowns, wear, data written, bad
  sectors and errors. For hard disks and SATA SSDs, **All SMART values**
  lists the drive's full table. It only reads. On Windows it reads the
  drive itself (NVMe health log, ATA SMART, and ATA pass-through for USB
  drives). Windows gives most of these counters only to administrators, so
  **🔑 Read all values** asks for administrator rights once. On Linux the
  system's disk service provides it without admin rights; for USB drives,
  **Read all values** runs smartctl through pkexec. Command line:
  `bsr smart [--admin] FOLDER`.
- **Rename a pool or a drive** with ✏ next to its name. A drive that is not
  connected gets the new names the next time it is. Names are per pool, so
  the same disk can have a different name in another pool. Command line:
  `bsr rename`, `bsr rename-drive`.
- **Several folders at once.** Protect, stop protecting, leave out and
  include again work on all selected folders: select them with Ctrl/Shift
  in the explorer, or use Ctrl+A. **Protect folders…**, **Add folders…**
  and **Open…** accept several folders in one go.
- **Version and license** at the bottom of the window. Click the license
  to read it.
- **Protection buttons above the file list.** Select folders (Ctrl/Shift
  for several) and click **🛡 Protect**, **Stop protecting…**,
  **Leave out…**, **Include again** or **Make sub-pool…**.
- **Last bit refresh kept on each drive.** The date of the last finished
  bit refresh is kept on the drive itself. The bit refresh dialog shows it
  with the age of the drive's oldest data, the activity log notes it, and
  `bsr status` shows it. Before the first bit refresh, ages count from
  when each file was written onto the drive (its creation date there).
  Files the app copies or repairs onto a drive count as freshly written.
  Bit refresh still only runs when you start it.
- **Tray icon shows what is happening.** The icon's badge becomes a green
  ring that fills with the running job's progress (it turns while the
  job's size is still unknown), and a red **!** when a pool has damaged
  files or mirroring is paused. The tooltip says which job runs and how far it is.

### Changed

- **A bit refresh never fills a drive.** It still rewrites one file at a
  time, and now checks the free space before each file: 2% of the drive
  (at least 1 GB, at most 20 GB) always stays free. Files that do not fit
  are skipped and listed in the log; the dialog shows the free space.
- **Free edition: more drives per pool, used in turn.** The limit is now
  2 copies live at the same time (2 drives connected), not 2 drives in the
  pool. Unplug one drive, connect another and click **Link a drive…**: the
  pool keeps all its drives and brings each one up to date when it is
  connected again. A failed drive no longer has to be removed before its
  replacement is linked. Pro keeps 3 or more copies live at the same time.
- **Protecting a folder can be paused.** A **Protect** job now has
  **⏸ Pause** next to **⏹ Stop**, like scans and hash checks. **▶ Resume**
  continues with a scan of that folder; the files already hashed are not
  hashed again. This also works after closing the app or unplugging the drive.
- **“Hash check” is now called “Hash check & repair”**, as it also repairs
  any damaged copy it finds from the healthy one.
- **Job list: drag the divider between the job names and their progress**
  to make the names wider or narrower (double-click it for the default).
  The width is remembered.
- **New app icon**: two drives (the mirrored copies) with a green check
  badge. In the tray, the badge shows a running job or a problem.
- **"Only files not refreshed for N days"** also counts from when a file
  was written onto the drive, so files that arrived recently are not
  rewritten.
- **Left side reorganised.** The selected pool's actions are at the top,
  the list of pools below them. The list of protected folders is gone: the
  file browser shows what is protected, and that is where you change it.
- **Only one copy of the app runs at a time.** Starting it again brings
  the running window to the front. Starting a different version asks
  whether to close the running one and switch. Its running job is paused
  and can be resumed.
- **Resizable job queue and activity log.** Drag the line above each
  one; the sizes are kept. The progress bar of a running job now uses all
  the width up to the buttons.
- **Making a sub-pool of another pool's folder** opens the Join window. The
  activity log explains step by step how to join a pool. The same steps are
  shown whenever a folder is blocked by a pool inside it.
- Joining a pool reads its newest layout from all its connected drives,
  not only from the first one.

### Fixed

- **The app seemed to hang after creating a pool or linking a drive** on a
  folder with many subfolders (for example a Unity project on a USB hard
  disk): jobs stayed at “0 items” and buttons did nothing for minutes.
  Live monitoring is now set up in the background, and kept as it is when
  the pool reopens on the same drives.
- **Linux: the app closed when a folder dialog opened** (New pool…, Open…,
  Link a drive…, Add files…). The dialogs now work.
- Some symbols showed as empty boxes (the SMART button, sub-pools in the
  pool list, “Left out” and “Partly protected” in the file list).
- **Drives shown as disconnected while a job ran.** Protecting a folder, or
  any change of the pool tree while a scan or hash job was running, made
  the pool look like it had no drive connected, with an empty explorer,
  until the job finished.

## V2026-12-17-03 (2026-12-17)

### Added

- **Protect folders one by one, and sub-pools.** A pool can protect its
  whole folder or only the folders you choose, so you can start small and
  hash more over time. Folders can be added, removed or left out at any
  time. Their files are never touched by that. A **sub-pool** is a named
  folder inside a pool, shown as a tree. Hash check, bit refresh and scan &
  sync can focus on one sub-pool. A folder belongs to the nearest pool above
  it, and one set of records is kept at the top, so nothing is synced twice.
  Command line: `bsr tree`, `protect`, `unprotect`, `leave-out`, `include`,
  `subpool`, `join`, `create --chosen`, and `--at` for sync, verify and
  refresh.
- **Join a pool into a bigger one.** A pool found inside another pool
  becomes a sub-pool of it. Its hashes are taken over (nothing is hashed
  again, and an unfinished scan continues), and its trash and quarantine
  move along. Its copy on the other drive is joined too, also later when
  that drive is plugged in.

### Changed

- **Adding files writes every drive at the same time.** Dropped or added
  files used to be copied to the first drive and then, from there, to the
  other drive, one after the other. Now each connected drive writes its own
  copy at the same time, checked against the same hash. If one drive fails,
  the others still get the file, and the next sync copies it to that drive.
  With one drive connected, this is a plain copy.
- **Syncing copies to every drive at the same time.** Each drive that needs
  files gets its own copy threads, like hashing already reads all drives at
  once.
- **See the files in the trash and quarantine.** The "Trash & quarantine"
  window now lists them: where each file was, when it was put there, on
  which drive, with a search box and a button to show it in the file
  manager. A "♻ Trash & quarantine" button above the file list opens it.
- **Removing a drive or a pool now asks you to type its name.** The
  "Remove drive" and "Remove pool" buttons stay disabled until the name is
  typed, and the dialog explains what stops: the pool loses that copy, or
  the pool is no longer synced and checked.
- **Removing the Pro license and discarding a paused job now ask first.**
  Both used to happen on a single click.

### Fixed

- **A pool inside another pool had its data copied as normal files.** The
  inner pool's `.bitscanrepair` folder was mirrored to the outer pool's
  other drive. That made a second folder that claimed to be the same pool
  drive, and both pools synced and repaired the same files. Now a pool
  inside a pool is fenced off until you join it or leave it out. A
  `.bitscanrepair` folder is never mirrored at any depth, and a pool can no
  longer be created or linked inside another pool's folder.

- **Renaming a file or folder by changing only capital letters could move it
  to the trash on both drives.** On drives that ignore capitals (Windows,
  exFAT, FAT, NTFS), renaming "IMG.jpg" to "img.jpg" made the next syncs copy
  the file over itself and then trash it, first on the other drive and then
  on the renamed one. Nothing was deleted outright: look in
  `.bitscanrepair/trash` on each drive. Such renames are now repeated on the
  other drives.
- **Two files whose names differ only in capitals could overwrite each
  other.** When a drive holding both "a.txt" and "A.txt" was mirrored to a
  drive that ignores capitals, one replaced the other there, and the next
  sync moved it to the trash on the first drive as well. Now both are left
  as they are and the clash is shown as a problem.
- **A file that could not be opened was reported as damaged.** A copy locked
  by another program, or not readable for lack of permission, counted as
  damaged: it was rewritten from the other copy (the original kept in
  quarantine), or reported as "damaged in every copy". It is now left
  unchecked and checked again next time.

## V2026-12-17-02 (2026-12-17)

### Fixed

- **Windows: hash check reported healthy files as damaged.** Almost every
  file whose size is not a multiple of 4 KiB (photos, documents, most files)
  was listed as "damaged in every copy". The uncached read asked Windows for
  more data after the end of the file, which Windows refuses (error 87), and
  that was counted as an unreadable block. Nothing was changed on the drives;
  run the hash check again to clear the false problems. Uncached reads now
  stop at the end of the file, and a block that fails an uncached read is
  read once more the normal way before it is called unreadable.
- **Windows: the window froze when closed.** Closing the window (to the tray
  or to exit) left it on screen, not responding, until the app finished
  exiting or was opened again from the tray. The window is now hidden at once.

## V2026-12-17-01 (2026-12-17)

### Added

- **Jobs.** Creating or linking a pool, scan & sync, hash check, bit refresh and
  restore each run as a job in the new Jobs list, with their own progress bar.
  One job runs per pool at a time, others wait in line; different pools run at
  the same time.
- **Pause and resume.** A job can be paused or stopped at any time. A paused
  job stays in the list, also after closing the app or unplugging the drives,
  and offers Resume, Restart or Discard once a drive of the pool is connected
  again. Nothing continues on its own.
  - A paused scan keeps the hashes it already computed (in
    `.bitscanrepair/hashcache.jsonl` on each drive) and only hashes the rest.
  - A paused hash check skips the files it already checked.
- **Job log.** Every job writes a log of what it did, file by file, to
  `.bitscanrepair/jobs/` on the pool's drives. Open it with 📜 Log; it updates
  live. The log window can be resized, moved and collapsed.
- **Trash & quarantine window.** Shows, per drive, how much is in the trash
  (replaced and deleted files) and the quarantine (damaged copies), opens the
  folders and empties them after a confirmation.
- **Faster on several drives.** All drives of a pool are read at the same time.
  New setting "Files read at once per drive" (1–2 for hard disks, 4–8 for SSDs).
- Version number in the window, in `bsr version` and in the Windows file
  properties.

### Changed

- **The trash and quarantine are no longer emptied after 30 days.** Nothing is
  ever deleted automatically; you empty them yourself.
- The progress bar shows one steady line per phase (percent, amount done,
  speed, time left) instead of switching between "Scanning" and file names.
- The window stays responsive while jobs run, and buttons are no longer greyed
  out during a job.
- Drive detection only runs when a drive is plugged in or removed (and every
  2 minutes), instead of every 4 seconds.
- Closing the app pauses running jobs safely; they can be resumed next time.

### Fixed

- A drive unplugged during a scan could look empty, and its files could then
  be marked as deleted on the other drives. The job now stops with "drive was
  disconnected" and can be resumed.
- On a drive whose first scan never finished, files that differ from the pool
  could replace the pool's version. They are now kept as conflict copies, the
  same as when linking a drive.
- Stopping "Create pool" threw away all hashing done so far.
- The progress bar text flickered while scanning.

## 0.1.0 (2026-12-16)

- First public build: mirrored pools on two drives, BLAKE3 whole-file and
  1 MiB block hashes, hash check with block-level repair, bit refresh, live
  monitoring, trash and quarantine, GUI and `bsr` command line.
