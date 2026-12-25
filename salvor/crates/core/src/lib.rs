//! Salvor recovery engine.
//!
//! Two complementary methods feed one result list:
//!  * filesystem metadata (NTFS, FAT12/16/32, exFAT, ext2/3/4,
//!    XFS, btrfs, HFS+), which keeps names, folders and dates, including
//!    metadata left behind by a format;
//!  * PhotoRec-style signature carving, which needs no filesystem at all.
//!
//! Sources are only ever opened read-only.

pub mod carve;
pub mod cur;
pub mod custom;
pub mod device;
pub mod formats;
pub mod fs;
pub mod i18n;
pub mod image;
pub mod mend;
pub mod model;
pub mod partition;
pub mod ranges;
pub mod recover;
pub mod scan;
pub mod session;
pub mod source;
pub mod util;
