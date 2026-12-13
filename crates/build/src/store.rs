//! Fixed-length paths under `/wrath/store`, and where they are kept on the host.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub(crate) const HASH_LENGTH: usize = 40;

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Sets the permissions files are made with to the usual 022, whatever the host's are, so a
/// package's files, which its address covers, come out the same everywhere.
pub(crate) fn usual_umask() {
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
}

/// Turns an I/O error into a message starting with the `path` it happened on.
pub(crate) fn with_path(path: &Path) -> impl FnOnce(std::io::Error) -> String {
    move |e| format!("{}: {e}", path.display())
}

/// Where the store is on a machine, and in every build and program wrath runs.
pub const STORE_DIR: &str = "/wrath/store";

/// A path under `/wrath/store`: a hash of the same length for every path, then for a package a
/// name, as `<hash>-jq-1.8.1`. A package keeps its name while it moves from where it was built to
/// where its contents put it, so one path can be rewritten to the other in place.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorePath(String);

impl StorePath {
    /// The path for a `kind` of thing described by `parts`. Each part is hashed with its length,
    /// so different splits of the same bytes differ.
    pub fn derive(kind: &str, parts: &[&[u8]]) -> Self {
        let mut hasher = Sha256::new();
        for part in std::iter::once(kind.as_bytes()).chain(parts.iter().copied()) {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        Self(hex(&hasher.finalize())[..HASH_LENGTH].to_owned())
    }

    /// The path with this hash.
    pub fn from_hash(hash: &str) -> Self {
        Self(hash.to_owned())
    }

    /// The path's entry in `/wrath/store`: its hash, and its name when it has one.
    pub fn hash(&self) -> &str {
        &self.0
    }

    /// This path's hash with `name` after it.
    pub fn named(&self, name: &str) -> Self {
        Self(format!("{}-{name}", self.digest()))
    }

    /// The hash the path starts with.
    pub fn digest(&self) -> &str {
        &self.0[..HASH_LENGTH.min(self.0.len())]
    }

    /// The name after the hash, when the path has one.
    pub fn name(&self) -> Option<&str> {
        self.0.get(HASH_LENGTH + 1..)
    }

    /// The path as builds see it.
    pub fn inside(&self) -> String {
        format!("{STORE_DIR}/{}", self.0)
    }

    /// Where a build of the package at `self` sees itself: a path named by the package's name
    /// alone, as long as its own. What the build writes then doesn't depend on its key, even
    /// pieces of the path a compiler splits apart, which nothing could find to rewrite, so a
    /// build that makes the same files gets the same address whatever changed its key.
    pub fn temporary(&self) -> Self {
        Self::temporary_named(self.0.get(HASH_LENGTH + 1..).unwrap_or_default())
    }

    /// The path a build of the package called `name` sees itself at, known before its key.
    pub fn temporary_named(name: &str) -> Self {
        let path = Self::derive("temporary", &[name.as_bytes()]);
        if name.is_empty() {
            path
        } else {
            path.named(name)
        }
    }
}

/// The length of the store entry `bytes` start with: a hash, and a name after it when there is
/// one, up to the first byte a name can't have. `None` when they don't start with a hash.
pub fn entry_length(bytes: &[u8]) -> Option<usize> {
    let hash = bytes.get(..HASH_LENGTH)?;
    if !hash.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let name = match bytes.get(HASH_LENGTH) {
        Some(b'-') => bytes[HASH_LENGTH + 1..]
            .iter()
            .take_while(|b| name_byte(**b))
            .count(),
        _ => 0,
    };
    Some(if name == 0 {
        HASH_LENGTH
    } else {
        HASH_LENGTH + 1 + name
    })
}

/// Whether `byte` can be in a store path's name.
pub(crate) fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._+-".contains(&byte)
}

/// Whether `name` is a whole store entry, such as a directory in `/wrath/store`.
pub fn is_entry(name: &str) -> bool {
    entry_length(name.as_bytes()) == Some(name.len())
}

/// The harness's working directory on the host.
#[derive(Debug, Clone)]
pub struct Lab {
    pub work: PathBuf,
}

impl Lab {
    pub fn new(work: impl AsRef<Path>) -> Self {
        Self {
            work: work.as_ref().to_path_buf(),
        }
    }

    /// Where `path` is kept on the host.
    pub fn on_host(&self, path: &StorePath) -> PathBuf {
        self.work.join("store").join(path.hash())
    }
}

/// Waits until what was written to the filesystem `path` is on is on its disk. A file renamed
/// before that can be there, empty or cut short, after the power goes, so what's in the store under
/// its own path has to be on the disk first: from then on it's taken to be whole.
pub fn on_disk(path: &Path) -> Result<(), String> {
    std::fs::File::open(path)
        .and_then(|file| Ok(rustix::fs::syncfs(file)?))
        .map_err(with_path(path))
}

