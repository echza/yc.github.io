//! The firmware interface used by WinFlash: ACPI/WMI methods named by a
//! four-character code, plus one shared 4 KiB page below 4 GiB.

use std::fmt;

pub const PAGE: usize = 0x1000;

const fn id(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

pub const SFUN: u32 = id(b"SFUN"); // supported functions; bit 5 = flashing
pub const ECSR: u32 = id(b"ECSR"); // reset behaviour after an update
pub const FLSH: u32 = id(b"FLSH"); // 0 enter, 1 leave, 2 commit (extended)
pub const FINI: u32 = id(b"FINI"); // arg: physical address of the page
pub const FERS: u32 = id(b"FERS"); // erase; 2 = poll
pub const FWRI: u32 = id(b"FWRI"); // arg: ROM address; writes the page
pub const FWRP: u32 = id(b"FWRP"); // bytes written so far
pub const FIME: u32 = id(b"FIME"); // Management Engine region
pub const FREC: u32 = id(b"FREC"); // embedded controller
pub const FCPW: u32 = id(b"FCPW"); // capsule upload; arg: offset
pub const FCPP: u32 = id(b"FCPP"); // capsule verification result

/// Everything the original ever calls. The kernel module has the same list.
pub const METHODS: [u32; 11] = [SFUN, ECSR, FLSH, FINI, FERS, FWRI, FWRP, FIME, FREC, FCPW, FCPP];

#[derive(Debug)]
pub struct FwError(pub String);

impl fmt::Display for FwError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for FwError {}

pub type Result<T> = std::result::Result<T, FwError>;

pub trait Firmware: Send {
    fn call(&mut self, method: u32, arg: u32) -> Result<u32>;
    fn write_page(&mut self, off: usize, data: &[u8]) -> Result<()>;
    fn read_page(&mut self) -> Result<Vec<u8>>;
    /// Physical address of the shared page.
    fn page_phys(&self) -> u32;
    fn read_phys(&mut self, addr: u32, len: usize) -> Result<Vec<u8>>;
    /// True when calls reach a real machine.
    fn is_hardware(&self) -> bool;

    fn read_rom(&mut self, len: usize) -> Result<Vec<u8>> {
        self.read_phys((len as u32).wrapping_neg(), len)
    }
}
