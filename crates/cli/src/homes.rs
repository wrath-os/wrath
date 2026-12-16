//! Users' files on the machine. A system gives each user files, their units among them, under
//! `users/NAME/files`, and each one is linked from the user's home through `/run/system`, so a
//! switch moves all of them at once. Links an earlier system made that this one doesn't have are
//! removed. A file of the user's own where a link would go is left alone, and so is one a program
//! put in place of a link, which is said whenever it's seen. A link to a file whose text changed
//! is made again, though it points where it did, so a program watching the directory it's in sees
//! the change; the link alone, through `/run/system`, never changes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{lchown, symlink};
use std::path::{Path, PathBuf};

use wrath_build::whole;

use crate::trees::at;

/// Where wrath keeps the list of what it linked into each home.
pub const HOME_RECORDS: &str = "/var/lib/wrath/homes";

/// One user's files to link: where they are in the system on this machine, and where links to
/// them point, which is the same place through `/run/system`.
pub struct Files<'a> {
    pub user: &'a str,
    /// The user's home, as their account names it.
    pub home: &'a Path,
    pub owner: Option<(u32, u32)>,
    /// The user's files in the system being activated.
    pub source: &'a Path,
    /// What links point at, such as `/run/system/users/john/files`.
    pub through: &'a Path,
}

/// What's in the home where one of the system's files goes.
enum Found {
    Missing,
    /// A link of the system's.
    Ours,
    /// A file in place of a link the system made, as the system has it.
    Same,
    /// A file in place of a link the system made, which differs from the system's: a program
    /// saved its own over the link.
    Replaced,
    /// The user's own, there before the system linked anything.
    Own,
}

fn found(path: &Path, relative: &Path, files: &Files<'_>, linked_before: &Linked) -> Found {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Found::Missing;
    };
    if ours(path, files.through) {
        return Found::Ours;
    }
    if !linked_before.contains_key(relative) {
        return Found::Own;
    }
    let system = fs::read(files.source.join(relative));
    if meta.is_file() && system.is_ok_and(|system| fs::read(path).is_ok_and(|own| own == system)) {
        Found::Same
    } else {
        Found::Replaced
    }
}

/// What was linked into a home, each with the file it led to then, when the record says.
type Linked = BTreeMap<PathBuf, Option<PathBuf>>;

/// A record's lines are each a path in the home, and after a tab the file it led to.
fn read_record(record: &Path) -> Linked {
    fs::read_to_string(record)
        .unwrap_or_default()
        .lines()
        .map(|line| match line.split_once('\t') {
            Some((relative, file)) => (PathBuf::from(relative), Some(PathBuf::from(file))),
            None => (PathBuf::from(line), None),
        })
        .collect()
}

/// Whether the file a link leads to now, `now`, says other than `then` did. A file that's gone,
/// or not known, counts as changed, so a program is told once too often rather than not at all.
fn changed(then: Option<&Path>, now: &Path) -> bool {
    match then {
        Some(then) => then != now && fs::read(then).ok() != fs::read(now).ok(),
        None => true,
    }
}

/// Links `files` into the home under `root`, keeping what it linked in `record`, and returns
/// notes about files it left alone. Root keeps the record, and the home is changed as its owner.
pub fn link(root: &Path, files: &Files<'_>, record: &Path) -> Result<Vec<String>, String> {
    let wanted = crate::activate::files_in(files.source).unwrap_or_default();
    let before = read_record(record);
    let (notes, linked) = wrath_build::untrusted::as_uid(files.owner, || {
        link_in_home(root, files, &wanted, &before)
    })?;
    if let Some(parent) = record.parent() {
        fs::create_dir_all(parent).map_err(at(parent))?;
    }
    let listed: String = linked
        .iter()
        .map(|relative| {
            let led = fs::canonicalize(files.source.join(relative)).unwrap_or_default();
            format!("{}\t{}\n", relative.display(), led.display())
        })
        .collect();
    // Root's alone to change, whatever umask it was written with, such as the first program's.
    whole::replace(record, listed, 0o644).map_err(at(record))?;
    Ok(notes)
}

