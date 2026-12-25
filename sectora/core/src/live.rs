//! Freezing mounted filesystems for a consistent image, with a watchdog.
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;

const FIFREEZE: libc::c_ulong = 0xC004_5877;
const FITHAW: libc::c_ulong = 0xC004_5878;

/// Keeps a filesystem frozen. A forked guardian thaws it if this process dies or takes too long.
pub struct Frozen {
    dir: File,
    pipe: i32,
    child: i32,
    done: bool,
}

impl Frozen {
    /// `Ok(None)` when the filesystem has no freeze support (e.g. FAT); it is synced instead.
    pub fn new(mount: &Path, timeout_secs: i32) -> Result<Option<Frozen>> {
        let dir = File::open(mount).with_context(|| format!("opening {}", mount.display()))?;
        let fd = dir.as_raw_fd();
        unsafe { libc::syncfs(fd) };
        let mut p = [0i32; 2];
        if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            bail!("pipe: {}", std::io::Error::last_os_error());
        }
        // The child only makes async-signal-safe calls, as required after fork in a threaded process.
        let child = unsafe { libc::fork() };
        if child < 0 {
            bail!("fork: {}", std::io::Error::last_os_error());
        }
        if child == 0 {
            unsafe {
                libc::close(p[1]);
                libc::setsid();
                let mut pf = libc::pollfd { fd: p[0], events: libc::POLLIN, revents: 0 };
                let mut left = timeout_secs;
                // Ends when the parent closes its side, dies, or the time is up.
                while left > 0 && libc::poll(&mut pf, 1, 1000) == 0 {
                    left -= 1;
                }
                libc::ioctl(fd, FITHAW as _, 0);
                libc::_exit(0);
            }
        }
        unsafe { libc::close(p[0]) };
        let mut f = Frozen { dir, pipe: p[1], child, done: false };
        if unsafe { libc::ioctl(fd, FIFREEZE as _, 0) } != 0 {
            let e = std::io::Error::last_os_error();
            f.done = true; // nothing to thaw
            return match e.raw_os_error() {
                Some(libc::EOPNOTSUPP) | Some(libc::ENOTTY) | Some(libc::EINVAL) => Ok(None),
                _ => Err(e).with_context(|| format!("freezing {}", mount.display())),
            };
        }
        Ok(Some(f))
    }
    /// Thaws and reports whether the freeze held the whole time.
    pub fn thaw(mut self) -> Result<()> {
        self.done = true;
        if unsafe { libc::ioctl(self.dir.as_raw_fd(), FITHAW as _, 0) } != 0 {
            bail!("the filesystem was thawed early by the watchdog, so the image is not consistent");
        }
        Ok(())
    }
}
impl Drop for Frozen {
    fn drop(&mut self) {
        unsafe {
            if !self.done {
                libc::ioctl(self.dir.as_raw_fd(), FITHAW as _, 0);
            }
            libc::close(self.pipe);
            libc::waitpid(self.child, std::ptr::null_mut(), 0);
        }
    }
}
