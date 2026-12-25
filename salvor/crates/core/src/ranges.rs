use serde::{Deserialize, Serialize};

/// A set of `[start, end)` byte ranges. Call [`RangeSet::normalize`] after a
/// batch of `push`es and before querying.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct RangeSet {
    r: Vec<(u64, u64)>,
}

impl RangeSet {
    pub fn push(&mut self, start: u64, len: u64) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len);
        if let Some(l) = self.r.last_mut() {
            if start == l.1 {
                l.1 = end;
                return;
            }
        }
        self.r.push((start, end));
    }

    pub fn normalize(&mut self) {
        self.r.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(self.r.len());
        for &(s, e) in &self.r {
            match out.last_mut() {
                Some(l) if s <= l.1 => l.1 = l.1.max(e),
                _ => out.push((s, e)),
            }
        }
        self.r = out;
    }

    pub fn is_empty(&self) -> bool {
        self.r.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.r.iter().copied()
    }

    pub fn total(&self) -> u64 {
        self.r.iter().map(|r| r.1 - r.0).sum()
    }

    /// If `pos` is inside a range, the end of that range.
    pub fn end_if_contains(&self, pos: u64) -> Option<u64> {
        let i = self.r.partition_point(|r| r.1 <= pos);
        self.r.get(i).filter(|r| r.0 <= pos).map(|r| r.1)
    }

    pub fn contains(&self, pos: u64) -> bool {
        self.end_if_contains(pos).is_some()
    }

    /// Start of the first range at or after `pos`.
    pub fn next_start(&self, pos: u64) -> Option<u64> {
        self.r.get(self.r.partition_point(|r| r.0 < pos)).map(|r| r.0)
    }

    /// Number of bytes of `[start, start+len)` covered by the set.
    pub fn overlap(&self, start: u64, len: u64) -> u64 {
        let end = start.saturating_add(len);
        let mut i = self.r.partition_point(|r| r.1 <= start);
        let mut n = 0;
        while let Some(&(s, e)) = self.r.get(i) {
            if s >= end {
                break;
            }
            n += e.min(end) - s.max(start);
            i += 1;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_and_contains() {
        let mut r = RangeSet::default();
        r.push(100, 50);
        r.push(10, 10);
        r.push(140, 20);
        r.normalize();
        assert_eq!(r.iter().collect::<Vec<_>>(), [(10, 20), (100, 160)]);
        assert!(r.contains(10) && !r.contains(20) && r.contains(159));
        assert_eq!(r.overlap(0, 1000), 70);
        assert_eq!(r.overlap(15, 90), 10);
        assert_eq!(r.overlap(20, 80), 0);
    }
}
