use crate::scan::ScanResult;
use crate::source::Source;
use anyhow::{bail, ensure, Context, Result};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

/// A scan saved to disk, so results survive a restart.
#[derive(Serialize, Deserialize)]
pub struct Session {
    version: u32,
    pub source: PathBuf,
    pub source_size: u64,
    fingerprint: Vec<String>,
    pub result: ScanResult,
}

pub fn save(path: &Path, src: &Source, result: &ScanResult) -> Result<()> {
    #[derive(Serialize)]
    struct Out<'a> {
        version: u32,
        source: &'a Path,
        source_size: u64,
        fingerprint: Vec<String>,
        result: &'a ScanResult,
    }
    // Written aside first: a full disk must not destroy the previous session.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".part");
    let mut w = GzEncoder::new(BufWriter::new(File::create(&tmp)?), Compression::fast());
    let out = Out { version: VERSION, source: &src.path, source_size: src.size, fingerprint: src.fingerprint(), result };
    serde_json::to_writer(&mut w, &out)?;
    w.finish()?.flush()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load(path: &Path) -> Result<Session> {
    let f = File::open(path).with_context(|| crate::trf!("cannot open {}", path.display()))?;
    let s: Session = serde_json::from_reader(BufReader::new(GzDecoder::new(BufReader::new(f))))
        .context(crate::i18n::tr("this is not a Salvor session file"))?;
    ensure!(s.version == VERSION, "{}", crate::i18n::tr("session was written by another version of Salvor"));
    Ok(s)
}

impl Session {
    /// Refuses to apply saved offsets to a different medium.
    pub fn verify(&self, src: &Source) -> Result<()> {
        if src.size != self.source_size || !src.is_same_medium(&self.fingerprint) {
            bail!(crate::trf!("{} is not the medium this session was made from, or most of it has been overwritten since", src.path.display()));
        }
        Ok(())
    }
}
