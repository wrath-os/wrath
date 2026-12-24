//! What's in a package's files, read and changed without holding big ones in memory: a browser is
//! one file of half a gigabyte, and several packages are gone over at once.
//!
//! Changing this changes [`crate::fixup::rules`], so every package is fixed up again.

use std::fs;
use std::ops::Deref;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::Path;

use crate::store::with_path;

/// The size from which a file is mapped rather than read.
const BIG: u64 = 16 << 20;

/// A file's bytes.
pub(crate) enum Contents {
    Read(Vec<u8>),
    /// The kernel's own copy, which it drops and reads again as it needs the memory.
    Mapped(memmap2::Mmap),
}

impl Deref for Contents {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Read(bytes) => bytes,
            Self::Mapped(map) => map,
        }
    }
}

/// The bytes of `file`, one in a package whose build is done. They mustn't be used once the file
/// is written to.
pub(crate) fn of(file: &Path) -> Result<Contents, String> {
    let opened = fs::File::open(file).map_err(with_path(file))?;
    if opened.metadata().map_err(with_path(file))?.len() < BIG {
        return fs::read(file).map(Contents::Read).map_err(with_path(file));
    }
    #[expect(unsafe_code, reason = "there's no safe way to map a file")]
    // SAFETY: a map is only sound while nothing changes its file. The build that made it is over,
    // and what changes files here is done with their bytes first.
    let map = unsafe { memmap2::Mmap::map(&opened) };
    map.map(Contents::Mapped).map_err(with_path(file))
}

/// Bytes to write over those at a place in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    pub at: usize,
    pub bytes: Vec<u8>,
}

/// Makes `edits` to `bytes`.
pub(crate) fn apply(bytes: &mut [u8], edits: &[Edit]) {
    for edit in edits {
        bytes[edit.at..edit.at + edit.bytes.len()].copy_from_slice(&edit.bytes);
    }
}

/// Makes `edits` to a file that may be read-only, keeping its mode.
pub(crate) fn edit(file: &Path, edits: &[Edit]) -> Result<(), String> {
    if edits.is_empty() {
        return Ok(());
    }
    let mode = fs::metadata(file)
        .map_err(with_path(file))?
        .permissions()
        .mode();
    fs::set_permissions(file, fs::Permissions::from_mode(mode | 0o200)).map_err(with_path(file))?;
    let opened = crate::whole::draft::open(file).map_err(with_path(file))?;
    for edit in edits {
        opened
            .write_all_at(&edit.bytes, edit.at as u64)
            .map_err(with_path(file))?;
    }
    fs::set_permissions(file, fs::Permissions::from_mode(mode)).map_err(with_path(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_file_is_mapped_and_reads_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chrome");
        let small = b"small".to_vec();
        let mut big = vec![7; usize::try_from(BIG).unwrap()];
        big.extend_from_slice(b"end");
        for (bytes, mapped) in [(&small, false), (&big, true), (&Vec::new(), false)] {
            fs::write(&file, bytes).unwrap();
            let contents = of(&file).unwrap();
            assert_eq!(matches!(contents, Contents::Mapped(_)), mapped);
            assert!(*contents == bytes[..]);
        }
    }

    #[test]
    fn edits_go_where_they_say_and_a_read_only_file_stays_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app");
        fs::write(&file, "one two three").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
        let at = |at: usize, text: &str| Edit {
            at,
            bytes: text.into(),
        };

        edit(&file, &[at(0, "ONE"), at(8, "THREE")]).unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"ONE two THREE");
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o555);
    }
}
