//! How many packages reproduce when built again, and when built somewhere else.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use memchr::memmem;
use sha2::{Digest, Sha256};

use crate::chain::{self, Built, Package, Sources};
use crate::fixup;
use crate::sandbox::Identity;
use crate::seed;
use crate::split::{Class, Outputs};
use crate::store::{Lab, StorePath, hex, with_path};
use crate::whole;

const HASH_LENGTH: usize = 40;

/// Replaces the hash in every store path, so a tree compares equal however its dependencies are
/// addressed.
pub fn mask_references(bytes: &[u8]) -> Vec<u8> {
    let finder = memmem::Finder::new(b"/wrath/store/");
    let mut masked = bytes.to_vec();
    for at in finder.find_iter(bytes) {
        let start = at + "/wrath/store/".len();
        let Some(tail) = bytes.get(start..start + HASH_LENGTH) else {
            continue;
        };
        if tail.iter().all(u8::is_ascii_hexdigit) {
            masked[start..start + HASH_LENGTH].fill(b'0');
        }
    }
    masked
}

/// Each file of a tree with what identifies its contents, with references masked.
fn tree(dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let digest = |bytes: &[u8]| hex(&Sha256::digest(bytes));
    let mut found = BTreeMap::new();
    for file in fixup::files_under(dir)? {
        let relative = file
            .strip_prefix(dir)
            .unwrap_or(&file)
            .display()
            .to_string();
        let meta = fs::symlink_metadata(&file).map_err(with_path(&file))?;
        let (kind, bytes) = if meta.is_symlink() {
            let target = fs::read_link(&file).map_err(with_path(&file))?;
            ("link", target.into_os_string().into_encoded_bytes())
        } else {
            let bytes = fs::read(&file).map_err(with_path(&file))?;
            let executable = meta.permissions().mode() & 0o111 != 0;
            (if executable { "exec" } else { "file" }, bytes)
        };
        let masked = format!("{kind}:{}", digest(&mask_references(&bytes)));
        // A path can be in a file's name too, as glib's gdb scripts are.
        let name = String::from_utf8_lossy(&mask_references(relative.as_bytes())).into_owned();
        found.insert(name, masked);
    }
    Ok(found)
}

/// Every recipe, the toolchain's and the system's, with its build style applied, in the order
/// they build from the seed.
pub(crate) fn all_packages(lab: &Lab, repository: &Path) -> Result<Vec<Package>, String> {
    let mut packages = Vec::new();
    for file in chain::recipe_files(repository)? {
        packages.extend(chain::load_styled(lab, repository, &file)?);
    }
    chain::in_order(packages, |id| id == "seed")
}

#[derive(Debug)]
struct Reproduction {
    package: String,
    status: String,
    differing_files: usize,
    samples: Vec<String>,
}

impl Reproduction {
    fn new(package: &Package) -> Self {
        Self {
            package: package.id.clone(),
            status: "reproduced".to_owned(),
            differing_files: 0,
            samples: Vec::new(),
        }
    }

    fn note_difference(&mut self, lab: &Lab, name: &str, first: &Path, second: &Path) {
        keep_difference(lab, &self.package, name, first, second);
        self.differing_files += 1;
        if self.samples.len() < 8 {
            self.samples.push(name.to_owned());
        }
    }
}

/// The package whose library runs a build with its clock shifted.
const FAKETIME: &str = "libfaketime";

/// The toolchain whose builds run with the real clock: its rustc hangs with libfaketime loaded.
const UNSHIFTED: &str = "rust-bin";

/// Runs `build` with another uid, hostname and number of jobs, and with `clock`, libfaketime,
/// a year ahead.
fn elsewhere<T>(clock: Option<StorePath>, build: impl FnOnce() -> T) -> T {
    Identity::set(Identity {
        uid: 1234,
        hostname: "elsewhere".to_owned(),
        jobs: 5,
        clock,
    });
    let result = build();
    Identity::set(Identity::standard());
    result
}

