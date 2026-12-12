//! What people keep in a machine's store besides its generations (0052): the packages they asked
//! for, the links they keep them by, and what running processes use. `clean` keeps all of it.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use wrath_build::store::{STORE_DIR, StorePath, is_entry};

/// Where requests are recorded under the machine's root, in a directory for each uid that only
/// root reads.
pub const ROOTS: &str = "wrath/work/roots";

/// Where `wrath shell` and `wrath run` link a set's programs, under the user's cache. A process
/// whose environment names a set's directory keeps the set.
pub const ENVIRONMENTS: &str = "wrath/environments";

/// The name a set of packages is recorded and linked under: readable when the names are plain,
/// with a short hash so different sets never share one.
pub fn set_name(packages: &[String]) -> String {
    let mut sorted: Vec<&str> = packages.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let names = sorted.join(" ");
    let readable: String = names
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(60)
        .collect();
    // FNV-1a, stable across Rust versions, unlike the standard hasher.
    let hash = names.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{readable}-{:08x}", hash as u32)
}

/// Records that `uid` asked for `paths` as the set `name` now, and that `link`, when there is
/// one, keeps the set for as long as it points at the set's directory.
pub fn record(
    root: &Path,
    uid: u32,
    name: &str,
    paths: &[StorePath],
    link: Option<&Path>,
) -> Result<(), String> {
    let _held = lock(root)?;
    let dir = user_dir(root, uid)?;
    let file = dir.join(format!("{name}.json"));
    let mut links = read(&file).map(|record| record.links).unwrap_or_default();
    links.extend(link.map(Path::to_path_buf));
    let paths: Vec<&str> = paths.iter().map(StorePath::hash).collect();
    let text = json!({ "paths": paths, "links": links }).to_string();
    let partial = dir.join(format!(".{name}.{}", std::process::id()));
    fs::write(&partial, text).map_err(|e| format!("{}: {e}", partial.display()))?;
    fs::rename(&partial, &file).map_err(|e| format!("{}: {e}", file.display()))
}

/// The store paths people keep on the machine at `root`, while the returned lock stops anyone
/// recording more: what running processes use, as `proc` shows them, and each set a process or
/// a kept link still holds or that was asked for within `unused_for`. A record that holds
/// nothing any more is removed.
pub fn kept(
    root: &Path,
    proc: &Path,
    unused_for: Duration,
) -> Result<(BTreeSet<StorePath>, fs::File), String> {
    let held = lock(root)?;
    let running = Running::read(proc);
    let mut kept = running.paths;
    for (file, record) in records(root) {
        let name = file
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let holds = running.environments.contains(&name)
            || record.links.iter().any(|link| links_to(link, &name))
            || used_within(&file, unused_for);
        if holds {
            kept.extend(record.paths);
        } else {
            fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    Ok((kept, held))
}

/// The trees `uid` stored through the agent that their records still hold: a stored tree's
/// record is named after it.
pub fn stored_trees(root: &Path, uid: u32) -> Vec<StorePath> {
    let dir = root.join(ROOTS).join(uid.to_string());
    let files = fs::read_dir(dir).into_iter().flatten().flatten();
    files
        .filter_map(|file| {
            let path = file.path();
            let name = path.file_stem()?.to_str()?.to_owned();
            let record = read(&path)?;
            (record.paths.len() == 1 && record.paths[0].hash() == name)
                .then(|| record.paths[0].clone())
        })
        .collect()
}

/// One set someone asked for.
#[derive(Debug, Default, PartialEq)]
struct Record {
    paths: Vec<StorePath>,
    links: BTreeSet<PathBuf>,
}

fn read(file: &Path) -> Option<Record> {
    let value: Value = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
    let strings = |key: &str| {
        let items = value[key].as_array().into_iter().flatten();
        items
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    Some(Record {
        paths: strings("paths")
            .iter()
            .filter(|hash| is_entry(hash))
            .map(|hash| StorePath::from_hash(hash))
            .collect(),
        links: strings("links").into_iter().map(PathBuf::from).collect(),
    })
}

/// Every record under `root`, with its file. One that can't be read keeps nothing.
fn records(root: &Path) -> Vec<(PathBuf, Record)> {
    let Ok(uids) = fs::read_dir(root.join(ROOTS)) else {
        return Vec::new();
    };
    let files = uids
        .flatten()
        .filter_map(|uid| fs::read_dir(uid.path()).ok())
        .flat_map(|files| files.flatten().map(|file| file.path()))
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "json")
        });
    files
        .map(|file| {
            let record = read(&file).unwrap_or_default();
            (file, record)
        })
        .collect()
}