/// The home side of [`link`]: removes the links of `before` that `wanted` lacks and links the
/// rest, returning notes and what's linked.
fn link_in_home<'a>(
    root: &Path,
    files: &Files<'_>,
    wanted: &'a BTreeSet<PathBuf>,
    before: &Linked,
) -> Result<(Vec<String>, BTreeSet<&'a PathBuf>), String> {
    let home = under(root, files.home);
    for gone in before.keys().filter(|relative| !wanted.contains(*relative)) {
        let path = home.join(gone);
        if ours(&path, files.through) {
            fs::remove_file(&path).map_err(at(&path))?;
        }
    }
    let mut notes = Vec::new();
    let mut linked = BTreeSet::new();
    for relative in wanted {
        let path = home.join(relative);
        let target = files.through.join(relative);
        if let Some(parent) = path.parent() {
            crate::state::make_dirs(&home, parent, files.owner)?;
        }
        match found(&path, relative, files, before) {
            Found::Missing => {}
            Found::Ours if fs::read_link(&path).is_ok_and(|now| now == target) => {
                let then = before.get(relative).and_then(Option::as_deref);
                if changed(then, &files.source.join(relative)) {
                    whole::link(&target, &path).map_err(at(&path))?;
                    own(&path, files.owner)?;
                }
                linked.insert(relative);
                continue;
            }
            Found::Ours | Found::Same => fs::remove_file(&path).map_err(at(&path))?,
            Found::Replaced => {
                notes.push(replaced_note(files, relative));
                // Still the system's, so it's said again until it's settled.
                linked.insert(relative);
                continue;
            }
            Found::Own => {
                notes.push(format!(
                    "{}'s ~/{} is their own, so the system's is left out",
                    files.user,
                    relative.display()
                ));
                continue;
            }
        }
        symlink(&target, &path).map_err(at(&path))?;
        own(&path, files.owner)?;
        linked.insert(relative);
    }
    Ok((notes, linked))
}

/// Gives the link at `path` to `owner`, when there is one.
fn own(path: &Path, owner: Option<(u32, u32)>) -> Result<(), String> {
    if let Some((uid, gid)) = owner {
        lchown(path, Some(uid), Some(gid)).map_err(at(path))?;
    }
    Ok(())
}

/// The system's files in the home under `root` that a program saved its own over, as notes on
/// how to settle each.
pub fn replaced(root: &Path, files: &Files<'_>, record: &Path) -> Vec<String> {
    let home = under(root, files.home);
    let before = read_record(record);
    before
        .keys()
        .filter(|relative| files.source.join(relative).exists())
        .filter(|relative| {
            matches!(
                found(&home.join(relative), relative, files, &before),
                Found::Replaced
            )
        })
        .map(|relative| replaced_note(files, relative))
        .collect()
}

/// Each user in `/etc/passwd` under `root`, with the home it gives them.
pub fn passwd_homes(root: &Path) -> Vec<(String, String)> {
    let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap_or_default();
    passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            Some((fields.first()?.to_string(), fields.get(5)?.to_string()))
        })
        .collect()
}

/// [`replaced`] for every home the running system under `root` linked files into.
pub fn replaced_in_homes(root: &Path) -> Vec<String> {
    let records = under(root, Path::new(HOME_RECORDS));
    let mut notes = Vec::new();
    for (user, home) in passwd_homes(root) {
        let record = records.join(&user);
        if !record.exists() {
            continue;
        }
        let through = through_running(&user);
        let source = under(root, &through);
        let files = Files {
            user: &user,
            home: Path::new(&home),
            owner: None,
            source: &source,
            through: &through,
        };
        notes.extend(replaced(root, &files, &record));
    }
    notes
}

fn replaced_note(files: &Files<'_>, relative: &Path) -> String {
    let path = relative.display();
    format!(
        "{}'s ~/{path} was replaced by a file of its own, likely by the program that reads it, \
         so the system's isn't used. `diff ~/{path} {}` shows how they differ; take what's \
         wanted into the configuration, then `mv ~/{path} ~/{path}.old` and apply again",
        files.user,
        files.through.join(relative).display()
    )
}

