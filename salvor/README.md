# Salvor

Recovers deleted and formatted files on Linux. GTK 4 / libadwaita application
and command line tool, written in Rust. The disk being searched is only ever
opened for reading.

It works like PhotoRec at heart, finding files by their content without needing
a file system, and adds what PhotoRec leaves out: names, folders, dates, a
preview and an honest estimate of what is still intact.

## What it does

| | |
|---|---|
| **Quick scan** | Deleted files from NTFS, FAT12/16/32, exFAT, ext2/3/4, XFS and btrfs metadata, with name, folder and date. ext4 files are restored through the journal, btrfs files through older versions of its trees. HFS+ is read too, but keeps little about deleted files. |
| **Deep scan** | Reads every sector: files by signature, plus folders and file records left behind by a format or a lost partition. |
| **Formatted disks** | Old MFT records, FAT/exFAT folders, ext and XFS inodes, btrfs trees, HFS+ catalogues and backup boot sectors are found again and used, even after changing the file system type. |
| **Compression** | Files compressed by NTFS or btrfs (zlib, LZO, zstd) are unpacked for checking, preview and saving. |
| **Fragmented files** | Pictures (JPEG, PNG) and ZIP based files (also Office documents) are put together again when no record of their pieces is left. |
| **File formats** | About 60 parsers (pictures and camera RAW, video, audio, office, archives, databases, programs, fonts). Each follows the format's structure to the real end of the file. |
| **Own signatures** | `~/.config/salvor/signatures.sig`, in `photorec.sig` syntax with optional `footer=` and `max=`. |
| **Recovery chance** | Based on checking the content and whether the space was reused, with the reason shown. |
| **Preview** | Pictures, text, hex; "Open a Copy" uses a RAM-backed temporary file. |
| **Useful names** | Files without a name get the EXIF or video date, or artist and title. |
| **Failing disks** | Unreadable sectors are skipped and reported. Disks can be copied to an image first (easy areas first, then single sectors). |
| **Long scans** | Pause, stop, continue later, save as session; results are usable while the scan runs. |
| **Saving** | By original folder, type or date; duplicates skipped; CSV report with SHA-256. Refuses to write to the disk being recovered. |
| **Languages** | English and Turkish. |
| **No root window** | Access to disks goes through UDisks and the system's password dialog. |

There is no size limit, account or network access.

## Build

Needs Rust 1.92 or newer, GTK 4.12 and libadwaita 1.5 (Ubuntu 24.04, Fedora 40, Debian 13).

```sh
sudo apt install libgtk-4-dev libadwaita-1-dev build-essential   # Debian, Ubuntu
make
sudo make install
```

`make deb` builds a package instead (needs `dpkg-dev`); install it with
`sudo apt install ./target/salvor_*.deb`.

## Command line

```sh
salvor-cli devices
sudo salvor-cli image /dev/sdb /mnt/other/sdb.img         # failing disk: copy first
salvor-cli scan /mnt/other/sdb.img --session sdb.salvor   # add --quick for metadata only
salvor-cli list sdb.salvor --name holiday --min-chance medium
salvor-cli recover sdb.salvor /mnt/other/found --only pictures,videos
```

Ctrl+C stops a scan and, with `--session`, saves it; the same command with
`--resume` continues there.

## What it cannot do

* Bring back data that was overwritten, or that an SSD discarded (TRIM). Such
  files are listed as "Overwritten".
* Put together every fragmented file whose metadata is gone. It works for PNG,
  for baseline JPEG in two pieces (more pieces only sometimes), and for ZIP based
  files with one break per packed file. Rejoined JPEGs are rated "Medium" because
  data of a similar photo can fit by accident: look at them. Of other types, such
  as videos, the intact beginning is offered as a damaged file.
* Read names from APFS (current Macs); files there are found by content only. On
  HFS+, names of deleted files are found only where old catalogue nodes survive.
* Read btrfs or XFS spread over several disks with striping, or names of
  deleted files that were already overwritten by later metadata.
* Decrypt files encrypted by Windows (EFS), unlock BitLocker or
  LUKS (unlock first, then scan the opened device), or assemble RAID arrays.
* Restore names of top-level folders after formatting over the same file system
  type: they were stored in the area the format rewrites.

## Tests

`make check` runs unit, fuzz and resume tests. `sudo make e2e` creates real file
systems, deletes or formats them, and compares every recovered file with the
original by checksum. `tests/e2e.py --photorec` shows PhotoRec's result next to it.

## Layout

* `crates/core`: engine (`scan.rs` is the entry point, `formats.rs` the file
  formats, `fs/` the file systems)
* `crates/cli`: `salvor-cli`
* `crates/gtk`: `salvor`
* `po/`: translations. `SALVOR_POT=1 cargo test --test translations -- --nocapture`
  prints all texts; add a new file to `LANGUAGES` in `crates/core/src/i18n.rs`.

License: GPL-3.0-or-later. Written from scratch; no PhotoRec code is included.
