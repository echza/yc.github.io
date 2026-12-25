# coreboot on the ASUS K56CM: starting notes

Status: **research only. Nothing here can be flashed, and none of it has run on a
K56CM.** The facts come from ASUS's `K56CMAS.209` (BIOS 209, 2012-11-19). No ASUS
code or data files are included. "(?)" marks an inference.

## Found in the BIOS

| Item | Value |
|---|---|
| Platform | Ivy/Sandy Bridge, 7-series PCH; `GPIOBASE` 0x500, `PMBASE` 0x400 |
| BIOS region | top 6 MiB below 4 GiB; the whole chip is probably 8 MiB (?) |
| Embedded controller | ITE (8051 core), ACPI ports 0x62/0x66, GPE 0x19; lid is read through the EC |
| Discrete GPU | NVIDIA 10de:0de3 option ROM present; `PEG0` |
| dGPU control | GPIO54 low = powered, GPIO17 = power good, GPIO50 low = held in reset |
| LAN | Realtek 10ec:8168 option ROM; ACPI puts it on root port 4 (1c.3) |
| WLAN | ACPI puts it on root port 2 (1c.1) |
| Display | VBT version 165, LVDS panel type 2; analog CRT and HDMI outputs |
| Audio | Realtek; the BIOS has pin tables for many boards, so read yours from Linux |

Not found: any built-in RAM timing data (SPD), so soldered memory, if this board has
any, needs `inteltool` output.

`gpio.c` holds the 20 pins that the BIOS sets from its table at 0xfffa4e50. It
omits every other pin, which in this format means "native", so it is for
cross-checking `autoport` output and is not usable alone.

## The embedded controller firmware shares the flash chip

The first 64 KiB of the BIOS region (0xffa00000-0xffa0ffff) is the controller's own
program: it has ITE's flash signature at 0x40 and is 8051 code. The controller
handles the keyboard, battery, charging, fan and probably power-on (?).

**Erasing or overwriting that block will probably leave the laptop unable to power
on**, and coreboot does not provide a replacement. A port must keep it in place, and
coreboot's own area (`CBFS_SIZE`) must stay clear of it. Keep 0xffa30000-0xffa3ffff
too: ASUS's updater preserves it, so it probably holds per-machine data (?).

## Next: collect data on the laptop

In Linux on the K56CM, with git, gcc, make, Go, pciutils, dmidecode, acpica-tools,
and the zlib and libpci development files installed:

    git clone --depth 1 https://github.com/coreboot/coreboot
    cd coreboot
    for t in ectool inteltool superiotool; do make -C util/$t; done
    cd util/autoport && go build
    sudo ./autoport --input_log=logs --make_logs --coreboot_dir=../..

It does not write to the flash chip, but probing can hang the machine: save your work,
and answer "no" to the graphics register question if it hangs. If register access is
refused, turn off Secure Boot and boot once with `iomem=relaxed`. The logs contain
serial numbers and the UUID, so do not publish them unedited.

## After that

1. Read the whole chip with an external 3.3 V programmer, at least twice, until the
   copies match. Keep copies off the laptop.
2. Merge the `autoport` result with `gpio.c`; extract the VBT and NVIDIA option ROM
   from your own dump.
3. Write EC support (battery, lid, hotkeys, fan) from the ACPI tables.
4. Build with a console, write only coreboot's part of the BIOS region, test, repeat.
5. Libreboot would only follow once coreboot itself supports the board.
