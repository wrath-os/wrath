//! What was read from files, kept for as long as the files stay the same: a command works out
//! the same locks, recipes and source trees many times, and a watcher does it on every save.
//! Each file is looked at again every time, so a change on disk is never missed.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// How long after a file last changed what was read from it is kept. A file's times only move
/// every few milliseconds, so one written again just after it was read could look the same.
const SETTLED: Duration = Duration::from_secs(1);

/// What a file was when it was read. Writing a file changes its change time, which nothing can
/// set back, and replacing it changes its inode.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    /// Whether the file changed within `settled` of `now`, or seems to have changed later.
    fn unsettled(&self, now: SystemTime, settled: Duration) -> bool {
        let (secs, nanos) = self.changed;
        let since_epoch = Duration::new(
            u64::try_from(secs).unwrap_or(0),
            u32::try_from(nanos).unwrap_or(0),
        );
        let changed = SystemTime::UNIX_EPOCH + since_epoch;
        now.duration_since(changed)
            .map_or(true, |age| age < settled)
    }
}

/// The stamp of what's at `path`, without following a link there; `None` when nothing is.
pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let meta = path.symlink_metadata().ok()?;
    Some(Stamp {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

/// Values worked out from files, each kept with the stamps of the files it came from.
pub(crate) struct Memo<K, T> {
    kept: Mutex<Option<Kept<K, T>>>,
}

/// Each value by its key, with the stamps of the files it came from.
type Kept<K, T> = HashMap<K, (Vec<Option<Stamp>>, Arc<T>)>;

impl<K: std::hash::Hash + Eq + Clone, T> Memo<K, T> {
    pub(crate) const fn new() -> Self {
        Self {
            kept: Mutex::new(None),
        }
    }

    /// The value for `key`, from `files`: kept when none of them changed since, otherwise
    /// worked out by `work`. It's kept unless `work` fails or a file changed too recently to
    /// tell a later change from it.
    pub(crate) fn get(
        &self,
        key: &K,
        files: &[PathBuf],
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        self.get_settled(key, files, SETTLED, work)
    }

    fn get_settled(
        &self,
        key: &K,
        files: &[PathBuf],
        settled: Duration,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        let now = SystemTime::now();
        let stamps: Vec<Option<Stamp>> = files.iter().map(|file| stamp(file)).collect();
        if let Some((kept, value)) = self.lock().as_ref().and_then(|kept| kept.get(key))
            && *kept == stamps
        {
            return Ok(Arc::clone(value));
        }
        let value = Arc::new(work()?);
        let mut kept = self.lock();
        let kept = kept.get_or_insert_with(HashMap::new);
        if stamps
            .iter()
            .flatten()
            .any(|stamp| stamp.unsettled(now, settled))
        {
            kept.remove(key);
        } else {
            kept.insert(key.clone(), (stamps, Arc::clone(&value)));
        }
        Ok(value)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Kept<K, T>>> {
        // A value is only ever inserted whole, so one a panicking thread left is still sound.
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Every file and directory under `paths`, in order, links included but not followed, leaving
/// out what `skip` names wherever it is: what a tree packed from them holds, for [`Memo::get`]
/// to stamp.
pub(crate) fn files_under(paths: &[PathBuf], skip: &[&str]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending: Vec<PathBuf> = paths.iter().rev().cloned().collect();
    while let Some(path) = pending.pop() {
        let is_dir = path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
        found.push(path.clone());
        if is_dir && let Ok(entries) = std::fs::read_dir(&path) {
            let mut below: Vec<PathBuf> = entries
                .flatten()
                .filter(|entry| !skip.iter().any(|name| entry.file_name() == *name))
                .map(|entry| entry.path())
                .collect();
            below.sort();
            pending.extend(below.into_iter().rev());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_value_is_kept_until_a_file_it_came_from_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.lock");
        std::fs::write(&file, "one").unwrap();
        let memo: Memo<String, String> = Memo::new();
        let worked = Cell::new(0);
        let read = || {
            worked.set(worked.get() + 1);
            Ok(std::fs::read_to_string(&file).unwrap())
        };
        let key = "a".to_owned();
        let files = [file.clone()];
        let get = |work: &dyn Fn() -> Result<String, String>| {
            memo.get_settled(&key, &files, Duration::ZERO, work)
                .unwrap()
        };
        assert_eq!(*get(&read), "one");
        assert_eq!(*get(&read), "one");
        assert_eq!(worked.get(), 1);
        std::fs::write(&file, "three").unwrap();
        assert_eq!(*get(&read), "three");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(*get(&|| Ok("none".to_owned())), "none");
        assert_eq!(worked.get(), 2);
    }

    #[test]
    fn what_was_read_from_a_file_that_just_changed_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.lock");
        std::fs::write(&file, "one").unwrap();
        let memo: Memo<u8, u8> = Memo::new();
        let worked = Cell::new(0);
        let read = || {
            worked.set(worked.get() + 1);
            Ok(1)
        };
        memo.get(&0, std::slice::from_ref(&file), read).unwrap();
        memo.get(&0, std::slice::from_ref(&file), read).unwrap();
        assert_eq!(worked.get(), 2);
    }

    #[test]
    fn a_value_that_failed_is_worked_out_again() {
        let memo: Memo<u8, u8> = Memo::new();
        assert!(memo.get(&0, &[], || Err("no".to_owned())).is_err());
        assert_eq!(*memo.get(&0, &[], || Ok(1)).unwrap(), 1);
    }

    #[test]
    fn a_tree_is_every_file_and_directory_under_it_in_order_but_what_it_skips() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("t/b")).unwrap();
        std::fs::write(dir.path().join("t/b/c"), "").unwrap();
        std::fs::write(dir.path().join("t/a"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("t/target/x")).unwrap();
        let names: Vec<PathBuf> = files_under(&[dir.path().join("t")], &["target"])
            .into_iter()
            .map(|path| path.strip_prefix(dir.path()).unwrap().to_owned())
            .collect();
        assert_eq!(names, ["t", "t/a", "t/b", "t/b/c"].map(PathBuf::from));
    }
}
