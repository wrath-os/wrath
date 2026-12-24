//! What's done to a package once its build has run, on the host: modes settled, its runtime
//! dependencies written in, libraries checked, `.la` files removed, shebangs and run paths
//! pointed at the store, and the package split and moved to its content addresses (decision 0037).
//!
//! A build's own output is kept as it came out of the sandbox, and this is a step of its own,
//! keyed by that build and [`rules`]: the code here and in the modules it uses. Changing any of it
//! runs this again on every package, which takes seconds each, and rebuilds nothing.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use crate::chain::{
    Built, Package, Prepared, content_addressed, logs_dir, references_of, remember_outputs,
};
use crate::contents;
use crate::runpath;
use crate::split;
use crate::store::{HASH_LENGTH, Lab, STORE_DIR, StorePath, with_path};

#[derive(Debug, Default)]
pub(crate) struct Leaks {
    unresolved_shebangs: usize,
    samples: Vec<String>,
}

impl Leaks {
    fn sample(&mut self, text: String) {
        if self.samples.len() < 20 {
            self.samples.push(text);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Fixups {
    la_removed: usize,
    shebangs: usize,
    build_tool: usize,
}

pub(crate) fn files_under(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(with_path(dir))? {
        let entry = entry.map_err(with_path(dir))?;
        let kind = entry.file_type().map_err(with_path(&entry.path()))?;
        if kind.is_dir() {
            found.extend(files_under(&entry.path())?);
        } else {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Writes `bytes` to a file that may be read-only, keeping its mode.
pub(crate) fn replace_contents(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mode = fs::metadata(path)
        .map_err(with_path(path))?
        .permissions()
        .mode();
    fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200)).map_err(with_path(path))?;
    crate::whole::draft::write(path, bytes).map_err(with_path(path))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(with_path(path))
}

pub(crate) fn path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._+/-".contains(&byte)
}

/// Where `relative`, a path in the view, really is in the store, if some dependency provides it.
fn owner_of(view: &Path, relative: &str) -> Option<String> {
    let target = fs::read_link(view.join(relative)).ok()?;
    target.to_str().map(str::to_owned)
}

/// Where a script's interpreter really is, or `None` when nothing provides it.
fn real_interpreter(
    path: &str,
    prefix: &str,
    out_host: &Path,
    out_inside: &str,
    view: &Path,
    seed: &str,
) -> Option<String> {
    let rest = path.strip_prefix(prefix)?.trim_start_matches('/');
    // The seed only starts the toolchain: a package that kept a path into it would carry every
    // prebuilt compiler with it.
    let in_seed = |real: &String| {
        real.strip_prefix(seed)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    if let Some(real) = owner_of(view, rest).filter(|real| !in_seed(real)) {
        return Some(real);
    }
    out_host
        .join(rest)
        .exists()
        .then(|| format!("{out_inside}/{rest}"))
}

/// Points a script's first line at the store. Returns whether it changed.
pub(crate) fn fix_shebang(
    file: &Path,
    out_host: &Path,
    out_inside: &str,
    view: &Path,
    seed: &str,
    leaks: &mut Leaks,
) -> Result<bool, String> {
    let bytes = contents::of(file)?;
    if !bytes.starts_with(b"#!") {
        return Ok(false);
    }
    let end = bytes
        .iter()
        .position(|b| *b == b'\n')
        .unwrap_or(bytes.len());
    let Ok(line) = std::str::from_utf8(&bytes[2..end]) else {
        return Ok(false);
    };
    let mut words = line.split_whitespace();
    let Some(first) = words.next() else {
        return Ok(false);
    };
    let rest: Vec<&str> = words.collect();
    let rewrite = |line: String| -> Result<bool, String> {
        let mut new = line.into_bytes();
        new.extend_from_slice(&bytes[end..]);
        replace_contents(file, &new)?;
        Ok(true)
    };
    // A build that looked its interpreter up wrote the seed's path when the seed had it, as the
    // seed's programs are on its path: it's the program of that name, as for /bin.
    let unseeded = first
        .strip_prefix(seed)
        .filter(|path| path.starts_with('/'))
        .map(|path| path.strip_prefix("/usr").unwrap_or(path));
    let first = unseeded.unwrap_or(first);
    if unseeded == Some("/bin/sh") {
        return rewrite([&["#!/bin/sh"], &rest[..]].concat().join(" "));
    }
    // /bin/sh is provided everywhere. Anything else in /bin is really a program of the view's.
    let moved = format!("/usr{first}");
    let first = if first.starts_with("/bin/") && first != "/bin/sh" {
        moved.as_str()
    } else {
        first
    };
    let prefix = "/usr";
    if !first.starts_with(prefix) {
        return Ok(false);
    }
    let (target, arguments): (String, Vec<&str>) = if first.ends_with("/bin/env") {
        match rest.iter().position(|word| !word.starts_with('-')) {
            Some(at) => (
                format!("{prefix}/bin/{}", rest[at]),
                rest[at + 1..].to_vec(),
            ),
            None => return Ok(false),
        }
    } else {
        (first.to_owned(), rest)
    };
    let line = match real_interpreter(&target, prefix, out_host, out_inside, view, seed) {
        Some(real) => {
            let mut line = format!("#!{real}");
            for word in arguments {
                line.push(' ');
                line.push_str(word);
            }
            line
        }
        None => {
            leaks.unresolved_shebangs += 1;
            leaks.sample(format!("shebang {first}: {}", file.display()));
            if first.ends_with("/bin/env") {
                return Ok(false);
            }
            // The build doesn't have it, so the system's PATH finds it when the script runs,
            // through /usr/bin/env, the one other path a system makes for scripts (decision
            // 0016). The kernel passes what follows as one argument, so `-S` splits it when
            // there's more than a name.
            let name = target.rsplit('/').next().unwrap_or(&target);
            if arguments.is_empty() {
                format!("#!/usr/bin/env {name}")
            } else {
                format!("#!/usr/bin/env -S {name} {}", arguments.join(" "))
            }
        }
    };
    rewrite(line)
}

/// `bytes` without the build tool at `tool`, a store path a package mustn't take along: the
/// compiler wrapper only builds, and runs with the seed's C library. A compiler recorded through
/// it is its bare name, found on the path when it's used, in a text file. Any other mention keeps
/// its length but names nothing in the store. `None` when there's no mention.
fn without_build_tool(bytes: &[u8], tool: &str) -> Option<Vec<u8>> {
    let hashed = &tool.as_bytes()[..STORE_DIR.len() + 1 + HASH_LENGTH];
    memchr::memmem::find(bytes, hashed)?;
    let mut bytes = if bytes.contains(&0) {
        bytes.to_vec()
    } else {
        let programs = format!("{tool}/bin/");
        let mut kept = Vec::with_capacity(bytes.len());
        let mut from = 0;
        for at in memchr::memmem::find_iter(bytes, programs.as_bytes()) {
            kept.extend_from_slice(&bytes[from..at]);
            from = at + programs.len();
        }
        kept.extend_from_slice(&bytes[from..]);
        kept
    };
    let starts: Vec<usize> = memchr::memmem::find_iter(&bytes, hashed).collect();
    for at in starts {
        bytes[at + hashed.len() - HASH_LENGTH..at + hashed.len()].fill(b'x');
    }
    Some(bytes)
}

/// What's done to a package once it's installed, on the host.
pub(crate) fn fix_up(
    lab: &Lab,
    prepared: &Prepared,
    seed: &StorePath,
    wrapper: Option<&StorePath>,
    fixups: &mut Fixups,
    leaks: &mut Leaks,
) -> Result<(), String> {
    let out = lab.on_host(&prepared.out);
    let inside = prepared.out.temporary().inside();
    let seed = seed.inside();
    let view = &prepared.view.dir;
    for file in files_under(&out)? {
        let meta = fs::symlink_metadata(&file).map_err(with_path(&file))?;
        if meta.is_symlink() {
            continue;
        }
        if file
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".la"))
        {
            fs::remove_file(&file).map_err(with_path(&file))?;
            fixups.la_removed += 1;
            continue;
        }
        if fix_shebang(&file, &out, &inside, view, &seed, leaks)? {
            fixups.shebangs += 1;
        }
        if let Some(wrapper) = wrapper {
            let without = without_build_tool(&contents::of(&file)?, &wrapper.inside());
            if let Some(bytes) = without {
                replace_contents(&file, &bytes)?;
                fixups.build_tool += 1;
            }
        }
    }
    runpath::shrink_files(
        lab,
        &prepared.out.temporary(),
        &out,
        &files_under(&out)?,
        contents::edit,
    )?;
    Ok(())
}

/// What this step is keyed by besides the build: a digest of the code of this module and those
/// that change what it writes into packages, so a change to any of them runs it again.
pub fn rules() -> &'static str {
    static RULES: OnceLock<String> = OnceLock::new();
    RULES.get_or_init(|| {
        let code = [
            include_str!("fixup.rs"),
            include_str!("runpath.rs"),
            include_str!("split.rs"),
            include_str!("content.rs"),
            include_str!("contents.rs"),
            include_str!("settle.rs"),
        ];
        let mut hasher = Sha256::new();
        for text in code {
            hasher.update((text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        crate::unchanged::before(crate::store::hex(&hasher.finalize()))
    })
}

/// Where what fixing up the build at `out` under today's [`rules`] made is recorded: the outputs
/// of a package that's `moved` to its content addresses. One that stays where it was built is
/// fixed up once, with its build, and never by later rules: its dependents know it by that path,
/// so they couldn't tell it had changed.
pub(crate) fn fixed_record(lab: &Lab, out: &StorePath, moved: bool) -> PathBuf {
    let rules = if moved { &rules()[..16] } else { "built" };
    lab.work
        .join("fixed")
        .join(format!("{}-{rules}", out.hash()))
}

/// Everything done to a package after its build, on what the build left at its path: modes
/// settled, libraries checked, its runtime dependencies written in, its files fixed up when
/// `fix_files` says so, and the package moved to its content addresses.
pub(crate) fn run(
    lab: &Lab,
    package: &Package,
    prepared: &Prepared,
    built: &mut Built,
    fix_files: bool,
) -> Result<(), String> {
    fix(lab, package, prepared, built, fix_files)?;
    let placed = place(lab, package, &prepared.out)?;
    record(lab, package, &prepared.out, placed, built)
}

/// [`run`] but for moving the package: what's done to its files where the build left them.
pub(crate) fn fix(
    lab: &Lab,
    package: &Package,
    prepared: &Prepared,
    built: &Built,
    fix_files: bool,
) -> Result<(), String> {
    crate::settle::settle(lab, package, prepared, built)?;
    if fix_files {
        let seed = built.paths.get("seed").ok_or("nothing built the seed")?;
        fix_up(
            lab,
            prepared,
            seed,
            built.paths.get("wrapper"),
            &mut Fixups::default(),
            &mut Leaks::default(),
        )?;
    }
    Ok(())
}

/// Where a finished package is: the outputs of one that moved to its content addresses.
pub(crate) struct Placed(Option<split::Outputs>);

/// Moves a finished package to its content addresses, so what's built next is keyed on what this
/// one really produced. Boot packages stay where they were built. Either way its files have their
/// times and are on the disk after. Only its own files change, so other builds go on meanwhile.
pub(crate) fn place(lab: &Lab, package: &Package, out: &StorePath) -> Result<Placed, String> {
    if !content_addressed(package) {
        let built = lab.on_host(out);
        crate::store::settle_times(&built)?;
        crate::whole::on_disk(&built).map_err(with_path(&built))?;
        return Ok(Placed(None));
    }
    let (outputs, whole) = place_outputs(lab, package, out)?;
    for path in outputs.values() {
        references_of(lab, path)?;
    }
    if let Some(reason) = whole {
        note_whole(lab, package, &reason)?;
    }
    Ok(Placed(Some(outputs)))
}

/// Records where `package`, built at `out`, was [`place`]d.
pub(crate) fn record(
    lab: &Lab,
    package: &Package,
    out: &StorePath,
    placed: Placed,
    built: &mut Built,
) -> Result<(), String> {
    let fixed = fixed_record(lab, out, placed.0.is_some());
    let dir = fixed.parent().expect("a record is in a directory");
    fs::create_dir_all(dir).map_err(with_path(dir))?;
    let Some(outputs) = placed.0 else {
        return crate::whole::write(&fixed, "").map_err(with_path(&fixed));
    };
    let record = outputs
        .iter()
        .map(|(class, path)| format!("{}={}", class.name(), path.hash()))
        .collect::<Vec<_>>()
        .join(" ");
    remember_outputs(built, package, &record);
    // Checked before the record is written, so a package that fails it is built again.
    match crate::requires::unbrought_headers(lab, built, &package.id) {
        Ok(lines) if !lines.is_empty() => return Err(unbrought(&package.id, &lines)),
        Ok(_) => {}
        Err(why) => eprintln!(
            "warning: couldn't check what `{}`'s headers include: {why}",
            package.id
        ),
    }
    crate::whole::write(&fixed, &record).map_err(with_path(&fixed))
}

/// The error for a package whose headers include ones from dependencies it doesn't bring along.
fn unbrought(id: &str, lines: &[String]) -> String {
    format!(
        "`{id}`'s headers include ones from dependencies it doesn't bring along, so builds using \
         them would fail; add those to `propagates` in its recipe:\n  {}",
        lines.join("\n  ")
    )
}

/// Moves a finished package to its content addresses, and says why if it stayed whole.
pub(crate) fn place_outputs(
    lab: &Lab,
    package: &Package,
    out: &StorePath,
) -> Result<(split::Outputs, Option<String>), String> {
    let seen_as = out.temporary();
    let root = lab.on_host(out);
    let pieces = crate::content::split_pieces(&root, seen_as.hash())?;
    if !pieces.is_empty() {
        let says = "keeps pieces of its build's path, which can't be rewritten, in";
        note_files(lab, package, out, &pieces, says, "split-pieces.txt")?;
    }
    let packed = crate::content::packed_mentions(&root, seen_as.hash())?;
    if !packed.is_empty() {
        let says = "keeps its build's path, which names nothing once it moves, inside compressed \
                    files the rewrite can't reach; its recipe should leave them uncompressed:";
        note_files(lab, package, out, &packed, says, "packed-paths.txt")?;
    }
    let cut = crate::content::cut_names(&root, seen_as.hash())?;
    if package.whole {
        split::keep_whole(lab, out, &seen_as, "the recipe asks".to_owned())
    } else if let Some(file) = cut.first() {
        let file = file.strip_prefix(&root).unwrap_or(file).display();
        let reason = format!(
            "{file} names its path with the name after the hash cut apart, so which part it \
             means can't be told"
        );
        split::keep_whole(lab, out, &seen_as, reason)
    } else {
        split::split_package(lab, out, &seen_as)
    }
}

/// Records that a package stayed whole, and why.
fn note_whole(lab: &Lab, package: &Package, reason: &str) -> Result<(), String> {
    let path = logs_dir(lab).join("whole.txt");
    let mut file = crate::whole::draft::append(&path).map_err(with_path(&path))?;
    writeln!(file, "{} {reason}", package.id).map_err(with_path(&path))
}

/// Warns that a package's `files` keep naming the path its build saw once it's moved, as `says`
/// puts it, and records them in the log `name` for the packaging findings.
fn note_files(
    lab: &Lab,
    package: &Package,
    out: &StorePath,
    files: &[PathBuf],
    says: &str,
    name: &str,
) -> Result<(), String> {
    let root = lab.on_host(out);
    let names: Vec<String> = files
        .iter()
        .map(|file| {
            file.strip_prefix(&root)
                .unwrap_or(file)
                .display()
                .to_string()
        })
        .collect();
    eprintln!("warning: `{}` {says} {}", package.id, names.join(", "));
    let path = logs_dir(lab).join(name);
    let mut file = crate::whole::draft::append(&path).map_err(with_path(&path))?;
    writeln!(file, "{} {}", package.id, names.join(" ")).map_err(with_path(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    use crate::settle::{linked_by_path, outside_store, settle_modes};

    const WRAPPER: &str = "/wrath/store/0123456789abcdef0123456789abcdef01234567-wrapper";

    #[test]
    fn a_compiler_a_package_recorded_through_the_wrapper_is_its_bare_name() {
        let before = format!("'CXX': '{WRAPPER}/bin/g++', 'LDSHARED': '{WRAPPER}/bin/gcc -shared'");
        let after = without_build_tool(before.as_bytes(), WRAPPER).unwrap();
        assert_eq!(
            String::from_utf8(after).unwrap(),
            "'CXX': 'g++', 'LDSHARED': 'gcc -shared'"
        );
    }

    #[test]
    fn any_other_mention_of_the_wrapper_names_nothing_in_the_store() {
        let gone = "/wrath/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-wrapper";
        let text = format!("PATH={WRAPPER}/bin:/usr/bin");
        assert_eq!(
            String::from_utf8(without_build_tool(text.as_bytes(), WRAPPER).unwrap()).unwrap(),
            format!("PATH={gone}/bin:/usr/bin")
        );
        // A binary keeps its length, so only the hash changes.
        let binary = format!("\0exec-path\0/build/src:{WRAPPER}/bin\0{WRAPPER}/bin/cc\0");
        let after = without_build_tool(binary.as_bytes(), WRAPPER).unwrap();
        assert_eq!(after.len(), binary.len());
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("emacs.pdmp"), &after).unwrap();
        assert!(crate::chain::references(dir.path()).unwrap().is_empty());
        assert_eq!(
            String::from_utf8(after).unwrap(),
            format!("\0exec-path\0/build/src:{gone}/bin\0{gone}/bin/cc\0")
        );
    }

    #[test]
    fn a_file_that_doesnt_name_the_wrapper_is_left_alone() {
        assert!(without_build_tool(b"/wrath/store/other/bin/gcc", WRAPPER).is_none());
    }

    fn view_with(dir: &Path, relative: &str, target: &str) {
        let at = dir.join(relative);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        symlink(target, at).unwrap();
    }

    #[test]
    fn a_shebang_through_env_or_usr_points_at_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        view_with(&view, "bin/python3", "/wrath/store/aaa/bin/python3");
        let out = dir.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let mut leaks = Leaks::default();
        for (before, after) in [
            (
                "#!/usr/bin/python3 -E\nprint\n",
                "#!/wrath/store/aaa/bin/python3 -E\nprint\n",
            ),
            (
                "#!/usr/bin/env python3\nprint\n",
                "#!/wrath/store/aaa/bin/python3\nprint\n",
            ),
        ] {
            let file = out.join("script");
            fs::write(&file, before).unwrap();
            assert!(
                fix_shebang(
                    &file,
                    &out,
                    "/wrath/store/self",
                    &view,
                    "/wrath/store/seed",
                    &mut leaks
                )
                .unwrap()
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), after);
        }
    }

    #[test]
    fn a_shebang_never_points_at_the_seed() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        fs::create_dir_all(view.join("bin")).unwrap();
        std::os::unix::fs::symlink("/wrath/store/seed/bin/bash", view.join("bin/bash")).unwrap();
        let file = dir.path().join("script");
        fs::write(&file, "#!/bin/bash\nx\n").unwrap();
        let mut leaks = Leaks::default();
        fix_shebang(
            &file,
            dir.path(),
            "/wrath/store/s",
            &view,
            "/wrath/store/seed",
            &mut leaks,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "#!/usr/bin/env bash\nx\n"
        );
    }

    #[test]
    fn a_shebang_the_build_wrote_the_seeds_path_into_is_one_into_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        fs::create_dir_all(view.join("bin")).unwrap();
        std::os::unix::fs::symlink("/wrath/store/bash/bin/bash", view.join("bin/bash")).unwrap();
        std::os::unix::fs::symlink("/wrath/store/seed/bin/sh", view.join("bin/sh")).unwrap();
        let mut leaks = Leaks::default();
        for (before, after) in [
            (
                "#!/wrath/store/seed/bin/bash -e\nx\n",
                "#!/wrath/store/bash/bin/bash -e\nx\n",
            ),
            (
                "#!/wrath/store/seed/bin/perl\nx\n",
                "#!/usr/bin/env perl\nx\n",
            ),
            ("#!/wrath/store/seed/bin/sh\nx\n", "#!/bin/sh\nx\n"),
        ] {
            let file = dir.path().join("script");
            fs::write(&file, before).unwrap();
            assert!(
                fix_shebang(
                    &file,
                    dir.path(),
                    "/wrath/store/s",
                    &view,
                    "/wrath/store/seed",
                    &mut leaks
                )
                .unwrap()
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), after);
        }
        // A store path that only starts like the seed's is another package's.
        let file = dir.path().join("script");
        fs::write(&file, "#!/wrath/store/seeded/bin/bash\nx\n").unwrap();
        let fixed = fix_shebang(
            &file,
            dir.path(),
            "/wrath/store/s",
            &view,
            "/wrath/store/seed",
            &mut leaks,
        );
        assert!(!fixed.unwrap());
    }

