//! Building chosen packages: what it would take, building them on the final toolchain, fixing up
//! what they say about `/usr`, and checking them with their smoke commands and tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use crate::chain::{self, Built, Package, Prepared, Sources};
use crate::fixup;
use crate::room::Room;
use crate::sandbox::{self, Limits, Status, Step, View};
use crate::seed;
use crate::store::{Lab, StorePath, with_path};

#[derive(Debug)]
struct Check {
    what: String,
    status: Status,
    log: String,
}

/// A smoke runs a program once, so one still going after this has hung, as a server waiting for
/// input that never ends would.
const SMOKE_LIMITS: Limits = Limits {
    total: Some(Duration::from_secs(5 * 60)),
    silence: Duration::from_secs(5 * 60),
};

/// Runs `command` from the package's final location with no view and no `/usr`.
fn run_final(
    lab: &Lab,
    seed: &StorePath,
    out: &StorePath,
    name: &str,
    command: &str,
) -> Result<Check, String> {
    let dir = lab.work.join("alone").join(out.hash()).join(name);
    chain::remove(&dir)?;
    let mut inputs = chain::runtime_closure(lab, out)?;
    inputs.insert(seed.clone());
    let bins = format!("{0}/bin:{1}/bin", out.inside(), seed.inside());
    let log = dir.join("log");
    let outcome = sandbox::run(
        lab,
        &Step {
            name: name.to_owned(),
            argv: vec![
                "/bin/sh".to_owned(),
                "-euc".to_owned(),
                match command.strip_prefix("sh: ") {
                    Some(script) => script.to_owned(),
                    // From the package, so `bin/jq --version` and a pipeline into it both work.
                    None => format!("cd {} && {command}", out.inside()),
                },
            ],
            inputs: inputs.into_iter().collect(),
            output: None,
            view: None,
            build_dir: dir.join("build"),
            log: log.clone(),
            env: BTreeMap::from([("PATH".to_owned(), bins), ("OUT".to_owned(), out.inside())]),
            limits: SMOKE_LIMITS,
            links: vec![(format!("{}/bin/bash", seed.inside()), "/bin/sh".to_owned())],
            at: None,
        },
    )?;
    Ok(Check {
        what: command.to_owned(),
        status: outcome.status,
        log: log.display().to_string(),
    })
}

/// Lists, for each program in `bin` and `libexec`, the libraries its loader can't find from where
/// the package is installed, and fails if there are any. A program's own build tools can take
/// entries out of its run path as they install it, which only running it shows.
const FINDS_LIBRARIES: &str = r#"sh: cd "$OUT"
missing=$(for file in bin/* libexec/* libexec/*/*; do
  [ -f "$file" ] || continue
  loader=$(readelf -l "$file" 2>/dev/null | sed -n 's/.*program interpreter: \(.*\)]$/\1/p')
  [ -n "$loader" ] || continue
  "$loader" --list "$file" 2>&1 | grep 'not found' | sed "s#^#$file: #" || true
done)
[ -z "$missing" ] || { echo "$missing"; exit 1; }"#;