/// Whether `link` points at the directory of the set `name`, or at `name` in the store, as a
/// home's generation links do.
fn links_to(link: &Path, name: &str) -> bool {
    fs::read_link(link).is_ok_and(|target| {
        target.file_name().is_some_and(|file| file == name)
            && target.parent().is_some_and(|dir| {
                dir.ends_with(ENVIRONMENTS) || dir == Path::new(wrath_build::store::STORE_DIR)
            })
    })
}

fn used_within(file: &Path, unused_for: Duration) -> bool {
    let modified = fs::metadata(file).and_then(|meta| meta.modified());
    modified.is_ok_and(|modified| {
        SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age < unused_for)
    })
}

/// Recording and collecting take turns, so nothing asked for goes between its fetch and its
/// record.
fn lock(root: &Path) -> Result<fs::File, String> {
    let dir = root.join(ROOTS);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
    lock_file(&dir.join("lock"))
}

/// The directory `uid`'s records are in on the machine at `root`, which only root reads.
pub fn user_dir(root: &Path, uid: u32) -> Result<PathBuf, String> {
    let dir = root.join(ROOTS).join(uid.to_string());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

/// Opens the file at `path`, making it when it isn't there, and waits for an exclusive lock.
pub fn lock_file(path: &Path) -> Result<fs::File, String> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(file)
}

/// What running processes use: the store paths of their programs, libraries, open files,
/// working and root directories, and their environments, and the sets their environments name.
#[derive(Debug, Default)]
struct Running {
    paths: BTreeSet<StorePath>,
    environments: BTreeSet<String>,
}

impl Running {
    /// Reads every process under `proc`. One that ends while it's read keeps what was read.
    fn read(proc: &Path) -> Self {
        let mut running = Self::default();
        let Ok(entries) = fs::read_dir(proc) else {
            return running;
        };
        let processes = entries.flatten().filter(|entry| {
            let name = entry.file_name();
            name.to_str()
                .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()))
        });
        for process in processes {
            let dir = process.path();
            for link in ["exe", "cwd", "root"] {
                if let Ok(target) = fs::read_link(dir.join(link)) {
                    running.text(&target.to_string_lossy());
                }
            }
            if let Ok(fds) = fs::read_dir(dir.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(target) = fs::read_link(fd.path()) {
                        running.text(&target.to_string_lossy());
                    }
                }
            }
            for file in ["maps", "environ"] {
                if let Ok(bytes) = fs::read(dir.join(file)) {
                    running.text(&String::from_utf8_lossy(&bytes));
                }
            }
        }
        running
    }

    /// Takes the store paths and sets `text` names.
    fn text(&mut self, text: &str) {
        let names = after(text, STORE_DIR).filter(|name| is_entry(name));
        self.paths.extend(names.map(StorePath::from_hash));
        self.environments
            .extend(after(text, ENVIRONMENTS).map(str::to_owned));
    }
}