/// Where links to `user`'s files point: their files in the running system.
pub fn through_running(user: &str) -> PathBuf {
    Path::new("/")
        .join(crate::activate::RUNNING)
        .join("users")
        .join(user)
        .join("files")
}

/// The absolute `path` as it is under `root`.
fn under(root: &Path, path: &Path) -> PathBuf {
    root.join(path.strip_prefix("/").unwrap_or(path))
}

/// Whether `path` is a link a system made, pointing into `through`.
fn ours(path: &Path, through: &Path) -> bool {
    fs::read_link(path).is_ok_and(|target| target.starts_with(through))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_users_files_are_linked_and_what_a_system_drops_goes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let source = dir.path().join("system/users/john/files");
        write(&source.join(".config/git/config"), "[user]\n");
        write(
            &source.join(".config/systemd/user/sync.service"),
            "[Service]\n",
        );
        write(&root.join("home/john/.bashrc"), "mine\n");
        write(&source.join(".bashrc"), "the system's\n");
        let files = Files {
            user: "john",
            home: Path::new("/home/john"),
            owner: None,
            source: &source,
            through: Path::new("/run/system/users/john/files"),
        };
        let record = root.join("var/lib/wrath/homes/john");

        let notes = link(&root, &files, &record).unwrap();

        let home = root.join("home/john");
        assert_eq!(
            fs::read_link(home.join(".config/git/config")).unwrap(),
            Path::new("/run/system/users/john/files/.config/git/config")
        );
        assert!(fs::symlink_metadata(home.join(".config/systemd/user/sync.service")).is_ok());
        assert_eq!(fs::read_to_string(home.join(".bashrc")).unwrap(), "mine\n");
        assert_eq!(
            notes,
            ["john's ~/.bashrc is their own, so the system's is left out"]
        );

        fs::remove_file(source.join(".config/git/config")).unwrap();
        link(&root, &files, &record).unwrap();
        assert!(
            fs::symlink_metadata(home.join(".config/git/config")).is_err(),
            "a file the system no longer has is unlinked"
        );
        assert!(home.join(".bashrc").exists(), "the user's own stays");
        let mode = fs::metadata(&record).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "only root changes the record");
        let listed = fs::read_to_string(&record).unwrap();
        assert!(
            listed.contains(".config/systemd/user/sync.service"),
            "{listed}"
        );
    }

    /// A home with the system's `.config/app/config` linked, and what linking it needs.
    struct Linked {
        _dir: tempfile::TempDir,
        root: PathBuf,
        source: PathBuf,
        record: PathBuf,
    }

    impl Linked {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let source = root.join("run/system/users/john/files");
            write(&source.join(".config/app/config"), "the system's\n");
            write(
                &root.join("etc/passwd"),
                "john:x:1000:100::/home/john:/bin/sh\n",
            );
            fs::create_dir_all(root.join("home/john")).unwrap();
            let record = root.join("var/lib/wrath/homes/john");
            let linked = Linked {
                _dir: dir,
                root,
                source,
                record,
            };
            assert!(linked.link().is_empty());
            linked
        }

        fn files(&self) -> Files<'_> {
            Files {
                user: "john",
                home: Path::new("/home/john"),
                owner: None,
                source: &self.source,
                through: Path::new("/run/system/users/john/files"),
            }
        }

        fn link(&self) -> Vec<String> {
            link(&self.root, &self.files(), &self.record).unwrap()
        }

        fn file(&self) -> PathBuf {
            self.root.join("home/john/.config/app/config")
        }

        /// What a program that saves by renaming over its file does.
        fn save_over(&self, text: &str) {
            let new = self.file().with_extension("new");
            fs::write(&new, text).unwrap();
            fs::rename(&new, self.file()).unwrap();
        }
    }

    #[test]
    fn a_link_a_program_saved_over_is_left_and_said_until_it_is_settled() {
        let home = Linked::new();
        home.save_over("the program's\n");

        let notes = home.link();

        assert_eq!(fs::read_to_string(home.file()).unwrap(), "the program's\n");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("john's ~/.config/app/config was replaced"),
            "{notes:?}"
        );
        assert!(notes[0].contains("mv ~/.config/app/config ~/.config/app/config.old"));
        assert_eq!(home.link(), notes, "said again at the next switch");
        assert_eq!(replaced_in_homes(&home.root), notes, "and by status");

        fs::rename(home.file(), home.file().with_extension("old")).unwrap();
        assert!(home.link().is_empty());
        assert!(
            fs::read_link(home.file()).is_ok(),
            "the system's is linked again"
        );
        assert!(replaced_in_homes(&home.root).is_empty());
    }

    #[test]
    fn a_link_a_program_saved_over_with_the_systems_text_is_linked_again() {
        let home = Linked::new();
        home.save_over("the system's\n");

        assert!(home.link().is_empty());
        assert!(fs::read_link(home.file()).is_ok());
    }

    #[test]
    fn a_users_own_file_is_not_taken_for_one_a_program_replaced() {
        let home = Linked::new();
        fs::remove_file(home.file()).unwrap();
        fs::remove_file(&home.record).unwrap();
        write(&home.file(), "mine\n");

        let notes = home.link();

        assert_eq!(
            notes,
            ["john's ~/.config/app/config is their own, so the system's is left out"]
        );
        assert!(replaced_in_homes(&home.root).is_empty());
        assert_eq!(
            fs::read_to_string(&home.record).unwrap(),
            "",
            "only links are recorded"
        );
    }

    #[test]
    fn a_replaced_file_the_system_no_longer_has_is_left_and_not_said() {
        let home = Linked::new();
        home.save_over("the program's\n");
        fs::remove_file(home.source.join(".config/app/config")).unwrap();

        assert!(home.link().is_empty());
        assert_eq!(fs::read_to_string(home.file()).unwrap(), "the program's\n");
    }

    #[test]
    fn a_link_to_a_file_whose_text_changed_is_made_again_and_others_are_left_alone() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let record = root.join("var/lib/wrath/homes/john");
        let home = root.join("home/john");
        fs::create_dir_all(&home).unwrap();
        let link_of = |generation: &str| {
            let source = dir.path().join(generation);
            let files = Files {
                user: "john",
                home: Path::new("/home/john"),
                owner: None,
                source: &source,
                through: Path::new("/run/system/users/john/files"),
            };
            link(&root, &files, &record).unwrap();
        };
        let made = |relative: &str| fs::symlink_metadata(home.join(relative)).unwrap().ino();
        for (generation, wezterm) in [
            ("1", "font = 12\n"),
            ("2", "font = 12\n"),
            ("3", "font = 14\n"),
        ] {
            write(
                &dir.path()
                    .join(generation)
                    .join(".config/wezterm/wezterm.lua"),
                wezterm,
            );
            write(
                &dir.path().join(generation).join(".config/git/config"),
                "[user]\n",
            );
        }

        link_of("1");
        let (wezterm, git) = (
            made(".config/wezterm/wezterm.lua"),
            made(".config/git/config"),
        );
        assert!(
            fs::read_to_string(&record)
                .unwrap()
                .contains(".config/git/config\t")
        );
        // The same text in a new generation: nothing in the home moves.
        link_of("2");
        assert_eq!(made(".config/wezterm/wezterm.lua"), wezterm);
        // Changed text: its link is made again, where it was, and only its.
        link_of("3");
        assert_ne!(made(".config/wezterm/wezterm.lua"), wezterm);
        assert_eq!(made(".config/git/config"), git);
        assert_eq!(
            fs::read_link(home.join(".config/wezterm/wezterm.lua")).unwrap(),
            Path::new("/run/system/users/john/files/.config/wezterm/wezterm.lua")
        );
        // A record from before links said where they led: each is made again, once.
        fs::write(&record, ".config/git/config\n.config/wezterm/wezterm.lua\n").unwrap();
        link_of("3");
        assert_ne!(made(".config/git/config"), git);
        let git = made(".config/git/config");
        link_of("3");
        assert_eq!(made(".config/git/config"), git);
    }
}