/// Moves the item named `which` in `items`, an order where each comes after what it needs, to
/// just after the last of `needs`, so it's ready before what comes later.
fn soonest<T>(items: &mut Vec<T>, id: impl Fn(&T) -> &str, which: &str, needs: &BTreeSet<String>) {
    let Some(at) = items.iter().position(|item| id(item) == which) else {
        return;
    };
    let item = items.remove(at);
    let after = items
        .iter()
        .rposition(|item| needs.contains(id(item)))
        .map_or(0, |last| last + 1);
    items.insert(after, item);
}

/// Rebuilds one package as someone else, on a different number of cores, and compares. It
/// reproduces if the second build lands on the same content addresses. The first copy never
/// moves, so what depends on it is undisturbed.
fn compare_rebuild(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    ahead: bool,
    sources: &mut Sources,
    built: &mut Built,
) -> Result<Reproduction, String> {
    crate::building::build_and_finish(lab, repository, package, seed, sources, built)
        .map_err(|e| format!("{}: not built: {e}", package.id))?;
    let mut result = Reproduction::new(package);
    // Only what differs this time is kept.
    chain::remove(&lab.work.join("diffs").join(&package.id))?;
    let path = built.paths[&package.id].clone();
    let first = built
        .outputs
        .get(&package.id)
        .cloned()
        .unwrap_or_else(|| Outputs::from([(Class::Out, path.clone())]));
    // Without its records, the package is built again rather than taken as built or fixed up
    // again from what its first build made.
    let out = built.temporary[&package.id].clone();
    let fixed = fixup::fixed_record(lab, &out, chain::content_addressed(package));
    let record = fs::read_to_string(&fixed).map_err(with_path(&fixed))?;
    fs::remove_file(&fixed).map_err(with_path(&fixed))?;
    let done = lab.work.join("done").join(out.hash());
    if done.exists() {
        fs::remove_file(&done).map_err(with_path(&done))?;
    }
    // A build on the seed's C library can't load libfaketime, which is built on ours, and rustc
    // deadlocks as libfaketime loads, so neither runs with the clock shifted.
    let shifted =
        !ahead && package.fixed_up() && !package.dep_ids()?.iter().any(|id| id == UNSHIFTED);
    let clock = if shifted && built.paths.contains_key(FAKETIME) {
        built
            .output_paths(FAKETIME)
            .into_iter()
            .find(|path| lab.on_host(path).join("lib/faketime").is_dir())
    } else {
        None
    };
    let rebuilt = elsewhere(clock, || {
        chain::build_one(lab, repository, package, seed, sources, built)
    });
    let outcome = match rebuilt {
        Ok(Some(prepared)) => fixup::fix(lab, package, &prepared, built, package.fixed_up())
            .and_then(|()| fixup::place_outputs(lab, package, &prepared.out))
            .and_then(|(second, _)| {
                record_differences(lab, &mut result, &first, &second)?;
                chain::remove(&prepared.build_dir)
            }),
        Ok(None) => Err(format!("{}: unexpectedly already built", package.id)),
        Err(message) => {
            result.status = format!("rebuild failed: {message}");
            Ok(())
        }
    };
    built.paths.insert(package.id.clone(), path);
    whole::write(&fixed, record).map_err(with_path(&fixed))?;
    outcome?;
    Ok(result)
}

/// Notes which files of two builds' outputs differ, references aside, and removes the second
/// build's copy of each output that isn't the first's.
fn record_differences(
    lab: &Lab,
    result: &mut Reproduction,
    first: &Outputs,
    second: &Outputs,
) -> Result<(), String> {
    for class in first.keys().chain(second.keys()).collect::<BTreeSet<_>>() {
        let (one, two) = (first.get(class), second.get(class));
        if one == two {
            continue;
        }
        result.status = "differs".to_owned();
        if let (Some(one), Some(two)) = (one, two) {
            compare_files(lab, result, &lab.on_host(one), &lab.on_host(two))?;
        } else {
            result.differing_files += 1;
            result
                .samples
                .push(format!("{} in one build only", class.name()));
        }
        if let Some(two) = two {
            chain::remove(&lab.on_host(two))?;
        }
    }
    Ok(())
}

