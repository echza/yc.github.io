//! Makes a restored Linux system start on different hardware.
use crate::backup::mountpoint;
use crate::device::{self, Mounted};
use crate::layout::DiskLayout;
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

struct Found {
    dev: PathBuf,
    opts: &'static str,
    name: String,
}

fn find_root(disk: &Path, l: &DiskLayout) -> Result<Found> {
    let (_s, m) = mountpoint("probe")?;
    for p in l.parts.iter().filter(|p| matches!(p.fs.as_str(), "ext2" | "ext3" | "ext4" | "xfs" | "btrfs")) {
        let dev = device::part_path(disk, p.number);
        let tries: &[&'static str] = if p.fs == "btrfs" { &["rw,subvol=@", "rw,subvol=root", "rw"] } else { &["rw"] };
        for o in tries {
            let Ok(_g) = Mounted::new(&dev, &m, o) else { continue };
            if m.join("etc/fstab").exists() && (m.join("etc/os-release").exists() || m.join("usr/lib/os-release").exists()) {
                let t = std::fs::read_to_string(m.join("usr/lib/os-release")).or_else(|_| std::fs::read_to_string(m.join("etc/os-release")))?;
                let name = t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).unwrap_or("Linux").trim_matches('"').to_string();
                return Ok(Found { dev, opts: o, name });
            }
        }
    }
    bail!("no Linux system found on {} (Windows adapts by itself on first start; encrypted or LVM systems have to be opened first)", disk.display())
}

/// Finds which partition of this disk an fstab source means.
fn resolve(spec: &str, disk: &Path, l: &DiskLayout) -> Option<PathBuf> {
    for p in &l.parts {
        let d = device::part_path(disk, p.number);
        let id = |tag: &str| run("blkid", &["-p", "-o", "value", "-s", tag, &d.to_string_lossy()]).unwrap_or_default().trim().to_string();
        let hit = if let Some(u) = spec.strip_prefix("UUID=") {
            id("UUID").eq_ignore_ascii_case(u.trim_matches('"'))
        } else if let Some(u) = spec.strip_prefix("LABEL=") {
            id("LABEL") == u.trim_matches('"')
        } else if let Some(u) = spec.strip_prefix("PARTUUID=") {
            p.uuid.eq_ignore_ascii_case(u.trim_matches('"'))
        } else if let Some(u) = spec.strip_prefix("/dev/disk/by-uuid/") {
            id("UUID").eq_ignore_ascii_case(u)
        } else {
            false
        };
        if hit {
            return Some(d);
        }
    }
    None
}

