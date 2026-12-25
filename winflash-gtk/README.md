# winflash-gtk

A GTK 4 / Rust reimplementation of ASUS WinFlash 2.41.1, the Windows BIOS
updater for ASUS notebooks of about 2008–2013. It was written from an analysis
of the original program ([REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md)) and
contains none of ASUS's code, artwork or translations.

> **Warning: flashing has never been tried on a real ASUS computer.** A wrong
> BIOS write can leave a computer unable to start, repairable only with an
> external programmer. If your BIOS setup has *ASUS EZ Flash*, use that instead.

## Build

    sudo apt install libgtk-4-dev build-essential    # GTK 4.10 or later
    cargo build --release
    cargo test

## Use

    winflash-gtk K53SV.310                  # show what is in a file
    winflash-gtk --inspect K53SV.310        # the same, as text

    winflash-gtk --write-samples /tmp/s     # try the whole procedure safely
    winflash-gtk --simulate /tmp/s/update.bin

Firmware is only touched with `--hardware`, which needs the kernel module:

    make -C kmod && sudo insmod kmod/bsitf.ko
    sudo ./target/release/winflash-gtk --hardware --inspect K53SV.310
    sudo -E ./target/release/winflash-gtk --hardware --backup-dir ~/bios K53SV.310

The second command runs every check but does not flash. It does put the firmware
into flash mode for a moment. With Secure Boot the module must be signed, and it
refuses to work when the kernel is locked down.

`--help` lists the original's switches (`/NODATE`, `/FORCE`, ...). For other
languages, pass your own copy of the original file: `--ini WinFlash.ini`.

## Differences from the original

Safer:
- the installed BIOS is saved and read back before anything is erased;
- a failed ROM read stops the update (it was ignored);
- images larger than the ROM, or with tables pointing outside it, are refused;
- an unknown model never counts as a match;
- two-digit years sort correctly against four-digit ones;
- the kernel driver limits which addresses and methods can be used.

Left out:
- Intel Anti-Theft timer check through `tdtclientsdk.dll` (the firmware's own
  report of it is still honoured);
- terminating `USBChargerPlus.exe`;
- the fallback of the recovery copy to `C:\`.
