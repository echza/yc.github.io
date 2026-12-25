//! Bootable rescue media built from the running system's kernel and tools.
use crate::blockio::{Dev, ReadAt};
use crate::device::{self, Node};
use crate::repo::Repo;
use crate::restore::work_dir;
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const REQUIRED: &[&str] = &["lsblk", "sfdisk", "losetup", "mount", "umount", "blkid", "modprobe", "e2fsck", "resize2fs"];
const OPTIONAL: &[&str] = &[
    "ntfsresize", "ntfs-3g", "mount.ntfs", "mount.ntfs-3g", "xfs_growfs", "xfs_logprint", "xfs_repair", "xfs_db", "btrfs", "mkfs.ext4",
    "mkfs.vfat", "fsck.vfat", "blkdiscard", "smartctl", "cryptsetup", "lvm", "mdadm", "rsync", "rclone", "ssh", "sshfs", "fusermount3",
    "mount.cifs", "mount.nfs", "ip", "chroot", "efibootmgr", "qemu-img", "nano", "partprobe", "bash",
];
const MODULE_DIRS: &[&str] = &[
    "kernel/fs", "kernel/crypto", "kernel/lib", "kernel/arch", "kernel/block", "kernel/drivers/ata", "kernel/drivers/nvme",
    "kernel/drivers/scsi", "kernel/drivers/usb/host", "kernel/drivers/usb/storage", "kernel/drivers/usb/core", "kernel/drivers/usb/common",
    "kernel/drivers/usb/dwc3", "kernel/drivers/usb/typec", "kernel/drivers/block", "kernel/drivers/md", "kernel/drivers/mmc",
    "kernel/drivers/virtio", "kernel/drivers/hid", "kernel/drivers/input", "kernel/drivers/net/ethernet", "kernel/drivers/net/usb",
    "kernel/drivers/net/phy", "kernel/drivers/net/mdio", "kernel/drivers/net/virtio_net.ko", "kernel/drivers/pci", "kernel/drivers/cdrom", "kernel/drivers/message",
    "kernel/drivers/phy", "kernel/drivers/thunderbolt", "kernel/drivers/hv", "kernel/drivers/xen", "kernel/drivers/nvdimm", "kernel/drivers/dax",
    "kernel/drivers/acpi", "kernel/drivers/ufs", "kernel/drivers/reset", "kernel/drivers/clk", "kernel/drivers/pinctrl", "kernel/drivers/i2c",
    "kernel/drivers/misc", "kernel/drivers/mfd", "kernel/net/core", "kernel/net/ipv6", "kernel/net/sunrpc", "kernel/net/dns_resolver", "kernel/net/packet",
];

const INIT: &str = r#"#!/usr/bin/busybox sh
/usr/bin/busybox mkdir -p /proc /sys /dev /run /tmp /mnt /media /var/tmp /usr/local/bb
/usr/bin/busybox mount -t proc proc /proc
/usr/bin/busybox mount -t sysfs sys /sys
/usr/bin/busybox mount -t devtmpfs dev /dev
/usr/bin/busybox mkdir -p /dev/pts
/usr/bin/busybox mount -t devpts pts /dev/pts
/usr/bin/busybox mount -t tmpfs -o mode=755 run /run
/usr/bin/busybox --install -s /usr/local/bb
export PATH=/usr/sbin:/usr/bin:/usr/local/bb HOME=/root TERM=linux
# Busybox prefers its own applets over PATH, and its modprobe cannot read compressed modules.
MP=/usr/sbin/modprobe; [ -x $MP ] || MP=/usr/bin/modprobe
ln -sf /proc/self/mounts /etc/mtab
[ -d /sys/firmware/efi ] && mount -t efivarfs efivarfs /sys/firmware/efi/efivars 2>/dev/null
echo "Starting Sectora Rescue, detecting hardware..."
for pass in 1 2 3; do
  find /sys/devices -name modalias -exec cat {} + 2>/dev/null | sort -u | xargs -r -n 40 $MP -qab 2>/dev/null
  sleep 1