/// Lists, for each library in a package's library output, the libraries it needs that its run
/// path doesn't find among what that output brings, and fails if there are any. What links or
/// loads a library gets that output alone, so one the package kept elsewhere, such as in a
/// subdirectory of `lib`, is missing there while the whole package looks fine.
const LIBRARIES_FIND_THEIRS: &str = r#"sh: cd "$OUT"
missing=$(for file in lib/*.so*; do
  [ -f "$file" ] && [ ! -L "$file" ] || continue
  dynamic=$(readelf -d "$file" 2>/dev/null) || continue
  origin=$OUT/$(dirname "$file")
  path=$(echo "$dynamic" | sed -n 's/.*(R[UN]*PATH).*\[\(.*\)\]$/\1/p' | sed "s#\$ORIGIN#$origin#g")
  for needed in $(echo "$dynamic" | sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p'); do
    found=
    for dir in $(echo "$path" | tr ':' ' '); do
      [ -e "$dir/$needed" ] && { found=1; break; }
    done
    [ -n "$found" ] || echo "$file: $needed not found"
  done
done)
[ -z "$missing" ] || { echo "$missing"; exit 1; }"#;

/// Prints a suite's own logs when it fails, since the build tree doesn't outlive the step.
const SHOW_TEST_LOGS: &str = concat!(
    r#"trap 'status=$?; [ $status -eq 0 ] || PATH=$PATH:/usr/bin find /build "#,
    r#"\( -name test-suite.log -o -name testsuite.log -o -name "*.failed" \) -type f "#,
    r#"-exec sh -c "for f; do echo \"=== \$f\"; head -c 100000 \"\$f\"; done" _ {} +; "#,
    r#"exit $status' EXIT"#,
);

/// Runs the package's own tests, against the installed package with no `/usr` unless they
/// compile as they run.
fn run_check(
    lab: &Lab,
    package: &Package,
    prepared: &Prepared,
    built: &Built,
) -> Result<Option<Check>, String> {
    let mut extra_paths = Vec::new();
    let mut extra_inputs = BTreeSet::new();
    for id in &package.check_deps {
        let path = built
            .paths
            .get(id)
            .ok_or_else(|| format!("`{}`'s tests need `{id}`, not built before it", package.id))?;
        extra_inputs.insert(path.clone());
        extra_inputs.extend(built.closures[id].iter().cloned());
        link_tools(lab, path, &prepared.view)?;
        extra_paths.push(format!("{}/bin", path.inside()));
    }
    let shell = |command: &str| {
        vec![
            "/bin/sh".to_owned(),
            "-euc".to_owned(),
            format!("cd /build/src\n{command}"),
        ]
    };
    let log = chain::logs_dir(lab).join(format!("{}.check.log", package.id));
    if let Some(command) = &package.check_build {
        let outcome = sandbox::run(
            lab,
            &Step {
                name: format!("{} check build", package.id),
                argv: shell(command),
                inputs: prepared
                    .closure
                    .iter()
                    .chain([&prepared.out])
                    .cloned()
                    .collect(),
                output: None,
                view: Some(prepared.view.clone()),
                build_dir: prepared.build_dir.clone(),
                log: log.clone(),
                env: prepared.env.clone(),
                limits: prepared.limits,
                links: Vec::new(),
                at: Some((prepared.out.clone(), prepared.out.temporary())),
            },
        )?;
        if outcome.status != Status::Passed {
            return Ok(Some(Check {
                what: format!("building tests: {command}"),
                status: outcome.status,
                log: log.display().to_string(),
            }));
        }
    }
    let Some(command) = &package.check else {
        return Ok(None);
    };
    let in_view = package.check_in_view;
    if !in_view {
        // Depfiles name headers in /usr, which isn't there, and make would rebuild from them.
        let blank = "find . \\( -name '*.Po' -o -name '*.Plo' \\) -type f -exec sh -c \
                     'for f; do : > \"$f\"; done' _ {} +";
        let outcome = sandbox::run(
            lab,
            &Step {
                name: format!("{} blank depfiles", package.id),
                argv: shell(blank),
                inputs: prepared.closure.iter().cloned().collect(),
                output: None,
                view: Some(prepared.view.clone()),
                build_dir: prepared.build_dir.clone(),
                log: log.with_extension("blank.log"),
                env: prepared.env.clone(),
                limits: prepared.limits,
                links: Vec::new(),
                at: None,
            },
        )?;
        if outcome.status != Status::Passed {
            return Err(format!("blanking depfiles for {}", package.id));
        }
    }
    let mut env = prepared.env.clone();
    if in_view
        && !extra_paths.is_empty()
        && let Some(path) = env.get_mut("PATH")
    {
        *path = format!("{}:{path}", extra_paths.join(":"));
    }
    let view = if in_view {
        prepared.view.clone()
    } else {
        let mut bins = vec![format!("{}/bin", prepared.out.temporary().inside())];
        bins.extend(extra_paths);
        for dep in &prepared.dep_paths {
            if lab.on_host(dep).join("bin").is_dir() {
                bins.push(format!("{}/bin", dep.inside()));
            }
        }
        env.insert("PATH".to_owned(), bins.join(":"));
        env.remove("WRATH_LINK_FLAGS");
        tools_only(prepared)?
    };
    let outcome = sandbox::run(
        lab,
        &Step {
            name: format!("{} check", package.id),
            argv: shell(&format!("{SHOW_TEST_LOGS}\n{command}")),
            inputs: prepared
                .closure
                .iter()
                .chain([&prepared.out])
                .chain(&extra_inputs)
                .cloned()
                .collect(),
            output: None,
            view: Some(view),
            build_dir: prepared.build_dir.clone(),
            log: log.clone(),
            env,
            limits: prepared.limits,
            links: Vec::new(),
            at: Some((prepared.out.clone(), prepared.out.temporary())),
        },
    )?;
    Ok(Some(Check {
        what: command.clone(),
        status: outcome.status,
        log: log.display().to_string(),
    }))
}

/// Links the programs of `path` into `view`, for a test that names them as `/usr/bin/...`.
fn link_tools(lab: &Lab, path: &StorePath, view: &View) -> Result<(), String> {
    let bin = lab.on_host(path).join("bin");
    for entry in fs::read_dir(&bin).map_err(with_path(&bin))? {
        let entry = entry.map_err(with_path(&bin))?;
        let link = view.dir.join("bin").join(entry.file_name());
        if link.symlink_metadata().is_err() {
            let target = Path::new(&path.inside())
                .join("bin")
                .join(entry.file_name());
            symlink(target, &link).map_err(with_path(&link))?;
        }
    }
    Ok(())
}

/// The view with only its programs, for a test suite whose scripts name tools by path. Libraries,
/// headers and data stay out of reach, so a program that needs them from `/usr` still fails.
fn tools_only(prepared: &Prepared) -> Result<View, String> {
    let dir = prepared.build_dir.join("tools-only");
    chain::remove(&dir)?;
    fs::create_dir_all(dir.join("bin")).map_err(with_path(&dir))?;
    let bin = prepared.view.dir.join("bin");
    for entry in fs::read_dir(&bin).map_err(with_path(&bin))? {
        let entry = entry.map_err(with_path(&bin))?;
        let target = fs::read_link(entry.path()).map_err(with_path(&entry.path()))?;
        symlink(target, dir.join("bin").join(entry.file_name())).map_err(with_path(&dir))?;
    }
    Ok(View { dir })
}

/// One check of a package, from `wrath build --check`: its build logs, a smoke command or a test
/// run.
pub struct Checked {
    pub id: String,
    /// The command, or what was being built or checked.
    pub what: String,
    pub passed: bool,
    /// Where its output is, or the build logs found.
    pub log: String,
}

/// Builds the packages `ids` and checks each: no build logs among what it installs, its smoke
/// commands run on what was built, and its own tests, when its recipe has them, run in a build of
/// it made again and thrown away.
pub fn check_packages(
    repository: &Path,
    work: &Path,
    ids: &[&str],
) -> Result<Vec<Checked>, String> {
    unknown(ids, &crate::graph::recipe_ids(repository)?)?;
    let lab = Lab::new(work);
    let files = chain::recipe_files(repository)?;
    let recipes = chain::names_of(&files);
    // What the tests need is built too, though nothing checked may depend on it.
    let check_deps: Vec<String> = chain::load_reached(&lab, repository, &recipes, ids)?
        .into_iter()
        .filter(|package| ids.contains(&package.id.as_str()))
        .flat_map(|package| package.check_deps)
        .collect();
    let mut wanted = ids.to_vec();
    wanted.extend(check_deps.iter().map(String::as_str));
    let (built, seed, mut packages) = build_some(&lab, repository, Some(&wanted))?;
    // The toolchain is built before the rest and isn't among what that returns.
    let toolchain: Vec<&str> = ids
        .iter()
        .copied()
        .filter(|id| !packages.iter().any(|package| package.id == *id))
        .collect();
    if !toolchain.is_empty() {
        packages.extend(
            chain::load_reached(&lab, repository, &recipes, &toolchain)?
                .into_iter()
                .filter(|package| toolchain.contains(&package.id.as_str())),
        );
    }
    let mut sources = Sources::load(repository)?;
    let mut checked = Vec::new();
    for id in ids {
        let package = packages
            .iter()
            .find(|package| package.id == *id)
            .ok_or_else(|| format!("there's no recipe for `{id}`"))?;
        let logs = build_logs(&lab, &built, id)?;
        checked.push(Checked {
            id: (*id).to_owned(),
            what: "leaves no build logs in what it installs".to_owned(),
            passed: logs.is_empty(),
            log: logs.join(" "),
        });
        checked.push(runs_with(&lab, &built, &seed, package)?);
        let mut checks = Vec::new();
        for (index, command) in package.smoke.iter().enumerate() {
            let name = format!("{id}-smoke-{index}");
            checks.push(run_final(&lab, &seed, &built.paths[*id], &name, command)?);
        }
        let name = format!("{id}-libraries");
        let mut libraries = run_final(&lab, &seed, &built.paths[*id], &name, FINDS_LIBRARIES)?;
        libraries.what = "every program finds its libraries".to_owned();
        checks.push(libraries);
        if let Some(lib) = built
            .outputs
            .get(*id)
            .and_then(|outputs| outputs.get(&crate::split::Class::Lib))
        {
            let name = format!("{id}-own-libraries");
            let mut own = run_final(&lab, &seed, lib, &name, LIBRARIES_FIND_THEIRS)?;
            own.what = "its libraries find theirs from the library output".to_owned();
            checks.push(own);
        }
        if package.check.is_some()
            && let Some(prepared) =
                chain::rebuild_one(&lab, repository, package, &seed, &mut sources, &built)?
        {
            let tested = run_check(&lab, package, &prepared, &built);
            chain::remove(&prepared.build_dir)?;
            chain::remove(&lab.on_host(&prepared.out))?;
            checks.extend(tested?);
        }
        checked.extend(checks.into_iter().map(|check| Checked {
            id: (*id).to_owned(),
            passed: passed(&check),
            what: check.what,
            log: check.log,
        }));
    }
    Ok(checked)
}

/// What a machine with `package` downloads: its programs and libraries and everything they refer
/// to, which mustn't take in the seed unless it's a boot package, built from the seed to build the
/// toolchain. Says how big that is and what's biggest in it, as packagers keep it lean.
fn runs_with(
    lab: &Lab,
    built: &Built,
    seed: &StorePath,
    package: &Package,
) -> Result<Checked, String> {
    use crate::split::Class;
    let id = package.id.as_str();
    let starts: Vec<&StorePath> = match built.outputs.get(id) {
        Some(outputs) => [Class::Out, Class::Lib]
            .iter()
            .filter_map(|class| outputs.get(class))
            .collect(),
        None => built.paths.get(id).into_iter().collect(),
    };
    let mut closure = BTreeSet::new();
    for start in starts {
        closure.extend(chain::closure_with(lab, start, |_| Ok(()))?);
    }
    let sizes = closure
        .iter()
        .map(|path| {
            let name = path.name().unwrap_or(path.hash()).to_owned();
            Ok((name, bytes_under(&lab.on_host(path))?))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let (passed, what) = closure_report(sizes, !package.is_boot() && closure.contains(seed));
    Ok(Checked {
        id: id.to_owned(),
        what,
        passed,
        log: String::new(),
    })
}

/// The check's line for a closure of `sizes`, each path's name and bytes, and whether it passed:
/// it fails when the closure holds the seed.
fn closure_report(mut sizes: Vec<(String, u64)>, has_seed: bool) -> (bool, String) {
    const MIB: u64 = 1 << 20;
    let total: u64 = sizes.iter().map(|(_, bytes)| bytes).sum();
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let biggest: Vec<String> = sizes
        .iter()
        .take(3)
        .map(|(name, bytes)| format!("{name} {} MiB", bytes.div_ceil(MIB)))
        .collect();
    let mut what = format!(
        "runs with {} MiB in {} store paths, most in {}",
        total.div_ceil(MIB),
        sizes.len(),
        biggest.join(", ")
    );
    if has_seed {
        what.push_str("; it refers to the seed, which only builds the toolchain");
    }
    (!has_seed, what)
}

/// How many bytes the files under `dir` take, symlinks counted as themselves.
fn bytes_under(dir: &Path) -> Result<u64, String> {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(with_path(&dir))? {
            let entry = entry.map_err(with_path(&dir))?;
            let meta = entry.metadata().map_err(with_path(&entry.path()))?;
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    Ok(total)
}

/// Files a build writes about itself that installs sometimes copy along: they name temporary files
/// and times, so a package with one comes out different each build, and nothing reads them.
const BUILD_LOGS: [&str; 5] = [
    "config.log",
    "mkmf.log",
    "CMakeError.log",
    "CMakeOutput.log",
    "CMakeConfigureLog.yaml",
];

/// The build logs in the outputs of `id`, as each output's name and the file under it.
fn build_logs(lab: &Lab, built: &Built, id: &str) -> Result<Vec<String>, String> {
    let outputs: Vec<&StorePath> = match built.outputs.get(id) {
        Some(outputs) => outputs.values().collect(),
        None => built.paths.get(id).into_iter().collect(),
    };
    let mut found = Vec::new();
    for output in outputs {
        let root = lab.on_host(output);
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let entry = entry.map_err(with_path(&dir))?;
                let path = entry.path();
                let kind = entry.file_type().map_err(with_path(&path))?;
                if kind.is_dir() {
                    pending.push(path);
                } else if BUILD_LOGS.iter().any(|log| entry.file_name() == *log) {
                    let under = path.strip_prefix(&root).unwrap_or(&path);
                    found.push(format!(
                        "{}/{}",
                        output.name().unwrap_or(output.hash()),
                        under.display()
                    ));
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

fn passed(check: &Check) -> bool {
    check.status == Status::Passed
}

/// Builds the toolchain and then the system recipes, only `wanted` and what it depends on when
/// given. Returns what was built, the seed and the packages built.
pub(crate) fn build_some(
    lab: &Lab,
    repository: &Path,
    wanted: Option<&[&str]>,
) -> Result<(Built, StorePath, Vec<Package>), String> {
    let found = chain::built_from_seed(&seed::path(lab)?);
    let files = chain::recipe_files(repository)?;
    let recipes = chain::names_of(&files);
    let built = chain::build_toolchain_onto(lab, repository, found)?;
    let seed = seed::path(lab)?;
    let sources = Sources::load(repository)?;
    let loaded = match wanted {
        Some(wanted) => chain::load_reached(lab, repository, &recipes, wanted)?,
        None => {
            let mut loaded = Vec::new();
            for file in recipes {
                loaded.extend(chain::load_styled(lab, repository, file)?);
            }
            loaded
        }
    };
    // The toolchain is built already.
    let loaded = loaded
        .into_iter()
        .filter(|package| !built.paths.contains_key(&package.id))
        .collect();
    let loaded = chain::in_order(loaded, |id| built.paths.contains_key(id))?;
    let shared = Mutex::new((built, sources));
    let packages = carry_on(loaded, Room::here(), |package, jobs| {
        build_shared(lab, repository, package, &seed, &shared, jobs)
    })?;
    let (built, _) = shared
        .into_inner()
        .map_err(|_| "a build stopped partway".to_owned())?;
    // What was asked for runs, so it and what it runs with are in the store; what only built it
    // can stay a trace.
    let outputs: Vec<StorePath> = built
        .paths
        .keys()
        .filter(|id| wanted.is_none_or(|wanted| wanted.contains(&id.as_str())))
        .flat_map(|id| built.run_outputs(id))
        .collect();
    chain::fetch_closures(lab, &outputs)?;
    for path in &outputs {
        chain::runtime_closure(lab, path)?;
    }
    Ok((built, seed, packages))
}

/// Why a package would be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// Neither the store nor any cache has it.
    Nowhere,
    /// It's built with this package, which would be built.
    BuiltWith(String),
}

/// What [`build_some`] would do, found by a dry run that builds nothing: each package's key worked
/// out from the store and the caches' traces.
#[derive(Clone)]
pub(crate) struct Dry {
    pub built: Built,
    seed: StorePath,
    /// The packages loaded besides the toolchain.
    pub loaded: Vec<Package>,
    /// What would be built, and why.
    pub missing: BTreeMap<String, Why>,
    /// What those builds would build with, which comes into the store before they run.
    pub build_closure: BTreeSet<StorePath>,
    sources: Sources,
}

impl Dry {
    /// A dry run of [`build_some`] for `wanted`.
    pub(crate) fn of(lab: &Lab, repository: &Path, wanted: &[&str]) -> Result<Self, String> {
        let files = chain::recipe_files(repository)?;
        let recipes = chain::names_of(&files);
        let seed = seed::path(lab)?;
        let found = chain::built_from_seed(&seed);
        let toolchain = chain::load_reached(lab, repository, &recipes, &chain::TOOLCHAIN)?;
        let toolchain_ids: BTreeSet<String> = toolchain.iter().map(|p| p.id.clone()).collect();
        let loaded: Vec<Package> = chain::load_reached(lab, repository, &recipes, wanted)?
            .into_iter()
            .filter(|package| !toolchain_ids.contains(&package.id))
            .collect();
        let mut dry = Self {
            built: found,
            seed,
            loaded: Vec::new(),
            missing: BTreeMap::new(),
            build_closure: BTreeSet::new(),
            sources: Sources::load(repository)?,
        };
        let all = toolchain
            .into_iter()
            .chain(loaded.iter().cloned())
            .filter(|package| !dry.built.paths.contains_key(&package.id))
            .collect();
        let ordered = chain::in_order(all, |id| dry.built.paths.contains_key(id))?;
        crate::progress::planning(ordered.len());
        let worked_out = levels(ordered).and_then(|levels| {
            for level in levels {
                dry.add_level(lab, repository, &level)?;
            }
            Ok(())
        });
        // A plan that stopped partway leaves no count behind for what's asked after.
        crate::progress::planning(0);
        worked_out?;
        dry.loaded = loaded;
        Ok(dry)
    }

    /// Works out the packages of `level`, which depend on none of each other, asking the caches
    /// at once about those that aren't here. Each key is worked out once, apart from those of
    /// packages that weren't here, which are worked out again once the caches have answered.
    fn add_level(&mut self, lab: &Lab, repository: &Path, level: &[Package]) -> Result<(), String> {
        let mut here = BTreeSet::new();
        let wanted = chain::collect_wanted(|| {
            for package in level {
                let after_missing = package
                    .dep_ids()
                    .is_ok_and(|deps| deps.iter().any(|dep| self.missing.contains_key(dep)));
                if after_missing {
                    continue;
                }
                let (built, sources) = (&mut self.built, &mut self.sources);
                let begun =
                    chain::begin(lab, repository, package, &self.seed, sources, built, false);
                if matches!(begun, Ok(chain::Begun::Built)) {
                    here.insert(package.id.as_str());
                }
            }
        });
        crate::cache::prefetch(lab, &wanted)?;
        for package in level {
            if !here.contains(package.id.as_str()) {
                self.add(lab, repository, package)?;
            }
            crate::progress::planned_one();
        }
        Ok(())
    }

    /// Works out `package` too, after everything it depends on.
    pub(crate) fn add(
        &mut self,
        lab: &Lab,
        repository: &Path,
        package: &Package,
    ) -> Result<(), String> {
        let deps = package.dep_ids()?;
        let (reason, closure) = match deps.iter().find(|dep| self.missing.contains_key(*dep)) {
            // Built after what's missing, with what of its dependencies is here or fetched.
            Some(dep) => {
                let present = deps
                    .iter()
                    .filter(|dep| {
                        self.built.paths.contains_key(*dep) && !self.missing.contains_key(*dep)
                    })
                    .map(String::as_str);
                let closure = chain::build_closure(&self.built, &self.seed, &package.id, present)?;
                (Some(Why::BuiltWith(dep.clone())), closure)
            }
            None => {
                let begun = chain::dry_run(|| {
                    let (built, sources) = (&mut self.built, &mut self.sources);
                    chain::begin(lab, repository, package, &self.seed, sources, built, false)
                })?;
                match begun {
                    chain::Begun::Built => (None, BTreeSet::new()),
                    chain::Begun::Missing(closure) => (Some(Why::Nowhere), closure),
                    chain::Begun::Run(_) => unreachable!("a dry run runs nothing"),
                }
            }
        };
        if let Some(reason) = reason {
            self.missing.insert(package.id.clone(), reason);
            self.build_closure.extend(closure);
        }
        Ok(())
    }
}

/// `ordered`, each after what it depends on, in levels: each package in the level after the
/// deepest of its dependencies, so none in a level depends on another in it.
fn levels(ordered: Vec<Package>) -> Result<Vec<Vec<Package>>, String> {
    let mut depth: BTreeMap<String, usize> = BTreeMap::new();
    let mut levels: Vec<Vec<Package>> = Vec::new();
    for package in ordered {
        let level = package
            .dep_ids()?
            .iter()
            .filter_map(|dep| depth.get(dep))
            .map(|dep| dep + 1)
            .max()
            .unwrap_or(0);
        depth.insert(package.id.clone(), level);
        if levels.len() <= level {
            levels.resize_with(level + 1, Vec::new);
        }
        levels[level].push(package);
    }
    Ok(levels)
}

/// How often a build held back for memory is tried again.
const MEMORY_POLL: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether programs here have spent a tenth of the last ten seconds waiting for memory, when
/// another build would only make them all slower.
fn short_of_memory() -> bool {
    let pressure = fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    waited_for_memory(&pressure).is_some_and(|percent| percent > 10.0)
}

/// The share of the last ten seconds some program waited, in percent, as the kernel's `pressure`
/// file says it.
fn waited_for_memory(pressure: &str) -> Option<f64> {
    let some = pressure
        .lines()
        .find_map(|line| line.strip_prefix("some avg10="))?;
    some.split(' ').next()?.parse().ok()
}

/// [`build_and_finish`] for builds running side by side: what's built and the sources are
/// shared, and held only while a build is worked out and while it's finished, never while it
/// runs. It runs `jobs` jobs at once.
fn build_shared(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    shared: &Mutex<(Built, Sources)>,
    jobs: usize,
) -> Result<(), String> {
    let lock = || {
        shared
            .lock()
            .map_err(|_| "another build stopped partway".to_owned())
    };
    let begun = {
        let mut held = lock()?;
        let (built, sources) = &mut *held;
        chain::begin(lab, repository, package, seed, sources, built, false)?
    };
    let chain::Begun::Run(mut pending) = begun else {
        return Ok(());
    };
    pending
        .step
        .env
        .insert("NPROC".to_owned(), jobs.max(2).to_string());
    // Only now is it a build: most packages were fetched, or were here.
    let counted = crate::progress::running();
    let outcome = chain::run(lab, &pending)?;
    drop(counted);
    let (prepared, wrapper) = {
        let mut held = lock()?;
        let (built, _) = &mut *held;
        let prepared = chain::end(lab, package, *pending, &outcome, built)?;
        crate::settle::settle(lab, package, &prepared, built)?;
        (prepared, built.paths.get("wrapper").cloned())
    };
    // Its files are its own, so they're fixed up while other builds go on.
    chain::remove(&prepared.build_dir)?;
    if package.fixed_up() {
        fixup::fix_up(
            lab,
            &prepared,
            seed,
            wrapper.as_ref(),
            &mut fixup::Fixups::default(),
            &mut fixup::Leaks::default(),
        )?;
    }
    let placed = fixup::place(lab, package, &prepared.out)?;
    let mut held = lock()?;
    let (built, _) = &mut *held;
    fixup::record(lab, package, &prepared.out, placed, built)
}

/// The error for `name`, which none of `ids` is.
fn no_recipe(name: &str, ids: &BTreeSet<String>) -> String {
    no_line(name, ids).unwrap_or_else(|| format!("there's no recipe for `{name}`"))
}

/// The error for `name`, which none of `ids` is, when it's a line of a package grapes has: the
/// lines it has.
pub fn no_line(name: &str, ids: &BTreeSet<String>) -> Option<String> {
    let named = match lines_of(name, ids).split_last() {
        None => return None,
        Some((last, [])) => format!("`{last}`"),
        Some((last, rest)) => format!("`{}` and `{last}`", rest.join("`, `")),
    };
    Some(format!("grapes keeps no `{name}`; it has {named}"))
}

/// The lines of the package `name` is a line of, its default first, when `name` names one.
fn lines_of<'a>(name: &str, ids: &'a BTreeSet<String>) -> Vec<&'a str> {
    let Some((package, _)) = name.split_once('@') else {
        return Vec::new();
    };
    ids.iter()
        .map(String::as_str)
        .filter(|id| *id == package || id.split_once('@').is_some_and(|(of, _)| of == package))
        .collect()
}

/// That every package someone named, `wanted`, has a recipe among `ids`, before anything builds.
/// A system's packages aren't checked here: some are builds its configuration declares.
pub(crate) fn unknown(wanted: &[&str], ids: &BTreeSet<String>) -> Result<(), String> {
    let missing: Vec<String> = wanted
        .iter()
        .filter(|name| !ids.contains(**name))
        .map(|name| no_recipe(name, ids))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing.join("\n"))
    }
}

/// What `build` of `package` says, or an error when it panics: a thread that ended without a word
/// would be waited for forever. The panic itself has been printed by then.
fn caught(package: &Package, build: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)).unwrap_or_else(|_| {
        Err(format!(
            "wrath itself failed while building `{}`, which is a bug in wrath; what it said is \
             above",
            package.id
        ))
    })
}

/// Builds `packages`, given in an order where each comes after what it needs, with `build`: each
/// starts as soon as what it needs among them is built and there's `room`, and only one runs while
/// programs wait for memory. `build` is told how many jobs it has. One that fails doesn't stop
/// the others: what doesn't need it is still built, so a run shows every failure at once, and what
/// needs it is skipped. The error lists the failures, in the order given, and how many packages
/// waited on them.
fn carry_on(
    packages: Vec<Package>,
    room: Room,
    build: impl Fn(&Package, usize) -> Result<(), String> + Sync,
) -> Result<Vec<Package>, String> {
    let ids: BTreeSet<&str> = packages.iter().map(|package| package.id.as_str()).collect();
    let mut needs = Vec::with_capacity(packages.len());
    for package in &packages {
        let deps: BTreeSet<String> = package
            .dep_ids()?
            .into_iter()
            .filter(|dep| ids.contains(dep.as_str()))
            .collect();
        needs.push(deps);
    }
    let mut waiting: Vec<usize> = (0..packages.len()).collect();
    let (mut built, mut broken) = (BTreeSet::new(), BTreeSet::new());
    let (mut done, mut failures) = (Vec::new(), Vec::new());
    let mut skipped = 0;
    std::thread::scope(|scope| {
        let (sender, results) = std::sync::mpsc::channel();
        // The builds that are running, each with how many jobs it has.
        let mut running: BTreeMap<usize, usize> = BTreeMap::new();
        loop {
            let mut still = Vec::with_capacity(waiting.len());
            let mut ready = waiting
                .iter()
                .filter(|&&index| needs[index].is_subset(&built))
                .count();
            for index in waiting {
                let package = &packages[index];
                if needs[index].iter().any(|dep| broken.contains(dep)) {
                    broken.insert(package.id.clone());
                    skipped += 1;
                    continue;
                }
                let jobs = if needs[index].is_subset(&built) {
                    let taken: Vec<usize> = running.values().copied().collect();
                    room.jobs(&taken, ready)
                        .filter(|_| taken.is_empty() || !short_of_memory())
                } else {
                    None
                };
                let Some(jobs) = jobs else {
                    still.push(index);
                    continue;
                };
                ready -= 1;
                running.insert(index, jobs);
                let (sender, build) = (sender.clone(), &build);
                scope.spawn(move || {
                    let _ = sender.send((index, caught(package, || build(package, jobs))));
                });
            }
            waiting = still;
            if running.is_empty() {
                break;
            }
            // Now and then memory is looked at again, when it's what held a build back.
            let Ok((index, result)) = results.recv_timeout(MEMORY_POLL) else {
                continue;
            };
            running.remove(&index);
            match result {
                Ok(()) => {
                    built.insert(packages[index].id.clone());
                    done.push(index);
                }
                Err(error) => {
                    broken.insert(packages[index].id.clone());
                    failures.push((index, error));
                }
            }
        }
    });
    done.sort_unstable();
    failures.sort_unstable();
    let mut failures: Vec<String> = failures.into_iter().map(|(_, error)| error).collect();
    let mut packages: Vec<Option<Package>> = packages.into_iter().map(Some).collect();
    let done = done
        .into_iter()
        .filter_map(|index| packages[index].take())
        .collect();
    match failures.len() {
        0 => Ok(done),
        1 if skipped == 0 => Err(failures.remove(0)),
        count => {
            let waited = if skipped == 0 {
                String::new()
            } else {
                format!(", and {skipped} that need them weren't built")
            };
            // Packages failing for one reason, such as no seed to build from, say it once.
            let mut seen = BTreeSet::new();
            failures.retain(|error| seen.insert(error.clone()));
            let reasons = failures.join("\n");
            Err(format!("{count} failed{waited}:\n{reasons}"))
        }
    }
}

/// Builds `package` when it hasn't been, fixes it up, and moves it to where its contents put it,
/// so the next run has it.
pub(crate) fn build_and_finish(
    lab: &Lab,
    repository: &Path,
    package: &Package,
    seed: &StorePath,
    sources: &mut chain::Sources,
    built: &mut Built,
) -> Result<(), String> {
    if let Some(prepared) = chain::build_one(lab, repository, package, seed, sources, built)? {
        fixup::run(lab, package, &prepared, built, package.fixed_up())?;
        chain::remove(&prepared.build_dir)?;
    }
    for path in built.run_outputs(&package.id) {
        chain::runtime_closure(lab, &path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closure_says_how_big_it_is_and_fails_with_the_seed_in_it() {
        let sizes = vec![
            ("glibc-2.42".to_owned(), 46 << 20),
            ("jq-1.8.1".to_owned(), 1 << 20),
            ("oniguruma-6.9".to_owned(), (1 << 20) + 1),
            ("zlib-1.3.1".to_owned(), 100),
        ];
        assert_eq!(
            closure_report(sizes.clone(), false),
            (
                true,
                "runs with 49 MiB in 4 store paths, most in glibc-2.42 46 MiB, oniguruma-6.9 2 MiB, \
                 jq-1.8.1 1 MiB"
                    .to_owned()
            )
        );
        let (passed, what) = closure_report(sizes, true);
        assert!(!passed);
        assert!(what.ends_with("it refers to the seed, which only builds the toolchain"));
    }

    #[test]
    fn how_long_programs_waited_for_memory_is_read_from_what_the_kernel_says() {
        let pressure = "some avg10=12.50 avg60=0.03 avg300=0.00 total=44129853\n\
                        full avg10=0.14 avg60=0.03 avg300=0.00 total=40559775\n";
        assert_eq!(waited_for_memory(pressure), Some(12.5));
        assert_eq!(waited_for_memory(""), None, "a kernel that doesn't say");
    }

    #[test]
    fn build_logs_left_in_any_output_are_found_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let out = StorePath::from_hash("0123456789abcdef0123456789abcdef01234567-ruby-4.0");
        let lib = StorePath::from_hash("89abcdef0123456789abcdef0123456789abcdef-ruby-4.0");
        let gem = lab.on_host(&lib).join("lib/gems/bigdecimal/ext");
        fs::create_dir_all(&gem).unwrap();
        fs::write(gem.join("mkmf.log"), "cc -o /tmp/cc1234.o").unwrap();
        fs::write(gem.join("extconf.rb"), "").unwrap();
        fs::create_dir_all(lab.on_host(&out).join("bin")).unwrap();
        fs::write(lab.on_host(&out).join("bin/ruby"), "").unwrap();
        let mut built = Built::default();
        built.paths.insert("ruby".into(), out.clone());
        assert!(build_logs(&lab, &built, "ruby").unwrap().is_empty());
        built.outputs.insert(
            "ruby".into(),
            [
                (crate::split::Class::Out, out),
                (crate::split::Class::Lib, lib),
            ]
            .into(),
        );
        let found = build_logs(&lab, &built, "ruby").unwrap();
        assert_eq!(found, ["ruby-4.0/lib/gems/bigdecimal/ext/mkmf.log"]);
    }

    /// A machine with 32 cores and plenty of memory, for so many builds at once.
    fn room(builds: usize) -> Room {
        Room::new(32, 124 << 30, Some(builds))
    }

    /// Packages `zlib`, `curl` (needing zlib), `jq` and `git` (needing curl), in that order.
    fn chain_of_four(dir: &Path) -> Vec<Package> {
        fs::create_dir_all(dir.join("recipes")).unwrap();
        let recipe = |id: &str, deps: &str| {
            format!(
                "[[package]]\nid = \"{id}\"\nscope = \"runtime\"\nscript = \"true\"\n\
                 deps = [{deps}]\n"
            )
        };
        let text = [
            recipe("zlib", ""),
            recipe("curl", "\"zlib\""),
            recipe("jq", ""),
            recipe("git", "\"curl\""),
        ]
        .concat();
        fs::write(dir.join("recipes/r.toml"), text).unwrap();
        chain::load(dir, "r.toml").unwrap()
    }

    #[test]
    fn packages_come_in_levels_none_of_which_depends_on_another_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let levels = levels(chain_of_four(dir.path())).unwrap();
        let ids: Vec<Vec<&str>> = levels
            .iter()
            .map(|level| level.iter().map(|package| package.id.as_str()).collect())
            .collect();
        assert_eq!(ids, [vec!["zlib", "jq"], vec!["curl"], vec!["git"]]);
    }

    #[test]
    fn a_name_without_a_recipe_is_refused_before_anything_builds() {
        let ids: BTreeSet<String> = ["jq".to_owned(), "ripgrep".to_owned()].into();
        assert!(unknown(&["jq", "ripgrep"], &ids).is_ok());
        assert_eq!(
            unknown(&["jq", "ripgrp", "nope"], &ids).unwrap_err(),
            "there's no recipe for `ripgrp`\nthere's no recipe for `nope`"
        );
        let ids: BTreeSet<String> = ["node", "node@22", "node@24"].map(str::to_owned).into();
        assert!(unknown(&["node@22"], &ids).is_ok());
        assert_eq!(
            unknown(&["node@23"], &ids).unwrap_err(),
            "grapes keeps no `node@23`; it has `node`, `node@22` and `node@24`"
        );
    }

    #[test]
    fn a_failed_package_stops_only_what_needs_it() {
        let dir = tempfile::tempdir().unwrap();
        let tried = Mutex::new(Vec::new());
        let error = carry_on(chain_of_four(dir.path()), room(1), |package, _| {
            tried.lock().unwrap().push(package.id.clone());
            match package.id.as_str() {
                "zlib" => Err("`zlib` failed".to_owned()),
                _ => Ok(()),
            }
        })
        .unwrap_err();
        assert_eq!(tried.into_inner().unwrap(), ["zlib", "jq"]);
        assert_eq!(
            error,
            "1 failed, and 2 that need them weren't built:\n`zlib` failed"
        );
    }

    #[test]
    fn every_failure_is_reported_and_one_alone_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let failing = |ids: &'static [&'static str]| {
            move |package: &Package, _: usize| match ids.contains(&package.id.as_str()) {
                true => Err(format!("`{}` failed", package.id)),
                false => Ok(()),
            }
        };
        for slots in [1, 4] {
            let packages = || chain_of_four(dir.path());
            let error = carry_on(packages(), room(slots), failing(&["jq", "git"])).unwrap_err();
            assert_eq!(error, "2 failed:\n`jq` failed\n`git` failed");
            let error = carry_on(packages(), room(slots), failing(&["git"])).unwrap_err();
            assert_eq!(error, "`git` failed");
            let built = carry_on(packages(), room(slots), failing(&[])).unwrap();
            assert_eq!(built.len(), 4);
        }
    }

    #[test]
    fn a_build_that_panics_fails_and_the_others_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let built = Mutex::new(Vec::new());
        let error = carry_on(chain_of_four(dir.path()), room(4), |package, _| {
            assert_ne!(package.id, "zlib", "a bug");
            built.lock().unwrap().push(package.id.clone());
            Ok(())
        })
        .unwrap_err();
        assert!(
            error.contains("1 failed, and 2 that need them weren't built")
                && error.contains("wrath itself failed while building `zlib`"),
            "{error}"
        );
        assert_eq!(built.into_inner().unwrap(), ["jq"]);
    }

    #[test]
    fn packages_failing_for_one_reason_say_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let error = carry_on(
            chain_of_four(dir.path()),
            room(1),
            |package, _| match package.id.as_str() {
                "zlib" | "jq" => Err("no seed".to_owned()),
                _ => Ok(()),
            },
        )
        .unwrap_err();
        assert_eq!(
            error,
            "2 failed, and 2 that need them weren't built:\nno seed"
        );
    }

    /// Packages `zlib`, `curl` (needing zlib), `jq` and `git` (needing curl): jq needs nothing,
    /// so with room it builds beside zlib, and nothing starts before what it needs is built.
    #[test]
    fn a_package_starts_once_what_it_needs_is_built_beside_others() {
        let dir = tempfile::tempdir().unwrap();
        let events = Mutex::new(Vec::new());
        let jobs_of = Mutex::new(BTreeMap::new());
        let built = carry_on(chain_of_four(dir.path()), room(4), |package, jobs| {
            events.lock().unwrap().push(format!("start {}", package.id));
            jobs_of.lock().unwrap().insert(package.id.clone(), jobs);
            std::thread::sleep(std::time::Duration::from_millis(50));
            events.lock().unwrap().push(format!("end {}", package.id));
            Ok(())
        })
        .unwrap();
        assert_eq!(built.len(), 4);
        let events = events.into_inner().unwrap();
        let at = |event: &str| events.iter().position(|e| e == event).unwrap();
        assert!(at("start jq") < at("end zlib"), "{events:?}");
        for (needed, by) in [("zlib", "curl"), ("curl", "git")] {
            assert!(
                at(&format!("end {needed}")) < at(&format!("start {by}")),
                "{events:?}"
            );
        }
        // zlib and jq start together and share the cores.
        let jobs_of = jobs_of.into_inner().unwrap();
        assert_eq!((jobs_of["zlib"], jobs_of["jq"]), (16, 16));
    }

    #[test]
    fn only_what_is_wanted_and_its_dependencies_are_needed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("recipes")).unwrap();
        let recipe = |id: &str, deps: &str| {
            format!(
                "[[package]]\nid = \"{id}\"\nscope = \"runtime\"\nscript = \"true\"\n\
                 deps = [{deps}]\n"
            )
        };
        let text = [
            recipe("zlib", ""),
            recipe("curl", "\"zlib\""),
            recipe("jq", ""),
            recipe("git", "\"curl\", \"glibc\""),
        ]
        .concat();
        fs::write(dir.path().join("recipes/r.toml"), text).unwrap();
        let lab = Lab::new(dir.path().join("work"));
        let needed = |wanted: &[&str]| -> BTreeSet<String> {
            let found = chain::load_reached(&lab, dir.path(), &["r.toml"], wanted).unwrap();
            found.into_iter().map(|package| package.id).collect()
        };
        assert_eq!(
            needed(&["git"]),
            BTreeSet::from(["curl".into(), "git".into(), "zlib".into()])
        );
        assert_eq!(needed(&["jq"]), BTreeSet::from(["jq".into()]));
    }
}
