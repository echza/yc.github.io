//! BIOS image formats understood by WinFlash 2.41.1.
//!
//! Addresses in ASUS's tables are 32-bit physical addresses of a ROM that ends
//! at 4 GiB, so `addr + rom_len` (wrapping) is an offset into the dump.

/// EFI GUID 4A3CA68B-7723-48FB-803D-578CC1FEC44D (AMI Aptio signed capsule).
pub const CAPSULE_GUID: [u8; 16] = [
    0x8b, 0xa6, 0x3c, 0x4a, 0x23, 0x77, 0xfb, 0x48, 0x80, 0x3d, 0x57, 0x8c, 0xc1, 0xfe, 0xc4, 0x4d,
];
/// The original copies region tables into 0xF0-byte buffers.
pub const MAX_REGIONS: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Region {
    pub addr: u32,
    pub len: u32,
}

impl Region {
    /// Byte range of this region in a dump of `rom_len` bytes ending at 4 GiB.
    pub fn range(&self, rom_len: usize) -> Option<std::ops::Range<usize>> {
        let start = self.addr as u64 + rom_len as u64;
        let start = start.checked_sub(1 << 32)? as usize;
        let end = start.checked_add(self.len as usize)?;
        (end <= rom_len).then_some(start..end)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BiosInfo {
    pub model: String,
    pub version: String,
    /// As stored: MM/DD/YY or MM/DD/YYYY.
    pub date: String,
    pub boot_block: Region,
    /// Copied from the installed ROM into the new image before flashing.
    pub preserve: Vec<Region>,
    /// Allowed to differ when verifying.
    pub verify_ignore: Vec<Region>,
    /// No usable region table: rewrite everything, preserve nothing.
    pub no_table: bool,
    /// The installed ROM only accepts signed capsules.
    pub needs_capsule: bool,
}

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o.checked_add(2)?)?.try_into().ok()?))
}
pub fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o.checked_add(4)?)?.try_into().ok()?))
}

pub fn cstr(d: &[u8], o: usize) -> String {
    let s = d.get(o..).unwrap_or(&[]);
    let s = &s[..s.len().min(64)];
    let n = s.iter().position(|&b| b == 0).unwrap_or(s.len());
    s[..n].iter().map(|&b| if (32..127).contains(&b) { b as char } else { '?' }).collect()
}

fn regions(d: &[u8], o: usize, n: u32) -> Option<Vec<Region>> {
    if n as usize > MAX_REGIONS {
        return None;
    }
    (0..n as usize)
        .map(|i| Some(Region { addr: u32_at(d, o + i * 8)?, len: u32_at(d, o + i * 8 + 4)? }))
        .collect()
}

/// Boot-block entries keep attributes in the low byte of the address.
fn boot_block(d: &[u8], o: usize) -> Option<Region> {
    Some(Region { addr: u32_at(d, o)? & 0xffff_ff00, len: u32_at(d, o + 4)? })
}

/// Extended layout (firmware with an `EXTF` table of version >= 0x20).
/// The last matching structure wins, as in the original.
pub fn parse_extended(d: &[u8]) -> Option<BiosInfo> {
    let mut found = None;
    for (p, w) in d.windows(8).enumerate() {
        if w != b"BIOSINFO" {
            continue;
        }
        let Some(&ver) = d.get(p + 8) else { continue };
        if !(0x10..0x80).contains(&ver) {
            continue; // signed comparison in the original
        }
        let parse = || {
            let n = u32_at(d, p + 0x28)?;
            let preserve = regions(d, p + 0x2c, n)?;
            let q = p + 0x2c + 8 * n as usize;
            Some(BiosInfo {
                version: cstr(d, p + u16_at(d, p + 0x0a)? as usize),
                date: cstr(d, p + u16_at(d, p + 0x0c)? as usize),
                model: cstr(d, p + u16_at(d, p + 0x10)? as usize),
                boot_block: boot_block(d, p + 0x20)?,
                verify_ignore: regions(d, q + 4, u32_at(d, q)?)?,
                preserve,
                no_table: false,
                needs_capsule: ver >= 0x20,
            })
        };
        if let Some(i) = parse() {
            found = Some(i);
        }
    }
    found
}