done
for m in loop fuse ext4 xfs btrfs vfat exfat ntfs3 nls_iso8859-1 nls_cp437 nls_utf8 sd_mod sr_mod usb_storage uas usbhid hid_generic atkbd dm_mod dm_crypt; do
  $MP -qb $m 2>/dev/null
done
sleep 2
command -v lvm >/dev/null && lvm vgchange -ay >/dev/null 2>&1
for i in /sys/class/net/e*; do
  [ -e "$i" ] && ip link set "${i##*/}" up 2>/dev/null && (udhcpc -q -n -i "${i##*/}" -s /etc/udhcpc.sh >/dev/null 2>&1 &)
done
dmesg -n 1
while true; do
  setsid cttyhack sectora wizard
  case $? in
    10) sync; reboot -f ;;
    11) sync; poweroff -f ;;
    *) echo; echo "Type 'exit' to return to the menu."; if [ -x /usr/bin/bash ]; then setsid cttyhack /usr/bin/bash; else setsid cttyhack sh; fi ;;
  esac
done
"#;
const UDHCPC: &str = "#!/usr/bin/busybox sh\n[ \"$1\" = bound ] || [ \"$1\" = renew ] || exit 0\nifconfig $interface $ip netmask ${subnet:-255.255.255.0}\nfor r in $router; do route add default gw $r dev $interface; done\n: > /etc/resolv.conf\nfor d in $dns; do echo nameserver $d >> /etc/resolv.conf; done\n";

fn install(stage: &Path, src: &Path, done: &mut HashSet<PathBuf>) -> Result<()> {
    if !done.insert(src.to_path_buf()) {
        return Ok(());
    }
    let to = stage.join(src.strip_prefix("/")?);
    std::fs::create_dir_all(to.parent().unwrap())?;
    std::fs::copy(src, &to).with_context(|| format!("copying {}", src.display()))?;
    // ldd fails for static binaries and scripts, which is fine.
    for l in run_ok("ldd", &[&src.to_string_lossy()], &[1]).unwrap_or_default().lines() {
        let p = l.split("=>").last().unwrap_or("").split_whitespace().next().unwrap_or("");
        if p.starts_with('/') {
            install(stage, Path::new(p), done)?;
        }
    }
    Ok(())
}

fn kernels() -> Vec<(String, PathBuf)> {
    let running = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim().to_string();
    let mut v: Vec<(String, PathBuf)> = Vec::new();
    for e in std::fs::read_dir("/lib/modules").into_iter().flatten().flatten() {
        let ver = e.file_name().to_string_lossy().into_owned();
        for k in [PathBuf::from(format!("/boot/vmlinuz-{ver}")), e.path().join("vmlinuz")] {
            if k.exists() {
                v.push((ver.clone(), k));
                break;
            }
        }
    }
    v.sort_by_key(|(k, p)| (*k == running, p.metadata().and_then(|m| m.modified()).ok()));
    v.reverse();
    v
}

