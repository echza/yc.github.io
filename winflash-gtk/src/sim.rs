//! A simulated machine, for trying the program and for the test-suite.

use crate::firmware::*;
use crate::image::{self, u32_at};

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Fault {
    #[default]
    None,
    /// The first erase never completes.
    EraseOnce,
    /// Every page write stalls half-way.
    WriteStall,
    /// The first attempt leaves a corrupted byte.
    CorruptOnce,
    /// FINI reports that the adapter is missing.
    NoPower,
    /// ROM reads fail.
    ReadError,
}

pub struct Simulator {
    pub rom: Vec<u8>,
    page: Vec<u8>,
    extended: bool,
    boot_block: usize,
    erase_polls: u32,
    written: u32,
    tick: bool,
    capsule: Vec<u8>,
    pub fault: Fault,
    /// Reported by ECSR(1).
    pub ecsr: u32,
    pub log: Vec<(u32, u32)>,
}

impl Simulator {
    pub fn new(rom: Vec<u8>) -> std::result::Result<Self, String> {
        let ext = image::parse_extended(&rom);
        let extended = ext.is_some();
        let info = ext
            .or_else(|| image::parse_legacy(&rom))
            .ok_or("no ASUS BIOS information found in the simulated ROM")?;
        if rom.len() % PAGE != 0 {
            return Err("simulated ROM size is not a multiple of 4 KiB".into());
        }
        Ok(Self {
            boot_block: (info.boot_block.len as usize).min(rom.len()),
            rom,
            page: vec![0; PAGE],
            extended,
            erase_polls: 0,
            written: 0,
            tick: false,
            capsule: Vec::new(),
            fault: Fault::None,
            ecsr: 0,
            log: Vec::new(),
        })
    }
}

impl Firmware for Simulator {
    fn call(&mut self, method: u32, arg: u32) -> Result<u32> {
        self.log.push((method, arg));
        Ok(match method {
            SFUN => 0x20,
            ECSR => if arg == 1 { self.ecsr } else { 0 },
            FLSH => 0,
            FINI => {
                assert_eq!(&self.page[..4], b"_FT_");
                assert_eq!(arg, self.page_phys());
                if self.fault == Fault::NoPower {
                    self.page[0x20..0x24].copy_from_slice(b"_$$_");
                    return Ok(4);
                }
                // Container entries carry a tag that says which machine they fit.
                let r = match &self.page[0x20..0x24] {
                    b"_BS_" if self.page.get(0x20 + 0x44..0x20 + 0x48) != Some(b"SIM\0") => 3,
                    _ => 0,
                };
                self.page.fill(0);
                self.page[0] = 0xff;
                self.page[1..14].copy_from_slice(b"Simulated ROM");
                self.page[0x20..0x24].copy_from_slice(b"_$$_");
                let n = self.rom.len() as u32;
                self.page[0x100..0x104].copy_from_slice(&n.to_le_bytes());
                r
            }
            FERS if arg == 2 => {
                if self.fault == Fault::EraseOnce {
                    self.erase_polls += 1;
                    if self.erase_polls >= 5000 {
                        self.fault = Fault::None;
                    }
                    return Ok(1);
                }
                self.erase_polls = self.erase_polls.saturating_sub(1);
                self.erase_polls
            }
            FERS => {
                let keep = if arg & 1 == 0 { self.boot_block } else { 0 };
                let n = self.rom.len() - keep;
                self.rom[..n].fill(0xff);
                self.erase_polls = if self.fault == Fault::EraseOnce { 0 } else { 40 };
                1
            }
            FWRI => {
                let off = (arg as u64 + self.rom.len() as u64)
                    .checked_sub(1 << 32)
                    .ok_or_else(|| FwError(format!("write outside the ROM: {arg:#x}")))? as usize;
                // Flash memory can only clear bits.
                for (r, b) in self.rom[off..off + PAGE].iter_mut().zip(&self.page) {
                    *r &= b;
                }
                if self.fault == Fault::CorruptOnce {
                    self.fault = Fault::None;
                    self.rom[off + 7] ^= 0x55;
                }
                // Every other page completes only after polling.
                self.tick = !self.tick;
                self.written = if self.tick { PAGE as u32 } else { 0x800 };
                if self.fault == Fault::WriteStall {
                    self.written = 0x800;
                }
                self.written
            }
            FWRP => {
                if self.fault != Fault::WriteStall {
                    self.written = PAGE as u32;
                }
                self.written
            }
            FCPW => {
                let off = arg as usize;
                self.capsule.resize(off + PAGE, 0);
                self.capsule[off..].copy_from_slice(&self.page);
                0
            }
            FCPP => u32::from(self.capsule.get(..16) != Some(&image::CAPSULE_GUID[..])),
            FIME | FREC => 0xffff_fffe,
            _ => return Err(FwError(format!("unknown method {method:#x}"))),
        })
    }
    fn write_page(&mut self, off: usize, data: &[u8]) -> Result<()> {
        self.page[off..off + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn read_page(&mut self) -> Result<Vec<u8>> {
        Ok(self.page.clone())
    }
    fn page_phys(&self) -> u32 {
        0x7fff_0000
    }
    fn read_phys(&mut self, addr: u32, len: usize) -> Result<Vec<u8>> {
        if self.fault == Fault::ReadError {
            return Err(FwError("simulated read error".into()));
        }
        if addr == 0xf0000 {
            let mut seg = vec![0; len];
            if self.extended {
                seg[0x500..0x504].copy_from_slice(b"EXTF");
                seg[0x507] = 0x20;
            }
            return Ok(seg);
        }
        let off = (addr as u64 + self.rom.len() as u64).checked_sub(1 << 32);
        off.and_then(|o| self.rom.get(o as usize..o as usize + len))
            .map(<[u8]>::to_vec)
            .ok_or_else(|| FwError(format!("nothing at {addr:#x}")))
    }
    fn is_hardware(&self) -> bool {
        false
    }
}

/// Builds a small, well-formed extended-layout image. `fill` varies the code.
pub fn sample_image(model: &str, version: &str, date: &str, fill: u8, capsule_rom: bool) -> Vec<u8> {
    const SIZE: usize = 0x80000;
    let mut d: Vec<u8> = (0..SIZE).map(|i| fill ^ (i / 251) as u8).collect();
    let p = 0x7f000;
    d[p..p + 0x100].fill(0);
    d[p..p + 8].copy_from_slice(b"BIOSINFO");
    d[p + 8] = if capsule_rom { 0x20 } else { 0x10 };
    for (field, at, s) in [(0xa, 0x60, version), (0xc, 0x80, date), (0x10, 0xa0, model)] {
        d[p + field] = at as u8;
        d[p + at..p + at + s.len()].copy_from_slice(s.as_bytes());
    }
    let words: [(usize, u32); 9] = [
        (0x20, 0xffff_0000 | 0x01), // boot block, attribute bits in the low byte
        (0x24, 0x10000),
        (0x28, 1), // preserve the 4 KiB at offset 0x2000
        (0x2c, 0xfff8_2000),
        (0x30, 0x1000),
        (0x34, 1), // and ignore it when verifying
        (0x38, 0xfff8_2000),
        (0x3c, 0x1000),
        (0x40, 0),
    ];
    for (o, v) in words {
        d[p + o..p + o + 4].copy_from_slice(&v.to_le_bytes());
    }
    debug_assert_eq!(u32_at(&d, p + 0x28), Some(1));
    d
}