/// Moves the file `partial` to `path` once what's in it is on the disk, as [`on_disk`] has it for a
/// whole tree, so a file there is whole even after the power went.
pub(crate) fn move_whole(partial: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::File::open(partial)?.sync_all()?;
    std::fs::rename(partial, path)
}

/// The time every file in the store has, whenever it was built: `SOURCE_DATE_EPOCH`'s, so what's
/// copied, archived or put in an image from the store is the same on any builder.
pub const STORE_TIME: i64 = 1;

/// Gives everything under `dir`, and `dir`, [`STORE_TIME`] as its time, links included.
pub fn settle_times(dir: &Path) -> Result<(), String> {
    let time = filetime::FileTime::from_unix_time(STORE_TIME, 0);
    let entries = std::fs::read_dir(dir).map_err(with_path(dir))?;
    for entry in entries {
        let entry = entry.map_err(with_path(dir))?;
        let path = entry.path();
        if entry.file_type().map_err(with_path(&path))?.is_dir() {
            settle_times(&path)?;
        } else {
            filetime::set_symlink_file_times(&path, time, time).map_err(with_path(&path))?;
        }
    }
    // A directory's own time changes as its entries do, so it's set after them.
    filetime::set_symlink_file_times(dir, time, time).map_err(with_path(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_in_a_package_gets_the_store_time() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("package");
        fs::create_dir_all(root.join("lib/deep")).unwrap();
        fs::write(root.join("lib/deep/file"), "x").unwrap();
        std::os::unix::fs::symlink("deep/file", root.join("lib/link")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();

        settle_times(&root).unwrap();

        for path in [
            "",
            "lib",
            "lib/deep",
            "lib/deep/file",
            "lib/link",
            "dangling",
        ] {
            let meta = fs::symlink_metadata(root.join(path)).unwrap();
            let time = filetime::FileTime::from_last_modification_time(&meta);
            assert_eq!(time.unix_seconds(), STORE_TIME, "{path}");
        }
    }

    #[test]
    fn a_build_sees_itself_at_a_path_named_by_the_package_alone() {
        let one = StorePath::derive("build", &[b"key one"]).named("glibc-2.42");
        let two = StorePath::derive("build", &[b"key two"]).named("glibc-2.42");
        assert_ne!(one, two);
        assert_eq!(
            one.temporary(),
            two.temporary(),
            "the same whatever the key"
        );
        assert_eq!(one.temporary().hash().len(), one.hash().len());
        assert!(one.temporary().hash().ends_with("-glibc-2.42"));
        let other = StorePath::derive("build", &[b"key one"]).named("zlib-1.3");
        assert_ne!(one.temporary(), other.temporary());
    }

    #[test]
    fn files_are_made_with_the_usual_permissions_whatever_the_hosts() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        // The umask is the whole process's, and other tests make files whose modes their
        // addresses cover, so this runs again in a process of its own.
        const ALONE: &str = "WRATH_TEST_UMASK_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--quiet"])
                .arg("store::tests::files_are_made_with_the_usual_permissions_whatever_the_hosts")
                .env(ALONE, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
        usual_umask();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "").unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn an_entry_is_a_hash_and_maybe_a_name() {
        let hash = "a".repeat(HASH_LENGTH);
        assert_eq!(
            entry_length(format!("{hash}/bin").as_bytes()),
            Some(HASH_LENGTH)
        );
        let named = format!("{hash}-jq-1.8.1");
        assert_eq!(
            entry_length(format!("{named}/bin/jq").as_bytes()),
            Some(named.len())
        );
        assert_eq!(
            entry_length(format!("{hash}-/x").as_bytes()),
            Some(HASH_LENGTH)
        );
        assert_eq!(entry_length(b"not a hash"), None);
        assert!(is_entry(&named) && is_entry(&hash));
        assert!(!is_entry(".system") && !is_entry(&format!("{named}/bin")));
    }

    #[test]
    fn every_path_has_the_same_length() {
        let short = StorePath::derive("a", &[b"x"]);
        let long = StorePath::derive("a much longer kind", &[&[7; 4096]]);

        assert_eq!(short.inside().len(), long.inside().len());
        assert_eq!(short.inside().len(), "/wrath/store/".len() + HASH_LENGTH);
    }

    #[test]
    fn splitting_the_same_bytes_differently_gives_another_path() {
        assert_ne!(
            StorePath::derive("a", &[b"xy", b"z"]),
            StorePath::derive("a", &[b"x", b"yz"])
        );
    }

    #[test]
    fn the_kind_is_part_of_the_path() {
        assert_ne!(
            StorePath::derive("a", &[b"x"]),
            StorePath::derive("b", &[b"x"])
        );
    }
}
