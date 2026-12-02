//! What a builder's store can do without: every path no build or plan reached lately, and that
//! nothing it reached refers to.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::store::{Lab, StorePath, is_entry, with_path};

/// The store paths in `lab` nothing used within `within` of now. What a build or plan reached in
/// that time stays, as does each system built in it, whatever came into the store in it, and
/// everything those refer to.
pub fn unused(lab: &Lab, within: Duration) -> Result<Vec<StorePath>, String> {
    unused_at(lab, SystemTime::now(), within)
}

fn unused_at(lab: &Lab, now: SystemTime, within: Duration) -> Result<Vec<StorePath>, String> {
    let recent = |time: SystemTime| now.duration_since(time).map_or(true, |age| age < within);
    let mut roots = Vec::new();
    let mut entries = Vec::new();
    for (name, meta) in listed(&lab.work.join("store"))? {
        if !is_entry(&name) {
            continue;
        }
        // When it came into the store: a copy keeps the time a file was last modified, but
        // never its status-change time.
        let arrived = UNIX_EPOCH + Duration::from_secs(u64::try_from(meta.ctime()).unwrap_or(0));
        let path = StorePath::from_hash(&name);
        if recent(arrived) {
            roots.push(path.clone());
        }
        entries.push(path);
    }
    // A build's record is touched each time a build or plan finds it, and a system's list of
    // builds written each time it's built.
    let fixed = lab.work.join("fixed");
    for (name, meta) in listed(&fixed)? {
        if meta.modified().is_ok_and(recent) {
            roots.extend(outputs(&fixed, &name)?);
        }
    }
    let builds = lab.work.join("builds");
    for (name, meta) in listed(&builds)? {
        if !is_entry(&name) || !meta.modified().is_ok_and(recent) {
            continue;
        }
        roots.push(StorePath::from_hash(&name));
        let list = builds.join(&name);
        let text = fs::read_to_string(&list).map_err(with_path(&list))?;
        for record in text.lines().filter_map(|line| line.strip_prefix("fixed/")) {
            roots.extend(outputs(&fixed, record)?);
        }
    }

    let mut kept = BTreeSet::new();
    while let Some(path) = roots.pop() {
        if lab.on_host(&path).exists() && kept.insert(path.clone()) {
            roots.extend(crate::chain::references_of(lab, &path)?);
        }
    }
    entries.retain(|path| !kept.contains(path));
    entries.sort();
    Ok(entries)
}

/// The entries of `dir` by name, each with its metadata; none for a directory that isn't there.
fn listed(dir: &Path) -> Result<Vec<(String, fs::Metadata)>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(with_path(dir)(e)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(with_path(dir))?;
        let meta = entry.metadata().map_err(with_path(&entry.path()))?;
        found.push((entry.file_name().to_string_lossy().into_owned(), meta));
    }
    Ok(found)
}

/// The paths the build record `name` in `fixed` names: its outputs, or, for an empty record, the
/// build's own path, before the rules that end the name.
fn outputs(fixed: &Path, name: &str) -> Result<Vec<StorePath>, String> {
    let record = fixed.join(name);
    let text = match fs::read_to_string(&record) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(with_path(&record)(e)),
    };
    let hashes: Vec<StorePath> = text
        .split_whitespace()
        .filter_map(|part| part.split_once('='))
        .map(|(_, hash)| StorePath::from_hash(hash))
        .collect();
    if !hashes.is_empty() {
        return Ok(hashes);
    }
    Ok(name
        .rsplit_once('-')
        .map(|(out, _)| vec![StorePath::from_hash(out)])
        .unwrap_or_default())
}

/// Says a build or plan found the build record `fixed` just now, so a clean keeps what it names.
/// One that can't be written to, as on a machine for a plan without root, is left as it was.
pub(crate) fn touch(fixed: &Path) {
    let _ = fs::File::options()
        .write(true)
        .open(fixed)
        .and_then(|file| file.set_modified(SystemTime::now()));
}

/// Removes `paths` from `lab`'s store, with the list of builds of any that's a system.
pub fn remove(lab: &Lab, paths: &[StorePath]) -> Result<(), String> {
    for path in paths {
        remove_entry(&lab.on_host(path))?;
        let _ = fs::remove_file(lab.work.join("builds").join(path.hash()));
    }
    Ok(())
}

