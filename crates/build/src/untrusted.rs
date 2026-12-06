//! Work on what comes from the web before a build: downloading, cloning, listing and unpacking.
//! When root builds, it's done as a uid of its own, from a range nothing else hands out, so a flaw
//! in curl, git, tar or an archive's format that a source finds reaches nothing of root's. Who
//! does it changes nothing it makes: a source is named by its hash, and an unpacked tree goes to
//! the build's own uid before the build starts.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, lchown};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::store::with_path;

/// Where the uids this work runs as start, and how many there are: just below builds' own.
const UIDS: u32 = 0x6F00_0000;
const UID_COUNT: u32 = 1 << 24;

/// The uid work in `dir` runs as when root builds. Work side by side almost always gets a uid
/// each, so one source can't reach another's work either.
pub(crate) fn uid(dir: &Path) -> Option<u32> {
    rustix::process::geteuid().is_root().then(|| slot(dir))
}

fn slot(dir: &Path) -> u32 {
    let digest = Sha256::digest(dir.as_os_str().as_bytes());
    UIDS + u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % UID_COUNT
}

/// Makes the empty directory `dir` the place `uid` works, and the only one it can write to.
pub(crate) fn give(dir: &Path, uid: Option<u32>) -> Result<(), String> {
    match uid {
        Some(uid) => lchown(dir, Some(uid), Some(uid)).map_err(with_path(dir)),
        None => Ok(()),
    }
}

/// `command`, to run as `uid` with no groups.
pub(crate) fn command(command: &mut Command, uid: Option<u32>) -> &mut Command {
    if let Some(uid) = uid {
        command.uid(uid).gid(uid);
    }
    command
}

/// Takes back from the uid that made it the file at `path`, refusing anything else, such as a
/// link to one of root's, so what root does with it next is with what was fetched.
pub(crate) fn take(path: &Path, uid: Option<u32>) -> Result<(), String> {
    let found = path.symlink_metadata().map_err(with_path(path))?;
    // A hard link would be one of root's own files where a host lets anyone make one.
    if !found.is_file() || found.nlink() > 1 {
        return Err(format!(
            "{}: what was fetched isn't a file of its own",
            path.display()
        ));
    }
    match uid {
        Some(_) => lchown(path, Some(0), Some(0)).map_err(with_path(path)),
        None => Ok(()),
    }
}

/// Runs `work` as `uid`, with `gid` its only group, on a thread of its own when root runs it.
/// Only that thread changes, and it ends with the work.
pub fn as_uid<T: Send>(
    ids: Option<(u32, u32)>,
    work: impl FnOnce() -> Result<T, String> + Send,
) -> Result<T, String> {
    let Some((uid, gid)) = ids.filter(|_| rustix::process::geteuid().is_root()) else {
        return work();
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            use rustix::process::{Gid, Uid};
            use rustix::thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid};
            let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
            let becoming = |e| format!("becoming uid {}: {e}", uid.as_raw());
            set_thread_groups(&[gid]).map_err(becoming)?;
            set_thread_res_gid(gid, gid, gid).map_err(becoming)?;
            set_thread_res_uid(uid, uid, uid).map_err(becoming)?;
            work()
        });
        worker
            .join()
            .unwrap_or_else(|_| Err(format!("work as uid {uid} stopped short")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_on_sources_gets_uids_apart_from_builds_and_from_each_other() {
        let uids: std::collections::BTreeSet<u32> = (0..1000)
            .map(|n| slot(Path::new(&format!("/wrath/work/sources/fetch.{n}"))))
            .collect();
        assert_eq!(uids.len(), 1000);
        // Builds run from 0x7000_0000 on.
        assert!(uids.iter().all(|uid| (UIDS..0x7000_0000).contains(uid)));
    }

    #[test]
    fn only_a_file_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("download");
        std::fs::write(&file, "source").unwrap();
        assert_eq!(take(&file, None), Ok(()));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/etc/shadow", &link).unwrap();
        assert!(take(&link, None).unwrap_err().contains("isn't a file"));
        assert!(take(dir.path(), None).unwrap_err().contains("isn't a file"));
        let hard = dir.path().join("hard");
        std::fs::hard_link(&file, &hard).unwrap();
        assert!(take(&hard, None).unwrap_err().contains("isn't a file"));
    }
}
