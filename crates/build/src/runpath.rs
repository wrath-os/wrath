//! Cuts each ELF file's run path down to the directories it can load from.
//!
//! Changing this changes [`crate::fixup::rules`], so every package is fixed up again.
//!
//! The compiler wrapper gives every program a run path entry per declared dependency, and each
//! entry counts as a run-time reference. The string is overwritten in place, always with something
//! shorter, so no section has to grow and nothing like `patchelf` is needed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use memchr::memmem;

use crate::contents::{self, Edit};
use crate::store::{Lab, StorePath, with_path};

const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn string_at(bytes: &[u8], at: usize) -> Option<String> {
    let rest = bytes.get(at..)?;
    let end = rest.iter().position(|b| *b == 0)?;
    String::from_utf8(rest[..end].to_vec()).ok()
}

struct Dynamic {
    needed: Vec<String>,
    runpath_at: usize,
    runpath: String,
    /// Whether it's an old-style run path (DT_RPATH) without a new one, which the loader also
    /// uses for every library the program loads that has none of its own.
    inherited: bool,
}

/// The parts of a 64-bit little-endian ELF file that matter here, if it has a run path.
fn parse(bytes: &[u8]) -> Option<Dynamic> {
    if bytes.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let table = usize::try_from(u64_at(bytes, 32)?).ok()?;
    let size = usize::from(u16_at(bytes, 54)?);
    let count = usize::from(u16_at(bytes, 56)?);
    let mut loads = Vec::new();
    let mut dynamic = None;
    for index in 0..count {
        let header = table + index * size;
        let offset = u64_at(bytes, header + 8)?;
        let address = u64_at(bytes, header + 16)?;
        let length = u64_at(bytes, header + 32)?;
        match u32_at(bytes, header)? {
            PT_LOAD => loads.push((address, offset, length)),
            PT_DYNAMIC => dynamic = Some((usize::try_from(offset).ok()?, length)),
            _ => {}
        }
    }
    let (start, length) = dynamic?;
    let (mut needed, mut strtab, mut runpath, mut rpath) = (Vec::new(), None, None, None);
    for entry in (start..start + usize::try_from(length).ok()?).step_by(16) {
        let (tag, value) = (u64_at(bytes, entry)?, u64_at(bytes, entry + 8)?);
        match tag {
            0 => break,
            DT_NEEDED => needed.push(value),
            DT_STRTAB => strtab = Some(value),
            DT_RUNPATH => runpath = Some(value),
            DT_RPATH => rpath = Some(value),
            _ => {}
        }
    }
    let strtab = strtab?;
    let strtab = loads.iter().find_map(|&(address, offset, length)| {
        (strtab >= address && strtab < address + length).then(|| strtab - address + offset)
    })?;
    let strtab = usize::try_from(strtab).ok()?;
    let runpath_at = strtab + usize::try_from(runpath.or(rpath)?).ok()?;
    Some(Dynamic {
        needed: needed
            .into_iter()
            .map(|at| string_at(bytes, strtab + usize::try_from(at).ok()?))
            .collect::<Option<_>>()?,
        runpath_at,
        runpath: string_at(bytes, runpath_at)?,
        inherited: runpath.is_none(),
    })
}

fn library_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+' | b'.')
}

/// Every `lib*.so*` name written anywhere in the file, which covers `dlopen` of a literal name and
/// systemd's `.note.dlopen`. A name put together at run time is out of reach. A name ends after
/// its version numbers, since Rust's strings have no NUL between them.
fn named_libraries(bytes: &[u8]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut previous_end = 0;
    for at in memmem::find_iter(bytes, b".so") {
        let start = bytes[..at]
            .iter()
            .rposition(|b| !library_byte(*b))
            .map_or(0, |p| p + 1)
            .max(previous_end);
        let mut end = at + 3;
        while bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
            end += 1;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
        }
        previous_end = end;
        let name = &bytes[start..end];
        if name.starts_with(b"lib")
            && let Ok(name) = std::str::from_utf8(name)
        {
            names.insert(name.to_owned());
        }
    }
    names
}