/// Removes the store entry at `path`, whose directories are read-only, as store paths are.
pub fn remove_entry(path: &Path) -> Result<(), String> {
    make_writable(path);
    fs::remove_dir_all(path)
        .or_else(|_| fs::remove_file(path))
        .map_err(with_path(path))
}

fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            make_writable(&entry.path());
        }
    }
}

/// What `path` and everything under it takes on disk.
pub fn size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    let own = meta.blocks() * 512;
    if !meta.is_dir() {
        return own;
    }
    own + fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| size(&entry.path()))
        .sum::<u64>()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn path(n: u8, name: &str) -> StorePath {
        StorePath::from_hash(&format!("{}{n:02}-{name}", &HASH[..38]))
    }

    fn put(lab: &Lab, path: &StorePath, refers_to: &[&StorePath]) {
        fs::create_dir_all(lab.on_host(path).join("bin")).unwrap();
        let refs = lab.work.join("refs");
        fs::create_dir_all(&refs).unwrap();
        let text: String = refers_to
            .iter()
            .map(|p| format!("{}\n", p.hash()))
            .collect();
        fs::write(refs.join(path.hash()), text).unwrap();
    }

    fn set_modified(file: &Path, at: SystemTime) {
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn record(lab: &Lab, dir: &str, name: &str, text: &str, at: SystemTime) {
        let dir = lab.work.join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), text).unwrap();
        set_modified(&dir.join(name), at);
    }

    #[test]
    fn what_builds_reached_lately_stays_with_what_it_refers_to_and_the_rest_goes() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let (lib, app, split, split_lib, stays, system, in_system, old) = (
            path(1, "lib"),
            path(2, "app"),
            path(3, "split"),
            path(4, "split-lib"),
            path(5, "stays"),
            path(6, "system"),
            path(7, "in-system"),
            path(8, "old"),
        );
        put(&lab, &lib, &[]);
        put(&lab, &app, &[&lib]);
        put(&lab, &split, &[]);
        put(&lab, &split_lib, &[]);
        put(&lab, &stays, &[]);
        put(&lab, &system, &[]);
        put(&lab, &in_system, &[]);
        put(&lab, &old, &[]);
        // Everything here came into the store 20 days before the clean.
        let now = SystemTime::now() + Duration::from_secs(20 * 86_400);
        let lately = now - Duration::from_secs(60);
        let long_ago = now - Duration::from_secs(30 * 86_400);
        record(&lab, "fixed", &format!("{}-built", app.hash()), "", lately);
        let outputs = format!("out={} lib={}", split.hash(), split_lib.hash());
        record(
            &lab,
            "fixed",
            "aaaa-split-68d3a629843a1845",
            &outputs,
            lately,
        );
        record(
            &lab,
            "fixed",
            &format!("{}-built", in_system.hash()),
            "",
            long_ago,
        );
        record(
            &lab,
            "fixed",
            &format!("{}-built", old.hash()),
            "",
            long_ago,
        );
        let list = format!("fixed/{}-built\n", in_system.hash());
        record(&lab, "builds", system.hash(), &list, lately);
        record(&lab, "builds", stays.hash(), "", long_ago);

        let unused = unused_at(&lab, now, Duration::from_secs(14 * 86_400)).unwrap();
        assert_eq!(unused, vec![stays.clone(), old.clone()]);

        remove(&lab, &unused).unwrap();
        assert!(!lab.on_host(&old).exists() && !lab.on_host(&stays).exists());
        assert!(!lab.work.join("builds").join(stays.hash()).exists());
        assert!(lab.on_host(&lib).exists());
    }

    #[test]
    fn whatever_came_into_the_store_lately_stays() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let (new, refers) = (path(1, "new"), path(2, "refers"));
        put(&lab, &refers, &[]);
        put(&lab, &new, &[&refers]);
        let unused = unused_at(&lab, SystemTime::now(), Duration::from_secs(3600)).unwrap();
        assert!(unused.is_empty());
        let later = SystemTime::now() + Duration::from_secs(7200);
        assert_eq!(
            unused_at(&lab, later, Duration::from_secs(3600))
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn a_touched_record_counts_as_used_now() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        fs::write(&record, "").unwrap();
        set_modified(&record, SystemTime::now() - Duration::from_secs(86_400));
        touch(&record);
        let modified = fs::metadata(&record).unwrap().modified().unwrap();
        assert!(SystemTime::now().duration_since(modified).unwrap() < Duration::from_secs(60));
        touch(&dir.path().join("missing"));
        assert!(!dir.path().join("missing").exists());
    }
}
