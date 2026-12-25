//! Signature carving at a given position.

use crate::cur::Cur;
use crate::custom::Signature;
use crate::formats::{Carved, Format, FORMATS};
use crate::model::Category;
use crate::source::Data;

pub struct Carver {
    /// Formats with magic at offset 0, by first byte.
    first: Vec<Vec<&'static Format>>,
    /// Formats and signatures whose magic sits further in.
    inner: Vec<&'static Format>,
    custom: Vec<Signature>,
    categories: Vec<Category>,
}

impl Carver {
    pub fn new(categories: &[Category], custom: &[Signature]) -> Self {
        let mut c = Carver {
            first: vec![Vec::new(); 256],
            inner: Vec::new(),
            custom: custom.to_vec(),
            categories: categories.to_vec(),
        };
        for f in FORMATS {
            if !f.exts.iter().any(|e| categories.contains(&Category::of_ext(e))) {
                continue;
            }
            if f.offset == 0 {
                c.first[f.magic[0] as usize].push(f);
            } else {
                c.inner.push(f);
            }
        }
        c
    }

    /// `head` is the data at the candidate position, `open` yields a reader for it.
    pub fn identify<'d>(&self, head: &[u8], data: &'d dyn Data) -> Option<Carved> {
        for s in self.custom.iter().filter(|s| s.matches(head)) {
            return Some(s.identify(&Cur::new(data)));
        }
        let fast = self.first[*head.first()? as usize].iter().chain(&self.inner);
        let mut partial: Option<Carved> = None;
        for f in fast.filter(|f| f.matches(head)) {
            if let Some(r) = f.identify(&Cur::limited(data, f.max)) {
                if !self.categories.contains(&Category::of_ext(r.ext.trim_start_matches("tar."))) {
                    continue;
                }
                if r.complete {
                    return Some(r);
                }
                partial.get_or_insert(r);
            }
        }
        partial
    }
}
