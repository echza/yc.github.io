//! The update procedure, transcribed from WinFlash.exe 2.41.1.
//! Function addresses in comments refer to that binary.

use crate::firmware::*;
use crate::image::{self, BiosInfo};
use crate::strings::Msg;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FAIL: u32 = u32::MAX;
const ERASE_POLLS: u32 = 5000;
const REGION_POLLS: u32 = 500;
/// First try plus the automatic retries of 4014BC.
pub const ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub no_default: bool,
    pub no_date: bool,
    pub force: bool,
    pub no_reboot: bool,
    pub no_warning: bool,
    pub no_vendor: bool,
    /// Where to save the installed ROM first. Mandatory on real hardware.
    pub backup_dir: Option<PathBuf>,
}

/// Same numbers as the original's "Error Code" registry value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: u32,
    pub msg: Msg,
    pub detail: String,
}

impl Failure {
    pub fn new(code: u32, msg: Msg, detail: impl Into<String>) -> Self {
        Self { code, msg, detail: detail.into() }
    }
}

impl From<FwError> for Failure {
    fn from(e: FwError) -> Self {
        Failure::new(0x6c, Msg::DefaultError, e.0)
    }
}

type Res<T> = std::result::Result<T, Failure>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Erase,
    Flash,
    Verify,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Phase(Phase),
    Progress(Phase, f64),
    Log(String),
}

/// A BIOS file split into its parts.
#[derive(Debug, Clone, Default)]
pub struct Payload {
    pub capsule_header: Vec<u8>,
    pub image: Vec<u8>,
    pub me: Vec<u8>,
    pub ec: Vec<u8>,
}

struct MeModes {
    before: u8,
    after: u8,
}

pub struct Session {
    fw: Box<dyn Firmware>,
    pub opts: Options,
    pub payload: Payload,
    pub new: BiosInfo,
    pub current: BiosInfo,
    pub rom_type: String,
    pub rom_size: usize,
    pub ecsr: u32,
    /// Set when the file is acceptable only because of an override switch.
    pub warning: Option<Msg>,
    me_modes: MeModes,
    extended: bool,
    write_boot_block: Option<bool>,
    attempts: u32,
    backup: Option<PathBuf>,
    pub succeeded: bool,
    /// The ROM has been (partly) erased and not successfully rewritten.
    pub dirty: bool,
    in_flash_mode: bool,
}

/// Reads and splits a file without any firmware. For containers the first
/// intact image is shown.
pub fn inspect(file: &[u8]) -> Res<(Payload, BiosInfo)> {
    let decoded;
    let mut body = file;
    if image::is_container(file) {
        decoded = image::container_entries(file)
            .iter()
            .find_map(|e| image::decode_entry(file, e))
            .ok_or_else(|| Failure::new(200, Msg::UnknownSign, "no intact image in the container"))?;
        body = &decoded;
    }
    let p = split(body, 0, 0)?;
    let info = image::parse_extended(&p.image)
        .or_else(|| image::parse_legacy(&p.image))
        .ok_or_else(|| Failure::new(0x130, Msg::UnknownFileVer, ""))?;
    Ok((p, info))
}

/// 4049CE: `[capsule header] image [ME region] [EC firmware]`.
fn split(file: &[u8], me: usize, ec: usize) -> Res<Payload> {
    let bad = |why: &str| Failure::new(300, Msg::InvalidSize, why);
    let (header, body) = image::split_capsule(file).unwrap_or((&[], file));
    let n = body.len().checked_sub(me).and_then(|n| n.checked_sub(ec)).unwrap_or(0);
    if n == 0 {
        return Err(bad("file is too short"));
    }
    // Checked for capsules too; the original skipped it there.
    if n % 0x4000 != 0 {
        return Err(bad("not a multiple of 16 KiB"));
    }
    Ok(Payload {
        capsule_header: header.to_vec(),
        image: body[..n].to_vec(),
        me: body[n..n + me].to_vec(),
        ec: body[n + me..].to_vec(),
    })
}

