//! Opens disks without running the whole application as root.

use anyhow::{bail, Context, Result};
use gtk::gio::{self, prelude::*};
use gtk::glib::{self, variant::ToVariant};
use salvor_core::i18n::tr;
use salvor_core::source::Source;
use std::os::fd::OwnedFd;
use std::path::Path;

/// Opens a disk or image read-only. If the user lacks permission, UDisks is
/// asked for a descriptor, which shows the system's password dialog.
/// Blocks; call it from a worker thread.
pub fn open(path: &Path) -> Result<Source> {
    match std::fs::File::open(path) {
        Ok(f) => Source::from_file(f, path),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && path.starts_with("/dev") => {
            Source::from_file(open_udisks(path)?.into(), path)
        }
        Err(e) => Err(e).with_context(|| salvor_core::trf!("Cannot open {}", path.display())),
    }
}

fn open_udisks(path: &Path) -> Result<OwnedFd> {
    let real = std::fs::canonicalize(path)?;
    let name = real.file_name().unwrap_or_default().to_string_lossy();
    // D-Bus object paths allow only [A-Za-z0-9_].
    let object: String = name
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("_{b:02x}") })
        .collect();
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).context(tr("The system bus is not available"))?;
    let options = glib::VariantDict::new(None).end();
    let args = glib::Variant::tuple_from_iter(["r".to_variant(), options]);
    let (reply, fds) = bus
        .call_with_unix_fd_list_sync(
            Some("org.freedesktop.UDisks2"),
            &format!("/org/freedesktop/UDisks2/block_devices/{object}"),
            "org.freedesktop.UDisks2.Block",
            "OpenDevice",
            Some(&args),
            None,
            gio::DBusCallFlags::ALLOW_INTERACTIVE_AUTHORIZATION,
            // The user may take a while to type a password.
            i32::MAX,
            None::<&gio::UnixFDList>,
            gio::Cancellable::NONE,
        )
        .map_err(|mut e| {
            gio::DBusError::strip_remote_error(&mut e);
            anyhow::anyhow!(salvor_core::trf!("Cannot get access to {}: {}", path.display(), e.message()))
        })?;
    let index = reply.child_value(0).get::<glib::variant::Handle>().map(|h| h.0);
    match (index, fds) {
        (Some(i), Some(l)) => Ok(l.get(i)?),
        _ => bail!("{}", tr("UDisks did not return the device")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a running UDisks: `SALVOR_TEST_DEVICE=/dev/loop0 cargo test -p salvor`
    #[test]
    fn udisks_descriptor_is_readable() {
        let Some(dev) = std::env::var_os("SALVOR_TEST_DEVICE") else { return };
        let dev = Path::new(&dev);
        let src = Source::from_file(open_udisks(dev).unwrap().into(), dev).unwrap();
        assert!(src.is_device && src.read_raw(0, &mut [0; 512]).unwrap() == 512);
    }
}