/// Builds a hybrid ISO that boots from CD or USB, on BIOS and UEFI (as far as GRUB's modules are installed).
pub fn build_iso(out: &Path, ctl: &Ctl) -> Result<()> {
    if out.exists() {
        bail!("{} already exists", out.display());
    }
    let mk = ["grub-mkrescue", "grub2-mkrescue"].into_iter().find(|t| which(t).is_some()).context("grub-mkrescue is not installed (package grub-common or grub2-tools-extra)")?;
    for t in ["xorriso", "cpio", "gzip", "depmod", "ldd", "mformat"] {
        which(t).with_context(|| format!("required tool '{t}' is not installed"))?;
    }
    let busybox = which("busybox").context("busybox is not installed (package busybox-static)")?;
    let (ver, kernel) = kernels().into_iter().next().context("no readable kernel in /boot (try as administrator)")?;
    ctl.info(format!("Using kernel {ver}"));
    let work = work_dir("rescue")?;
    let stage = work.0.join("root");
    let iso = work.0.join("iso");
    let res = (|| -> Result<()> {
        ctl.begin("Collecting tools", 0);
        for d in ["usr/bin", "usr/sbin", "usr/lib", "usr/lib64", "etc", "root", "proc", "sys", "dev", "run", "tmp"] {
            std::fs::create_dir_all(stage.join(d))?;
        }
        for d in ["bin", "sbin", "lib", "lib64"] {
            std::os::unix::fs::symlink(format!("usr/{d}"), stage.join(d))?;
        }
        let mut done = HashSet::new();
        let me = std::env::current_exe()?;
        install(&stage, &me, &mut done)?;
        if me != Path::new("/usr/bin/sectora") {
            std::fs::rename(stage.join(me.strip_prefix("/")?), stage.join("usr/bin/sectora"))?;
        }
        install(&stage, &busybox, &mut done)?;
        if busybox != Path::new("/usr/bin/busybox") {
            std::fs::copy(&busybox, stage.join("usr/bin/busybox"))?;
        }
        for t in REQUIRED {
            install(&stage, &which(t).with_context(|| format!("required tool '{t}' is not installed"))?, &mut done)?;
        }
        let missing: Vec<_> = OPTIONAL
            .iter()
            .filter(|t| which(t).is_none_or(|p| install(&stage, &p, &mut done).is_err()))
            .copied()
            .collect();
        if !missing.is_empty() {
            ctl.info(format!("Not installed here, so not on the rescue disk: {}", missing.join(", ")));
        }
        write_exec(&stage.join("init"), INIT)?;
        write_exec(&stage.join("etc/udhcpc.sh"), UDHCPC)?;
        std::fs::write(stage.join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\n")?;
        std::fs::write(stage.join("etc/group"), "root:x:0:\ndisk:x:6:\n")?;
        std::fs::write(stage.join("etc/hostname"), "sectora-rescue\n")?;
        ctl.begin("Collecting drivers", 0);
        let m = Path::new("/lib/modules").join(&ver);
        let to = stage.join("usr/lib/modules").join(&ver);
        std::fs::create_dir_all(&to)?;
        for d in MODULE_DIRS {
            for e in walkdir::WalkDir::new(m.join(d)).into_iter().flatten().filter(|e| e.file_type().is_file()) {
                ctl.check()?;
                let t = to.join(e.path().strip_prefix(&m)?);
                std::fs::create_dir_all(t.parent().unwrap())?;
                std::fs::copy(e.path(), t)?;
            }
        }
        for f in ["modules.order", "modules.builtin", "modules.builtin.modinfo"] {
            let _ = std::fs::copy(m.join(f), to.join(f));
        }
        run("depmod", &["-b", &stage.to_string_lossy(), &ver])?;
        ctl.begin("Packing the rescue system", 0);
        std::fs::create_dir_all(iso.join("boot/grub"))?;
        std::fs::copy(&kernel, iso.join("boot/vmlinuz"))?;
        let st = cmd("sh")?
            .args(["-c", "set -e; find . -print0 | cpio --null -o -H newc --quiet | gzip -1 > \"$1\"", "sh"])
            .arg(iso.join("boot/initrd.gz"))
            .current_dir(&stage)
            .status()?;
        if !st.success() {
            bail!("packing the rescue system failed");
        }
        std::fs::write(
            iso.join("boot/grub/grub.cfg"),
            "set timeout=5\nset default=0\nmenuentry 'Sectora Rescue' {\n linux /boot/vmlinuz quiet console=tty0\n initrd /boot/initrd.gz\n}\nmenuentry 'Sectora Rescue (serial console)' {\n linux /boot/vmlinuz console=ttyS0,115200\n initrd /boot/initrd.gz\n}\nmenuentry 'Sectora Rescue (safe graphics)' {\n linux /boot/vmlinuz nomodeset\n initrd /boot/initrd.gz\n}\n",
        )?;
        ctl.begin("Writing ISO image", 0);
        run(mk, &["-o", &out.to_string_lossy(), &iso.to_string_lossy()])?;
        Ok(())
    })();
    // Both folders only ever hold copies made above.
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(&iso);
    if res.is_err() {
        let _ = std::fs::remove_file(out);
    }
    res
}

fn write_exec(p: &Path, s: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(p, s)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Writes an ISO to a USB drive and checks it.
pub fn write_usb(iso: &Path, usb: &Path, ctl: &Ctl) -> Result<()> {
    device::ensure_writable_target(usb, Some(iso))?;
    let src = Dev::open(iso, false)?;
    let mut head = [0u8; 5];
    if src.read_at(&mut head, 0x8001).is_err() || &head != b"CD001" {
        bail!("{} is not an ISO image", iso.display());
    }
    let dev = Dev::open_exclusive(usb)?;
    if dev.size() < src.size() {
        bail!("the drive is too small; {} are needed", human(src.size()));
    }
    let n = src.size().div_ceil(MIB) as usize;
    let piece = |i: usize| src.read_vec(i as u64 * MIB, MIB.min(src.size() - i as u64 * MIB) as usize);
    ctl.begin("Writing USB drive", src.size());
    for i in 0..n {
        let b = piece(i)?;
        dev.write_at(&b, i as u64 * MIB)?;
        ctl.advance(b.len() as u64)?;
    }
    dev.file.sync_all()?;
    dev.drop_cache();
    ctl.begin("Checking USB drive", src.size());
    for i in 0..n {
        let b = piece(i)?;
        if dev.read_vec(i as u64 * MIB, b.len())? != b {
            bail!("the USB drive returned wrong data; it may be faulty");
        }
        ctl.advance(b.len() as u64)?;
    }
    dev.reread_partitions();
    ctl.finish();
    Ok(())
}

/// Looks for vaults on all drives, mounting unmounted filesystems read-only below /run/sectora-media.
/// Mounts that hold a vault stay; the others are undone.
pub fn find_vaults() -> Result<Vec<PathBuf>> {
    fn leaves(n: &Node, v: &mut Vec<Node>) {
        if n.children.is_empty() {
            v.push(n.clone())
        }
        n.children.iter().for_each(|c| leaves(c, v))
    }
    let scan = |root: &Path| -> Vec<PathBuf> {
        walkdir::WalkDir::new(root)
            .max_depth(3)
            .same_file_system(true)
            .into_iter()
            .flatten()
            .filter(|e| e.file_name() == "vault.json")
            .filter_map(|e| e.path().parent().map(|p| p.to_path_buf()))
            .filter(|p| Repo::exists(p))
            .collect()
    };
    let mut nodes = Vec::new();
    device::disks()?.iter().for_each(|d| leaves(d, &mut nodes));
    let mut out = Vec::new();
    for n in nodes {
        let m = n.mounts();
        if let Some(m) = m.iter().find(|m| m.starts_with('/')) {
            out.extend(scan(Path::new(m)));
            continue;
        }
        if !is_root() || !m.is_empty() {
            continue;
        }
        let dev = PathBuf::from(&n.path);
        let fs = Dev::open(&dev, false).map(|d| crate::fsmap::probe(&d).0).unwrap_or_default();
        if !matches!(fs.as_str(), "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "ntfs" | "vfat" | "exfat") {
            continue;
        }
        let at = Path::new("/run/sectora-media").join(dev.file_name().unwrap());
        std::fs::create_dir_all(&at)?;
        let o = if fs == "xfs" { "ro,norecovery,nouuid" } else if fs.starts_with("ext") { "ro,noload" } else { "ro" };
        if run("mount", &["-o", o, &n.path, &at.to_string_lossy()]).is_ok() {
            let f = scan(&at);
            if f.is_empty() {
                let _ = run("umount", &[&at.to_string_lossy()]);
            }
            out.extend(f);
        }
        let _ = std::fs::remove_dir(&at);
    }
    out.sort();
    out.dedup();
    Ok(out)
}
