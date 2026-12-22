//! Which font file the last walk of the font trees chose.
//!
//! Finding the font means listing every directory under the font roots, and the
//! answer is the same on almost every start. So a walk writes down the file it
//! chose, beside a fingerprint of everything that choice depends on: the names
//! it looked for, the roots it began at, and the state of each directory it went
//! through. A start takes the state of those directories again and walks only
//! when the fingerprint no longer matches.
//!
//! Every directory is covered, not only the roots, because installing a font
//! changes the directory it lands in and none above it. A new directory shows in
//! the state of its parent, so the recorded ones are enough to notice it, and a
//! root that does not exist is recorded as missing, so creating it shows too.
//!
//! One change can slip by. Before Linux 6.13 file times move in ticks of a few
//! milliseconds, and a font added in the same tick in which the walk reads its
//! directory leaves the time as it was. The launcher then keeps the font it has
//! until the directory changes again.
//!
//! The file is disposable. One that is missing, cut short or damaged does not
//! match its own fingerprint, and the start walks. It is a file apart from the
//! entries cache, which also holds the recent launches, and those outlast any
//! change of font.
//!
//! Layout:
//!   fingerprint  u64 little-endian
//!   font         path, NUL-terminated
//!   directories  one path per directory visited, each NUL-terminated

use crate::platform::arena::ArrayVec;
use crate::platform::error::{Error, Result};
use crate::platform::fs::ScanPath;
use crate::platform::{bytes, fs};

/// Largest record, which is room for a few hundred directories. A walk through
/// more than fit is not recorded.
const RECORD_MAX: usize = 16 * 1024;

/// A running hash of what the choice of font depends on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint(u64);

impl Fingerprint {
    /// The part known before any directory is looked at: the names in order of
    /// preference, and the roots in the order they are walked.
    pub fn new(names: &[&str], roots: &[ScanPath]) -> Self {
        let mut fingerprint = Self(bytes::FNV1A_START);
        for name in names {
            fingerprint.path(name);
        }
        for root in roots {
            fingerprint.path(root);
        }
        fingerprint
    }

    /// Take in a path. The NUL keeps two paths apart from one longer one.
    fn path(&mut self, path: &str) {
        self.0 = bytes::fnv1a_extend(self.0, path.as_bytes());
        self.0 = bytes::fnv1a_extend(self.0, &[0]);
    }

    /// Take in a directory and the state it is in now. One that is missing
    /// counts as all zeros, which no real directory has.
    fn directory(&mut self, dir: &str) {
        self.path(dir);
        for number in fs::dir_state(dir).unwrap_or_default() {
            self.0 = bytes::fnv1a_extend(self.0, &number.to_le_bytes());
        }
    }
}

/// The directories a walk goes through, taken down as it goes.
pub struct Walk {
    fingerprint: Fingerprint,
    dirs: ArrayVec<u8, RECORD_MAX>,
    /// Cleared when a directory does not fit, since what is left would not
    /// notice a change to it, and when one could not be listed.
    complete: bool,
}

impl Walk {
    pub fn new(start: Fingerprint) -> Self {
        Self {
            fingerprint: start,
            dirs: ArrayVec::new(),
            complete: true,
        }
    }

    /// Take down a directory. Called before it is listed, so that a font landing
    /// during the listing makes the recorded state the older one.
    pub fn visit(&mut self, dir: &str) {
        self.fingerprint.directory(dir);
        self.complete &= push_path(&mut self.dirs, dir).is_ok();
    }

    /// Note that a directory could not be listed. It may be readable next time
    /// without having changed, so this walk's choice is not one to keep.
    pub fn unlisted(&mut self) {
        self.complete = false;
    }

    /// Write down the font this walk chose.
    pub fn save(mut self, record: &str, font: &str) -> Result<()> {
        if !self.complete {
            return Err(Error::msg("the walk did not cover every font directory"));
        }
        self.fingerprint.path(font);

        let mut out: ArrayVec<u8, RECORD_MAX> = ArrayVec::new();
        out.extend_from_slice(&self.fingerprint.0.to_le_bytes())
            .map_err(|_| too_large())?;
        push_path(&mut out, font)?;
        out.extend_from_slice(&self.dirs).map_err(|_| too_large())?;
        fs::replace_file(record, &out)
    }
}

/// The font a walk from start would choose, when the record can tell. None means
/// something the choice depends on has changed, or there is no usable record.
pub fn recall(record: &str, start: Fingerprint) -> Option<ScanPath> {
    let mut data: ArrayVec<u8, RECORD_MAX> = ArrayVec::new();
    fs::read_file(record, &mut data).ok()?;
    let (recorded, paths) = data.split_first_chunk::<8>()?;

    let mut paths = core::str::from_utf8(paths).ok()?.split_terminator('\0');
    let mut font = ScanPath::new();
    font.push_str(paths.next()?).ok()?;

    let mut fingerprint = start;
    for dir in paths {
        fingerprint.directory(dir);
    }
    fingerprint.path(&font);
    (fingerprint.0 == u64::from_le_bytes(*recorded)).then_some(font)
}

fn push_path(out: &mut ArrayVec<u8, RECORD_MAX>, path: &str) -> Result<()> {
    out.extend_from_slice(path.as_bytes())
        .and_then(|()| out.extend_from_slice(&[0]))
        .map_err(|_| too_large())
}

fn too_large() -> Error {
    Error::msg("font record too large")
}