/// Legacy layout: version/date from `BIOSINFO` or `*BBSS*`, regions from `MyBB`.
pub fn parse_legacy(d: &[u8]) -> Option<BiosInfo> {
    let tail_off = d.len().checked_sub(0x10000)?;
    let tail = &d[tail_off..];
    let (version, date) = legacy_biosinfo(d).or_else(|| bbss(tail))?;
    let mut info = BiosInfo { version, date, no_table: true, ..Default::default() };

    let Some(p) = (0..0x10000 - 4).step_by(0x10).find(|&p| &tail[p..p + 4] == b"MyBB") else {
        return Some(info);
    };
    let flags = *tail.get(p + 0x10)?;
    if flags & 0x80 != 0 {
        return Some(info);
    }
    let n = u32_at(tail, p + 0x18)?;
    let Some(preserve) = regions(tail, p + 0x1c, n) else { return Some(info) };
    let q = p + 0x1c + 8 * n as usize;
    info.boot_block = boot_block(tail, p + 0x10)?;
    info.preserve = preserve;
    info.model = cstr(tail, q);
    info.no_table = false;
    if flags >= 0x10 {
        // The count is truncated to 16 bits in the original.
        let m = u32_at(tail, q + 8)? & 0xffff;
        info.verify_ignore = regions(tail, q + 12, m)?;
    }
    Some(info)
}

fn legacy_biosinfo(d: &[u8]) -> Option<(String, String)> {
    let p = (0..d.len().saturating_sub(16)).step_by(4).find(|&p| &d[p..p + 8] == b"BIOSINFO")?;
    let base = if d[p + 8] == 1 { p } else { p.checked_sub(8)? };
    Some((
        cstr(d, base + u16_at(d, p + 10)? as usize),
        cstr(d, base + u16_at(d, p + 12)? as usize),
    ))
}

fn bbss(tail: &[u8]) -> Option<(String, String)> {
    let p = (0..tail.len() - 6).step_by(4).find(|&p| &tail[p..p + 6] == b"*BBSS*")?;
    if p < 4 || tail[p - 2] != 0x33 || tail[p - 1] != 0xcc {
        return None;
    }
    let t = u16_at(tail, p - 4)? as usize;
    Some((cstr(tail, u16_at(tail, t)? as usize), cstr(tail, u16_at(tail, t + 2)? as usize)))
}

pub fn parse(d: &[u8], extended: bool) -> Option<BiosInfo> {
    if extended { parse_extended(d) } else { parse_legacy(d) }
}

/// Sortable YYYYMMDD. The original did not expand two-digit years, so it
/// misordered them against four-digit ones; that is corrected here.
pub fn date_key(s: &str) -> Option<u32> {
    let mut it = s.trim().split(['/', '-', '.']).map(|p| p.parse::<u32>().ok());
    let (m, d, mut y) = (it.next()??, it.next()??, it.next()??);
    if y < 100 {
        y += if y >= 80 { 1900 } else { 2000 };
    }
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some(y * 10000 + m * 100 + d)
}

/// Splits an Aptio capsule header off. Returns `(header, body)`.
pub fn split_capsule(d: &[u8]) -> Option<(&[u8], &[u8])> {
    if d.get(..16)? != CAPSULE_GUID {
        return None;
    }
    let n = u16_at(d, 0x1c)? as usize;
    (n >= 0x1e && n < d.len()).then(|| d.split_at(n))
}

// ---- multi-image container ("_BS_") -----------------------------------------

pub const BS_HEADER: usize = 0x44;

#[derive(Debug, Clone)]
pub struct Entry {
    /// Header plus extension, handed to the firmware unmodified.
    pub header: Vec<u8>,
    data: usize,
    len: usize,
    key: u32,
}

