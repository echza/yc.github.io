# Sectora

Disk imaging, backup, recovery and cloning for Linux, written in Rust with a GTK 4 / libadwaita app.
It covers the core of what Acronis True Image, Macrium Reflect, AOMEI Backupper and Clonezilla
advertise, without an account or a subscription.

> **Young software.** It has been tested on virtual disks and in virtual machines, not on a range of real
> hardware. Try a restore onto a spare drive before you rely on it, and keep a second backup.

## Features

| Advertised by commercial tools | In Sectora |
| --- | --- |
| Full disk and partition images | Copies used blocks only for ext2/3/4, NTFS, FAT, XFS, btrfs; anything else is copied whole. Optional sector-by-sector |
| Back up a running system | Copies while mounted, then freezes each filesystem briefly and re-reads what changed. A watchdog always unfreezes |
| Full, incremental, differential | Any version can be deleted without breaking others |
| Compression, encryption | zstd; AES-256-GCM with an Argon2id-protected key; deduplication |
| File and folder backup | Exclusions, permissions, ACLs/xattrs, hard links, sparse files |
| Scheduling | Daily, weekly, monthly, or when a USB drive is connected (systemd; the drive is mounted if the desktop has not done so); hooks before and after |
| Retention | Newest/daily/weekly/monthly/yearly, age; pinned versions |
| Verification | Checks every block; can run after each backup |
| Restore to a smaller or larger drive | Shrinks ext, NTFS, btrfs; grows those and XFS |
| Rapid delta restore/clone | Writes only blocks that differ |
| Universal Restore / ReDeploy | Rebuilds initramfs and boot loader of a restored Linux system for other hardware |
| Disk cloning | Direct, with resizing |
| Rescue media | Bootable ISO/USB (BIOS and UEFI) made from the installed kernel, with a text menu |
| Browse images, instant VM boot | Read-only mount; start an image in QEMU with changes discarded |
| Export to virtual disks | raw, qcow2, VHDX, VMDK, VDI |
| Ransomware protection | Suspends programs that mass-encrypt watched folders; backup files can be made immutable |
| Off-site copy (3-2-1) | Folder, SSH (rsync) or any rclone cloud remote. Refuses a destination that holds anything but an earlier copy of the same vault |
| Folder sync, archive old files, drive erase, drive health | Included |
| Notifications | Desktop, e-mail, webhook |

### Not included

- Antivirus, web filtering and vulnerability scanning
- A hosted cloud, web dashboard or remote management (rclone reaches your own cloud storage)
- Phone, Microsoft 365 and Google Workspace backup
- Try&Decide, Secure Zone and blockchain notarisation
- Changed-block tracking: an incremental image stores only changes but still reads all used blocks
- LVM snapshots; LUKS and LVM volumes are copied as whole, unresizable partitions
- Repairing the start-up files of a restored Windows system
- A Windows or macOS version

## Install

Debian/Ubuntu 24.04 or newer (GTK 4.12, libadwaita 1.5, a current stable Rust):

```sh
sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev \
  fdisk util-linux e2fsprogs ntfs-3g btrfs-progs xfsprogs dosfstools fuse3 pkexec
# Optional: drive health, export and VM boot, rescue ISO, off-site copies
sudo apt install smartmontools qemu-utils qemu-system-x86 ovmf \
  grub-pc-bin grub-efi-amd64-bin xorriso mtools busybox-static cpio rsync rclone
make
sudo make install        # PREFIX=/usr/local by default
```

Start **Sectora** from the menu. The app runs as your user; a helper started through polkit touches the disks.
To watch folders for ransomware permanently: `sudo systemctl enable --now sectora-guard`
(choose the folders with `systemctl edit sectora-guard`).

## Command line

```sh
sudo sectora disks
sudo sectora init /mnt/backup/vault --encrypt
sudo sectora backup-disk /dev/nvme0n1 --vault /mnt/backup/vault --verify
sudo sectora versions /mnt/backup/vault
sudo sectora mount /mnt/backup/vault latest /mnt/look
sudo sectora restore-disk /mnt/backup/vault latest /dev/sdX --fit proportional
sudo sectora rescue-media rescue.iso
```

`sectora help <command>` explains every option. **Without the vault password an encrypted vault cannot be
recovered by anyone.** Scheduled plans keep it in a file only root can read.

## Restore a computer that no longer starts

1. Make the rescue disk *before* you need it and start it once to check that it works.
2. Boot it and choose “Restore a disk”; it finds vaults on connected drives.
3. Choose Universal Restore if the hardware is different.

The rescue kernel is unsigned as a boot chain, so Secure Boot has to be switched off for it.

## Development

`core` is the engine, `cli` the `sectora` program and helper, `gui` the app.

```sh
make check               # unit tests
sudo make integration    # images, resizes, restores and clones on temporary loop devices
```

## Research

Feature list compiled in 2026 from search summaries of the vendors' pages and from reviews and forums:
[Acronis features](https://www.acronis.com/en-us/products/true-image/features/),
[Macrium comparison](https://kbx.macrium.com/macrium-reflect-x/macrium-reflect-feature-comparison),
[AOMEI features](https://ubackup.com/features/),
[PCWorld](https://www.pcworld.com/article/393356),
[AskWoody on Linux backup programs](https://askwoody.com/forums/topic/backup-program-for-linux),
[Rescuezilla](https://www.ghacks.net/2022/08/08/rescuezilla-open-source-backup-restore-and-recovery-environment/),
[Clonezilla](https://en.wikipedia.org/wiki/Clonezilla).
Not affiliated with any of them; product names belong to their owners.
