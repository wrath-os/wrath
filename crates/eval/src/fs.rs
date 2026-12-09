//! Where configuration files come from: a directory, or memory in tests.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

/// Read access to a configuration tree. Paths are relative and use `/`.
pub trait ConfigFs {
    fn read(&self, path: &str) -> io::Result<String>;

    /// A file that may not be text, such as an encrypted secret.
    fn read_bytes(&self, path: &str) -> io::Result<Vec<u8>>;

    /// TOML files under `dir`, recursively, as sorted relative paths. A missing directory has none.
    fn toml_files(&self, dir: &str) -> io::Result<Vec<String>>;

    /// The names of the directories directly in `dir`, sorted. A missing directory has none.
    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>>;

    /// How locations refer to a file.
    fn display(&self, path: &str) -> String;

    /// The files of the source `name`, which follows `url`, for including them. The
    /// configuration's lock says which version.
    fn source(&self, name: &str, url: &str) -> Result<Box<dyn ConfigFs>, String> {
        let _ = url;
        Err(format!("source `{name}` isn't available here"))
    }

    /// The directory the files are in, when they're on disk.
    fn dir(&self) -> Option<&Path> {
        None
    }
}

/// A configuration directory on disk.
#[derive(Debug, Clone)]
pub struct DirFs {
    root: PathBuf,
}

impl DirFs {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl ConfigFs for DirFs {
    fn read(&self, path: &str) -> io::Result<String> {
        std::fs::read_to_string(self.root.join(path))
    }

    fn read_bytes(&self, path: &str) -> io::Result<Vec<u8>> {
        std::fs::read(self.root.join(path))
    }

    fn toml_files(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut files = Vec::new();
        collect_toml(&self.root, Path::new(dir), &mut files)?;
        files.sort();
        Ok(files)
    }

    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(self.root.join(dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Some(name) = entry.file_name().to_str()
            {
                dirs.push(name.to_owned());
            }
        }
        dirs.sort();
        Ok(dirs)
    }

    fn display(&self, path: &str) -> String {
        self.root.join(path).display().to_string()
    }

    fn dir(&self) -> Option<&Path> {
        Some(&self.root)
    }
}

/// A configuration tree that keeps every file read from it, so a system can carry the files it
/// was made from. What comes from a source isn't kept: the lock says where to fetch it.
pub(crate) struct Recording<'a> {
    fs: &'a dyn ConfigFs,
    read: std::cell::RefCell<BTreeMap<String, Vec<u8>>>,
}

impl<'a> Recording<'a> {
    pub(crate) fn new(fs: &'a dyn ConfigFs) -> Self {
        Self {
            fs,
            read: Default::default(),
        }
    }

    /// Each file read, by its path in the tree.
    pub(crate) fn take(&self) -> BTreeMap<String, Vec<u8>> {
        self.read.take()
    }

    fn keep<T: AsRef<[u8]>>(&self, path: &str, read: io::Result<T>) -> io::Result<T> {
        if let Ok(bytes) = &read {
            let bytes = bytes.as_ref().to_vec();
            self.read.borrow_mut().insert(path.to_owned(), bytes);
        }
        read
    }
}

impl ConfigFs for Recording<'_> {
    fn read(&self, path: &str) -> io::Result<String> {
        self.keep(path, self.fs.read(path))
    }

    fn read_bytes(&self, path: &str) -> io::Result<Vec<u8>> {
        self.keep(path, self.fs.read_bytes(path))
    }

    fn toml_files(&self, dir: &str) -> io::Result<Vec<String>> {
        self.fs.toml_files(dir)
    }

    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>> {
        self.fs.subdirs(dir)
    }

    fn display(&self, path: &str) -> String {
        self.fs.display(path)
    }

    fn source(&self, name: &str, url: &str) -> Result<Box<dyn ConfigFs>, String> {
        self.fs.source(name, url)
    }

    fn dir(&self) -> Option<&Path> {
        self.fs.dir()
    }
}

