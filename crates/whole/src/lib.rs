//! Writing what's trusted later by being there: a store path, a record of what was built, a
//! generation, a key. After the power goes, a file written or renamed a moment before can be there
//! empty or cut short, as file systems write a file's name and its contents apart. So here the
//! contents go to the disk first, and only then get the name: what has the name is whole. Once one
//! of these returns, what it wrote stays through a power cut too, but for [`link`]'s.
//!
//! Everything in this workspace writes through this module, and `clippy.toml` refuses the plain
//! calls. What's still being made, or is thrown away after, says so by using [`draft`].

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{CWD, RenameFlags};

/// Waits until everything written to the file system `path` is on is on its disk.
pub fn on_disk(path: &Path) -> io::Result<()> {
    Ok(rustix::fs::syncfs(File::open(path)?)?)
}

/// Makes `path` hold `contents`. One that's there keeps its owner and mode, and where `path` is a
/// link, the file it leads to is written. A device or a pipe is written to as it is: a file in its
/// place would break it for everyone, as with a link to `/dev/null`. So is a file that can't be
/// replaced, such as a mounted one, or one of someone else's that's open to write to.
pub fn write(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let contents = contents.as_ref();
    // A link to nothing yet leads to where the file is to be, which only opening it finds.
    let Ok(followed) = fs::canonicalize(path) else {
        return if path.is_symlink() {
            in_place(path, contents)
        } else {
            put(path, None, RenameFlags::empty(), |file| {
                file.write_all(contents)
            })
        };
    };
    let there = fs::metadata(&followed)?;
    if !there.is_file() {
        return draft::write(&followed, contents);
    }
    match replace_like(&followed, &there, contents) {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ResourceBusy
            ) =>
        {
            in_place(&followed, contents)
        }
        written => written,
    }
}

/// Replaces the file `path` with one that has the owner and mode `there` says.
fn replace_like(path: &Path, there: &fs::Metadata, contents: &[u8]) -> io::Result<()> {
    if unchanged(path, contents) {
        return Ok(());
    }
    // Nobody else can open it before it has the owner and mode of the one that's there.
    put(path, Some(0o600), RenameFlags::empty(), |file| {
        let mine = file.metadata()?;
        if (mine.uid(), mine.gid()) != (there.uid(), there.gid()) {
            fchown(&*file, Some(there.uid()), Some(there.gid()))?;
        }
        file.set_permissions(Permissions::from_mode(there.mode() & 0o7777))?;
        file.write_all(contents)
    })
}