fn compare_files(
    lab: &Lab,
    result: &mut Reproduction,
    first: &Path,
    second: &Path,
) -> Result<(), String> {
    let (one, two) = (tree(first)?, tree(second)?);
    for name in one.keys().chain(two.keys()).collect::<BTreeSet<_>>() {
        if one.get(name) != two.get(name) {
            result.note_difference(lab, name, first, second);
        }
    }
    Ok(())
}

/// Keeps both copies of a file that differed, to see why.
fn keep_difference(lab: &Lab, id: &str, name: &str, first: &Path, second: &Path) {
    for (label, tree) in [("first", first), ("second", second)] {
        let to = lab.work.join("diffs").join(id).join(label).join(name);
        if let Some(parent) = to.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // An earlier copy from the store is read-only, and copying over it would fail.
        let _ = fs::remove_file(&to);
        let _ = whole::draft::copy(tree.join(name), to);
    }
}

/// Rebuilds every package, or those in `only`, after what they need, and says what differs as a
/// report. With `ahead`, the clock is a year ahead already, as in a VM, and every build runs with
/// it as it is; otherwise those that can run with libfaketime's.
pub fn reproduce(
    lab: &Lab,
    repository: &Path,
    only: &[&str],
    ahead: bool,
) -> Result<String, String> {
    let seed = seed::prepare(lab)?;
    let mut sources = Sources::load(repository)?;
    let mut built = chain::built_from_seed(&seed);
    let mut results = Vec::new();
    let mut packages = needed_by(all_packages(lab, repository)?, only)?;
    if ahead {
        packages.retain(|package| package.id != FAKETIME || only.contains(&FAKETIME));
    } else if let Some(faketime) = packages.iter().find(|package| package.id == FAKETIME) {
        let needs: BTreeSet<String> = faketime
            .dep_ids()?
            .into_iter()
            .chain(chain::seen_by_every_build().map(str::to_owned))
            .collect();
        soonest(&mut packages, |package| &package.id, FAKETIME, &needs);
    }
    for package in packages {
        if package.is_boot() || !(only.is_empty() || only.contains(&package.id.as_str())) {
            // As a build would, so what it depends on is where and how a build leaves it.
            crate::building::build_and_finish(
                lab,
                repository,
                &package,
                &seed,
                &mut sources,
                &mut built,
            )?;
            continue;
        }
        let result = compare_rebuild(
            lab,
            repository,
            &package,
            &seed,
            ahead,
            &mut sources,
            &mut built,
        );
        match result {
            Ok(result) => {
                println!(
                    "{}: {} {}",
                    result.package, result.status, result.differing_files
                );
                results.push(result);
            }
            Err(message) => println!("{}: skipped: {message}", package.id),
        }
    }
    let same = results.iter().filter(|r| r.status == "reproduced").count();
    let mut text = format!(
        "# Reproduction\n\nBuilt a second time with another uid, hostname and 5 jobs \
         instead of 32, and the clock a year ahead.\n{same} of {} reproduced bit for bit.\n\n\
         | Package | Result | Files | Examples |\n|---|---|---|---|\n",
        results.len()
    );
    for result in &results {
        text.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            result.package,
            result.status,
            result.differing_files,
            result.samples.join(" ")
        ));
    }
    Ok(text)
}

