use crate::source::{Data, Source};
use crate::util::{le32, le64};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Partition {
    pub number: u32,
    pub start: u64,
    pub size: u64,
}

/// Reads a GPT (primary or backup) or an MBR including logical partitions.
pub fn list(src: &Source) -> Vec<Partition> {
    let mut mbr = [0; 512];
    src.read_at(0, &mut mbr);
    for ss in [512u64, 4096] {
        let p = gpt(src, ss, ss).or_else(|| gpt(src, src.size / ss * ss - ss, ss));
        if let Some(p) = p {
            return p;
        }
    }
    if mbr[510..] != [0x55, 0xaa] || crate::fs::looks_like_boot(&mbr) {
        return Vec::new();
    }
    let entry = |b: &[u8], i: usize| {
        let e = &b[446 + i * 16..462 + i * 16];
        (e[0], e[4], le32(e, 8) as u64 * 512, le32(e, 12) as u64 * 512)
    };
    let mut out = Vec::new();
    for i in 0..4 {
        let (flag, kind, start, size) = entry(&mbr, i);
        if flag & 0x7f != 0 {
            return Vec::new();
        }
        if kind == 0 || size == 0 || start >= src.size {
            continue;
        }
        if !matches!(kind, 5 | 0x0f | 0x85) {
            out.push(Partition { number: i as u32 + 1, start, size });
            continue;
        }
        // Extended partition: linked list of one-entry tables.
        let mut table = start;
        for n in 5..133 {
            let mut b = [0; 512];
            if src.read_at(table, &mut b) < 512 || b[510..] != [0x55, 0xaa] {
                break;
            }
            let (_, k, s, z) = entry(&b, 0);
            if k != 0 && z > 0 && table + s < src.size {
                out.push(Partition { number: n, start: table + s, size: z });
            }
            let (_, k, s, _) = entry(&b, 1);
            if k == 0 || s == 0 {
                break;
            }
            table = start + s;
        }
    }
    out
}

fn gpt(src: &Source, at: u64, ss: u64) -> Option<Vec<Partition>> {
    let mut h = [0; 512];
    src.read_at(at, &mut h);
    if &h[..8] != b"EFI PART" {
        return None;
    }
    let (lba, n, size) = (le64(&h, 72), le32(&h, 80), le32(&h, 84) as usize);
    if !(1..=1024).contains(&n) || !(128..=4096).contains(&size) {
        return None;
    }
    let mut b = vec![0; n as usize * size];
    src.read_at(lba.checked_mul(ss)?, &mut b);
    let parts = b.chunks_exact(size).enumerate().filter(|(_, e)| e[..16] != [0; 16]);
    Some(
        parts
            .filter_map(|(i, e)| {
                let (first, last) = (le64(e, 32), le64(e, 40));
                let p = Partition {
                    number: i as u32 + 1,
                    start: first.checked_mul(ss)?,
                    size: last.checked_sub(first)?.checked_add(1)?.checked_mul(ss)?,
                };
                (p.start < src.size).then_some(p)
            })
            .collect(),
    )
}
