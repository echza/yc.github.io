# How WinFlash 2.41.1 works

Source: `WinFlash_Win8_64_Z2411.zip` (`409.msi`, built 2012-03-20). Addresses are
in `WinFlash.exe`, a 32-bit MFC program. Items marked (?) are inferences.

| File | Purpose |
|---|---|
| `WinFlash.exe` | everything of interest |
| `bsitf64.sys`, `bsitf.sys` | physical memory helper driver |
| `pwr.dll` | saves, disables and restores power-plan timeouts |
| `tdtclientsdk.dll` | Intel Anti-Theft timer |
| `WinFlash.ini` | translations, UTF-16 |

## Drivers

`\\.\bsitf`:

| IOCTL | Input | Effect |
|---|---|---|
| `0x222804` | `u32 phys, u32 len` | copies physical memory behind the header; **no address check** |
| `0x222808` | `u32 size` | allocates contiguous memory below 4 GiB, returns user pointer and physical address |

`\\.\ATKACPI` (ATK0100, not in the package), IOCTL `0x222404`: input is argument
count, method, then an ACPI argument; output is an `ACPI_EVAL_OUTPUT_BUFFER`. The
method numbers share a namespace with Linux `asus-wmi` (`SFUN` is in its header),
so the port calls them through WMI GUID `97845ED0-4E6D-11DE-8A39-0800200C9A66` (?).

## Firmware methods

All data passes through one 4 KiB page.

| Method | Argument | Meaning |
|---|---|---|
| `SFUN` | – | feature bits; `0x20` = flashing supported |
| `ECSR` | 1 / 2 | query reset behaviour (bit 0: special reset, no progress bars; bit 1: power off) / arm it |
| `FLSH` | 0 / 1 / 2 | enter / leave flash mode / commit (`EXTF` >= 0x20 only) |
| `FINI` | physical address of page | submit request, receive ROM information |
| `FERS` | bit 0: also boot block, bit 15: `/NODEFAULT`; 2 = poll | erase; 0 = finished. Limit 5000 x 10 ms |
| `FWRI` | ROM address | write the page; returns bytes written |
| `FWRP` | – | bytes written so far; three polls without progress = failure |
| `FCPW` / `FCPP` | offset / – | upload signed capsule / verify it (0 = good) |
| `FREC` | 0; `0x8000`, 1 | EC firmware: query; set offset, write page |
| `FIME` | 0; 4, 1, `0x8001`; `0x8000`, 2, `0x8002`; 5 | ME region: query; prepare, erase, poll; offset, write, poll; finish |

The `FIME` query returns `"ME", before:u8, after:u8, size:u32, skip:u8` and the
`FREC` query `"EC", size:u32, skip:u8`. Those parts follow the image in the file.

### FINI

Request: 32-byte `_FT_` header (size `0x20` at +4, version fields, `/NOVENDER` at
+0x12), then `____` for a plain file or a complete `_BS_` header.

Newer firmware answers with `_$$_` at +0x20: 0 accepted, 1 unknown ROM, 2
unsupported, bits `0x0c` power, bit `0x40` Anti-Theft, anything else "not for this
machine". Older firmware returns 1 when it accepts. In both cases the page then
holds a size code at +0 (`n << 17`, or `0xff` with a `u32` at +0x100) and the chip
name at +1.

## File formats

**Capsule**: GUID `4A3CA68B-7723-48FB-803D-578CC1FEC44D`; image offset is the `u16`
at +0x1c. The size check (multiple of 16 KiB) applies to what follows.

**`_BS_` container**, several images in one file. Header fields:

| Offset | | Offset | |
|---|---|---|---|
| +0x06 | header size | +0x28 | checksum block length |
| +0x08 | data offset | +0x2c | signature offset - 0xf0000 |
| +0x0a | data size (`u32`) | +0x30 | signature |
| +0x10 | >= 0x44 | +0x34 | module chain head |
| +0x20 | XOR key | +0x38 | sum of module checksums |
| +0x24 | checksum block offset | +0x3c | 8 module IDs to skip |

Each dword *i* is XORed with the key rotated by *i* mod 32, left if the key's top
bit is set, else right (`40E556`, `40E58F`).

**Tables in the image.** The byte at +7 of the `EXTF` structure in segment F000
selects the layout. Regions are `u32 address, u32 length`, with the ROM ending at
4 GiB.

- `EXTF` >= 0x20 (`4072A0`): `BIOSINFO`, version at +8 (>= 0x20: only capsules are
  accepted), string offsets for version +0x0a, date +0x0c, model +0x10, boot block
  +0x20, count and regions to preserve +0x28, then count and regions not verified.
- otherwise: `BIOSINFO` (`4067CC`) or `*BBSS*` (`40691A`) for version and date, and
  `MyBB` in the last 64 KiB for the rest (`406648`, `406B24`).

## Procedure

1. `SFUN`, `ECSR(1)`, `FLSH(0)`, `FINI`; read `EXTF`, `FIME(0)`, `FREC(0)`.
2. Compare model (`/FORCE` overrides) and date (`/NODATE` or `/FORCE`); upload and
   verify the capsule if there is one.
3. Copy the preserved regions from the installed ROM into the image. Skip the boot
   block if it is unchanged (`4037F6`).
4. Erase, write boot block, write the rest upwards, EC, ME, verify (`403C4B`,
   `403F2E`, `404621`). Up to five attempts.
   The UEFI variable store is normally *not verified* but also not *preserved*, so
   BIOS settings and boot entries are probably reset by an update (?).
5. `FLSH(2)` if extended, `FLSH(1)`, `ECSR(2)` if bit 0 was set; copy the file to
   `EFI\ASUS\<model>.BIN` on the EFI partition; restart.

## What was checked, and how

- Engine, parsers, error paths: unit tests against a simulated machine.
- Kernel module and `--hardware` checks: QEMU with Ubuntu's 6.8 kernel, an SSDT
  imitating the WMI device, and a ROM dump in pflash. Erase and write calls were
  not exercised there.
- Capsule and extended table: the ASUS file `K56CMAS.209`. Its boot block address
  matches a UEFI firmware volume, its "not verified" list covers the UEFI variable
  store, and a complete simulated update with it succeeds.
- Not checked: any real ASUS computer; the legacy tables and `_BS_` container
  against real files; negotiating a `_BS_` container
  with firmware; the EC and ME paths.