/// `packages`, in order, less those `only` doesn't need: what it names and everything those build
/// with. All of them when it names none.
fn needed_by(packages: Vec<Package>, only: &[&str]) -> Result<Vec<Package>, String> {
    if only.is_empty() {
        return Ok(packages);
    }
    let deps: BTreeMap<String, Vec<String>> = packages
        .iter()
        .map(|package| Ok((package.id.clone(), package.dep_ids()?)))
        .collect::<Result<_, String>>()?;
    let mut needed = BTreeSet::new();
    let mut next: Vec<String> = only.iter().map(|id| (*id).to_owned()).collect();
    while let Some(id) = next.pop() {
        if let Some(of) = deps.get(&id)
            && needed.insert(id)
        {
            next.extend(of.iter().cloned());
        }
    }
    Ok(packages
        .into_iter()
        .filter(|package| needed.contains(&package.id))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(lab: &Lab, seed: &str, name: &str, text: &str) -> StorePath {
        let path = StorePath::derive(seed, &[seed.as_bytes()]);
        let dir = lab.on_host(&path);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), text).unwrap();
        path
    }

    #[test]
    fn a_package_moves_to_just_after_what_it_needs() {
        let order = |items: &[&str], needs: &[&str]| {
            let mut items: Vec<String> = items.iter().map(|item| item.to_string()).collect();
            let needs = needs.iter().map(|need| need.to_string()).collect();
            soonest(&mut items, |item| item, "faketime", &needs);
            items
        };
        assert_eq!(
            order(
                &["glibc", "gcc", "jq", "zlib", "faketime"],
                &["glibc", "gcc"]
            ),
            ["glibc", "gcc", "faketime", "jq", "zlib"]
        );
        // What needs nothing goes first; one that isn't there leaves the order as it was.
        assert_eq!(order(&["jq", "faketime"], &[]), ["faketime", "jq"]);
        assert_eq!(order(&["jq", "zlib"], &["jq"]), ["jq", "zlib"]);
    }

    fn reproduction() -> Reproduction {
        Reproduction {
            package: "p".to_owned(),
            status: "reproduced".to_owned(),
            differing_files: 0,
            samples: Vec::new(),
        }
    }

    #[test]
    fn the_same_addresses_reproduce_and_keep_their_files() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().to_str().unwrap());
        let lib = output(&lab, "lib", "a", "same");
        let outputs = Outputs::from([(Class::Lib, lib.clone())]);
        let mut result = reproduction();
        record_differences(&lab, &mut result, &outputs, &outputs).unwrap();
        assert_eq!(result.status, "reproduced");
        assert!(lab.on_host(&lib).join("a").exists());
    }

    #[test]
    fn a_differing_output_names_its_file_and_removes_only_the_second_copy() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().to_str().unwrap());
        let shared = output(&lab, "lib", "a", "same");
        let one = output(&lab, "first", "b", "one");
        let two = output(&lab, "second", "b", "two");
        let first = Outputs::from([(Class::Lib, shared.clone()), (Class::Out, one.clone())]);
        let second = Outputs::from([(Class::Lib, shared.clone()), (Class::Out, two.clone())]);
        let mut result = reproduction();
        record_differences(&lab, &mut result, &first, &second).unwrap();
        assert_eq!(result.status, "differs");
        assert_eq!(result.samples, ["b"]);
        assert!(lab.on_host(&shared).exists());
        assert!(lab.on_host(&one).exists());
        assert!(!lab.on_host(&two).exists());
    }

    #[test]
    fn an_output_only_one_build_made_differs() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().to_str().unwrap());
        let out = output(&lab, "out", "a", "same");
        let doc = output(&lab, "doc", "b", "extra");
        let first = Outputs::from([(Class::Out, out.clone())]);
        let second = Outputs::from([(Class::Out, out.clone()), (Class::Doc, doc.clone())]);
        let mut result = reproduction();
        record_differences(&lab, &mut result, &first, &second).unwrap();
        assert_eq!(result.status, "differs");
        assert_eq!(result.samples, ["doc in one build only"]);
        assert!(lab.on_host(&out).exists());
        assert!(!lab.on_host(&doc).exists());
    }

    #[test]
    fn store_hashes_are_masked_and_nothing_else_is() {
        let path = format!("x/wrath/store/{}/lib y", "a".repeat(HASH_LENGTH));
        let masked = String::from_utf8(mask_references(path.as_bytes())).unwrap();

        assert_eq!(
            masked,
            format!("x/wrath/store/{}/lib y", "0".repeat(HASH_LENGTH))
        );
        let short = b"/wrath/store/abc/lib";
        assert_eq!(mask_references(short), short);
    }
}
