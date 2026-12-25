//! Secure erase of whole drives or partitions.
use crate::blockio::{Dev, ReadAt};
use crate::device;
use crate::util::*;
use anyhow::{bail, Result};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Zero,
    Random,
    /// Zeros, ones, random.
    Dod,
    /// Ask the drive's controller to discard securely (SSD).
    Discard,
}

pub fn wipe(target: &Path, m: Method, verify: bool, ctl: &Ctl) -> Result<()> {
    device::ensure_writable_target(target, None)?;
    // Held until the end: blkdiscard needs -f to pass old signatures, which also skips its own check
    // whether the drive is in use, for example as part of a btrfs, RAID or LVM volume.
    let dev = Dev::open_exclusive(target)?;
    if m == Method::Discard {
        ctl.begin("Secure discard", 0);
        let t = target.to_string_lossy();
        if run("blkdiscard", &["-f", "--secure", &t]).is_err() {
            ctl.warn("the drive has no secure discard; using a normal discard, which only unmaps the data");
            run("blkdiscard", &["-f", &t])?;
        }
        return Ok(());
    }
    let passes: &[Option<u8>] = match m {
        Method::Zero => &[Some(0)],
        Method::Random => &[None],
        _ => &[Some(0), Some(0xFF), None],
    };
    let n = dev.size().div_ceil(MIB) as usize;
    for (i, fill) in passes.iter().enumerate() {
        ctl.begin(&format!("Erasing, pass {} of {}", i + 1, passes.len()), dev.size());
        let seed: [u8; 32] = rand::random();
        let block = |b: usize| -> Vec<u8> {
            let len = MIB.min(dev.size() - b as u64 * MIB) as usize;
            match fill {
                Some(v) => vec![*v; len],
                None => {
                    let mut o = vec![0; len];
                    blake3::Hasher::new_keyed(&seed).update(&(b as u64).to_le_bytes()).finalize_xof().fill(&mut o);
                    o
                }
            }
        };
        par_map(n, |b| {
            let d = block(b);
            dev.write_at(&d, b as u64 * MIB)?;
            ctl.advance(d.len() as u64)
        })?;
        dev.file.sync_all()?;
        if verify && i + 1 == passes.len() {
            dev.drop_cache();
            ctl.begin("Checking", dev.size());
            par_map(n, |b| {
                let d = block(b);
                if dev.read_vec(b as u64 * MIB, d.len())? != d {
                    bail!("the drive did not store the erase pattern near {}", human(b as u64 * MIB));
                }
                ctl.advance(d.len() as u64)
            })?;
        }
    }
    dev.reread_partitions();
    ctl.finish();
    Ok(())
}