/// The path component after each `dir/` in `text`.
fn after<'a>(text: &'a str, dir: &'a str) -> impl Iterator<Item = &'a str> {
    text.match_indices(dir).filter_map(move |(at, _)| {
        let rest = text[at + dir.len()..].strip_prefix('/')?;
        let end = rest
            .find(|c: char| c == '/' || c == ':' || c == '\0' || c.is_whitespace())
            .unwrap_or(rest.len());
        Some(&rest[..end]).filter(|name| !name.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const JQ: &str = "0123456789abcdef0123456789abcdef01234567-jq-1.8.1";
    const LIBC: &str = "89abcdef0123456789abcdef0123456789abcdef-glibc-2.42";
    const DAEMON: &str = "fedcba9876543210fedcba9876543210fedcba98-daemon-1.0";

    fn paths(names: &[&str]) -> BTreeSet<StorePath> {
        names
            .iter()
            .map(|name| StorePath::from_hash(name))
            .collect()
    }

    #[test]
    fn a_set_has_a_name_of_its_own_whatever_order_it_was_asked_for_in() {
        let set =
            |names: &[&str]| set_name(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(set(&["jq", "ripgrep"]), set(&["ripgrep", "jq"]));
        assert_ne!(set(&["jq ripgrep"]), set(&["jq_ripgrep"]));
        assert!(set(&["jq", "ripgrep"]).starts_with("jq_ripgrep-"));
    }

    #[test]
    fn running_processes_keep_what_they_use_and_the_sets_they_were_started_in() {
        let proc = tempfile::tempdir().unwrap();
        let shell = proc.path().join("41");
        fs::create_dir_all(shell.join("fd")).unwrap();
        fs::write(
            shell.join("environ"),
            "HOME=/home/a\0PATH=/home/a/.cache/wrath/environments/jq-1234abcd/bin:/usr/bin\0",
        )
        .unwrap();
        let daemon = proc.path().join("42");
        fs::create_dir_all(daemon.join("fd")).unwrap();
        symlink(
            format!("/wrath/store/{DAEMON}/bin/daemon"),
            daemon.join("exe"),
        )
        .unwrap();
        fs::write(
            daemon.join("maps"),
            format!("7f00-7f01 r-xp 00000000 00:1f 123 /wrath/store/{LIBC}/lib/libc.so.6\n"),
        )
        .unwrap();
        symlink(format!("/wrath/store/{JQ}/share/x"), daemon.join("fd/3")).unwrap();
        // Not a process.
        fs::create_dir_all(proc.path().join("self-ish")).unwrap();

        let running = Running::read(proc.path());
        assert_eq!(running.paths, paths(&[JQ, LIBC, DAEMON]));
        assert_eq!(
            running.environments,
            BTreeSet::from(["jq-1234abcd".to_owned()])
        );
    }

    #[test]
    fn a_stored_tree_is_kept_while_a_generation_link_points_at_it() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("generations/1");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        let tree = StorePath::from_hash(JQ);
        symlink(tree.inside(), &link).unwrap();
        record(
            root.path(),
            1000,
            tree.hash(),
            std::slice::from_ref(&tree),
            Some(&link),
        )
        .unwrap();
        let proc = tempfile::tempdir().unwrap();
        let (found, held) = kept(root.path(), proc.path(), Duration::ZERO).unwrap();
        drop(held);
        assert_eq!(found, paths(&[JQ]));

        // A link to the same name somewhere else isn't the store's.
        fs::remove_file(&link).unwrap();
        symlink(home.path().join(tree.hash()), &link).unwrap();
        let (found, _) = kept(root.path(), proc.path(), Duration::ZERO).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn a_set_is_kept_while_a_link_or_a_process_holds_it_or_it_was_asked_for_lately() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let proc = tempfile::tempdir().unwrap();
        let environment = home.path().join(".cache").join(ENVIRONMENTS).join("kept");
        let link = home.path().join("project/.wrath/shell");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&environment, &link).unwrap();
        record(
            root.path(),
            1000,
            "kept",
            &[StorePath::from_hash(JQ)],
            Some(&link),
        )
        .unwrap();
        record(
            root.path(),
            1000,
            "running",
            &[StorePath::from_hash(LIBC)],
            None,
        )
        .unwrap();
        record(
            root.path(),
            1001,
            "old",
            &[StorePath::from_hash(DAEMON)],
            None,
        )
        .unwrap();
        let shell = proc.path().join("7");
        fs::create_dir_all(&shell).unwrap();
        fs::write(
            shell.join("environ"),
            format!("PATH=/c/{ENVIRONMENTS}/running/bin"),
        )
        .unwrap();

        // Asked for just now, all three are kept.
        let (found, _) = kept(root.path(), proc.path(), Duration::from_secs(60)).unwrap();
        assert_eq!(found, paths(&[JQ, LIBC, DAEMON]));

        // Once that's long ago, only what a link or a process holds is.
        let (found, held) = kept(root.path(), proc.path(), Duration::ZERO).unwrap();
        drop(held);
        assert_eq!(found, paths(&[JQ, LIBC]));
        assert!(!root.path().join(ROOTS).join("1001/old.json").exists());

        // A link that points elsewhere, or is gone, holds nothing.
        fs::remove_file(&link).unwrap();
        symlink(home.path().join("elsewhere/kept"), &link).unwrap();
        fs::remove_file(shell.join("environ")).unwrap();
        let (found, _) = kept(root.path(), proc.path(), Duration::ZERO).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn asking_again_keeps_the_links_the_set_had() {
        let root = tempfile::tempdir().unwrap();
        let jq = [StorePath::from_hash(JQ)];
        record(
            root.path(),
            1000,
            "jq",
            &jq,
            Some(Path::new("/a/.wrath/shell")),
        )
        .unwrap();
        record(root.path(), 1000, "jq", &jq, None).unwrap();
        let file = root.path().join(ROOTS).join("1000/jq.json");
        let record = read(&file).unwrap();
        assert_eq!(
            record.links,
            BTreeSet::from([PathBuf::from("/a/.wrath/shell")])
        );
        let mode = fs::metadata(file.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn only_names_after_the_directory_count() {
        let found: Vec<_> = after(
            "/wrath/store/a-x/bin:/wrath/store/:/wrath/storey/b",
            STORE_DIR,
        )
        .collect();
        assert_eq!(found, ["a-x"]);
    }
}