fn collect_toml(root: &Path, dir: &Path, files: &mut Vec<String>) -> io::Result<()> {
    let entries = match std::fs::read_dir(root.join(dir)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let relative = dir.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            collect_toml(root, &relative, files)?;
        } else if relative.extension().is_some_and(|ext| ext == "toml") {
            let relative = relative.to_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("`{}` is not valid UTF-8", relative.display()),
                )
            })?;
            files.push(relative.to_owned());
        }
    }
    Ok(())
}

/// An in-memory configuration tree, for tests.
#[derive(Debug, Clone, Default)]
pub struct MemFs {
    files: BTreeMap<String, String>,
    sources: BTreeMap<String, MemFs>,
}

impl MemFs {
    pub fn new<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            files: files
                .into_iter()
                .map(|(path, text)| (path.to_owned(), text.to_owned()))
                .collect(),
            sources: BTreeMap::new(),
        }
    }

    /// The tree with a source `name` holding `files`.
    #[must_use]
    pub fn with_source(mut self, name: &str, files: MemFs) -> Self {
        self.sources.insert(name.to_owned(), files);
        self
    }
}

impl ConfigFs for MemFs {
    fn read(&self, path: &str) -> io::Result<String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn read_bytes(&self, path: &str) -> io::Result<Vec<u8>> {
        self.read(path).map(String::into_bytes)
    }

    fn toml_files(&self, dir: &str) -> io::Result<Vec<String>> {
        let prefix = format!("{dir}/");
        Ok(self
            .files
            .keys()
            .filter(|path| path.starts_with(&prefix) && path.ends_with(".toml"))
            .cloned()
            .collect())
    }

    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let dirs: BTreeSet<String> = self
            .files
            .keys()
            .filter_map(|path| path.strip_prefix(&prefix)?.split_once('/'))
            .map(|(name, _)| name.to_owned())
            .collect();
        Ok(dirs.into_iter().collect())
    }

    fn display(&self, path: &str) -> String {
        path.to_owned()
    }

    fn source(&self, name: &str, _url: &str) -> Result<Box<dyn ConfigFs>, String> {
        match self.sources.get(name) {
            Some(files) => Ok(Box::new(files.clone())),
            None => Err(format!("no source `{name}` in memory")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_lists_toml_files_recursively_and_sorted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("services/web")).unwrap();
        std::fs::write(dir.path().join("services/web/nginx.toml"), "").unwrap();
        std::fs::write(dir.path().join("services/a.toml"), "").unwrap();
        std::fs::write(dir.path().join("services/notes.txt"), "").unwrap();
        let fs = DirFs::new(dir.path());

        assert_eq!(
            fs.toml_files("services").unwrap(),
            ["services/a.toml", "services/web/nginx.toml"]
        );
        assert!(fs.toml_files("users").unwrap().is_empty());
        assert_eq!(
            fs.read("missing.toml").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn memory_lists_toml_files_under_a_directory() {
        let fs = MemFs::new([
            ("system.toml", ""),
            ("services/a.toml", ""),
            ("services/b/c.toml", ""),
            ("servicesx/d.toml", ""),
        ]);

        assert_eq!(
            fs.toml_files("services").unwrap(),
            ["services/a.toml", "services/b/c.toml"]
        );
    }

    #[test]
    fn the_directories_directly_in_one_are_listed_by_name() {
        let dir = tempfile::tempdir().unwrap();
        for machine in ["w-02", "w-01"] {
            std::fs::create_dir_all(dir.path().join("secrets/machines").join(machine)).unwrap();
        }
        std::fs::write(dir.path().join("secrets/machines/notes.txt"), "").unwrap();
        let fs = DirFs::new(dir.path());
        assert_eq!(fs.subdirs("secrets/machines").unwrap(), ["w-01", "w-02"]);
        assert!(fs.subdirs("missing").unwrap().is_empty());

        let fs = MemFs::new([
            ("secrets/machines/w-02/secure-boot.age", ""),
            ("secrets/machines/w-01/secure-boot.age", ""),
            ("secrets/machines/notes.txt", ""),
        ]);
        assert_eq!(fs.subdirs("secrets/machines").unwrap(), ["w-01", "w-02"]);
    }
}
