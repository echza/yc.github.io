//! Real hardware, through `/dev/bsitf` (see `kmod/bsitf.c`).

use crate::firmware::{Firmware, FwError, Result, PAGE};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

pub const DEVICE: &str = "/dev/bsitf";

#[repr(C)]
struct Call {
    method: u32,
    arg: u32,
    result: u32,
}
#[repr(C)]
struct Read {
    phys: u32,
    len: u32,
    user: u64,
}

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    dir << 30 | (size as u64) << 16 | (b'B' as u64) << 8 | nr
}
const GET_PAGE: u64 = ioc(2, 1, 4);
const CALL: u64 = ioc(3, 2, std::mem::size_of::<Call>());
const READ: u64 = ioc(1, 3, std::mem::size_of::<Read>());

pub struct Hardware {
    dev: File,
    phys: u32,
    page: NonNull<u8>,
}

// The mapping is owned by this value and only reached through `&mut self`.
unsafe impl Send for Hardware {}

fn err(what: &str) -> FwError {
    FwError(format!("{what}: {}", io::Error::last_os_error()))
}

impl Hardware {
    pub fn open() -> Result<Self> {
        let dev = OpenOptions::new()
            .read(true)
            .write(true)
            .open(DEVICE)
            .map_err(|e| FwError(format!("{DEVICE}: {e}. Is the bsitf module loaded?")))?;
        let mut phys = 0u32;
        // SAFETY: the driver writes one u32.
        if unsafe { libc::ioctl(dev.as_raw_fd(), GET_PAGE as _, &mut phys) } != 0 {
            return Err(err("bsitf: GET_PAGE"));
        }
        // SAFETY: a fresh shared mapping of the driver's single page.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                dev.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(err("bsitf: mmap"));
        }
        Ok(Self { dev, phys, page: NonNull::new(p.cast()).unwrap() })
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        // SAFETY: mapped in `open`, unmapped once.
        unsafe { libc::munmap(self.page.as_ptr().cast(), PAGE) };
    }
}

impl Firmware for Hardware {
    fn call(&mut self, method: u32, arg: u32) -> Result<u32> {
        let mut c = Call { method, arg, result: 0 };
        // SAFETY: `c` matches the driver's struct.
        if unsafe { libc::ioctl(self.dev.as_raw_fd(), CALL as _, &mut c) } != 0 {
            let name = String::from_utf8_lossy(&method.to_le_bytes()).into_owned();
            return Err(err(&format!("firmware method {name}({arg:#x})")));
        }
        Ok(c.result)
    }
    fn write_page(&mut self, off: usize, data: &[u8]) -> Result<()> {
        assert!(off + data.len() <= PAGE);
        // Volatile: firmware reads this page behind the compiler's back.
        for (i, b) in data.iter().enumerate() {
            // SAFETY: bounds asserted above.
            unsafe { self.page.as_ptr().add(off + i).write_volatile(*b) };
        }
        Ok(())
    }
    fn read_page(&mut self) -> Result<Vec<u8>> {
        // SAFETY: in bounds of the mapping.
        Ok((0..PAGE).map(|i| unsafe { self.page.as_ptr().add(i).read_volatile() }).collect())
    }
    fn page_phys(&self) -> u32 {
        self.phys
    }
    fn read_phys(&mut self, addr: u32, len: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        let r = Read { phys: addr, len: len as u32, user: out.as_mut_ptr() as u64 };
        // SAFETY: the driver writes at most `len` bytes to `out`.
        if unsafe { libc::ioctl(self.dev.as_raw_fd(), READ as _, &r) } != 0 {
            return Err(err(&format!("reading {len:#x} bytes at {addr:#x}")));
        }
        Ok(out)
    }
    fn is_hardware(&self) -> bool {
        true
    }
}
