use crate::source::Data;
use std::cell::{Cell, RefCell};

const MIN: usize = 4096;
const MAX: usize = 256 * 1024;

/// Cached little random-access reader the format parsers work on.
///
/// Every accessor returns `None` past the end, so parsers can simply use `?`.
/// A parser calls [`Cur::mark`] once it is convinced the header is real; if it
/// then bails out with `None`, the file is reported as damaged up to the mark.
pub struct Cur<'a> {
    d: &'a dyn Data,
    buf: RefCell<Vec<u8>>,
    start: Cell<u64>,
    next: Cell<usize>,
    mark: Cell<u64>,
    end: u64,
}

impl<'a> Cur<'a> {
    pub fn new(d: &'a dyn Data) -> Self {
        Self::limited(d, u64::MAX)
    }

    pub fn limited(d: &'a dyn Data, max: u64) -> Self {
        Cur {
            d,
            buf: RefCell::default(),
            start: Cell::new(0),
            next: Cell::new(MIN),
            mark: Cell::new(0),
            end: d.len().min(max),
        }
    }

    pub fn len(&self) -> u64 {
        self.end
    }

    pub fn is_empty(&self) -> bool {
        self.end == 0
    }

    pub fn mark(&self, p: u64) {
        self.mark.set(p.min(self.end));
    }

    pub fn marked(&self) -> u64 {
        self.mark.get()
    }

    fn fill(&self, off: u64, n: usize) -> bool {
        let mut b = self.buf.borrow_mut();
        let s = self.start.get();
        if off >= s && off + n as u64 <= s + b.len() as u64 {
            return true;
        }
        if off.checked_add(n as u64).is_none_or(|e| e > self.end) {
            return false;
        }
        // Grow the page while access is sequential, shrink it on long jumps.
        let sequential = off >= s && off <= s + b.len() as u64 + MIN as u64;
        let size = if sequential { (self.next.get() * 2).min(MAX) } else { MIN };
        self.next.set(size);
        let size = (size.max(n) as u64).min(self.end - off) as usize;
        b.resize(size, 0);
        let got = self.d.read_at(off, &mut b);
        b.truncate(got);
        self.start.set(off);
        got >= n
    }

    pub fn arr<const N: usize>(&self, off: u64) -> Option<[u8; N]> {
        if !self.fill(off, N) {
            return None;
        }
        let i = (off - self.start.get()) as usize;
        self.buf.borrow()[i..i + N].try_into().ok()
    }

    pub fn vec(&self, off: u64, n: usize) -> Option<Vec<u8>> {
        if !self.fill(off, n) {
            return None;
        }
        let i = (off - self.start.get()) as usize;
        Some(self.buf.borrow()[i..i + n].to_vec())
    }

    /// Runs `f` on the cached bytes from `off` on (at least one byte).
    pub fn chunk<R>(&self, off: u64, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        if !self.fill(off, 1) {
            return None;
        }
        let i = (off - self.start.get()) as usize;
        Some(f(&self.buf.borrow()[i..]))
    }

    pub fn is(&self, off: u64, magic: &[u8]) -> bool {
        self.fill(off, magic.len()) && {
            let i = (off - self.start.get()) as usize;
            &self.buf.borrow()[i..i + magic.len()] == magic
        }
    }

    pub fn u8(&self, o: u64) -> Option<u8> {
        self.arr::<1>(o).map(|a| a[0])
    }
    pub fn be16(&self, o: u64) -> Option<u16> {
        self.arr(o).map(u16::from_be_bytes)
    }
    pub fn be32(&self, o: u64) -> Option<u32> {
        self.arr(o).map(u32::from_be_bytes)
    }
    pub fn be64(&self, o: u64) -> Option<u64> {
        self.arr(o).map(u64::from_be_bytes)
    }
    pub fn le16(&self, o: u64) -> Option<u16> {
        self.arr(o).map(u16::from_le_bytes)
    }
    pub fn le32(&self, o: u64) -> Option<u32> {
        self.arr(o).map(u32::from_le_bytes)
    }
    pub fn le64(&self, o: u64) -> Option<u64> {
        self.arr(o).map(u64::from_le_bytes)
    }

    /// First occurrence of `needle` starting in `[from, to)`.
    pub fn find(&self, needle: &[u8], from: u64, to: u64) -> Option<u64> {
        let to = to.min(self.end);
        let finder = memchr::memmem::Finder::new(needle);
        let mut p = from;
        while p + needle.len() as u64 <= self.end && p < to {
            if !self.fill(p, needle.len()) {
                return None;
            }
            let (hit, n) = self.chunk(p, |b| (finder.find(b), b.len()))?;
            if let Some(i) = hit {
                return Some(p + i as u64).filter(|&q| q < to);
            }
            p += (n + 1 - needle.len()) as u64;
        }
        None
    }
}

/// `BufRead` view that knows how many bytes were consumed (for decompressors).
pub struct CurRead<'a, 'b> {
    pub cur: &'a Cur<'b>,
    pub pos: u64,
    page: Vec<u8>,
    at: usize,
}

impl<'a, 'b> CurRead<'a, 'b> {
    pub fn new(cur: &'a Cur<'b>, pos: u64) -> Self {
        CurRead { cur, pos, page: Vec::new(), at: 0 }
    }
}

impl std::io::Read for CurRead<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::BufRead;
        let b = self.fill_buf()?;
        let n = b.len().min(out.len());
        out[..n].copy_from_slice(&b[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl std::io::BufRead for CurRead<'_, '_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.at >= self.page.len() {
            self.page = self.cur.chunk(self.pos, |b| b[..b.len().min(65536)].to_vec()).unwrap_or_default();
            self.at = 0;
        }
        Ok(&self.page[self.at..])
    }
    fn consume(&mut self, n: usize) {
        self.at += n;
        self.pos += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_across_pages() {
        let mut v = vec![b'a'; 20_000];
        for at in [0usize, 4093, 4094, 12_287, 19_995] {
            v[at..at + 5].copy_from_slice(b"hello");
            let c = Cur::new(&v);
            assert_eq!(c.find(b"hello", 0, u64::MAX), Some(at as u64));
            assert_eq!(c.find(b"hello", 0, at as u64), None);
            v[at..at + 5].fill(b'a');
        }
    }
}
