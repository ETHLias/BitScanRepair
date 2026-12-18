# BitScanRepair

Keeps **two copies of your files on two drives** and makes sure both stay healthy.

Hard drives slowly lose data as they age ("bit rot"), and backups happily copy the damage. BitScanRepair:

- **detects** damage: every file is hashed
- **repairs** damaged files from the healthy copy on the other drive
- **verifies** every copy by reading it back from disk
- **refreshes** the stored bits on aging drives, drive by drive
- **mirrors** changes between the two drives live

Free and open source, for **Windows 10/11** and **Linux**.

## What you get

- **🔍 Hash check & repair**: reads every copy, compares it with its hash and repairs damage block by block from the good copy. It runs as a job you can pause and resume.
- **♻ Bit refresh per drive**: click **♻ Refresh…** next to a drive and choose the pool and folder, or select files and folders. Only secured files are rewritten, with a second drive connected as the reference: a file found rotten is written back from its good copy. It works one file at a time and always leaves free space on the drive.
- **Bit age on each drive**: the file browser has one **Age** column per drive. It shows how long ago each file was written or refreshed there, and folders show their oldest file.
- **⚕ SMART drive health**: temperature, hours powered on, wear, bad sectors and errors, read only.
- **Pools and sub-pools**: protect a whole folder or only the folders you choose, and give sub-folders their own name so jobs can focus on them.
- **More drives, in turn**: 2 drives are live at the same time. A pool can have more, used in turn (for example one at home and one at the office). Each one is brought up to date when it is connected.
- **Nothing is ever deleted outright**: replaced, deleted and damaged files go to **Trash & quarantine** on each drive until you empty it yourself.

## Download

From the [Releases](../../releases) page:

- **Windows:** `BitScanRepair-<version>.exe` (a single file: download and run it), or `BitScanRepair-<version>-windows-x64.zip` (unzip, run `BitScanRepair.exe`)
- **Linux:** `BitScanRepair-<version>-x86_64.AppImage` (make it executable, then run it) or the `.deb`

Each release lists its `SHA256SUMS`.

## Quick start

1. **New pool…**: pick the folder to protect.
2. **Link a drive…**: pick a folder on a second drive.
3. Run a **🔍 Hash check & repair** now and then. On hard disks, use **♻ Refresh…** next to each drive every 1–3 years: watch its **Age** column.

📖 Full guide (features, safety rules, command line, building): **[docs/GUIDE.md](docs/GUIDE.md)**

## Support

BitScanRepair is free. If it helps you, you can **[support it with a donation ☕](https://ETHLias.gumroad.com/l/bitscanrepair)**.

## License & Disclaimer

Coded using Claude Opus 5.5.

Copyright (c) 2026 ETHLias · [GPL-3.0](LICENSE) · Not a replacement for a backup.

## Versions

Releases are named after their date, `VYYYY-MM-DD-NN` (e.g. `V2026-12-18-01`).
What changed in each one is in [CHANGELOG.md](CHANGELOG.md).