    #[test]
    fn a_shebang_the_build_cant_resolve_finds_its_interpreter_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        fs::create_dir_all(&view).unwrap();
        let mut leaks = Leaks::default();
        for (before, after) in [
            ("#!/bin/bash -e\nx\n", "#!/usr/bin/env -S bash -e\nx\n"),
            ("#!/usr/bin/perl\nx\n", "#!/usr/bin/env perl\nx\n"),
            (
                "#!/usr/bin/env python3.13\nx\n",
                "#!/usr/bin/env python3.13\nx\n",
            ),
        ] {
            let file = dir.path().join("script");
            fs::write(&file, before).unwrap();
            fix_shebang(
                &file,
                dir.path(),
                "/wrath/store/s",
                &view,
                "/wrath/store/seed",
                &mut leaks,
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), after);
        }
        assert_eq!(
            leaks.unresolved_shebangs, 3,
            "each is still counted, to find recipes to fix"
        );
        // /bin/sh is on every system.
        let file = dir.path().join("script");
        fs::write(&file, "#!/bin/sh\nx\n").unwrap();
        assert!(
            !fix_shebang(
                &file,
                dir.path(),
                "/wrath/store/s",
                &view,
                "/wrath/store/seed",
                &mut leaks
            )
            .unwrap()
        );
    }

    #[test]
    fn a_library_needed_by_a_path_outside_the_store_is_one_a_machine_lacks() {
        assert!(outside_store("/usr/lib/libsqlite3.so"));
        assert!(!outside_store("libsqlite3.so.0"));
        assert!(!outside_store(
            "/wrath/store/abc-sqlite/lib/libsqlite3.so.0"
        ));
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("script"), "#!/bin/sh\n").unwrap();
        assert_eq!(linked_by_path(dir.path()).unwrap(), None);
    }

    #[test]
    fn a_built_package_loses_setuid_and_setgid_and_cant_hold_special_files() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, shared) = (dir.path().join("bin"), dir.path().join("share/games"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&shared).unwrap();
        fs::write(bin.join("sudo"), "").unwrap();
        fs::set_permissions(bin.join("sudo"), fs::Permissions::from_mode(0o4755)).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o2775)).unwrap();
        std::os::unix::fs::symlink("sudo", bin.join("su")).unwrap();
        settle_modes(dir.path()).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&bin.join("sudo")), 0o755);
        assert_eq!(mode(&shared), 0o775);

        let status = Command::new("mkfifo")
            .arg(bin.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success());
        let error = settle_modes(dir.path()).unwrap_err();
        assert!(
            error.contains("bin/pipe") && error.contains("only files"),
            "{error}"
        );
    }
}
