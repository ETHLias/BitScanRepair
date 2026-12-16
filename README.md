# BitScanRepair

Keeps **two copies of your files on two drives** and makes sure both stay healthy.

Hard drives slowly lose data as they age ("bit rot"), and backups happily copy the damage. BitScanRepair:

- **detects** damage: every file is hashed
- **repairs** damaged files from the healthy copy on the other drive
- **verifies** every copy by reading it back from disk
- **refreshes** the stored bits on aging drives
- **mirrors** changes between the two drives live

Free and open source, for **Windows 10/11** and **Linux**.

## Download

From the [Releases](../../releases) page:

- **Linux:** `BitScanRepair-x86_64.AppImage` (make it executable, then run it) or the `.deb`
- **Windows:** `BitScanRepair-<version>-windows-x64.zip` (unzip, run `BitScanRepair.exe`)

## Quick start

1. **New pool…**: pick the folder to protect.
2. **Link a drive…**: pick a folder on a second drive.
3. Run a **🔍 Hash check** now and then, and a **♻ Bit refresh** every 1–3 years on hard disks.

Nothing is ever deleted outright: replaced, deleted and damaged files are kept until you empty the trash yourself.

📖 Full guide (features, safety rules, command line, building): **[docs/GUIDE.md](docs/GUIDE.md)**

## Disclaimer

Coded using Claude Opus 5.5.

## License

Copyright (c) 2026 ETHLias · [GPL-3.0](LICENSE) · Not a replacement for a backup.