/// Writes over what `path` has, for where that's all that can be done.
fn in_place(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = draft::create(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Whether the file at `path` has `contents` already, on the disk too.
fn unchanged(path: &Path, contents: &[u8]) -> bool {
    fs::read(path).is_ok_and(|now| now == contents)
        && File::open(path).and_then(|file| file.sync_all()).is_ok()
        && keep_name(path).is_ok()
}

/// Puts a file with `contents` and `mode` at `path`, in the place of what's there, even a link.
pub fn replace(path: &Path, contents: impl AsRef<[u8]>, mode: u32) -> io::Result<()> {
    let contents = contents.as_ref();
    let same = fs::symlink_metadata(path).is_ok_and(|there| {
        there.is_file()
            && there.mode() & 0o7777 == mode
            && there.uid() == rustix::process::geteuid().as_raw()
    });
    if same && unchanged(path, contents) {
        return Ok(());
    }
    put(path, Some(mode), RenameFlags::empty(), |file| {
        file.write_all(contents)
    })
}

/// [`replace`], but an error when there's something at `path`, as for a key that's made once.
pub fn create(path: &Path, contents: impl AsRef<[u8]>, mode: u32) -> io::Result<()> {
    put(path, Some(mode), RenameFlags::NOREPLACE, |file| {
        file.write_all(contents.as_ref())
    })
}

/// Puts a copy of the file `from` at `to`, with its mode, in the place of what's there.
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mode = source.metadata()?.mode() & 0o7777;
    put(to, Some(mode), RenameFlags::empty(), |file| {
        io::copy(&mut source, file).map(drop)
    })
}

/// Gives the file `draft` the name `path`, once what's in it is on the disk.
pub fn file(draft: &Path, path: &Path) -> io::Result<()> {
    File::open(draft)?.sync_all()?;
    draft::rename(draft, path)?;
    keep_name(path)
}

/// Gives the directory `draft` the name `path`, once all that's in it is on the disk.
pub fn tree(draft: &Path, path: &Path) -> io::Result<()> {
    on_disk(draft)?;
    draft::rename(draft, path)?;
    keep_name(path)
}

/// Makes `path` a link to `target`, replacing what's there in one step. A link has no contents to
/// lose, so this waits for no disk: after a power cut it's the one before or this one.
pub fn link(target: &Path, path: &Path) -> io::Result<()> {
    let (new, ()) = beside(path, |new| symlink(target, new))?;
    let made = draft::rename(&new, path);
    if made.is_err() {
        let _ = fs::remove_file(&new);
    }
    made
}

/// Has `fill` write a file beside `path`, and gives it that name once it's on the disk. With a
/// `mode`, nobody else can open it before it has that.
fn put(
    path: &Path,
    mode: Option<u32>,
    flags: RenameFlags,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let (new, mut file) = beside(path, |new| match mode {
        Some(_) => draft::create_private(new),
        None => draft::create_new(new),
    })?;
    let fill_and_name = || {
        if let Some(mode) = mode {
            file.set_permissions(Permissions::from_mode(mode))?;
        }
        fill(&mut file)?;
        file.sync_all()?;
        match rustix::fs::renameat_with(CWD, &new, CWD, path, flags) {
            // Not every file system can rename so, such as NFS, but they can all link so.
            Err(rustix::io::Errno::INVAL) if flags == RenameFlags::NOREPLACE => {
                fs::hard_link(&new, path)?;
                fs::remove_file(&new)
            }
            named => Ok(named?),
        }
    };
    let made = fill_and_name();
    if made.is_err() {
        let _ = fs::remove_file(&new);
    }
    made.and_then(|()| keep_name(path))
}

/// What `statfs` says a FAT file system is, as an ESP has.
const FAT: i64 = 0x4d44;

/// Waits until the names in `dir` are on the disk. FAT keeps a file's length and where it starts
/// with its name, and after a rename syncing the directory leaves those out: the file is there
/// after a power cut, and empty. So there everything on the file system is waited for.
fn sync_names(dir: &File) -> io::Result<()> {
    if rustix::fs::fstatfs(dir)?.f_type as i64 == FAT {
        return Ok(rustix::fs::syncfs(dir)?);
    }
    dir.sync_all()
}

/// Waits until the name `path` is on the disk.
fn keep_name(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    // Some file systems can't sync a directory, and one can be written to without being read.
    match File::open(dir).and_then(|dir| sync_names(&dir)) {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::InvalidInput | ErrorKind::PermissionDenied
            ) =>
        {
            Ok(())
        }
        synced => synced,
    }
}

/// Has `make` make something new beside `path`, and returns its name with what `make` did. A name
/// that's taken, as by what a power cut left or a link someone put there, is passed over.
fn beside<T>(path: &Path, make: impl Fn(&Path) -> io::Result<T>) -> io::Result<(PathBuf, T)> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // A long name has no room for more.
    let name: String = name.chars().take(50).collect();
    loop {
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        let new = path.with_file_name(format!(".{name}.new{}-{n}", std::process::id()));
        match make(&new) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            made => return made.map(|made| (new, made)),
        }
    }
}