pub fn is_container(d: &[u8]) -> bool {
    d.len() >= BS_HEADER && &d[..4] == b"_BS_"
}

pub fn container_entries(d: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while let Some(h) = d.get(p..p + BS_HEADER) {
        if &h[..4] != b"_BS_" {
            break;
        }
        let hdr = u16_at(h, 6).unwrap() as usize;
        let data = u16_at(h, 8).unwrap() as usize;
        let len = u16_at(h, 0xa).unwrap() as usize | (u16_at(h, 0xc).unwrap() as usize) << 16;
        if hdr < BS_HEADER || data < hdr || len == 0 {
            break;
        }
        let (Some(header), Some(_)) = (d.get(p..p + hdr), d.get(p + data..p + data + len)) else {
            break;
        };
        out.push(Entry {
            header: header.to_vec(),
            data: p + data,
            len,
            key: u32_at(h, 0x20).unwrap(),
        });
        p += data + len;
    }
    out
}

/// XOR keystream: the key rotated by the dword index mod 32, leftwards when
/// its top bit is set and rightwards otherwise. The operation is an involution.
pub fn xor_stream(key: u32, d: &mut [u8]) {
    for (i, w) in d.chunks_exact_mut(4).enumerate() {
        let r = (i % 32) as u32;
        let k = if key >> 31 != 0 { key.rotate_left(r) } else { key.rotate_right(r) };
        for (b, k) in w.iter_mut().zip(k.to_le_bytes()) {
            *b ^= k;
        }
    }
}

fn dword_sum(d: &[u8]) -> u32 {
    d.chunks(4).fold(0u32, |s, c| {
        let mut w = [0; 4];
        w[..c.len()].copy_from_slice(c);
        s.wrapping_add(u32::from_le_bytes(w))
    })
}

/// Decodes an entry and checks it. `None` means the payload is damaged.
pub fn decode_entry(file: &[u8], e: &Entry) -> Option<Vec<u8>> {
    // Whole 256-byte blocks only, as the original does.
    let mut img = file.get(e.data..e.data + (e.len & !0xff))?.to_vec();
    xor_stream(e.key, &mut img);
    verify_entry(&img, &e.header, e.len as u32).then_some(img)
}