/// The 32-byte `_FT_` request header placed in front of FINI data.
fn request_header(no_vendor: bool) -> [u8; 0x20] {
    let mut h = [0u8; 0x20];
    h[..4].copy_from_slice(b"_FT_");
    h[4..6].copy_from_slice(&0x20u16.to_le_bytes());
    h[7] = 1;
    h[8..12].copy_from_slice(&0x100u32.to_le_bytes());
    h[12] = b'A';
    h[13] = 2;
    h[14..16].copy_from_slice(&0x0201u16.to_le_bytes());
    h[16..18].copy_from_slice(&0x2012u16.to_le_bytes());
    h[18..20].copy_from_slice(&u16::from(no_vendor).to_le_bytes());
    h
}

fn pause(ms: u64) {
    if !cfg!(test) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

impl Session {
    pub fn open(fw: Box<dyn Firmware>, file: &[u8], opts: Options) -> Res<Self> {
        let mut s = Self {
            fw,
            opts,
            payload: Payload::default(),
            new: BiosInfo::default(),
            current: BiosInfo::default(),
            rom_type: String::new(),
            rom_size: 0,
            ecsr: 0,
            warning: None,
            me_modes: MeModes { before: 0, after: 0 },
            extended: false,
            write_boot_block: None,
            attempts: 0,
            backup: None,
            succeeded: false,
            dirty: false,
            in_flash_mode: false,
        };
        s.prepare(file)?; // dropping `s` leaves flash mode again
        Ok(s)
    }

    fn call(&mut self, m: u32, arg: u32) -> Res<u32> {
        Ok(self.fw.call(m, arg)?)
    }

    fn prepare(&mut self, file: &[u8]) -> Res<()> {
        let funcs = self.call(SFUN, 0)?;
        if funcs == FAIL || funcs & 0x20 == 0 {
            return Err(Failure::new(999, Msg::Unsupported, "firmware has no flashing support"));
        }
        self.ecsr = match self.call(ECSR, 1)? {
            0xffff_fffe | FAIL => 0, // method not implemented
            v => v,
        };
        // Set first: if the call fails half-way we still want to leave.
        self.in_flash_mode = true;
        self.call(FLSH, 0)?;

        let decoded = self.negotiate(file)?;
        let body = decoded.as_deref().unwrap_or(file);
        let info_page = self.fw.read_page()?;
        self.read_extf()?;
        self.load(body, &info_page)?;
        self.check()
    }

    /// Hands the request to FINI. Returns the status and whether the firmware
    /// answered in the newer `_$$_` protocol.
    fn fini(&mut self, header: &[u8]) -> Res<(u32, bool)> {
        if 0x20 + header.len() > PAGE {
            return Err(Failure::new(200, Msg::UnknownSign, "container header too large"));
        }
        self.fw.write_page(0, &request_header(self.opts.no_vendor))?;
        self.fw.write_page(0x20, header)?;
        let status = self.call(FINI, self.fw.page_phys())?;
        let new_style = &self.fw.read_page()?[0x20..0x24] == b"_$$_";
        if status == FAIL {
            return Err(Failure::new(200, Msg::UnknownRomType, "FINI failed"));
        }
        if new_style {
            Self::check_power(status)?;
        }
        Ok((status, new_style))
    }

    fn check_power(status: u32) -> Res<()> {
        if status & 0x0c != 0 {
            return Err(Failure::new(0x322, Msg::PowerPrerequisite, ""));
        }
        if status & 0x40 != 0 {
            return Err(Failure::new(0x385, Msg::AtpNoTime, ""));
        }
        Ok(())
    }

    /// 40AA46..40BAB6: lets the firmware pick an image from a `_BS_`
    /// container, or announces a plain file. Returns the decoded image, if any.
    fn negotiate(&mut self, file: &[u8]) -> Res<Option<Vec<u8>>> {
        if !image::is_container(file) {
            let (status, new_style) = self.fini(b"____")?;
            if status != u32::from(!new_style) {
                Self::check_power(status)?;
                let d = format!("FINI returned {status:#x}");
                return Err(Failure::new(200, Msg::UnknownRomType, d));
            }
            return Ok(None);
        }
        for e in image::container_entries(file) {
            let (status, new_style) = self.fini(&e.header)?;
            match (new_style, status) {
                (true, 0) | (false, 1) => {
                    if let Some(img) = image::decode_entry(file, &e) {
                        return Ok(Some(img));
                    }
                    if !new_style {
                        self.call(FLSH, 1)?;
                        self.call(FLSH, 0)?;
                    }
                }
                (true, 1) | (false, _) => {
                    return Err(Failure::new(200, Msg::UnknownRomType, format!("FINI returned {status:#x}")))
                }
                (true, 2) => return Err(Failure::new(0xc9, Msg::Unsupported, "")),
                (true, _) => {} // for another machine
            }
        }
        Err(Failure::new(200, Msg::UnknownSign, "no image in the file matches this machine"))
    }

    /// 406FBF: the EXTF table selects between the two metadata layouts.
    fn read_extf(&mut self) -> Res<()> {
        // The Windows version silently assumed "legacy" when this read failed.
        let seg = self.fw.read_phys(0xf0000, 0x10000)?;
        self.extended = seg
            .windows(8)
            .find(|w| &w[..4] == b"EXTF")
            .is_some_and(|w| w[7] >= 0x20);
        Ok(())
    }

    fn load(&mut self, file: &[u8], info: &[u8]) -> Res<()> {
        // Ask whether ME and EC firmware are appended to the image.
        let (mut me, mut ec) = (0usize, 0usize);
        let (mut skip_me, mut skip_ec) = (false, false);
        if self.call(FIME, 0)? == 0 {
            let p = self.fw.read_page()?;
            if &p[..2] == b"ME" {
                self.me_modes = MeModes { before: p[2], after: p[3] };
                me = image::u32_at(&p, 4).unwrap() as usize;
                skip_me = p[8] != 0;
            }
        }
        if self.call(FREC, 0)? == 0 {
            let p = self.fw.read_page()?;
            if &p[..2] == b"EC" {
                ec = image::u32_at(&p, 2).unwrap() as usize;
                skip_ec = p[6] != 0;
            }
        }
        self.fw.write_page(0, info)?;
        self.payload = split(file, me, ec)?;
        if skip_me {
            self.payload.me.clear();
        }
        if skip_ec {
            self.payload.ec.clear();
        }
        if self.payload.me.len() % PAGE != 0 || self.payload.ec.len() % PAGE != 0 {
            return Err(Failure::new(300, Msg::InvalidSize, "ME/EC part is not page aligned"));
        }
        self.new = image::parse(&self.payload.image, self.extended)
            .ok_or_else(|| Failure::new(0x130, Msg::UnknownFileVer, ""))?;

        // 40373F: ROM size code, then the chip name.
        self.rom_size = match info[0] {
            0 => 0,
            0xff => image::u32_at(info, 0x100).unwrap() as usize,
            n if n < 0x80 => (n as usize) << 17,
            _ => 0,
        };
        if !(0x10000..=0x400_0000).contains(&self.rom_size) || self.rom_size % PAGE != 0 {
            let d = format!("ROM size {:#x}", self.rom_size);
            return Err(Failure::new(200, Msg::UnknownRomType, d));
        }
        self.rom_type = image::cstr(info, 1);

        let rom = self.fw.read_rom(self.rom_size)?;
        self.current = image::parse(&rom, self.extended)
            .ok_or_else(|| Failure::new(0x131, Msg::UnknownBiosVer, ""))?;
        Ok(())
    }

    fn check(&mut self) -> Res<()> {
        if self.payload.image.len() > self.rom_size {
            return Err(Failure::new(300, Msg::InvalidSize, "image is larger than the ROM"));
        }
        let capsule = !self.payload.capsule_header.is_empty();
        if capsule != self.current.needs_capsule {
            return Err(if capsule {
                Failure::new(0x2c4, Msg::Unsupported, "this ROM does not take signed capsules")
            } else {
                Failure::new(0x386, Msg::InvalidBios, "this ROM requires a signed capsule")
            });
        }
        if capsule && !self.upload_capsule()? {
            return Err(Failure::new(0x386, Msg::InvalidBios, "firmware rejected the capsule"));
        }
        let bb = &self.new.boot_block;
        let n = self.payload.image.len();
        if bb.len as usize > n || bb.len as usize % PAGE != 0 {
            return Err(Failure::new(0x386, Msg::InvalidBios, "implausible boot block"));
        }
        // It is written from the end of the image, so that is where it must be.
        if bb.len != 0 && bb.range(n) != Some(n - bb.len as usize..n) {
            return Err(Failure::new(0x386, Msg::InvalidBios, "boot block is not at the end"));
        }
        // Two unknown models compared equal in the original; that is no match.
        let model = self.new.model.trim_end();
        if model.is_empty() || model != self.current.model.trim_end() {
            if !self.opts.force {
                return Err(Failure::new(
                    600,
                    Msg::ModelMismatched,
                    format!("{} / {}", self.new.model, self.current.model),
                ));
            }
            self.warning = Some(Msg::ModelMismatched);
        }
        let newer = match (image::date_key(&self.new.date), image::date_key(&self.current.date)) {
            (Some(n), Some(c)) => n > c,
            _ => false,
        };
        if !newer {
            if !self.opts.force && !self.opts.no_date {
                return Err(Failure::new(
                    0x259,
                    Msg::Downgrade,
                    format!("{} / {}", self.new.date, self.current.date),
                ));
            }
            self.warning.get_or_insert(Msg::Downgrade);
        }
        Ok(())
    }

    /// 40772F: streams header and image through the page. A short last chunk
    /// leaves the previous contents behind it, exactly as the original does.
    fn upload_capsule(&mut self) -> Res<bool> {
        let all = [&self.payload.capsule_header[..], &self.payload.image[..]].concat();
        for (i, c) in all.chunks(PAGE).enumerate() {
            self.fw.write_page(0, c)?;
            self.call(FCPW, (i * PAGE) as u32)?;
        }
        Ok(self.call(FCPP, 0)? == 0)
    }

    /// 4037F6: carries machine-specific regions over and decides whether the
    /// boot block has to be rewritten.
    fn merge(&mut self, rom: &[u8], emit: &dyn Fn(Event)) -> Res<bool> {
        let cur = image::parse(rom, self.extended)
            .ok_or_else(|| Failure::new(0x131, Msg::UnknownBiosVer, ""))?;
        if self.new.no_table || cur.no_table {
            emit(Event::Log("No region table: nothing is carried over.".into()));
            return Ok(true);
        }
        let img = &mut self.payload.image;
        let (n, bb) = (img.len(), self.new.boot_block);
        let mut same = false;
        if bb.len != 0 && bb.len == cur.boot_block.len {
            if let (Some(a), Some(b)) = (bb.range(n), cur.boot_block.range(rom.len())) {
                same = img[a] == rom[b];
            }
        }
        for (i, (a, b)) in self.new.preserve.iter().zip(&cur.preserve).enumerate() {
            if a.len == 0 || a.len != b.len {
                emit(Event::Log(format!("Region {i} changed size and is not carried over.")));
                continue;
            }
            let (Some(dst), Some(src)) = (a.range(n), b.range(rom.len())) else {
                return Err(Failure::new(0x386, Msg::InvalidBios, format!("region {i} is out of range")));
            };
            img[dst].copy_from_slice(&rom[src]);
        }
        Ok(!same)
    }

    /// Runs the update, retrying like the original. On failure the caller may
    /// call this again; the ROM must then be assumed to be unbootable.
    pub fn flash(&mut self, emit: &dyn Fn(Event)) -> Res<()> {
        if self.write_boot_block.is_none() {
            let rom = self.fw.read_rom(self.rom_size)?;
            self.save_backup(&rom, emit)?;
            self.write_boot_block = Some(self.merge(&rom, emit)?);
        }
        let boot = self.write_boot_block.unwrap();
        loop {
            self.attempts += 1;
            emit(Event::Log(format!("Attempt {}", self.attempts)));
            match self.attempt(boot, emit) {
                Ok(()) => break,
                Err(e) if self.attempts < ATTEMPTS => {
                    emit(Event::Log(format!("Failed (code {:#x}) {}; retrying.", e.code, e.detail)));
                    if self.current.needs_capsule && !self.upload_capsule()? {
                        emit(Event::Log("Firmware rejected the capsule.".into()));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        self.dirty = false;
        self.succeeded = true;
        let mut leave = || -> Res<()> {
            if self.extended {
                self.call(FLSH, 2)?;
            }
            self.leave()?;
            if self.ecsr & 1 != 0 {
                self.call(ECSR, 2)?;
            }
            Ok(())
        };
        // The new image is verified at this point, so this is not fatal.
        if let Err(e) = leave() {
            emit(Event::Log(format!("While leaving flash mode: {}", e.detail)));
        }
        Ok(())
    }

    fn attempt(&mut self, boot: bool, emit: &dyn Fn(Event)) -> Res<()> {
        for p in [Phase::Erase, Phase::Flash, Phase::Verify] {
            emit(Event::Progress(p, 0.0));
        }
        self.dirty = true;
        emit(Event::Phase(Phase::Erase));
        self.erase(boot, emit)?;
        emit(Event::Phase(Phase::Flash));
        self.write(boot, emit)?;
        emit(Event::Phase(Phase::Verify));
        self.verify(emit)
    }

    /// 403C4B
    fn erase(&mut self, boot: bool, emit: &dyn Fn(Event)) -> Res<()> {
        let fail = || Failure::new(0x1f5, Msg::EraseFailed, "");
        let arg = u32::from(boot) | if self.opts.no_default { 0x8000 } else { 0 };
        let mut busy = self.call(FERS, arg)?;
        let mut polls = 0;
        while busy != 0 {
            polls += 1;
            if polls > ERASE_POLLS {
                return Err(fail());
            }
            if polls % 10 == 0 {
                emit(Event::Progress(Phase::Erase, polls as f64 / ERASE_POLLS as f64));
            }
            pause(10);
            busy = self.call(FERS, 2)?;
        }
        if !self.payload.me.is_empty() {
            self.fw.write_page(0, &[self.me_modes.before])?;
            self.call(FIME, 4)?;
            let r = self.call(FIME, 1)?;
            if !self.poll_me(r, 0x8001)? {
                emit(Event::Log("ME region erase timed out; continuing as WinFlash does.".into()));
            }
        }
        emit(Event::Progress(Phase::Erase, 1.0));
        Ok(())
    }

    fn poll_me(&mut self, mut r: u32, arg: u32) -> Res<bool> {
        for _ in 0..REGION_POLLS {
            if r == 0 {
                break;
            }
            pause(10);
            r = self.call(FIME, arg)?;
        }
        Ok(r == 0)
    }

    /// 403F2E
    fn write(&mut self, boot: bool, emit: &dyn Fn(Event)) -> Res<()> {
        let n = self.payload.image.len();
        let split = n - self.new.boot_block.len as usize;
        // The boot block goes first, then the rest from the bottom up.
        let boot_pages = if boot { split..n } else { n..n };
        let order: Vec<usize> = boot_pages.step_by(PAGE).chain((0..split).step_by(PAGE)).collect();
        for (i, &off) in order.iter().enumerate() {
            self.write_rom_page(off)?;
            emit(Event::Progress(Phase::Flash, (i + 1) as f64 / order.len() as f64));
        }
        for off in (0..self.payload.ec.len()).step_by(PAGE) {
            self.fw.write_page(0, &(off as u32).to_le_bytes())?;
            self.call(FREC, 0x8000)?;
            self.fw.write_page(0, &self.payload.ec[off..off + PAGE])?;
            if self.call(FREC, 1)? != 0 {
                return Err(Failure::new(0x201, Msg::FlashFailed, format!("EC firmware at {off:#x}")));
            }
        }
        if !self.payload.me.is_empty() {
            for off in (0..self.payload.me.len()).step_by(PAGE) {
                self.fw.write_page(0, &(off as u32).to_le_bytes())?;
                self.call(FIME, 0x8000)?;
                self.fw.write_page(0, &self.payload.me[off..off + PAGE])?;
                let r = self.call(FIME, 2)?;
                if !self.poll_me(r, 0x8002)? {
                    return Err(Failure::new(0x201, Msg::FlashFailed, format!("ME region at {off:#x}")));
                }
            }
            self.fw.write_page(0, &[self.me_modes.after])?;
            self.call(FIME, 5)?;
        }
        Ok(())
    }

    fn write_rom_page(&mut self, off: usize) -> Res<()> {
        let n = self.payload.image.len();
        self.fw.write_page(0, &self.payload.image[off..off + PAGE])?;
        let addr = (off as u32).wrapping_sub(n as u32);
        let mut done = self.call(FWRI, addr)?;
        let mut stalled = 0;
        while done < PAGE as u32 {
            pause(1); // the original polls without a pause
            let now = self.call(FWRP, 0)?;
            stalled = if now == done { stalled + 1 } else { 0 };
            done = now;
            if stalled == 3 {
                break;
            }
        }
        if done != PAGE as u32 {
            let d = format!("page {addr:#x}: {done:#x} bytes written");
            return Err(Failure::new(0x201, Msg::FlashFailed, d));
        }
        pause(10);
        Ok(())
    }

    /// 404621
    fn verify(&mut self, emit: &dyn Fn(Event)) -> Res<()> {
        let n = self.payload.image.len();
        // Read in pieces so that the bar moves.
        const STEP: usize = 0x10000;
        let info = if self.extended { &self.current } else { &self.new };
        let ignore: Vec<_> = info.verify_ignore.iter().filter_map(|r| r.range(n)).collect();
        for off in (0..n).step_by(STEP) {
            let len = STEP.min(n - off);
            let rom = self.fw.read_phys((off as u32).wrapping_sub(n as u32), len)?;
            let img = &self.payload.image[off..off + len];
            for i in (0..len).step_by(4) {
                if rom[i..i + 4] != img[i..i + 4] && !ignore.iter().any(|r| r.contains(&(off + i))) {
                    let d = format!("difference at offset {:#x}", off + i);
                    return Err(Failure::new(0x20a, Msg::VerifyFailed, d));
                }
            }
            emit(Event::Progress(Phase::Verify, (off + len) as f64 / n as f64));
        }
        Ok(())
    }

    /// Not in the original: keep a copy of what is about to be erased.
    fn save_backup(&mut self, rom: &[u8], emit: &dyn Fn(Event)) -> Res<()> {
        let fail = |d: String| Failure::new(800, Msg::BackupFailed, d);
        let Some(dir) = self.opts.backup_dir.clone() else {
            return if self.fw.is_hardware() { Err(fail("no backup directory".into())) } else { Ok(()) };
        };
        let name = format!("{}-{}.rom", safe_name(&self.current.model), safe_name(&self.current.date));
        // Never overwrite an earlier backup.
        let path = (0..1000)
            .map(|i| if i == 0 { dir.join(&name) } else { dir.join(format!("{name}.{i}")) })
            .find(|p| !p.exists())
            .ok_or_else(|| fail("too many backups".into()))?;
        let write = || -> std::io::Result<bool> {
            use std::io::Write;
            std::fs::create_dir_all(&dir)?;
            let mut f = std::fs::File::create_new(&path)?;
            f.write_all(rom)?;
            f.sync_all()?;
            Ok(std::fs::read(&path)? == rom)
        };
        match write() {
            Ok(true) => {
                emit(Event::Log(format!("Installed BIOS saved to {}", path.display())));
                self.backup = Some(path);
                Ok(())
            }
            Ok(false) => Err(fail(format!("{} reads back differently", path.display()))),
            Err(e) => Err(fail(format!("{}: {e}", path.display()))),
        }
    }

    pub fn backup(&self) -> Option<&Path> {
        self.backup.as_deref()
    }

    pub fn is_hardware(&self) -> bool {
        self.fw.is_hardware()
    }

    fn leave(&mut self) -> Res<()> {
        self.in_flash_mode = false;
        self.call(FLSH, 1).map(drop)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.in_flash_mode {
            let _ = self.leave();
        }
    }
}

fn safe_name(s: &str) -> String {
    let s: String = s.trim().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if s.is_empty() { "unknown".into() } else { s }
}

/// 40326A: leaves the file where the BIOS's crash recovery looks for it,
/// `EFI\ASUS\<model>.BIN` on the EFI system partition.
pub fn copy_to_esp(file: &[u8], model: &str, esp: &Path) -> std::io::Result<PathBuf> {
    let dir = esp.join("EFI/ASUS");
    std::fs::create_dir_all(&dir)?;
    let name = safe_name(model.split(' ').next().unwrap_or(""));
    let path = dir.join(format!("{name}.BIN"));
    std::fs::write(&path, file)?;
    Ok(path)
}

pub fn find_esp() -> Option<PathBuf> {
    ["/efi", "/boot/efi", "/boot"].iter().map(PathBuf::from).find(|p| p.join("EFI").is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{sample_image, Fault, Simulator};
    use std::sync::{Arc, Mutex};

    /// Lets a test look at the simulator after the session consumed it.
    struct Shared(Arc<Mutex<Simulator>>);
    impl Firmware for Shared {
        fn call(&mut self, m: u32, a: u32) -> Result<u32> { self.0.lock().unwrap().call(m, a) }
        fn write_page(&mut self, o: usize, d: &[u8]) -> Result<()> { self.0.lock().unwrap().write_page(o, d) }
        fn read_page(&mut self) -> Result<Vec<u8>> { self.0.lock().unwrap().read_page() }
        fn page_phys(&self) -> u32 { self.0.lock().unwrap().page_phys() }
        fn read_phys(&mut self, a: u32, l: usize) -> Result<Vec<u8>> { self.0.lock().unwrap().read_phys(a, l) }
        fn is_hardware(&self) -> bool { false }
    }
    use crate::firmware::Result;

    fn old() -> Vec<u8> { sample_image("K53SV", "0204", "03/20/12", 0x11, false) }
    fn new() -> Vec<u8> { sample_image("K53SV", "0310", "01/05/2013", 0x77, false) }

    fn open(rom: Vec<u8>, file: &[u8], opts: Options, fault: Fault) -> (Arc<Mutex<Simulator>>, Res<Session>) {
        let mut s = Simulator::new(rom).unwrap();
        s.fault = fault;
        let s = Arc::new(Mutex::new(s));
        let r = Session::open(Box::new(Shared(s.clone())), file, opts);
        (s, r)
    }
    fn code(r: Res<Session>) -> u32 { r.err().expect("should be refused").code }
    fn quiet(_: Event) {}

    #[test]
    fn full_update() {
        let (sim, s) = open(old(), &new(), Options::default(), Fault::None);
        let mut s = s.unwrap();
        assert_eq!((s.current.version.as_str(), s.new.version.as_str()), ("0204", "0310"));
        s.flash(&quiet).unwrap();
        drop(s);
        let sim = sim.lock().unwrap();
        let mut want = new();
        want[0x2000..0x3000].copy_from_slice(&old()[0x2000..0x3000]);
        assert!(sim.rom == want, "preserved region kept, everything else replaced");
        // Boot block differs: it is erased and written first.
        assert!(sim.log.contains(&(FERS, 1)));
        assert_eq!(sim.log.iter().find(|c| c.0 == FWRI), Some(&(FWRI, 0xffff_0000)));
        assert_eq!(sim.log.iter().filter(|c| c.0 == FWRI).count(), 0x80);
        // Leaves flash mode exactly once.
        assert_eq!(sim.log.iter().filter(|c| **c == (FLSH, 1)).count(), 1);
    }

    #[test]
    fn unchanged_boot_block_is_left_alone() {
        let mut rom = new();
        rom[0x3000] ^= 1;
        let opts = Options { no_date: true, ..Default::default() };
        let (sim, s) = open(rom, &new(), opts, Fault::None);
        let mut s = s.unwrap();
        assert_eq!(s.warning, Some(Msg::Downgrade));
        s.flash(&quiet).unwrap();
        let sim = sim.lock().unwrap();
        assert!(sim.log.contains(&(FERS, 0)));
        assert!(!sim.log.iter().any(|c| c.0 == FWRI && c.1 >= 0xffff_0000));
    }

    #[test]
    fn refusals() {
        let d = Options::default;
        assert_eq!(code(open(new(), &old(), d(), Fault::None).1), 0x259);
        let other = sample_image("X55A", "0310", "01/05/2013", 0x77, false);
        assert_eq!(code(open(old(), &other, d(), Fault::None).1), 600);
        assert_eq!(code(open(old(), &new()[..0x7f001], d(), Fault::None).1), 300);
        assert_eq!(code(open(old(), &vec![0; 0x80000], d(), Fault::None).1), 0x130);
        assert_eq!(code(open(old(), &new(), d(), Fault::NoPower).1), 0x322);
        let nameless = |v| sample_image("", v, if v == "2" { "01/05/2013" } else { "03/20/12" }, 0, false);
        assert_eq!(code(open(nameless("1"), &nameless("2"), d(), Fault::None).1), 600);
        let mut big = vec![0; 0x80000];
        big.extend(new());
        assert_eq!(code(open(old(), &big, d(), Fault::None).1), 300);
        // Refusing must leave flash mode and touch nothing.
        let (sim, r) = open(new(), &old(), d(), Fault::None);
        drop(r);
        let sim = sim.lock().unwrap();
        assert_eq!(sim.log.last(), Some(&(FLSH, 1)));
        assert!(!sim.log.iter().any(|c| c.0 == FERS || c.0 == FWRI));
        assert!(sim.rom == new());
    }

    #[test]
    fn capsules() {
        let rom = sample_image("K53SV", "0204", "03/20/12", 0x11, true);
        let img = sample_image("K53SV", "0310", "01/05/2013", 0x77, true);
        assert_eq!(code(open(rom.clone(), &img, Options::default(), Fault::None).1), 0x386);
        let mut cap = image::CAPSULE_GUID.to_vec();
        cap.resize(0x800, 0);
        cap[0x1c..0x1e].copy_from_slice(&0x800u16.to_le_bytes());
        cap.extend(&img);
        assert_eq!(code(open(old(), &cap, Options::default(), Fault::None).1), 0x2c4);
        let (sim, s) = open(rom, &cap, Options::default(), Fault::None);
        s.unwrap().flash(&quiet).unwrap();
        assert!(sim.lock().unwrap().rom[0x3000..] == img[0x3000..]);
    }

    #[test]
    fn transient_faults_are_retried() {
        for f in [Fault::EraseOnce, Fault::CorruptOnce] {
            let (sim, s) = open(old(), &new(), Options::default(), f);
            let mut s = s.unwrap();
            s.flash(&quiet).unwrap();
            assert_eq!(s.attempts, 2, "{f:?}");
            assert!(sim.lock().unwrap().rom[0x3000..] == new()[0x3000..]);
            // The preserved region must survive a retry after the erase.
            assert!(sim.lock().unwrap().rom[0x2000..0x3000] == old()[0x2000..0x3000]);
        }
    }

    #[test]
    fn permanent_fault_gives_up_and_stays_dirty() {
        let (sim, s) = open(old(), &new(), Options::default(), Fault::WriteStall);
        let mut s = s.unwrap();
        assert_eq!(s.flash(&quiet).unwrap_err().code, 0x201);
        assert_eq!(s.attempts, ATTEMPTS);
        assert!(s.dirty && !s.succeeded);
        // The user presses Flash again once the fault is gone.
        sim.lock().unwrap().fault = Fault::None;
        s.flash(&quiet).unwrap();
        assert!(!s.dirty && s.succeeded);
        assert!(sim.lock().unwrap().rom[0x2000..0x3000] == old()[0x2000..0x3000]);
    }

    #[test]
    fn unreadable_rom_is_never_erased() {
        let (sim, s) = open(old(), &new(), Options::default(), Fault::None);
        let mut s = s.unwrap();
        sim.lock().unwrap().fault = Fault::ReadError;
        assert!(s.flash(&quiet).is_err());
        assert!(!s.dirty);
        assert!(!sim.lock().unwrap().log.iter().any(|c| c.0 == FERS));
    }

    #[test]
    fn backup_is_written_and_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("winflash-test-{}", std::process::id()));
        for _ in 0..2 {
            let opts = Options { backup_dir: Some(dir.clone()), ..Default::default() };
            let mut s = open(old(), &new(), opts, Fault::None).1.unwrap();
            s.flash(&quiet).unwrap();
            assert!(std::fs::read(s.backup().unwrap()).unwrap() == old());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();

        let opts = Options { backup_dir: Some("/proc/nope".into()), ..Default::default() };
        let (sim, s) = open(old(), &new(), opts, Fault::None);
        assert_eq!(s.unwrap().flash(&quiet).unwrap_err().code, 800);
        assert!(!sim.lock().unwrap().log.iter().any(|c| c.0 == FERS));
    }
}