/// The plain calls, for what nothing trusts as it is: a file in a tree that gets its name from
/// [`tree`] or [`file`] later, one only this run reads, a lock, a log, and the kernel's own files.
#[expect(clippy::disallowed_methods, reason = "what the rest goes through")]
pub mod draft {
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
        fs::write(path, contents)
    }

    pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
        fs::copy(from, to)
    }

    pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        fs::rename(from, to)
    }

    /// Opens an empty file at `path` to write to.
    pub fn create(path: impl AsRef<Path>) -> io::Result<File> {
        File::create(path)
    }

    /// [`create`], but an error when there's something at `path`, even a link.
    pub fn create_new(path: impl AsRef<Path>) -> io::Result<File> {
        File::create_new(path)
    }

    /// [`create_new`], for a file only its owner can open.
    pub fn create_private(path: impl AsRef<Path>) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }

    /// Opens the file at `path` to write to with what's in it left as it is, making it if needed.
    pub fn open(path: impl AsRef<Path>) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }

    /// [`open`], to write after what's in it.
    pub fn append(path: impl AsRef<Path>) -> io::Result<File> {
        OpenOptions::new().append(true).create(true).open(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap().flatten();
        let mut names: Vec<_> = entries
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_written_again_keeps_its_mode_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        replace(&file, "one", 0o600).unwrap();
        write(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(names(dir.path()), ["key"]);
    }

    #[test]
    fn a_key_is_made_once_and_a_link_is_replaced_when_asked_to() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        create(&file, "one", 0o600).unwrap();
        let again = create(&file, "two", 0o600).unwrap_err();
        assert_eq!(again.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
        let through = dir.path().join("link");
        link(&file, &through).unwrap();
        replace(&through, "three", 0o644).unwrap();
        assert!(!through.is_symlink());
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
        assert_eq!(names(dir.path()), ["key", "link"]);
    }

    #[test]
    fn writing_through_a_link_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real.toml"), "one").unwrap();
        let through = dir.path().join("system.toml");
        link(Path::new("real.toml"), &through).unwrap();
        write(&through, "two").unwrap();
        assert!(through.is_symlink());
        assert_eq!(
            fs::read_to_string(dir.path().join("real.toml")).unwrap(),
            "two"
        );
    }

    #[test]
    fn a_device_is_written_to_and_stays_one() {
        let dir = tempfile::tempdir().unwrap();
        let masked = dir.path().join("wrath.socket");
        link(Path::new("/dev/null"), &masked).unwrap();
        write(&masked, "text").unwrap();
        assert!(!fs::metadata("/dev/null").unwrap().is_file());
        assert_eq!(names(dir.path()), ["wrath.socket"]);
    }

    #[test]
    fn a_name_thats_taken_is_passed_over_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let tried = std::cell::RefCell::new(Vec::new());
        let (new, _) = beside(&path, |new| {
            if tried.borrow().is_empty() {
                symlink("elsewhere", new)?;
            }
            tried.borrow_mut().push(new.to_owned());
            draft::create_new(new)
        })
        .unwrap();
        let tried = tried.into_inner();
        assert_eq!(tried.len(), 2);
        assert_eq!(new, tried[1]);
        assert!(tried[0].is_symlink());
        assert!(!dir.path().join("elsewhere").exists());
    }

    #[test]
    fn a_link_to_nothing_yet_is_written_through_and_a_readers_file_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let through = dir.path().join("link");
        link(Path::new("later"), &through).unwrap();
        write(&through, "one").unwrap();
        assert!(through.is_symlink());
        assert_eq!(fs::read_to_string(dir.path().join("later")).unwrap(), "one");
        // Nothing new can be made in this directory, only what's there written.
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("file"), "one").unwrap();
        fs::set_permissions(&closed, Permissions::from_mode(0o500)).unwrap();
        let written = write(&closed.join("file"), "two");
        fs::set_permissions(&closed, Permissions::from_mode(0o700)).unwrap();
        written.unwrap();
        assert_eq!(fs::read_to_string(closed.join("file")).unwrap(), "two");
    }

    #[test]
    fn a_file_thats_as_it_should_be_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hosts");
        replace(&file, "one", 0o644).unwrap();
        let before = fs::metadata(&file).unwrap().ino();
        replace(&file, "one", 0o644).unwrap();
        write(&file, "one").unwrap();
        assert_eq!(fs::metadata(&file).unwrap().ino(), before);
        replace(&file, "one", 0o600).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn what_was_there_stays_when_writing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("record");
        write(&file, "one").unwrap();
        put(&file, None, RenameFlags::empty(), |_| {
            Err(io::Error::other("full"))
        })
        .unwrap_err();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
        assert_eq!(names(dir.path()), ["record"]);
        copy(&dir.path().join("missing"), &file).unwrap_err();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
    }

    #[test]
    fn a_link_is_replaced_and_a_tree_gets_its_name_with_all_thats_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("current");
        link(Path::new("1"), &current).unwrap();
        link(Path::new("2"), &current).unwrap();
        assert_eq!(fs::read_link(&current).unwrap(), Path::new("2"));
        fs::create_dir(dir.path().join("draft")).unwrap();
        fs::write(dir.path().join("draft/a"), "a").unwrap();
        tree(&dir.path().join("draft"), &dir.path().join("path")).unwrap();
        assert_eq!(names(dir.path()), ["current", "path"]);
    }
}