/// The run path to keep: what isn't in the store, the package's own directories, and directories
/// holding a library in `wanted`.
fn keep<'a>(
    runpath: &'a str,
    own: &str,
    wanted: &BTreeSet<String>,
    provides: &mut impl FnMut(&str) -> BTreeSet<String>,
) -> Vec<&'a str> {
    runpath
        .split(':')
        .filter(|dir| {
            !dir.starts_with("/wrath/store/")
                || dir.starts_with(own)
                || !provides(dir).is_disjoint(wanted)
        })
        .collect()
}

/// The run path to write over the old one, if it gets shorter. An old-style run path is also where
/// the libraries the file loads look, and the ones they load in turn, so a directory stays when
/// it holds a library anything along the way needs or names. Every library in the package's own
/// directories counts as loaded, since a program can load one by a name it reads at run time, as
/// Firefox does its own. `$ORIGIN` is `origin`, the file's own directory, and `loads` says what a
/// library in a directory needs and names.
fn shrink(
    bytes: &[u8],
    own: &str,
    origin: &str,
    provides: &mut impl FnMut(&str) -> BTreeSet<String>,
    loads: &mut impl FnMut(&str, &str) -> BTreeSet<String>,
) -> Option<(Edit, Shrunk)> {
    let dynamic = parse(bytes)?;
    let mut wanted = named_libraries(bytes);
    wanted.extend(dynamic.needed.iter().cloned());
    if dynamic.inherited {
        let dirs: Vec<String> = dynamic
            .runpath
            .split(':')
            .map(|dir| dir.replace("${ORIGIN}", origin).replace("$ORIGIN", origin))
            .collect();
        for dir in dirs.iter().filter(|dir| format!("{dir}/").starts_with(own)) {
            wanted.extend(provides(dir));
        }
        let mut todo: Vec<String> = wanted.iter().cloned().collect();
        while let Some(library) = todo.pop() {
            let Some(dir) = dirs.iter().find(|dir| provides(dir).contains(&library)) else {
                continue;
            };
            for more in loads(dir, &library) {
                if wanted.insert(more.clone()) {
                    todo.push(more);
                }
            }
        }
    }
    let kept = keep(&dynamic.runpath, own, &wanted, provides);
    let before = dynamic.runpath.split(':').count();
    if kept.len() == before {
        return None;
    }
    let mut new = kept.join(":").into_bytes();
    new.resize(dynamic.runpath.len(), 0);
    let edit = Edit {
        at: dynamic.runpath_at,
        bytes: new,
    };
    let shrunk = Shrunk {
        files: 1,
        entries_before: before,
        entries_after: kept.len(),
    };
    Some((edit, shrunk))
}

/// The libraries an ELF file needs, with its run path.
pub fn needed_and_run_path(bytes: &[u8]) -> Option<(Vec<String>, String)> {
    let dynamic = parse(bytes)?;
    Some((dynamic.needed, dynamic.runpath))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Shrunk {
    pub files: usize,
    pub entries_before: usize,
    pub entries_after: usize,
}

impl Shrunk {
    pub fn add(&mut self, other: Self) {
        self.files += other.files;
        self.entries_before += other.entries_before;
        self.entries_after += other.entries_after;
    }
}

/// Where `dir`, a directory in the store, is on the host: under `root` when it's in `own`, the
/// package as its files name it.
fn on_host(lab: &Lab, own: &str, root: &Path, dir: &str) -> Option<PathBuf> {
    if let Some(relative) = format!("{dir}/").strip_prefix(own) {
        return Some(root.join(relative.trim_end_matches('/')));
    }
    let rest = dir.strip_prefix("/wrath/store/")?;
    let (hash, relative) = rest.split_once('/').unwrap_or((rest, ""));
    Some(lab.on_host(&StorePath::from_hash(hash)).join(relative))
}

fn libraries_in(dir: Option<PathBuf>) -> BTreeSet<String> {
    let Some(Ok(entries)) = dir.map(fs::read_dir) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".so"))
        .collect()
}