pub fn adapt(disk: &Path, ctl: &Ctl) -> Result<String> {
    if !is_root() {
        bail!("administrator rights are required");
    }
    device::ensure_writable_target(disk, None)?;
    if !device::is_block(disk) {
        bail!("{} is not a disk", disk.display());
    }
    ctl.begin("Looking for an operating system", 0);
    let l = DiskLayout::read(disk)?;
    let sys = find_root(disk, &l)?;
    ctl.info(format!("Found {}", sys.name));
    let (_s, m) = mountpoint("universal")?;
    let mut held = vec![Mounted::new(&sys.dev, &m, sys.opts)?];
    let fstab = std::fs::read_to_string(m.join("etc/fstab"))?;
    let mut mounts: Vec<(String, String)> = fstab
        .lines()
        .map(|l| l.split_whitespace().map(String::from).collect::<Vec<_>>())
        .filter(|f| f.len() >= 4 && !f[0].starts_with('#') && ["/boot", "/boot/efi", "/efi", "/usr", "/var"].contains(&f[1].as_str()))
        .map(|f| (f[1].clone(), f[0].clone()))
        .collect();
    mounts.sort();
    for (at, spec) in mounts {
        match resolve(&spec, disk, &l) {
            Some(d) => {
                let opts = if at.starts_with("/boot") || at == "/efi" || !sys.opts.contains("subvol") { "rw" } else { continue };
                held.push(Mounted::new(&d, &m.join(&at[1..]), opts).with_context(|| format!("mounting {at}"))?);
            }
            None => ctl.warn(format!("{at} ({spec}) is not on this disk")),
        }
    }
    for d in ["dev", "proc", "sys", "run"] {
        let t = m.join(d);
        run("mount", &["--rbind", "--make-rslave", &format!("/{d}"), &t.to_string_lossy()])?;
        held.push(Mounted(t));
    }
    // Without udev (rescue disk) these links are missing, and GRUB would then refer to
    // the root partition by a device name that changes between computers.
    for p in &l.parts {
        let d = device::part_path(disk, p.number);
        for (tag, dir) in [("UUID", "by-uuid"), ("PARTUUID", "by-partuuid")] {
            let id = if tag == "UUID" {
                run("blkid", &["-p", "-o", "value", "-s", tag, &d.to_string_lossy()]).unwrap_or_default().trim().to_string()
            } else {
                p.uuid.to_lowercase()
            };
            let link = Path::new("/dev/disk").join(dir).join(&id);
            if !id.is_empty() && !id.contains('/') && !link.exists() {
                std::fs::create_dir_all(link.parent().unwrap())?;
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(&d, &link)?;
            }
        }
    }
    let root = m.to_string_lossy().into_owned();
    let has = |t: &str| ["usr/sbin", "usr/bin", "sbin", "bin"].iter().any(|d| m.join(d).join(t).exists());
    let inside = |args: &[&str]| -> Result<()> {
        let mut a = vec![root.as_str(), "/usr/bin/env", "PATH=/usr/sbin:/usr/bin:/sbin:/bin"];
        a.extend(args);
        run("chroot", &a).map(|_| ())
    };
    ctl.begin("Adding drivers for other hardware", 0);
    if has("update-initramfs") {
        let d = m.join("etc/initramfs-tools/conf.d");
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join("zz-sectora-universal"), "# Added by Sectora Universal Restore: include drivers for any hardware\nMODULES=most\n")?;
        // "-u -k all" would silently skip kernels whose image is missing.
        for e in std::fs::read_dir(m.join("lib/modules"))?.flatten() {
            let v = e.file_name().to_string_lossy().into_owned();
            if m.join("boot").join(format!("vmlinuz-{v}")).exists() {
                let how = if m.join("boot").join(format!("initrd.img-{v}")).exists() { "-u" } else { "-c" };
                inside(&["update-initramfs", how, "-k", &v])?;
            }
        }
    } else if has("dracut") {
        let d = m.join("etc/dracut.conf.d");
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join("90-sectora-universal.conf"), "# Added by Sectora Universal Restore\nhostonly=no\n")?;
        inside(&["dracut", "--regenerate-all", "--force", "--no-hostonly"])?;
    } else if has("mkinitcpio") {
        // The stock "fallback" preset skips autodetect and carries all drivers.
        inside(&["mkinitcpio", "-P"])?;
        ctl.warn("choose the 'fallback' boot entry if the default one does not start");
    } else {
        ctl.warn("no known initramfs tool found; drivers were not changed");
    }
    ctl.begin("Installing the boot loader", 0);
    let esp = ["boot/efi", "efi", "boot"].iter().find(|d| m.join(d).join("EFI").is_dir()).map(|d| format!("/{d}"));
    let grub = ["grub-install", "grub2-install"].into_iter().find(|t| has(t));
    let mut boot = Vec::new();
    if let Some(g) = grub {
        if let Some(e) = &esp {
            // The removable path starts without a firmware boot entry, which new hardware lacks.
            let base = [g, "--target=x86_64-efi", &format!("--efi-directory={e}"), "--no-nvram"].map(String::from);
            let base: Vec<&str> = base.iter().map(|s| s.as_str()).collect();
            inside(&[&base[..], &["--removable"]].concat()).context("installing the UEFI boot loader")?;
            if Path::new("/sys/firmware/efi").exists() {
                if let Err(e) = inside(&base[..3]) {
                    ctl.warn(format!("no firmware boot entry was added: {e:#}"));
                }
            }
            boot.push("UEFI");
        }
        let bios = l.table == "dos" || l.parts.iter().any(|p| p.type_id.eq_ignore_ascii_case("21686148-6449-6E6F-744E-656564454649"));
        if bios && m.join("usr/lib/grub/i386-pc").is_dir() {
            inside(&[g, "--target=i386-pc", &disk.to_string_lossy()]).context("installing the BIOS boot loader")?;
            boot.push("BIOS");
        }
        for (t, a) in [("update-grub", vec!["update-grub"]), ("grub2-mkconfig", vec!["grub2-mkconfig", "-o", "/boot/grub2/grub.cfg"]), ("grub-mkconfig", vec!["grub-mkconfig", "-o", "/boot/grub/grub.cfg"])] {
            if has(t) {
                inside(&a)?;
                break;
            }
        }
    } else if has("bootctl") && esp.is_some() {
        inside(&["bootctl", "install", "--no-variables"])?;
        boot.push("systemd-boot");
    }
    if boot.is_empty() {
        ctl.warn("no boot loader was installed; the one from the image is kept");
    }
    while held.pop().is_some() {}
    run("sync", &[])?;
    ctl.finish();
    Ok(format!("{} adapted ({})", sys.name, if boot.is_empty() { "boot loader unchanged".into() } else { boot.join(" + ") }))
}