/// Checks the block checksum, the tail signature and the AMI module chain.
fn verify_entry(img: &[u8], h: &[u8], size: u32) -> bool {
    let check = || -> Option<bool> {
        if u16_at(h, 0x10)? < 0x44 {
            return Some(false);
        }
        // Offsets are relative to a 1 MiB window for images up to that size.
        let bias = if size <= 0x10_0000 { size.wrapping_sub(0x10_0000) } else { 0 };
        let at = |v: u32| v.wrapping_sub(bias) as usize;
        let slice = |o: usize, n: usize| img.get(o..o.checked_add(n)?);

        let block = slice(at(u32_at(h, 0x24)?), u32_at(h, 0x28)? as usize)?;
        if dword_sum(block) != 0 {
            return Some(false);
        }
        let sig = at(u32_at(h, 0x2c)?.wrapping_add(0xf0000));
        if u32_at(img, sig)? != u32_at(h, 0x30)? {
            return Some(false);
        }
        let head = slice(at(u32_at(h, 0x34)?), 0x16)?;
        let (mut off, mut seg) = (u16_at(head, 0x12)? as u32, u16_at(head, 0x14)? as u32);
        let skip = h.get(0x3c..0x44)?;
        let mut total = 0u32;
        // Bounded so that a cyclic chain cannot hang the program.
        for _ in 0..4096 {
            match (off, seg) {
                (0xffff, 0xffff) => return Some(total == u32_at(h, 0x38)?),
                (0, 0) => return Some(false),
                _ => {}
            }
            let p = at((seg * 0x10 + off).wrapping_sub(8));
            let m = slice(p, 0x14)?;
            if !skip.contains(&m[0xe]) {
                let body = slice(p + 0x14, u32_at(m, 0)? as usize)?;
                if dword_sum(m).wrapping_add(dword_sum(body)) != 0 {
                    return Some(false);
                }
                total = total.wrapping_add(u32_at(m, 4)?);
            }
            (off, seg) = (u16_at(m, 8)? as u32, u16_at(m, 0xa)? as u32);
        }
        Some(false)
    };
    check().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date_key("03/20/12"), Some(20120320));
        assert_eq!(date_key("12/31/1999"), Some(19991231));
        assert!(date_key("01/02/13") > date_key("12/31/2012"));
        assert_eq!(date_key("garbage"), None);
    }

    #[test]
    fn region_range() {
        let r = Region { addr: 0xffff_0000, len: 0x10000 };
        assert_eq!(r.range(0x100000), Some(0xf0000..0x100000));
        assert_eq!(Region { addr: 0xffff_0000, len: 0x10001 }.range(0x100000), None);
        assert_eq!(Region { addr: 0, len: 4 }.range(0x100000), None);
    }

    #[test]
    fn keystream_matches_reference() {
        // Bit-at-a-time transcription of the routines at 40E566 and 40E59F.
        for key in [0x1234_5679u32, 0x9234_5678] {
            let mut d = vec![0u8; 0x200];
            xor_stream(key, &mut d);
            for i in 0..0x80 {
                let mut k = key;
                for _ in 0..(i % 32) {
                    k = if key & 0x8000_0000 != 0 {
                        (k << 1) | (k >> 31)
                    } else {
                        (k >> 1) | (k & 1) << 31
                    };
                }
                assert_eq!(u32_at(&d, i * 4), Some(k));
            }
        }
    }

    #[test]
    fn legacy_tables() {
        let mut d = vec![0xff; 0x20000];
        d[0x100..0x110].copy_from_slice(b"BIOSINFO\x01\0\x10\0\x18\0\0\0");
        d[0x110..0x115].copy_from_slice(b"0204\0");
        d[0x118..0x121].copy_from_slice(b"03/20/12\0");
        let p = 0x1f000;
        d[p..p + 4].copy_from_slice(b"MyBB");
        let mut w = |o: usize, v: u32| d[p + o..p + o + 4].copy_from_slice(&v.to_le_bytes());
        w(0x10, 0xffff_0010);
        w(0x14, 0x10000);
        w(0x18, 1);
        w(0x1c, 0xfffe_1000);
        w(0x20, 0x1000);
        w(0x24, u32::from_le_bytes(*b"F3J\0"));
        w(0x2c, 1);
        w(0x30, 0xfffe_1000);
        w(0x34, 0x1000);
        let i = parse(&d, false).unwrap();
        assert_eq!((i.version.as_str(), i.date.as_str(), i.model.as_str()), ("0204", "03/20/12", "F3J"));
        assert_eq!(i.boot_block, Region { addr: 0xffff_0000, len: 0x10000 });
        assert_eq!(i.preserve, i.verify_ignore);
        assert!(!i.no_table);
    }

    /// The metadata table of a real file, K56CMAS.209, at its real offset.
    #[test]
    fn real_k56cm_table() {
        const LEN: usize = 0x600000;
        let mut d = vec![0xff; LEN];
        let p = 0x5c3c94;
        d[p..p + 0xc0].fill(0);
        d[p..p + 0x12].copy_from_slice(b"BIOSINFO\x20\0\x50\0\x60\0\xa0\0\xb0\0");
        let words = [
            0xfff6_4000u32, 0x9c000, // boot block
            1, 0xffa3_0000, 0x10000,
            3, 0xffa1_0000, 0x20000, 0xffa4_0000, 0x10000, 0xffa0_0000, 0x10000,
        ];
        for (i, w) in words.iter().enumerate() {
            d[p + 0x20 + i * 4..p + 0x24 + i * 4].copy_from_slice(&w.to_le_bytes());
        }
        d[p + 0x50..p + 0x53].copy_from_slice(b"209");
        d[p + 0x60..p + 0x6a].copy_from_slice(b"11/19/2012");
        d[p + 0xb0..p + 0xb5].copy_from_slice(b"K56CM");

        let i = parse(&d, true).unwrap();
        assert_eq!((i.model.as_str(), i.version.as_str(), i.date.as_str()), ("K56CM", "209", "11/19/2012"));
        assert!(i.needs_capsule);
        assert_eq!(i.boot_block.range(LEN), Some(0x564000..LEN));
        assert_eq!(i.preserve[0].range(LEN), Some(0x30000..0x40000));
        assert_eq!(i.verify_ignore.len(), 3);
    }

    fn container_fixture() -> (Vec<u8>, Vec<u8>) {
        let size = 0x100000usize;
        let mut img = vec![0u8; size];
        let mut put = |o: usize, v: u32| img[o..o + 4].copy_from_slice(&v.to_le_bytes());
        put(0x100, 5);
        put(0x104, 5u32.wrapping_neg());
        put(0xf0040, 0xCAFE_F00D);
        // Chain head at 0x200 -> module header at linear 0x400 (pointer - 8).
        put(0x210, 0x0408 << 16);
        put(0x400, 6); // body length
        put(0x408, 0xffff_ffff); // end of chain
        img[0x40e] = 0x42;
        img[0x414..0x41a].copy_from_slice(b"module");
        let s = dword_sum(&img[0x400..0x414]).wrapping_add(dword_sum(&img[0x414..0x41a]));
        let sum = s.wrapping_neg();
        img[0x404..0x408].copy_from_slice(&sum.to_le_bytes());

        let mut h = vec![0u8; 0x48];
        h[..4].copy_from_slice(b"_BS_");
        h[6..8].copy_from_slice(&0x48u16.to_le_bytes());
        h[8..10].copy_from_slice(&0x50u16.to_le_bytes());
        h[0xa..0xe].copy_from_slice(&(size as u32).to_le_bytes());
        h[0x10..0x12].copy_from_slice(&0x44u16.to_le_bytes());
        for (o, v) in [
            (0x20, 0x8123_4567),
            (0x24, 0x100),
            (0x28, 8),
            (0x2c, 0x40),
            (0x30, 0xCAFE_F00D),
            (0x34, 0x200),
            (0x38, sum),
        ] {
            h[o..o + 4].copy_from_slice(&u32::to_le_bytes(v));
        }
        let mut enc = img.clone();
        xor_stream(0x8123_4567, &mut enc);
        let mut f = h;
        f.resize(0x50, 0);
        f.extend(enc);
        (f, img)
    }

    #[test]
    fn container_roundtrip_and_damage() {
        let (one, img) = container_fixture();
        let mut f = one.clone();
        f.extend(&one);
        let e = container_entries(&f);
        assert_eq!(e.len(), 2);
        assert_eq!(decode_entry(&f, &e[1]).as_deref(), Some(&img[..]));
        f[0x50 + 0x415] ^= 1;
        assert!(decode_entry(&f, &e[0]).is_none());
        assert!(decode_entry(&f, &e[1]).is_some());
    }

    #[test]
    fn garbage_never_panics() {
        let mut x = 1u32;
        for round in 0..60 {
            let mut d: Vec<u8> = (0..0x10400)
                .map(|_| {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    (x >> 24) as u8
                })
                .collect();
            let end = d.len();
            for p in [0, 0x400, 0x8000, end - 0x10, end - 8] {
                let tag: &[u8] = [&b"BIOSINFO"[..], b"MyBB", b"*BBSS*", b"_BS_"][round % 4];
                let n = tag.len().min(end - p);
                d[p..p + n].copy_from_slice(&tag[..n]);
            }
            parse(&d, true);
            parse(&d, false);
            parse(&d[..round], true);
            parse(&d[..round], false);
            for e in container_entries(&d) {
                decode_entry(&d, &e);
            }
            d[..16].copy_from_slice(&CAPSULE_GUID);
            split_capsule(&d);
        }
    }
}