/// The libraries the library `name` in `dir` needs and names.
fn loaded_by(dir: Option<PathBuf>, name: &str) -> BTreeSet<String> {
    let Some(Ok(bytes)) = dir.map(|dir| contents::of(&dir.join(name))) else {
        return BTreeSet::new();
    };
    let mut names = named_libraries(&bytes);
    names.extend(
        parse(&bytes)
            .map(|dynamic| dynamic.needed)
            .unwrap_or_default(),
    );
    names
}

/// Shrinks the run path of every ELF file in `files`, which all belong to `out`, the package as
/// its files name it, and are under `root` on the host.
pub(crate) fn shrink_files(
    lab: &Lab,
    out: &StorePath,
    root: &Path,
    files: &[PathBuf],
    write: impl Fn(&Path, &[Edit]) -> Result<(), String>,
) -> Result<Shrunk, String> {
    let own = format!("{}/", out.inside());
    let mut cache = BTreeMap::new();
    let mut provides = |dir: &str| {
        cache
            .entry(dir.to_owned())
            .or_insert_with(|| libraries_in(on_host(lab, &own, root, dir)))
            .clone()
    };
    let mut loaded = BTreeMap::new();
    let mut loads = |dir: &str, name: &str| {
        loaded
            .entry((dir.to_owned(), name.to_owned()))
            .or_insert_with(|| loaded_by(on_host(lab, &own, root, dir), name))
            .clone()
    };
    let mut total = Shrunk::default();
    for file in files {
        let meta = fs::symlink_metadata(file).map_err(with_path(file))?;
        if !meta.is_file() {
            continue;
        }
        let bytes = contents::of(file)?;
        let parent = file.parent().and_then(|dir| dir.strip_prefix(root).ok());
        let origin = match parent {
            Some(dir) if !dir.as_os_str().is_empty() => {
                format!("{}/{}", out.inside(), dir.display())
            }
            _ => out.inside(),
        };
        let shorter = shrink(&bytes, &own, &origin, &mut provides, &mut loads);
        drop(bytes);
        if let Some((edit, shrunk)) = shorter {
            write(file, &[edit])?;
            total.add(shrunk);
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf(runpath: &str, needed: &[&str], extra: &[u8]) -> (Vec<u8>, usize) {
        elf_with(DT_RUNPATH, runpath, needed, extra)
    }

    /// A minimal ELF file: one load segment at address 0, a dynamic section and a string table,
    /// with its run path under `tag`.
    fn elf_with(tag: u64, runpath: &str, needed: &[&str], extra: &[u8]) -> (Vec<u8>, usize) {
        let mut strings = vec![0u8];
        let runpath_index = strings.len();
        strings.extend_from_slice(runpath.as_bytes());
        strings.push(0);
        let needed: Vec<usize> = needed
            .iter()
            .map(|name| {
                let at = strings.len();
                strings.extend_from_slice(name.as_bytes());
                strings.push(0);
                at
            })
            .collect();
        let headers = 64 + 2 * 56;
        let dynamic_length = (needed.len() + 3) * 16;
        let strtab = headers + dynamic_length;
        let mut bytes = vec![0u8; headers];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&2u16.to_le_bytes());
        let total = (strtab + strings.len() + extra.len()) as u64;
        let mut header = |at: usize, kind: u32, offset: u64, length: u64| {
            bytes[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            bytes[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
            bytes[at + 16..at + 24].copy_from_slice(&offset.to_le_bytes());
            bytes[at + 32..at + 40].copy_from_slice(&length.to_le_bytes());
        };
        header(64, PT_LOAD, 0, total);
        header(120, PT_DYNAMIC, headers as u64, dynamic_length as u64);
        let mut push = |tag: u64, value: u64| {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        };
        for at in needed {
            push(DT_NEEDED, at as u64);
        }
        push(DT_STRTAB, strtab as u64);
        push(tag, runpath_index as u64);
        push(0, 0);
        bytes.extend_from_slice(&strings);
        bytes.extend_from_slice(extra);
        (bytes, strtab + runpath_index)
    }

    fn provider(dir: &str) -> BTreeSet<String> {
        let names: &[&str] = match dir {
            "/wrath/store/a/lib" => &["libz.so.1"],
            "/wrath/store/b/lib" => &["libkmod.so.2"],
            "/wrath/store/c/lib" => &["libunused.so.3"],
            "/wrath/store/self/bin" => &["libapp.so"],
            _ => &[],
        };
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    const ORIGIN: &str = "/wrath/store/self/bin";

    /// What each library loads: libz loads libkmod, and the program's own libapp loads libz.
    fn loads(dir: &str, name: &str) -> BTreeSet<String> {
        let names: &[&str] = match (dir, name) {
            ("/wrath/store/a/lib", "libz.so.1") => &["libkmod.so.2"],
            ("/wrath/store/self/bin", "libapp.so") => &["libz.so.1"],
            _ => &[],
        };
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn edited(bytes: &[u8], edits: &[Edit]) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        contents::apply(&mut bytes, edits);
        bytes
    }

    fn runpath_of(bytes: &[u8], at: usize) -> String {
        string_at(bytes, at).unwrap()
    }

    #[test]
    fn keeps_what_is_needed_or_named_and_drops_the_rest() {
        let path = "/wrath/store/a/lib:/wrath/store/b/lib:/wrath/store/c/lib";
        let (bytes, at) = elf(path, &["libz.so.1"], b"\0libkmod.so.2\0");
        let (new, shrunk) = shrink(
            &bytes,
            "/wrath/store/self/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(
            runpath_of(&edited(&bytes, &[new]), at),
            "/wrath/store/a/lib:/wrath/store/b/lib"
        );
        assert_eq!((shrunk.entries_before, shrunk.entries_after), (3, 2));
    }

    #[test]
    fn an_old_style_run_path_keeps_what_the_libraries_it_loads_need_in_turn() {
        let path = "/wrath/store/a/lib:/wrath/store/b/lib:/wrath/store/c/lib";
        let (bytes, at) = elf_with(DT_RPATH, path, &["libz.so.1"], b"");
        let (new, ..) = shrink(
            &bytes,
            "/wrath/store/self/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(
            runpath_of(&edited(&bytes, &[new]), at),
            "/wrath/store/a/lib:/wrath/store/b/lib"
        );
        // A new-style one is the file's alone.
        let (bytes, at) = elf(path, &["libz.so.1"], b"");
        let (new, ..) = shrink(
            &bytes,
            "/wrath/store/self/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(
            runpath_of(&edited(&bytes, &[new]), at),
            "/wrath/store/a/lib"
        );
    }

    #[test]
    fn an_old_style_run_path_follows_libraries_beside_the_file() {
        let path = "$ORIGIN:/wrath/store/a/lib:/wrath/store/b/lib:/wrath/store/c/lib";
        let (bytes, at) = elf_with(DT_RPATH, path, &["libapp.so"], b"");
        let (new, ..) = shrink(
            &bytes,
            "/wrath/store/other/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(
            runpath_of(&edited(&bytes, &[new]), at),
            "$ORIGIN:/wrath/store/a/lib:/wrath/store/b/lib"
        );
    }

    #[test]
    fn an_old_style_run_path_follows_every_library_of_the_package_itself() {
        let path = "$ORIGIN:/wrath/store/a/lib:/wrath/store/b/lib:/wrath/store/c/lib";
        let (bytes, at) = elf_with(DT_RPATH, path, &["libc.so.6"], b"");
        let (new, ..) = shrink(
            &bytes,
            "/wrath/store/self/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(
            runpath_of(&edited(&bytes, &[new]), at),
            "$ORIGIN:/wrath/store/a/lib:/wrath/store/b/lib"
        );
    }

    /// The files are fixed where the package is on the host, while they name it by the path it
    /// was built at, so its own libraries are looked for there.
    #[test]
    fn files_follow_their_own_libraries_where_they_are_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().join("work"));
        for (hash, name) in [("a", "libz.so.1"), ("c", "libunused.so.3")] {
            let lib = lab.on_host(&StorePath::from_hash(hash)).join("lib");
            fs::create_dir_all(&lib).unwrap();
            fs::write(lib.join(name), b"").unwrap();
        }
        let root = dir.path().join("fixing");
        let app = root.join("lib/app");
        fs::create_dir_all(&app).unwrap();
        let (library, _) = elf("", &["libz.so.1"], b"");
        fs::write(app.join("libapp.so"), library).unwrap();
        let path = "$ORIGIN:/wrath/store/a/lib:/wrath/store/c/lib";
        let (program, at) = elf_with(DT_RPATH, path, &["libc.so.6"], b"");
        fs::write(app.join("app"), &program).unwrap();
        let written = std::cell::RefCell::new(Vec::new());
        shrink_files(
            &lab,
            &StorePath::from_hash("self"),
            &root,
            &[app.join("app")],
            |_, edits| {
                written.borrow_mut().push(edited(&program, edits));
                Ok(())
            },
        )
        .unwrap();
        let written = written.into_inner();
        assert_eq!(written.len(), 1);
        assert_eq!(runpath_of(&written[0], at), "$ORIGIN:/wrath/store/a/lib");
    }

    #[test]
    fn keeps_own_directories_and_anything_outside_the_store() {
        let path = "$ORIGIN/../lib:/wrath/store/self/lib/private:/wrath/store/c/lib";
        let (bytes, at) = elf(path, &[], b"");
        let (new, ..) = shrink(
            &bytes,
            "/wrath/store/self/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(
            runpath_of(&edited(&bytes, &[new]), at),
            "$ORIGIN/../lib:/wrath/store/self/lib/private"
        );
    }

    #[test]
    fn leaves_a_file_alone_when_everything_is_used() {
        let (bytes, _) = elf("/wrath/store/a/lib", &["libz.so.1"], b"");
        assert!(
            shrink(
                &bytes,
                "/wrath/store/self/",
                ORIGIN,
                &mut provider,
                &mut loads
            )
            .is_none()
        );
    }

    #[test]
    fn can_empty_a_run_path() {
        let (bytes, at) = elf("/wrath/store/c/lib", &[], b"");
        let (new, ..) = shrink(
            &bytes,
            "/wrath/store/self/",
            ORIGIN,
            &mut provider,
            &mut loads,
        )
        .unwrap();
        assert_eq!(runpath_of(&edited(&bytes, &[new]), at), "");
    }

    #[test]
    fn ignores_what_is_not_elf() {
        assert!(parse(b"#!/bin/sh\necho hello\n").is_none());
        assert!(parse(b"\x7fELF").is_none());
    }

    #[test]
    fn finds_library_names_in_any_bytes() {
        let names = named_libraries(b"x\0libfoo.so.2\0{\"soname\":[\"libbar-1.so\"]} not.so.1");
        assert!(names.contains("libfoo.so.2"));
        assert!(names.contains("libbar-1.so"));
        assert!(!names.contains("not.so.1"));
    }

    #[test]
    fn finds_library_names_written_one_after_another() {
        // Rust ends no string with a NUL, so names written next to each other run together.
        let names = named_libraries(b"\0libEGL.so.1libEGL.so\0libglib-2.0.so.0libz.so\0");
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["libEGL.so", "libEGL.so.1", "libglib-2.0.so.0", "libz.so"]
        );
    }
}
