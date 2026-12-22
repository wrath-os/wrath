//! A wrath model lowered into actions, each keyed by what it runs with: the packages it reads by
//! their paths, and the code that lowers it. Where an action came from is kept beside it, unhashed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::building;
use crate::chain::{self, Built, names_of, recipe_files};
use crate::early;
use crate::initrd;
use crate::memo;
use crate::sandbox;
use crate::split;
use crate::store::{Lab, STORE_DIR, StorePath, hex, is_entry, with_path};
use crate::whole;

fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))[..40].to_owned()
}

/// serde_json keeps object keys sorted, so a record's text is canonical.
fn key_of(record: &Value) -> String {
    digest(record.to_string().as_bytes())
}

fn sql(error: rusqlite::Error) -> String {
    format!("sqlite: {error}")
}

/// Records, outputs and where actions came from.
pub struct Db(Connection);

impl Db {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(with_path(parent))?;
        }
        let connection = Connection::open(path).map_err(sql)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(30))
            .map_err(sql)?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 CREATE TABLE IF NOT EXISTS actions(key TEXT PRIMARY KEY, record TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS outputs(key TEXT PRIMARY KEY, output TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS parts(generation TEXT, path TEXT, entry TEXT,
                     PRIMARY KEY(generation, path));",
            )
            .map_err(sql)?;
        Ok(Self(connection))
    }
}

fn insert_pair(tx: &Transaction, statement: &str, key: &str, value: &str) -> Result<(), String> {
    tx.prepare_cached(statement)
        .and_then(|mut s| s.execute(params![key, value]))
        .map(|_| ())
        .map_err(sql)
}

fn put_action(tx: &Transaction, key: &str, record: &Value) -> Result<(), String> {
    let statement = "INSERT OR IGNORE INTO actions VALUES (?1, ?2)";
    insert_pair(tx, statement, key, &record.to_string())
}

fn put_output(tx: &Transaction, key: &str, output: &str) -> Result<(), String> {
    insert_pair(
        tx,
        "INSERT OR IGNORE INTO outputs VALUES (?1, ?2)",
        key,
        output,
    )
}

fn output_of(tx: &Transaction, key: &str) -> Result<Option<String>, String> {
    tx.prepare_cached("SELECT output FROM outputs WHERE key = ?1")
        .and_then(|mut s| s.query_row([key], |row| row.get(0)).optional())
        .map_err(sql)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Entry {
    File { mode: u32, object: String },
    Link { target: String },
}

type Entries = BTreeMap<String, Entry>;

/// A package a model can use, as the graph knows it.
pub struct PackageRef {
    pub path: StorePath,
    /// The key it was built under, or its path for the seed, which has no build.
    pub key: String,
    /// What its tool makes from what packages share, which a generation has made.
    pub indexes: Vec<chain::Index>,
    /// Its outputs a system can run, programs and libraries, which closures are found from.
    pub outputs: Vec<StorePath>,
}

impl PackageRef {
    /// Where a system finds its files: its main output, then the others it can run.
    fn places(&self) -> impl Iterator<Item = &StorePath> {
        let others = self.outputs.iter().filter(|output| **output != self.path);
        std::iter::once(&self.path).chain(others)
    }
}

pub type Packages = BTreeMap<String, PackageRef>;

struct Objects {
    dir: PathBuf,
    /// Whether they're there for longer than this run.
    kept: bool,
}

impl Objects {
    /// Keeps `bytes` under their hash.
    fn put(&self, bytes: &[u8]) -> Result<String, String> {
        let hash = digest(bytes);
        let path = self.dir.join(&hash);
        if !path.exists() {
            let written = if self.kept {
                whole::write(&path, bytes)
            } else {
                whole::draft::write(&path, bytes)
            };
            written.map_err(with_path(&path))?;
        }
        Ok(hash)
    }

    /// Whether every file in `entries` has its object here.
    fn hold(&self, entries: &Entries) -> bool {
        entries.values().all(|entry| match entry {
            Entry::File { object, .. } => self.dir.join(object).is_file(),
            Entry::Link { .. } => true,
        })
    }
}

type Run<'a> = Box<dyn Fn(&Objects) -> Result<Entries, String> + 'a>;

struct Action<'a> {
    origin: String,
    record: Value,
    run: Run<'a>,
}

/// An action's record, its key's text: `record` given `ids` by their paths, with the code that
/// lowers it and a hash of every output of `ids`, as a library can change where its package's main
/// output doesn't.
fn action_records(
    ids: &[&str],
    packages: &Packages,
    record: impl Fn(Value) -> Value,
) -> Result<Value, String> {
    let mut paths = Map::new();
    let mut outputs = String::new();
    for id in ids {
        let package = package(packages, id)?;
        paths.insert((*id).to_owned(), json!(package.path.hash()));
        for output in package.places() {
            outputs.push_str(&format!("{id} {}\n", output.hash()));
        }
    }
    let mut record = record(Value::Object(paths));
    if let Some(fields) = record.as_object_mut() {
        fields.insert("outputs_hash".to_owned(), json!(digest(outputs.as_bytes())));
        fields.insert("lowering".to_owned(), json!(lowering()));
    }
    Ok(record)
}

/// The hash of the code that turns a model into actions, and of the sandbox some of them run in, in
/// every action's key: what an action makes is decided there as much as by its inputs, so
/// changing that code reruns the actions.
fn lowering() -> &'static str {
    static LOWERING: OnceLock<String> = OnceLock::new();
    LOWERING.get_or_init(|| {
        let code = [
            include_str!("graph.rs"),
            include_str!("initrd.rs"),
            include_str!("early.rs"),
        ];
        digest(format!("{} {}", code.concat(), crate::sandbox::fixed()).as_bytes())
    })
}

fn package<'a>(packages: &'a Packages, id: &str) -> Result<&'a PackageRef, String> {
    packages
        .get(id)
        .ok_or_else(|| format!("no recipe for package `{id}`"))
}

/// `template` with `@id@` replaced by package `id`'s path, for each of `ids`.
fn fill(template: &str, ids: &[impl AsRef<str>], packages: &Packages) -> Result<String, String> {
    let mut filled = template.to_owned();
    for id in ids {
        let id = id.as_ref();
        filled = filled.replace(&format!("@{id}@"), &package(packages, id)?.path.inside());
    }
    Ok(filled)
}

/// A file from a template, where `@id@` stands for package `id`'s path.
fn text<'a>(
    origin: &str,
    path: &str,
    mode: u32,
    template: String,
    ids: &[&str],
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let record = action_records(ids, packages, |deps| {
        json!({"kind": "text", "path": path, "mode": mode,
            "template": template, "deps": deps})
    })?;
    let path = path.to_owned();
    let names: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    Ok(Action {
        origin: origin.to_owned(),
        record,
        run: Box::new(move |objects| {
            let filled = fill(&template, &names, packages)?;
            let object = objects.put(filled.as_bytes())?;
            Ok(BTreeMap::from([(
                path.clone(),
                Entry::File { mode, object },
            )]))
        }),
    })
}

/// Directories whose entries are linked whole, directories included: each compiled locale is one.
const WHOLE_ENTRIES: &[&str] = &["lib/locale"];

/// Directories merged from every package, file by file at any depth: `share`, what programs look
/// for under `XDG_DATA_DIRS`, such as fonts, icons and portals, and `lib/cups`, CUPS' filters and
/// backends by kind, from CUPS and the packages that add to it.
const MERGED_TREES: &[&str] = &["share", "lib/cups"];

/// What a merged `share` leaves out: translations and manuals, which programs find in their own
/// package, and what only builds use.
const UNMERGED: &[&str] = &[
    "locale",
    "man",
    "info",
    "doc",
    "gtk-doc",
    "aclocal",
    "pkgconfig",
];

/// The files and links under `root`, as paths relative to it, leaving out [`UNMERGED`] at the top.
fn tree_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(relative) = pending.pop() {
        let Ok(listing) = fs::read_dir(root.join(&relative)) else {
            continue;
        };
        for entry in listing.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if relative.is_empty() && UNMERGED.contains(&name.as_str()) {
                continue;
            }
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(_) => found.push(path),
                Err(_) => {}
            }
        }
    }
    found.sort();
    found
}

/// Links in `to` for every file in `dir` of `package`, at any depth for [`MERGED_TREES`], and every
/// directory where `dir` is one of [`WHOLE_ENTRIES`], leaving entries already there alone. The
/// package's library output counts too, after its main one: what its libraries refer to, such as
/// fontconfig's presets or a service's D-Bus policy, is moved there when the package is split,
/// and programs look for it where the system shares it.
fn linked(
    lab: &Lab,
    package: &PackageRef,
    dir: &str,
    to: &str,
    entries: &mut Entries,
) -> Result<(), String> {
    let merged = MERGED_TREES.contains(&dir);
    for root in package.places() {
        let source = lab.on_host(root).join(dir);
        let names = if merged {
            tree_files(&source)
        } else {
            let Ok(listing) = fs::read_dir(&source) else {
                continue;
            };
            let mut names: Vec<_> = listing
                .filter_map(Result::ok)
                // A link counts as the file it is, whether or not its target is on this host: a
                // package's link into its own library output names the store's path.
                .filter(|entry| {
                    if entry.path().is_dir() {
                        WHOLE_ENTRIES.contains(&dir)
                    } else {
                        entry.file_type().is_ok()
                    }
                })
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        for name in names {
            let target = format!("{}/{dir}/{name}", root.inside());
            let path = format!("{to}/{name}");
            match entries.get(&path) {
                None => {
                    entries.insert(path, Entry::Link { target });
                }
                // Packages merged file by file can't quietly win over each other: the same file
                // twice is fine, two different ones stop the build.
                Some(Entry::Link { target: first })
                    if merged && *first != target && !same_contents(lab, first, &target)? =>
                {
                    return Err(format!(
                        "`{path}` is in two packages with different contents: {first} and \
                         {target}"
                    ));
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// The packages whose data a system with `named` shares: those, and every package one of whose
/// programs or libraries their run-time closure reaches (decision 0021).
fn sharing<'a>(
    lab: &Lab,
    named: &[&'a str],
    packages: &'a Packages,
) -> Result<Vec<&'a str>, String> {
    // An output neither here nor in a cache, such as a main output a split left empty, which
    // nothing refers to and so nothing pushes, is nothing the system runs.
    let mut outputs = Vec::new();
    for id in named {
        outputs.extend(
            package(packages, id)?
                .outputs
                .iter()
                .filter(|o| there(lab, o)),
        );
    }
    chain::fetch_closures(lab, outputs.iter().copied())?;
    let mut reached = BTreeSet::new();
    for output in outputs {
        if !reached.contains(output) {
            reached.extend(chain::runtime_closure(lab, output)?);
        }
    }
    let sharing: Vec<&str> = packages
        .iter()
        .filter(|(id, package)| {
            named.contains(&id.as_str()) || package.outputs.iter().any(|o| reached.contains(o))
        })
        .map(|(id, _)| id.as_str())
        .collect();
    // Where only a package's library runs, nothing refers to the output with its data.
    let mut shared = Vec::new();
    for id in &sharing {
        let outputs = &package(packages, id)?.outputs;
        let lacking = outputs
            .iter()
            .filter(|output| crate::cache::lacks_shared(lab, output, UNMERGED));
        shared.extend(lacking.map(|output| (*id, output)));
    }
    bring(lab, &shared, packages)?;
    Ok(sharing)
}

/// Brings what a system reads into the store: each of `used`, a package and an output of it, with
/// what that refers to. What a system has mustn't depend on what the store had before, so an output
/// known to hold files that no cache gives is an error.
fn bring(lab: &Lab, used: &[(&str, &StorePath)], packages: &Packages) -> Result<(), String> {
    let found = used.iter().map(|(_, output)| *output);
    chain::fetch_closures(lab, found.filter(|output| there(lab, output)))?;
    for (id, output) in used {
        if !crate::cache::lacks_files(lab, output) {
            continue;
        }
        // Nothing traced it, so the caches are asked for it by its name.
        crate::cache::materialize(lab, output)?;
        if !lab.on_host(output).exists() {
            let unreachable: Vec<String> = crate::cache::asked()
                .into_iter()
                .filter_map(|(cache, down)| down.then_some(cache))
                .collect();
            return Err(not_brought(lab, id, package(packages, id)?, &unreachable));
        }
    }
    Ok(())
}

/// Says that files of `package` are nowhere to be had, and forgets its build, so the next command
/// builds it. With caches `unreachable`, one of them may still have the files, so the build stays.
fn not_brought(lab: &Lab, id: &str, package: &PackageRef, unreachable: &[String]) -> String {
    let missing = format!("the system uses files of `{id}` that aren't in the store");
    if !unreachable.is_empty() {
        return format!(
            "{missing}, and {} can't be reached; try again when it can",
            unreachable.join(", ")
        );
    }
    let key = StorePath::from_hash(&package.key);
    for moved in [true, false] {
        let _ = fs::remove_file(crate::fixup::fixed_record(lab, &key, moved));
    }
    format!("{missing} or a cache in use; `{id}` is built the next time instead")
}

/// Whether two links into the store name files with the same contents.
fn same_contents(lab: &Lab, first: &str, second: &str) -> Result<bool, String> {
    let on_host = |target: &str| match target.strip_prefix("/wrath/store/") {
        Some(rest) => lab.work.join("store").join(rest),
        None => PathBuf::from(target),
    };
    let (first, second) = (on_host(first), on_host(second));
    match (fs::read_link(&first), fs::read_link(&second)) {
        (Ok(a), Ok(b)) => Ok(a == b),
        (Err(_), Err(_)) => Ok(fs::read(&first).map_err(with_path(&first))?
            == fs::read(&second).map_err(with_path(&second))?),
        (Ok(_), Err(_)) | (Err(_), Ok(_)) => Ok(false),
    }
}

/// An action that makes links into packages. `layout` lists directories as (from, to).
fn links<'a>(
    origin: &str,
    lab: &'a Lab,
    ids: Vec<&'a str>,
    layout: &[(&str, &str)],
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let layout: Vec<(String, String)> = layout
        .iter()
        .map(|(from, to)| ((*from).to_owned(), (*to).to_owned()))
        .collect();
    let record = action_records(
        &ids,
        packages,
        |deps| json!({"kind": "links", "layout": layout, "deps": deps}),
    )?;
    Ok(Action {
        origin: origin.to_owned(),
        record,
        run: Box::new(move |_| {
            let mut entries = Entries::new();
            for id in &ids {
                for (from, to) in &layout {
                    linked(lab, package(packages, id)?, from, to, &mut entries)?;
                }
            }
            Ok(entries)
        }),
    })
}

/// What the model says a package must ship that none of `sharing` does, as what needs each and
/// the file it wanted.
fn unmet_needs(lab: &Lab, model: &Value, sharing: &[&str], packages: &Packages) -> Vec<String> {
    let shipped = |path: &str| {
        sharing.iter().any(|id| {
            packages.get(*id).is_some_and(|package| {
                package
                    .places()
                    .any(|place| lab.on_host(place).join(path).exists())
            })
        })
    };
    model["needs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(path, _)| !shipped(path))
        .flat_map(|(path, whys)| {
            whys.as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(move |why| format!("{why}, but none of the system's packages ships `{path}`"))
        })
        .collect()
}

/// The files under `from` of each of `ids` that has some, as (path under `from`, file on the
/// host), the first package's where two have one, as [`linked`] takes them.
fn index_inputs(
    lab: &Lab,
    ids: &[&str],
    packages: &Packages,
    from: &str,
) -> Vec<(String, PathBuf)> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for id in ids {
        let Some(package) = packages.get(*id) else {
            continue;
        };
        for place in package.places() {
            let root = lab.on_host(place).join(from);
            for name in tree_files(&root) {
                let file = root.join(&name);
                found.entry(name).or_insert(file);
            }
        }
    }
    found.into_iter().collect()
}

/// For each index a package declares, the files its tool makes from what `ids` have under the
/// index's `from`, such as GSettings' compiled schemas (decision 0020). An index whose `from`
/// none of them has makes nothing.
fn index_actions<'a>(
    origin: &str,
    lab: &'a Lab,
    ids: &[&'a str],
    packages: &'a Packages,
) -> Result<Vec<Action<'a>>, String> {
    let mut actions = Vec::new();
    for (tool, package) in packages {
        for index in &package.indexes {
            let from = index.from.as_str();
            if !MERGED_TREES
                .iter()
                .any(|tree| from.starts_with(&format!("{tree}/")))
            {
                return Err(format!(
                    "`{tool}` indexes `{from}`, which isn't in what packages share"
                ));
            }
            let contributors: Vec<&str> = ids
                .iter()
                .copied()
                .filter(|id| !index_inputs(lab, &[id], packages, from).is_empty())
                .collect();
            if contributors.is_empty() {
                continue;
            }
            let mut deps = vec![tool.as_str()];
            deps.extend(contributors.iter().filter(|id| **id != tool));
            let record = action_records(&deps, packages, |deps| {
                json!({"kind": "index", "from": from, "run": index.run, "deps": deps,
                       "order": contributors})
            })?;
            let key = key_of(&record);
            actions.push(Action {
                origin: origin.to_owned(),
                record,
                run: Box::new(move |objects| {
                    let inputs = index_inputs(lab, &contributors, packages, from);
                    run_index(lab, objects, &key, &package.path, &index.run, from, &inputs)
                }),
            });
        }
    }
    Ok(actions)
}

/// Runs an index's tool over a copy of its inputs under `from`, and takes what it adds there.
fn run_index(
    lab: &Lab,
    objects: &Objects,
    key: &str,
    tool: &StorePath,
    run: &str,
    from: &str,
    inputs: &[(String, PathBuf)],
) -> Result<Entries, String> {
    let dir = lab.work.join("index").join(key);
    chain::fresh(&dir)?;
    let tree = dir.join("build");
    let indexed = tree.join(from);
    for (name, file) in inputs {
        let to = indexed.join(name);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(with_path(parent))?;
        }
        whole::draft::copy(file, &to).map_err(with_path(file))?;
    }
    let mut words = run.split_whitespace();
    let program = words
        .next()
        .ok_or_else(|| format!("an index of `{from}` runs nothing"))?;
    let log = dir.join("log");
    let outcome = sandbox::run(
        lab,
        &sandbox::Step {
            name: format!("index {from}"),
            argv: std::iter::once(format!("{}/{program}", tool.inside()))
                .chain(words.map(str::to_owned))
                .collect(),
            inputs: chain::runtime_closure(lab, tool)?.into_iter().collect(),
            output: None,
            view: None,
            build_dir: tree.clone(),
            log: log.clone(),
            env: BTreeMap::new(),
            limits: sandbox::Limits::DEFAULT,
            links: Vec::new(),
            at: None,
        },
    )?;
    if outcome.status != sandbox::Status::Passed {
        let text = fs::read_to_string(&log).unwrap_or_default();
        return Err(format!("indexing `{from}` with `{run}` failed:\n{text}"));
    }
    // What the tool made: files that are new, or that it rewrote, such as a compiled file a
    // package shipped too, which then clashes with that package's link and says so.
    let copied: BTreeMap<&String, &PathBuf> =
        inputs.iter().map(|(name, file)| (name, file)).collect();
    let mut entries = Entries::new();
    for name in tree_files(&indexed) {
        let file = indexed.join(&name);
        let bytes = fs::read(&file).map_err(with_path(&file))?;
        if let Some(input) = copied.get(&name)
            && fs::read(input).map_err(with_path(input))? == bytes
        {
            continue;
        }
        let mode = fs::metadata(&file)
            .map_err(with_path(&file))?
            .permissions()
            .mode()
            & 0o777;
        entries.insert(
            format!("{from}/{name}"),
            Entry::File {
                mode,
                object: objects.put(&bytes)?,
            },
        );
    }
    chain::remove(&dir)?;
    Ok(entries)
}

/// What every system has whatever its platform, since the mechanism needs it: wrath, which
/// switches; bash and coreutils, which its scripts run; systemd, which starts everything, and
/// util-linux and kmod, which it mounts with and loads modules with; D-Bus; and grapes, the set it
/// was built from, which wrath on the machine evaluates the configuration with. The rest of a
/// base system is what the platform's modules add.
const MECHANISM_PACKAGES: &[&str] = &[
    "bash",
    "coreutils",
    "dbus",
    "grapes",
    "wrath",
    "kmod",
    "systemd",
    "util-linux",
];

/// A home of its own as [`store_tree`] takes it (0053): what the system's build makes for
/// `user` under `users/NAME`, links to their programs in `bin` and their files and units in
/// `files`, at the top of the tree. `home` is the model's entry for them in `homes`, and
/// `packages` has every package it names, which the store at `work` holds. Files are written in
/// `scratch` as they're made.
pub fn home_tree(
    work: &Path,
    scratch: &Path,
    user: &str,
    home: &Value,
    packages: &Packages,
) -> Result<(Value, Map<String, Value>), String> {
    let lab = Lab::new(work);
    let objects = Objects {
        dir: scratch.to_path_buf(),
        kept: false,
    };
    let mut skipped = Vec::new();
    let actions = home_actions(&lab, user, home, &[], &mut skipped, packages)?;
    if let Some(missing) = skipped.first() {
        return Err(format!(
            "there's no package `{missing}` to put in {user}'s home"
        ));
    }
    let root = format!("users/{user}/");
    let mut entries = Entries::new();
    for action in actions {
        for (path, entry) in (action.run)(&objects)? {
            let path = path.strip_prefix(&root).unwrap_or(&path).to_owned();
            if entries
                .get(&path)
                .is_some_and(|existing| *existing != entry)
            {
                return Err(format!(
                    "`{path}` comes from two places with different contents"
                ));
            }
            entries.insert(path, entry);
        }
    }
    let mut texts = Map::new();
    for entry in entries.values() {
        if let Entry::File { object, .. } = entry {
            let file = objects.dir.join(object);
            let text = fs::read_to_string(&file).map_err(with_path(&file))?;
            texts.insert(object.clone(), json!(text));
        }
    }
    let entries = serde_json::to_value(&entries).map_err(|e| e.to_string())?;
    Ok((entries, texts))
}

/// What makes a user's home, under `users/NAME` in the generation: links to the programs of
/// their packages in `bin`, and their files, units among them, in `files`, which wrath on the
/// machine links into the home. Packages no recipe builds join `skipped`.
fn home_actions<'a>(
    lab: &'a Lab,
    user: &str,
    home: &'a Value,
    system: &[&'a str],
    skipped: &mut Vec<String>,
    packages: &'a Packages,
) -> Result<Vec<Action<'a>>, String> {
    let mut actions = Vec::new();
    let mut ids = Vec::new();
    for value in home["packages"].as_array().into_iter().flatten() {
        let id = str_field(value, "package")?;
        if packages.contains_key(id) {
            ids.push(id);
        } else if !skipped.iter().any(|seen| seen == id) {
            skipped.push(id.to_owned());
        }
    }
    let root = format!("users/{user}");
    if !ids.is_empty() {
        let bin = format!("{root}/bin");
        let pairs = [("bin", bin.as_str()), ("sbin", bin.as_str())];
        let origin = format!("users.{user}.packages");
        actions.push(links(&origin, lab, ids.clone(), &pairs, packages)?);
    }
    let origin = format!("users.{user}.files");
    for (path, file) in home["files"].as_object().into_iter().flatten() {
        let relative = path
            .strip_prefix("~/")
            .ok_or_else(|| format!("{user}'s file `{path}` isn't in their home"))?;
        let mode = file["mode"].as_u64().unwrap_or(0o644) as u32;
        let content = str_field(&file["text"], "file's text")?.to_owned();
        let at = format!("{root}/files/{relative}");
        actions.push(text(&origin, &at, mode, content, &[], packages)?);
    }
    // A user's units find the user's programs first, then the system's.
    let unit_ids: Vec<&str> = ids.iter().chain(system).copied().collect();
    let units = format!("{root}/files/{USER_UNITS}");
    for (name, unit) in home["units"].as_object().into_iter().flatten() {
        actions.push(unit_action(
            lab,
            name,
            unit,
            unit_ids.clone(),
            packages,
            &units,
        )?);
    }
    Ok(actions)
}

/// Where a user's units go, in their home.
const USER_UNITS: &str = ".config/systemd/user";

/// Where the system's units go.
const SYSTEM_UNITS: &str = "etc/systemd/system";
/// Where each user's service manager finds units the system adds.
const SYSTEM_USER_UNITS: &str = "etc/systemd/user";

/// The units of one kind of service manager: the model field enabling them, where packages keep
/// them, where the system adds them, and the packages whose units that manager finds already.
struct UnitKind {
    enabled: &'static str,
    packaged: &'static str,
    added: &'static str,
    found: &'static [&'static str],
}

const UNIT_KINDS: [UnitKind; 2] = [
    UnitKind {
        enabled: "enabled",
        packaged: "lib/systemd/system",
        added: SYSTEM_UNITS,
        found: &["systemd", "dbus"],
    },
    UnitKind {
        enabled: "enabled_user",
        packaged: "lib/systemd/user",
        added: SYSTEM_USER_UNITS,
        found: &["systemd"],
    },
];

fn system_layout() -> Vec<(&'static str, &'static str)> {
    vec![
        ("lib/sysusers.d", "etc/sysusers.d"),
        ("lib/tmpfiles.d", "etc/tmpfiles.d"),
        ("lib/sysctl.d", "etc/sysctl.d"),
        ("lib/binfmt.d", "etc/binfmt.d"),
        ("lib/modules-load.d", "etc/modules-load.d"),
        ("lib/udev/rules.d", "etc/udev/rules.d"),
        ("lib/udev/hwdb.d", "etc/udev/hwdb.d"),
        (
            "lib/systemd/system-generators",
            "etc/systemd/system-generators",
        ),
        ("share/dbus-1/system.d", "etc/dbus-1/system.d"),
        // What services such as rtkit let polkit decide, and rules they come with.
        ("share/polkit-1/actions", "etc/polkit-1/actions"),
        ("share/polkit-1/rules.d", "etc/polkit-1/rules.d"),
        // The TPM's NV indexes that systemd measures the machine and logins into.
        ("lib/nvpcr", "etc/nvpcr"),
        // PKCS#11 modules, such as GNOME Keyring's, which p11-kit loads.
        ("share/p11-kit/modules", "etc/pkcs11/modules"),
    ]
}

/// `etc/...` for a file under `/etc`, otherwise `files/...`, which a tmpfiles rule links in.
fn installed_at(path: &str) -> String {
    match path.strip_prefix("/etc/") {
        Some(rest) => format!("etc/{rest}"),
        None => format!("files{path}"),
    }
}

fn str_field<'a>(value: &'a Value, what: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("the model's {what} isn't text"))
}

/// The packages with firmware for the kernel that the model names.
fn firmware_ids(model: &Value) -> impl Iterator<Item = &str> {
    model["base"]["kernel"]["firmware"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// The firmware of each of `ids`, linked into one directory, `firmware`, for the kernel to load.
fn firmware_links<'a>(
    lab: &'a Lab,
    ids: Vec<&'a str>,
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let record = action_records(
        &ids,
        packages,
        |deps| json!({"kind": "firmware", "deps": deps}),
    )?;
    Ok(Action {
        origin: "hardware.firmware".to_owned(),
        record,
        run: Box::new(move |_| {
            let mut entries = Entries::new();
            for id in &ids {
                let path = &package(packages, id)?.path;
                let dir = lab.on_host(path).join("lib/firmware");
                let mut names: Vec<String> = fs::read_dir(&dir)
                    .map_err(with_path(&dir))?
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                for name in names {
                    let target = format!("{}/lib/firmware/{name}", path.inside());
                    entries
                        .entry(format!("firmware/{name}"))
                        .or_insert(Entry::Link { target });
                }
            }
            Ok(entries)
        }),
    })
}

/// The kernel's options for the system's boot entries, as the base module worked them out.
fn kernel_params(model: &Value) -> Result<String, String> {
    let params = model["base"]["boot"]["kernel_params"]
        .as_array()
        .into_iter()
        .flatten();
    let params: Vec<&str> = params
        .map(|param| str_field(param, "kernel option"))
        .collect::<Result<_, _>>()?;
    Ok(params.join(" ") + "\n")
}

/// tmpfiles rules that make each user's home, owned by them, when it doesn't exist.
fn homes(model: &Value) -> Result<String, String> {
    let mut rules = String::new();
    for (name, user) in model["base"]["users"].as_object().into_iter().flatten() {
        let home = str_field(&user["home"], "user's home")?;
        rules.push_str(&format!("d {home} 0700 {name} users -\n"));
    }
    Ok(rules)
}

fn render_unit(sections: &Value, packages: &[(PathBuf, String)]) -> Result<String, String> {
    let mut out = String::new();
    for section in sections.as_array().ok_or("a unit has no sections")? {
        out.push_str(&format!("[{}]\n", str_field(&section["name"], "section")?));
        for entry in section["entries"]
            .as_array()
            .ok_or("a section has no entries")?
        {
            let key = str_field(&entry[0], "key")?;
            let mut value = str_field(&entry[1], "value")?.to_owned();
            if key.starts_with("Exec") {
                // A command may start with prefixes such as `-` (failure is fine).
                let command = value.trim_start_matches(['-', '@', ':', '+', '!']);
                let (prefixes, command) = value.split_at(value.len() - command.len());
                let program = command.split(' ').next().unwrap_or("");
                // A program given by its path is used as it is. systemd looks for one given by
                // name only in its own fixed path, which has nothing of ours.
                if !program.is_empty() && !program.contains('/') {
                    let (_, inside) = packages
                        .iter()
                        .find(|(host, _)| host.join("bin").join(program).exists())
                        .ok_or_else(|| {
                            format!(
                                "`{key}` runs `{program}`, which none of the packages has\n\
                                 help: add a package with it to `packages`, or give its path"
                            )
                        })?;
                    value = format!("{prefixes}{inside}/bin/{command}");
                }
            }
            out.push_str(&format!("{key}={value}\n"));
        }
        out.push('\n');
    }
    Ok(out)
}

fn unit_action<'a>(
    lab: &'a Lab,
    name: &str,
    unit: &'a Value,
    ids: Vec<&'a str>,
    packages: &'a Packages,
    dir: &str,
) -> Result<Action<'a>, String> {
    let sections = &unit["sections"];
    let record = action_records(&ids, packages, |deps| {
        json!({
            "kind": "unit", "name": name, "dir": dir, "sections": sections, "deps": deps,
        })
    })?;
    let name = name.to_owned();
    let dir = dir.to_owned();
    Ok(Action {
        origin: format!("units.{name}"),
        record,
        run: Box::new(move |objects| {
            let mut found = Vec::new();
            for id in &ids {
                let path = &package(packages, id)?.path;
                found.push((lab.on_host(path), path.inside()));
            }
            let rendered = render_unit(sections, &found)?;
            let mut entries = BTreeMap::from([(
                format!("{dir}/{name}"),
                Entry::File {
                    mode: 0o644,
                    object: objects.put(rendered.as_bytes())?,
                },
            )]);
            for section in sections.as_array().into_iter().flatten() {
                if section["name"] != "Install" {
                    continue;
                }
                for entry in section["entries"].as_array().into_iter().flatten() {
                    if entry[0] == "WantedBy" {
                        let target = str_field(&entry[1], "target")?;
                        entries.insert(
                            format!("{dir}/{target}.wants/{name}"),
                            Entry::Link {
                                target: format!("../{name}"),
                            },
                        );
                    }
                }
            }
            Ok(entries)
        }),
    })
}

const INIT: &str = include_str!("../system/init");
const INITRD_ROOT: &str = include_str!("../system/initrd-root");

/// What runs before the initrd's shell on a machine whose TPM unlocks its disks.
const INITRD_RESCUE: &str = include_str!("../system/initrd-rescue");

/// Users' homes put in place at boot: their directories, what's kept of them and their files,
/// once /home is mounted, which may be a filesystem of its own, and before anyone logs in. The
/// first program does the rest before systemd starts, too early for /home.
const HOMES_UNIT: &str = "[Unit]\nDescription=Put users' homes in place\n\
    DefaultDependencies=no\nRequiresMountsFor=/home\nAfter=local-fs.target\n\
    Before=systemd-user-sessions.service shutdown.target\nConflicts=shutdown.target\n\n\
    [Service]\nType=oneshot\nRemainAfterExit=yes\n\
    ExecStart=/run/system-booted/bin/wrath activate --mode homes /run/system-booted\n";

/// What the first program sets up before systemd starts, set up again after a soft reboot, which
/// stops every unit, takes down the filesystems it made under /run/wrath and starts systemd again
/// without it. A boot that ran the first program has the wrappers' filesystem, so it skips this.
const SOFT_REBOOT_UNIT: &str = "[Unit]\nDescription=Set up again what boot sets up before systemd\n\
    DefaultDependencies=no\nConditionPathIsMountPoint=!/run/wrath/wrappers\nAfter=local-fs.target\n\
    Before=sysinit.target wrath-homes.service shutdown.target\nConflicts=shutdown.target\n\n\
    [Service]\nType=oneshot\nRemainAfterExit=yes\n\
    ExecStart=/run/system/bin/wrath activate --mode soft-reboot /run/system\n";
const SWITCH_TO: &str = include_str!("../system/switch-to-configuration");

/// The label of the file system a system's root is on.
pub const ROOT_LABEL: &str = "wrath-root";

/// What a generation keeps of its model, so wrath on the machine knows what it runs: wrath's
/// canonical text of it, and that text's hash.
pub struct Kept {
    pub text: String,
    pub hash: String,
    /// Each secret's encrypted file, by name, read from the configuration. Only the machine can
    /// decrypt them, so they go in the generation as they are.
    pub secrets: BTreeMap<String, Vec<u8>>,
    /// The configuration it came from, by each file's path in it, kept in `config/` so commands
    /// that only read work from what the machine runs.
    pub configuration: BTreeMap<String, Vec<u8>>,
    /// The system the machine's base partition boots, as a path in the store, which the
    /// generation links as `base` so it carries it wherever it goes.
    pub base: Option<String>,
}

#[cfg(test)]
impl Kept {
    /// For a test model that didn't come from wrath.
    pub fn plain(model: &Value) -> Self {
        let text = format!("{model}\n");
        Self {
            hash: digest(text.as_bytes()),
            text,
            secrets: BTreeMap::new(),
            configuration: BTreeMap::new(),
            base: None,
        }
    }
}

/// Where a generation keeps a secret's encrypted file, by the secret's name.
const SECRET_FILES: &str = "secrets";

/// What a generation says to fill in on the machine: each file's parts, by its name there.
const TEMPLATES_SPEC: &str = "templates.json";

/// Where activation fills in files with secrets or machine values.
pub const FILLED: &str = "/run/wrath/templates";

/// A filled-in file's name in [`FILLED`], from its path.
fn filled_name(path: &str) -> String {
    path.trim_start_matches('/').replace('/', "_")
}

/// Whether `model` has secrets, which need `age` on the machine.
fn has_secrets(model: &Value) -> bool {
    model["secrets"]
        .as_object()
        .is_some_and(|all| !all.is_empty())
}

/// A secret's or filled-in file's owner, as `owner` or `owner:group`, and its mode in octal.
fn owner_and_mode(entry: &Value) -> (String, String) {
    let owner = entry["owner"].as_str().unwrap_or("root");
    let owner = match entry["group"].as_str() {
        Some(group) => format!("{owner}:{group}"),
        None => owner.to_owned(),
    };
    let mode = entry["mode"].as_u64().unwrap_or(0o400);
    (owner, format!("{mode:04o}"))
}

/// What wrath on the machine reads at every boot and switch: files under /etc with a mode of
/// their own, which are copied instead of linked, the homes whose files it links, and the work it
/// does itself: secrets to decrypt, with what and with which keys, files to fill in with them or
/// with the machine's values, and whether the hostname is one of those.
fn activation(model: &Value) -> String {
    let homes: Vec<Value> = model["homes"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, home)| {
            let has = |key: &str| home[key].as_object().is_some_and(|all| !all.is_empty());
            has("files") || has("units")
        })
        .map(|(name, _)| {
            let user = &model["base"]["users"][name];
            json!({"name": name, "group": user["group"], "home": user["home"]})
        })
        .collect();
    let mut modes = Map::new();
    for (path, file) in model["files"].as_object().into_iter().flatten() {
        let mode = file["mode"].as_u64().unwrap_or(0o644);
        if let Some(inside) = path.strip_prefix("/etc/")
            && mode != 0o644
        {
            modes.insert(inside.to_owned(), json!(format!("{mode:04o}")));
        }
    }
    let mut secrets = Map::new();
    for (name, secret) in model["secrets"].as_object().into_iter().flatten() {
        let (owner, mode) = owner_and_mode(secret);
        secrets.insert(
            name.clone(),
            json!({
                "source": format!("{SECRET_FILES}/{name}.age"),
                "owner": owner,
                "mode": mode,
                "link": secret["link"].as_str().unwrap_or(""),
                "machine": secret["machine"].as_str().unwrap_or(""),
            }),
        );
    }
    let templates: Vec<Value> = model["templates"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(path, template)| {
            let (owner, mode) = owner_and_mode(template);
            json!({"name": filled_name(path), "owner": owner, "mode": mode})
        })
        .collect();
    json!({
        "etc_modes": modes,
        "bash": "@bash@/bin/bash",
        "age": if has_secrets(model) { "@age@/bin/age" } else { "" },
        "identities": model["base"]["secrets"]["identities"].as_array().cloned().unwrap_or_default(),
        "secrets": secrets,
        "templates": templates,
        "templates_spec": TEMPLATES_SPEC,
        "hostname_filled": model["templates"].get("/etc/hostname").is_some(),
        "secure_boot": model["base"]["boot"]["secure_boot"].as_bool().unwrap_or(false),
        "homes": homes,
    })
    .to_string()
}

/// The encrypted secrets, as they are, and the parts of every file the machine fills in, with each
/// such file under /etc linked to where activation fills it in.
fn runtime_files<'a>(
    model: &Value,
    secrets: BTreeMap<String, Vec<u8>>,
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let spec: Map<String, Value> = model["templates"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(path, template)| (filled_name(path), template["parts"].clone()))
        .collect();
    let links: Vec<(String, String)> = model["templates"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(path, _)| {
            let inside = path.strip_prefix('/')?;
            inside
                .starts_with("etc/")
                .then(|| (inside.to_owned(), format!("{FILLED}/{}", filled_name(path))))
        })
        .collect();
    let hashes: Map<String, Value> = secrets
        .iter()
        .map(|(name, bytes)| (name.clone(), json!(digest(bytes))))
        .collect();
    let spec = Value::Object(spec);
    let record = action_records(&[], packages, |deps| {
        json!({"kind": "runtime-files", "secrets": hashes, "templates": spec,
            "links": links, "deps": deps})
    })?;
    Ok(Action {
        origin: "secrets".to_owned(),
        record,
        run: Box::new(move |objects| {
            let mut entries = Entries::new();
            for (name, bytes) in &secrets {
                let object = objects.put(bytes)?;
                let path = format!("{SECRET_FILES}/{name}.age");
                entries.insert(
                    path,
                    Entry::File {
                        mode: 0o444,
                        object,
                    },
                );
            }
            let text = serde_json::to_string_pretty(&spec).map_err(|e| e.to_string())?;
            let object = objects.put(text.as_bytes())?;
            entries.insert(
                TEMPLATES_SPEC.to_owned(),
                Entry::File {
                    mode: 0o444,
                    object,
                },
            );
            for (path, target) in &links {
                entries.insert(
                    path.clone(),
                    Entry::Link {
                        target: target.clone(),
                    },
                );
            }
            Ok(entries)
        }),
    })
}

/// Where a generation keeps the configuration it came from.
pub const CONFIGURATION: &str = "config";

/// The configuration's files in [`CONFIGURATION`], each at its path there. Only root may read
/// them: a file only its owner reads can be made from any part of the configuration, more than
/// hiding finds. One the configuration read from beside it, as `../shared.toml`, has no place
/// inside and is left out.
fn configuration_files<'a>(
    files: BTreeMap<String, Vec<u8>>,
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let files: BTreeMap<String, Vec<u8>> = files
        .into_iter()
        .filter(|(path, _)| {
            Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        })
        .collect();
    let hashes: Map<String, Value> = files
        .iter()
        .map(|(path, bytes)| (path.clone(), json!(digest(bytes))))
        .collect();
    let record = action_records(
        &[],
        packages,
        |deps| json!({"kind": "configuration", "files": hashes, "deps": deps}),
    )?;
    Ok(Action {
        origin: "configuration".to_owned(),
        record,
        run: Box::new(move |objects| {
            let mut entries = Entries::new();
            for (path, bytes) in &files {
                let object = objects.put(bytes)?;
                let file = Entry::File {
                    mode: 0o400,
                    object,
                };
                entries.insert(format!("{CONFIGURATION}/{path}"), file);
            }
            Ok(entries)
        }),
    })
}

/// Turns a model into actions. Every package it names must have a recipe.
fn lower<'a>(
    lab: &'a Lab,
    model: &'a Value,
    kept: &Kept,
    packages: &'a Packages,
) -> Result<Lowered<'a>, String> {
    let (named, mut skipped) = model_packages(model, |id| packages.contains_key(id))?;
    // The kernel, its firmware and microcode are packages too, named where the kernel is set up.
    let kernel = &model["base"]["kernel"];
    let mut missing = |name: &str| {
        if !skipped.iter().any(|seen| seen == name) {
            skipped.push(name.to_owned());
        }
    };
    // There's one kernel recipe so far.
    if let Some(other) = kernel["package"].as_str().filter(|name| *name != "linux") {
        missing(other);
    }
    let mut firmware = Vec::new();
    for name in firmware_ids(model) {
        if packages.contains_key(name) {
            firmware.push(name);
        } else {
            missing(name);
        }
    }
    if let Some(name) = kernel["microcode"]["package"].as_str()
        && !packages.contains_key(name)
    {
        missing(name);
    }
    for name in kernel["module_packages"].as_array().into_iter().flatten() {
        if let Some(name) = name.as_str().filter(|id| !packages.contains_key(*id)) {
            missing(name);
        }
    }
    let everything: Vec<&'a str> = {
        let mut all: BTreeSet<&'a str> = MECHANISM_PACKAGES.iter().copied().collect();
        all.extend(named.iter().copied());
        all.into_iter().collect()
    };

    let sharing = sharing(lab, &everything, packages)?;
    let unmet = unmet_needs(lab, model, &sharing, packages);

    let base = "base";
    // Packages whose units, udev rules, D-Bus services and the like join the system, not only
    // their programs: systemd and dbus, then those the model names.
    let mut services: Vec<&'a str> = vec!["systemd", "dbus"];
    for value in model["service_packages"].as_array().into_iter().flatten() {
        if let Some(name) = value.as_str()
            && packages.contains_key(name)
            && !services.contains(&name)
        {
            services.push(name);
        }
    }
    // The buses' service directories, system and session, of every service package, and of its
    // library output when splitting it moved them there.
    let service_dirs = |dir: &str| -> String {
        let mut text = String::new();
        for id in &services {
            text.push_str(&format!(
                "<servicedir>@{id}@/share/dbus-1/{dir}</servicedir>"
            ));
            let Some(package) = packages.get(*id) else {
                continue;
            };
            for output in package.places().skip(1) {
                if lab.on_host(output).join("share/dbus-1").join(dir).is_dir() {
                    let path = output.inside();
                    text.push_str(&format!(
                        "<servicedir>{path}/share/dbus-1/{dir}</servicedir>"
                    ));
                }
            }
        }
        text
    };
    let (system_services, session_services) =
        (service_dirs("system-services"), service_dirs("services"));
    let hostname = str_field(&model["base"]["system"]["hostname"], "hostname")?;
    let mut actions = Vec::new();
    // What a system calls itself, unless its modules say, as wrath's `base-system` does.
    if model["files"].get("/etc/os-release").is_none() {
        actions.push(text(
            base,
            "etc/os-release",
            0o644,
            "NAME=wrath\nID=wrath\nPRETTY_NAME=wrath\n".into(),
            &[],
            packages,
        )?);
    }
    actions.extend([
        text(
            "base.users",
            "etc/tmpfiles.d/wrath-homes.conf",
            0o644,
            homes(model)?,
            &[],
            packages,
        )?,
        text(
            "base.users",
            "etc/systemd/system/wrath-homes.service",
            0o644,
            HOMES_UNIT.to_owned(),
            &[],
            packages,
        )?,
        text(
            base,
            "etc/systemd/system/wrath-soft-reboot.service",
            0o644,
            SOFT_REBOOT_UNIT.to_owned(),
            &[],
            packages,
        )?,
        text(
            base,
            "etc/dbus-1/system.d/services.conf",
            0o644,
            format!("<busconfig>{system_services}</busconfig>\n"),
            &services,
            packages,
        )?,
        text(
            base,
            "etc/dbus-1/session.d/services.conf",
            0o644,
            format!("<busconfig>{session_services}</busconfig>\n"),
            &services,
            packages,
        )?,
        text(
            base,
            "etc/systemd/system.conf",
            0o644,
            "[Manager]\nDefaultEnvironment=PATH=/run/wrath/wrappers/bin:/run/system/bin\n".into(),
            &[],
            packages,
        )?,
        text(
            base,
            "init",
            0o755,
            INIT.into(),
            &["bash", "coreutils"],
            packages,
        )?,
        text(
            base,
            "bin/switch-to-configuration",
            0o755,
            SWITCH_TO.into(),
            &["bash", "coreutils"],
            packages,
        )?,
        text(
            "model",
            "etc/wrath/model.json",
            0o644,
            kept.text.clone(),
            &[],
            packages,
        )?,
        text(
            "model",
            "etc/wrath/model-hash",
            0o644,
            kept.hash.clone(),
            &[],
            packages,
        )?,
        text(
            "files",
            "activation.json",
            0o644,
            activation(model),
            if has_secrets(model) {
                &["bash", "age"]
            } else {
                &["bash"]
            },
            packages,
        )?,
        text(
            "base.boot",
            "kernel-params",
            0o644,
            kernel_params(model)?,
            &[],
            packages,
        )?,
        links(
            "packages",
            lab,
            everything.clone(),
            &[
                ("bin", "bin"),
                // Some packages put programs for root in sbin, which is on the path all the same.
                ("sbin", "bin"),
                ("lib/security", "lib/security"),
                // NSS modules, which glibc looks for there when its own search finds none.
                ("lib/nss", "lib/nss"),
                // Compiled locales, which LOCPATH names.
                ("lib/locale", "lib/locale"),
                // GLib's modules, such as dconf's settings, which GIO_EXTRA_MODULES names.
                ("lib/gio/modules", "lib/gio/modules"),
                // CUPS' filters, backends and drivers, which its ServerBin names.
                ("lib/cups", "lib/cups"),
                // Video drivers, such as Mesa's for VA-API, which libva looks for there.
                ("lib/dri", "lib/dri"),
                // Network plugins, which container runtimes are told to look for there.
                ("libexec/cni", "libexec/cni"),
            ],
            packages,
        )?,
        links(base, lab, services.clone(), &system_layout(), packages)?,
        // systemd finds its own units; the others' join the system's.
        links(
            "services",
            lab,
            services[1..].to_vec(),
            &[
                ("lib/systemd/system", SYSTEM_UNITS),
                ("lib/systemd/user", SYSTEM_USER_UNITS),
            ],
            packages,
        )?,
        fixed_links(packages)?,
        localtime(
            model["base"]["system"]["timezone"]
                .as_str()
                .unwrap_or("UTC"),
            packages,
        )?,
    ]);
    actions.push(grapes_link(packages)?);
    if let Some(base) = &kept.base {
        actions.push(base_link(base, packages)?);
    }
    // How many times the boot loader tries this generation, which its entry is named with.
    if let Some(tries) = model["base"]["boot"]["tries"].as_u64() {
        actions.push(text(
            "base.boot",
            "boot-tries",
            0o644,
            format!("{tries}\n"),
            &[],
            packages,
        )?);
    }
    // A hostname filled in from the machine's name is one of the files the machine fills in.
    if !hostname.is_empty() {
        actions.push(text(
            base,
            "etc/hostname",
            0o644,
            format!("{hostname}\n"),
            &[],
            packages,
        )?);
    }
    if has_secrets(model)
        || model["templates"]
            .as_object()
            .is_some_and(|all| !all.is_empty())
    {
        actions.push(runtime_files(model, kept.secrets.clone(), packages)?);
    }
    if !kept.configuration.is_empty() {
        actions.push(configuration_files(kept.configuration.clone(), packages)?);
    }

    let disks = early::disks(&model["base"]["storage"]);
    for (path, contents) in [("etc/fstab", disks.fstab), ("etc/crypttab", disks.crypttab)] {
        if !contents.is_empty() {
            actions.push(text("base.storage", path, 0o644, contents, &[], packages)?);
        }
    }
    // What the initrd takes from the machine, as credentials the boot loader passes it: each
    // credential's name and the file it's made from.
    if disks.ssh.is_some() {
        actions.push(text(
            "base.storage",
            "initrd-credentials",
            0o644,
            format!("{INITRD_SSH_CREDENTIAL} {INITRD_SSH_KEY}\n"),
            &[],
            packages,
        )?);
    }
    let mut outside = String::new();
    for (path, file) in model["files"].as_object().ok_or("the model has no files")? {
        let at = installed_at(path);
        if at.starts_with("files/") {
            outside.push_str(&format!("L+ {path} - - - - /run/system/{at}\n"));
        }
        let mode = u32::try_from(file["mode"].as_u64().unwrap_or(0o644)).unwrap_or(0o644);
        actions.push(text(
            &format!("files.{path}"),
            &at,
            mode,
            str_field(&file["text"], "file text")?.to_owned(),
            &[],
            packages,
        )?);
    }
    actions.push(text(
        "files",
        "etc/tmpfiles.d/wrath-files.conf",
        0o644,
        outside,
        &[],
        packages,
    )?);
    for (name, unit) in model["units"].as_object().ok_or("the model has no units")? {
        actions.push(unit_action(
            lab,
            name,
            unit,
            named.clone(),
            packages,
            SYSTEM_UNITS,
        )?);
    }
    actions.extend(command_actions(model, packages, &mut missing)?);
    for (user, home) in model["homes"].as_object().into_iter().flatten() {
        actions.extend(home_actions(
            lab,
            user,
            home,
            &named,
            &mut skipped,
            packages,
        )?);
    }
    let (enabled, unfound) = enabled_units(lab, model, &everything, packages)?;
    actions.push(enabled);
    actions.push(boot_files(lab, model, packages)?);
    if !firmware.is_empty() {
        actions.push(firmware_links(lab, firmware, packages)?);
    }
    let foreign: Vec<&str> = model["base"]["foreign"]["libraries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut used: Vec<(&str, &StorePath)> = Vec::new();
    if !foreign.is_empty() {
        for id in &foreign {
            for output in package(packages, id)?.places() {
                if crate::cache::has_dir(lab, output, "lib")? {
                    used.push((id, output));
                }
            }
        }
        actions.push(foreign_files(lab, foreign, packages)?);
    }
    used.extend(
        packages_used(&actions, packages)
            .into_iter()
            .map(|(id, package)| (id, &package.path)),
    );
    bring(lab, &used, packages)?;
    // After those, as what's only shared may lack an output with nothing to share.
    actions.extend(index_actions("packages", lab, &sharing, packages)?);
    let share = [("share", "share")];
    actions.push(links("packages", lab, sharing, &share, packages)?);
    let keys = built_from(&actions, packages);
    actions.push(text("model", PACKAGE_KEYS, 0o644, keys, &[], packages)?);
    Ok(Lowered {
        actions,
        skipped,
        unfound,
        unmet,
    })
}

/// Links that pull in the model's enabled units, the system's and users': into each target it
/// names, or into those its `[Install]` section names when it names none. Also returns the units
/// no package has.
fn enabled_units<'a>(
    lab: &'a Lab,
    model: &'a Value,
    present: &[&'a str],
    packages: &'a Packages,
) -> Result<(Action<'a>, Vec<String>), String> {
    // systemd's and dbus's own units first, then those of every other package the system has.
    let first = ["systemd", "dbus"];
    let mut ids: Vec<&'a str> = first.to_vec();
    ids.extend(present.iter().filter(|id| !first.contains(id)));
    let mut links = BTreeMap::new();
    let mut missing = Vec::new();
    for kind in &UNIT_KINDS {
        for (unit, targets) in model[kind.enabled].as_object().into_iter().flatten() {
            // An instance such as `scrub@tank.timer` is its template, `scrub@.timer`, by another
            // name.
            let file = format!("{}/{}", kind.packaged, template_of(unit));
            let found = ids.iter().find_map(|id| {
                let path = &packages.get(*id)?.path;
                let host = lab.on_host(path).join(&file);
                host.is_file()
                    .then(|| (*id, host, format!("{}/{file}", path.inside())))
            });
            let Some((id, host, inside)) = found else {
                missing.push(unit.clone());
                continue;
            };
            let mut wanted: Vec<String> = targets
                .as_array()
                .into_iter()
                .flatten()
                .map(|target| str_field(target, "target").map(str::to_owned))
                .collect::<Result<_, _>>()?;
            if wanted.is_empty() {
                let text = fs::read_to_string(&host).map_err(with_path(&host))?;
                wanted = installed_into(&text);
            }
            for target in wanted {
                links.insert(
                    format!("{}/{target}.wants/{unit}", kind.added),
                    inside.clone(),
                );
            }
            // systemd finds a wanted unit by its name on its search path, which may have the
            // package's units already.
            if !kind.found.contains(&id) {
                links.insert(format!("{}/{unit}", kind.added), inside);
            }
        }
    }
    let record = action_records(
        &ids,
        packages,
        |deps| json!({"kind": "enabled", "links": links, "deps": deps}),
    )?;
    let action = Action {
        origin: "enabled".to_owned(),
        record,
        run: Box::new(move |_| {
            Ok(links
                .iter()
                .map(|(path, target)| {
                    (
                        path.clone(),
                        Entry::Link {
                            target: target.clone(),
                        },
                    )
                })
                .collect())
        }),
    };
    Ok((action, missing))
}

/// The unit file `unit` comes from: itself, or the template of an instance.
fn template_of(unit: &str) -> String {
    match (unit.split_once('@'), unit.rsplit_once('.')) {
        (Some((name, _)), Some((_, kind))) => format!("{name}@.{kind}"),
        _ => unit.to_owned(),
    }
}

/// The targets a unit's `[Install]` section adds it to.
fn installed_into(unit: &str) -> Vec<String> {
    let mut section = "";
    let mut targets = Vec::new();
    for line in unit.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
        } else if section == "[Install]"
            && let Some(names) = line.strip_prefix("WantedBy=")
        {
            // Only plain names: `/` or `..` would link from outside the target's directory.
            targets.extend(
                names
                    .split_whitespace()
                    .filter(|name| !name.contains('/') && !name.starts_with('.'))
                    .map(str::to_owned),
            );
        }
    }
    targets
}

/// Where a generation says what it was built from: the key each package it uses was built under,
/// by package. A plan compares them with the keys today's recipes and wrath work out to say what a
/// newer wrath rebuilds, whether its recipes changed or how it builds did.
pub const PACKAGE_KEYS: &str = "etc/wrath/packages.json";

/// The packages `actions` use, by their ids.
fn packages_used<'a>(
    actions: &[Action<'_>],
    packages: &'a Packages,
) -> BTreeMap<&'a str, &'a PackageRef> {
    actions
        .iter()
        .filter_map(|action| action.record["deps"].as_object())
        .flat_map(Map::keys)
        .filter_map(|id| packages.get_key_value(id))
        .map(|(id, package)| (id.as_str(), package))
        .collect()
}

/// The packages `actions` use, with their keys, as [`PACKAGE_KEYS`] holds them.
fn built_from(actions: &[Action<'_>], packages: &Packages) -> String {
    let used: BTreeMap<&str, &str> = packages_used(actions, packages)
        .into_iter()
        .map(|(id, package)| (id, package.key.as_str()))
        .collect();
    let mut text = serde_json::to_string_pretty(&used).expect("a map of strings serializes");
    text.push('\n');
    text
}

/// A model's actions, the packages it names that no recipe builds, and the units it enables that
/// no package it has provides.
struct Lowered<'a> {
    actions: Vec<Action<'a>>,
    skipped: Vec<String>,
    unfound: Vec<String>,
    /// What modules say a package must ship that none the system has does, each with why.
    unmet: Vec<String>,
}

/// Where the system keeps the commands modules add, and what `wrath` reads to find them.
pub const COMMANDS_DIR: &str = "etc/wrath/commands";
pub const COMMANDS: &str = "etc/wrath/commands.json";

/// The commands modules add: each one's program and input, and [`COMMANDS`], which lists them with
/// the `PATH` each runs with, of only the packages it uses.
fn command_actions<'a>(
    model: &Value,
    packages: &'a Packages,
    missing: &mut impl FnMut(&str),
) -> Result<Vec<Action<'a>>, String> {
    let mut actions = Vec::new();
    let mut listed = Map::new();
    let mut ids = BTreeSet::new();
    for (name, command) in model["commands"].as_object().into_iter().flatten() {
        let origin = format!("commands.{name}");
        let file = format!("{COMMANDS_DIR}/{}", name.replace(' ', "-"));
        let input = format!("{file}.json");
        let program = str_field(&command["text"], "command's program")?;
        actions.push(text(
            &origin,
            &file,
            0o755,
            program.to_owned(),
            &[],
            packages,
        )?);
        actions.push(text(
            &origin,
            &input,
            0o644,
            format!("{}\n", command["input"]),
            &[],
            packages,
        )?);
        let mut path = Vec::new();
        for id in command["uses"].as_array().into_iter().flatten() {
            let id = str_field(id, "package")?;
            match packages.get_key_value(id) {
                Some((id, _)) => {
                    path.push(format!("@{id}@/bin"));
                    ids.insert(id.as_str());
                }
                None => missing(id),
            }
        }
        listed.insert(
            name.clone(),
            json!({
                "module": command["module"], "doc": command["doc"], "root": command["root"],
                "operation": command["operation"], "run": file, "input": input,
                "path": path.join(":"),
            }),
        );
    }
    if !listed.is_empty() {
        let ids: Vec<&str> = ids.into_iter().collect();
        let list = format!("{}\n", Value::Object(listed));
        actions.push(text("commands", COMMANDS, 0o644, list, &ids, packages)?);
    }
    Ok(actions)
}

/// The recipes for the model's packages, and the names no recipe builds, each once.
fn model_packages(
    model: &Value,
    known: impl Fn(&str) -> bool,
) -> Result<(Vec<&str>, Vec<String>), String> {
    let (mut named, mut skipped) = (Vec::new(), Vec::new());
    let listed = ["packages", "service_packages"]
        .into_iter()
        .flat_map(|key| model[key].as_array().into_iter().flatten());
    for value in listed {
        let name = str_field(value, "package")?;
        if known(name) {
            if !named.contains(&name) {
                named.push(name);
            }
        } else if !skipped.iter().any(|seen| seen == name) {
            skipped.push(name.to_owned());
        }
    }
    Ok((named, skipped))
}

/// The programs the initrd runs, all of each package's: its init and the tools for the disks.
const INITRD_PACKAGES: [&str; 9] = [
    "systemd",
    "bash",
    "coreutils",
    "sed",
    "util-linux",
    "kmod",
    "device-mapper",
    "cryptsetup",
    "btrfs-progs",
];

/// The packages in the initrd of a system with `disks`: openssh too, for unlocking over SSH, and
/// ZFS's tools to import pools.
fn initrd_packages(disks: &early::Disks) -> Vec<&'static str> {
    let mut ids = INITRD_PACKAGES.to_vec();
    if disks.ssh.is_some() {
        ids.push("openssh");
    }
    if !disks.pools.is_empty() {
        ids.push("zfs");
    }
    ids
}

/// device-mapper's udev rules, which name unlocked containers so they can be mounted.
const DM_RULES: [&str; 3] = ["10-dm.rules", "13-dm-disk.rules", "95-dm-notify.rules"];

const INITRD_RELEASE: &str = "NAME=wrath\nID=wrath\nPRETTY_NAME=\"wrath (initrd)\"\n";

/// The initrd's own files, by path, where `@id@` stands for package `id`'s path: systemd's
/// configuration, accounts, how to unlock and mount the disks, and the service that readies the
/// root.
fn initrd_files(
    disks: &early::Disks,
    hostname: &str,
    modprobe: &str,
) -> Vec<(String, u32, String)> {
    let unit = "[Unit]\nDescription=Ready the root to switch to\nDefaultDependencies=no\n\
        RequiresMountsFor=/sysroot /sysroot/wrath\nAfter=initrd-fs.target\n\
        Before=initrd.target\n\n[Service]\nType=oneshot\nRemainAfterExit=yes\n\
        ExecStart=/etc/wrath-root\n";
    // A shell on the console when the root can't be reached, so the machine can be fixed. The
    // initrd's root has no password, and only the console reaches it. Where the TPM unlocks the
    // disks, whoever is at the console would get them with that shell, so it only opens once the
    // TPM refuses them and they're locked again.
    let tpm_unlocks = disks.crypttab.contains("tpm2-device=");
    let before_shell = if tpm_unlocks {
        "ExecStartPre=/etc/wrath-rescue\n"
    } else {
        ""
    };
    let force_shell = format!("[Service]\n{before_shell}ExecStart=\nExecStart=-/bin/sh\n");
    let groups: String = [
        "tty",
        "disk",
        "kmem",
        "input",
        "video",
        "audio",
        "lp",
        "dialout",
        "cdrom",
        "tape",
        "floppy",
        "render",
        "sgx",
        "clock",
        "kvm",
        "systemd-journal",
    ]
    .iter()
    .enumerate()
    .map(|(n, group)| format!("{group}:x:{}:\n", n + 1))
    .collect();
    let file = |path: &str, mode: u32, text: String| (path.to_owned(), mode, text);
    let modules: String = disks
        .modules
        .iter()
        .map(|module| format!("{module}\n"))
        .collect();
    let system_conf = "[Manager]\nDefaultEnvironment=PATH=/bin\nManagerEnvironment=PATH=/bin\n";
    // sshd separates privileges as its own user, and networkd runs as one.
    let (users, user_groups) = if disks.ssh.is_some() {
        (
            "sshd:x:74:74::/var/empty:/bin/nologin\n\
             systemd-network:x:152:152::/:/bin/nologin\n",
            "sshd:x:74:\nsystemd-network:x:152:\n",
        )
    } else {
        ("", "")
    };
    let mut files = vec![
        file("etc/initrd-release", 0o644, INITRD_RELEASE.to_owned()),
        file("etc/os-release", 0o644, INITRD_RELEASE.to_owned()),
        file("etc/systemd/system.conf", 0o644, system_conf.to_owned()),
        file(
            "etc/systemd/system/wrath-root.service",
            0o644,
            unit.to_owned(),
        ),
        file(
            "etc/systemd/system/emergency.service.d/wrath.conf",
            0o644,
            force_shell.clone(),
        ),
        file(
            "etc/systemd/system/rescue.service.d/wrath.conf",
            0o644,
            force_shell,
        ),
        // systemd looks for a unit's program in /usr, which the initrd hasn't.
        file(
            "etc/systemd/system/modprobe@.service.d/wrath.conf",
            0o644,
            "[Service]\nExecSearchPath=/bin\n".to_owned(),
        ),
        file("etc/wrath-root", 0o755, INITRD_ROOT.to_owned()),
        file("etc/fstab", 0o644, disks.initrd_fstab.clone()),
        file("etc/crypttab", 0o644, disks.crypttab.clone()),
        file(
            "etc/passwd",
            0o644,
            format!("root:x:0:0:root:/root:/bin/sh\n{users}"),
        ),
        file(
            "etc/group",
            0o644,
            format!("root:x:0:\n{groups}{user_groups}"),
        ),
        file("etc/shadow", 0o600, "root:*:::::::\n".to_owned()),
        file("etc/modules-load.d/wrath.conf", 0o644, modules),
    ];
    if !hostname.is_empty() {
        files.push(file("etc/hostname", 0o644, format!("{hostname}\n")));
    }
    if tpm_unlocks {
        files.push(file("etc/wrath-rescue", 0o755, INITRD_RESCUE.to_owned()));
    }
    if let Some(ssh) = &disks.ssh {
        files.extend(initrd_ssh_files(ssh));
    }
    for pool in &disks.pools {
        let unit = early::pool_import_unit(&pool.name);
        files.push(file(
            &format!("etc/systemd/system/{unit}"),
            0o644,
            pool_import(pool),
        ));
    }
    // Options for modules, which those loaded in the initrd need too.
    if !modprobe.is_empty() {
        files.push(file(
            "etc/modprobe.d/wrath.conf",
            0o644,
            modprobe.to_owned(),
        ));
    }
    files
}

/// The initrd's unit that imports a ZFS pool, without mounting anything, once its members are
/// unlocked and there. A mirror missing a member imports from the others, after a wait.
fn pool_import(pool: &early::Pool) -> String {
    let members = pool.members.join(" ");
    let mut dirs: Vec<&str> = pool
        .members
        .iter()
        .filter_map(|member| member.rsplit_once('/').map(|(dir, _)| dir))
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    let search: String = dirs.iter().map(|dir| format!(" -d {dir}")).collect();
    format!(
        "[Unit]\nDescription=Import the ZFS pool {name}\nDefaultDependencies=no\n\
         After=cryptsetup.target systemd-modules-load.service systemd-udevd.service\n\n\
         [Service]\nType=oneshot\nRemainAfterExit=yes\n\
         ExecStartPre=-@systemd@/bin/udevadm wait --timeout=30 {members}\n\
         ExecStart=@zfs@/bin/zpool import -N -o cachefile=none{search} {name}\n",
        name = pool.name
    )
}

/// The credential the initrd's SSH server takes its host key from: the machine's initrd key,
/// sealed to its TPM where it has one, next to the boot loader.
pub const INITRD_SSH_CREDENTIAL: &str = "wrath.initrd-ssh-key";

/// Where a machine keeps the key the initrd's SSH server presents.
pub const INITRD_SSH_KEY: &str = "/etc/ssh/initrd_ed25519_key";

/// The initrd's files for SSH: a server on `ssh`'s port that lets its keys in as root to type the
/// disks' passphrase, with its host key from a credential, and DHCP on every wired network.
fn initrd_ssh_files(ssh: &early::Ssh) -> Vec<(String, u32, String)> {
    // Every file in the initrd is wrath's, and its root is writable by more than root, which
    // sshd's checks of the authorized keys' directories would refuse.
    let config = format!(
        "Port {}\nPermitRootLogin prohibit-password\nPasswordAuthentication no\n\
         KbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\n\
         AuthorizedKeysFile /etc/ssh/authorized_keys.d/%u\n",
        ssh.port
    );
    let keys: String = ssh
        .authorized_keys
        .iter()
        .map(|key| format!("{key}\n"))
        .collect();
    let unit = format!(
        "[Unit]\nDescription=SSH to unlock the disks\nDefaultDependencies=no\n\
         Wants=systemd-networkd.service\nAfter=systemd-networkd.service\n\n\
         [Service]\nLoadCredentialEncrypted={INITRD_SSH_CREDENTIAL}\n\
         ExecStart=/bin/sshd -D -e -f /etc/ssh/sshd_config -h %d/{INITRD_SSH_CREDENTIAL}\n"
    );
    let network = "[Match]\nType=ether\n\n[Network]\nDHCP=yes\n";
    [
        ("etc/ssh/sshd_config", config),
        ("etc/ssh/authorized_keys.d/root", keys),
        ("etc/systemd/system/wrath-initrd-ssh.service", unit),
        ("etc/systemd/network/10-wired.network", network.to_owned()),
    ]
    .into_iter()
    .map(|(path, text)| (path.to_owned(), 0o644, text))
    .collect()
}

/// A modprobe deny-list for the initrd: the modules in `tree` that read firmware, themselves or
/// through a module they depend on, and `wanted` doesn't need. Its udev would otherwise load them
/// for devices it finds before the root, which holds the firmware, is mounted, and a driver that
/// fails to set up its device there doesn't try again. Other drivers, such as the root disk's,
/// still load for their devices, and loading a module by name, as for `wanted`, still works.
fn initrd_deny_list(tree: &Path, wanted: &[String]) -> String {
    let name = |path: &str| {
        let file = path.rsplit('/').next().unwrap_or_default();
        file.split(".ko")
            .next()
            .unwrap_or_default()
            .replace('-', "_")
    };
    let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut firmware = BTreeSet::new();
    for version in fs::read_dir(tree).into_iter().flatten().flatten() {
        let dir = version.path();
        let text = fs::read_to_string(dir.join("modules.dep")).unwrap_or_default();
        for line in text.lines() {
            let (path, needs) = line.split_once(':').unwrap_or((line, ""));
            let module = name(path);
            if reads_firmware(&dir.join(path)) {
                firmware.insert(module.clone());
            }
            deps.insert(module, needs.split_whitespace().map(name).collect());
        }
    }
    let closure = |start: Vec<String>| {
        let mut seen = BTreeSet::new();
        let mut pending = start;
        while let Some(module) = pending.pop() {
            if seen.insert(module.clone()) {
                pending.extend(deps.get(&module).into_iter().flatten().cloned());
            }
        }
        seen
    };
    let needed = closure(wanted.iter().map(|m| m.replace('-', "_")).collect());
    // A module whose dependencies read firmware reads it too: blocking only the one that names it
    // doesn't stop it loading as a dependency.
    deps.keys()
        .filter(|module| !needed.contains(*module))
        .filter(|module| !closure(vec![(*module).clone()]).is_disjoint(&firmware))
        .map(|module| format!("blacklist {module}\n"))
        .collect()
}

/// Whether the module at `path` names firmware it loads, as a `firmware=` entry of its modinfo.
/// Compressed modules aren't read, and count as not reading any.
fn reads_firmware(path: &Path) -> bool {
    fs::read(path).is_ok_and(|bytes| bytes.windows(10).any(|w| w == b"\0firmware="))
}

/// The modules of `wanted` that the kernel whose modules are in `tree` has, as a module or built
/// in. Names match with `-` and `_` alike, as kmod matches them.
fn kernel_has(tree: &Path, wanted: &[String]) -> Vec<String> {
    let mut known = BTreeSet::new();
    for version in fs::read_dir(tree).into_iter().flatten().flatten() {
        for list in ["modules.builtin", "modules.dep"] {
            let text = fs::read_to_string(version.path().join(list)).unwrap_or_default();
            for line in text.lines() {
                let path = line.split(':').next().unwrap_or_default();
                let file = path.rsplit('/').next().unwrap_or_default();
                let name = file.split(".ko").next().unwrap_or_default();
                known.insert(name.replace('-', "_"));
            }
        }
    }
    wanted
        .iter()
        .filter(|module| known.contains(&module.replace('-', "_")))
        .cloned()
        .collect()
}

/// The kernel's modules and those of `extra`, packages built against it (0058), in one tree that
/// `depmod` has indexed, stored by what's in it. Without `extra`, the kernel's own.
fn kernel_modules(lab: &Lab, packages: &Packages, extra: &[&str]) -> Result<StorePath, String> {
    let linux = &package(packages, "linux")?.path;
    if extra.is_empty() {
        return Ok(linux.clone());
    }
    let mut inputs = vec![linux.hash().to_owned()];
    for id in extra {
        inputs.push(package(packages, id)?.path.hash().to_owned());
    }
    let dir = lab
        .work
        .join("index")
        .join(digest(inputs.join(" ").as_bytes()));
    chain::fresh(&dir)?;
    let tree = dir.join("build");
    let modules = tree.join("lib/modules");
    merge_tree(&lab.on_host(linux).join("lib/modules"), &modules, "linux")?;
    // The kernel versions a `lib/modules` has modules for.
    let versions_in = |dir: &Path| {
        fs::read_dir(dir).map(|listing| {
            listing
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<String>>()
        })
    };
    let versions = versions_in(&modules).map_err(with_path(&modules))?;
    let [version] = versions.as_slice() else {
        return Err(format!(
            "`linux` has modules for {versions:?}, where one was expected"
        ));
    };
    for id in extra {
        let from = lab
            .on_host(&package(packages, id)?.path)
            .join("lib/modules");
        let built_for = versions_in(&from)
            .map_err(|_| format!("`{id}` has no kernel modules in `lib/modules`"))?;
        if let Some(other) = built_for.iter().find(|v| *v != version) {
            return Err(format!(
                "`{id}` was built for kernel {other}, and the system's is {version}"
            ));
        }
        merge_tree(&from, &modules, id)?;
    }
    let kmod = &package(packages, "kmod")?.path;
    let bash = &package(packages, "bash")?.path;
    let mut closure = chain::runtime_closure(lab, kmod)?;
    closure.extend(chain::runtime_closure(lab, bash)?);
    let log = dir.join("log");
    // kmod is one program that behaves by the name it's called.
    let depmod = format!(
        "exec -a depmod {}/bin/kmod -b \"$PWD\" {version}",
        kmod.inside()
    );
    let outcome = sandbox::run(
        lab,
        &sandbox::Step {
            name: "depmod".to_owned(),
            argv: vec![
                format!("{}/bin/bash", bash.inside()),
                "-c".to_owned(),
                depmod,
            ],
            inputs: closure.into_iter().collect(),
            output: None,
            view: None,
            build_dir: tree.clone(),
            log: log.clone(),
            env: BTreeMap::new(),
            limits: sandbox::Limits::DEFAULT,
            links: Vec::new(),
            at: None,
        },
    )?;
    if outcome.status != sandbox::Status::Passed {
        let text = fs::read_to_string(&log).unwrap_or_default();
        return Err(format!(
            "indexing the kernel's modules with depmod failed:\n{text}"
        ));
    }
    let mut hasher = Sha256::new();
    for name in tree_files(&tree) {
        let file = tree.join(&name);
        let mode = fs::metadata(&file)
            .map_err(with_path(&file))?
            .permissions()
            .mode();
        hasher.update(format!("{name}\0{:o}\0", mode & 0o777));
        hasher.update(fs::read(&file).map_err(with_path(&file))?);
        hasher.update([0]);
    }
    let path = StorePath::from_hash(&hex(&hasher.finalize())[..40]);
    let stored = lab.on_host(&path);
    if !stored.exists() {
        whole::tree(&tree, &stored).map_err(with_path(&stored))?;
    }
    chain::remove(&dir)?;
    Ok(path)
}

/// Copies the files under `from` into `to`, where `id`'s files mustn't replace another's.
fn merge_tree(from: &Path, to: &Path, id: &str) -> Result<(), String> {
    fs::create_dir_all(to).map_err(with_path(to))?;
    for entry in fs::read_dir(from).map_err(with_path(from))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            merge_tree(&entry.path(), &target, id)?;
        } else if target.exists() {
            return Err(format!(
                "`{id}` has the kernel module file `{}`, which another has too",
                target.display()
            ));
        } else {
            whole::draft::copy(entry.path(), &target).map_err(with_path(&target))?;
        }
    }
    Ok(())
}

/// Where a program built elsewhere asks for its loader, under the generation (decision 0015).
const FOREIGN_LOADER: &str = "lib64/ld-linux-x86-64.so.2";
/// The library cache that loader reads, under the generation.
const FOREIGN_CACHE: &str = "foreign/ld.so.cache";

/// glibc's loader with the cache it reads moved to `/run/ld.so.cache`, which activation links to
/// the running generation's. The path has the same length, so nothing else in the file moves.
fn foreign_loader(loader: &[u8]) -> Result<Vec<u8>, String> {
    const FROM: &[u8] = b"/etc/ld.so.cache\0";
    const TO: &[u8] = b"/run/ld.so.cache\0";
    let mut found = memchr::memmem::find_iter(loader, FROM);
    let (Some(at), None) = (found.next(), found.next()) else {
        return Err("glibc's loader doesn't name `/etc/ld.so.cache` once".to_owned());
    };
    let mut patched = loader.to_vec();
    patched[at..at + TO.len()].copy_from_slice(TO);
    Ok(patched)
}

/// The loader and library cache for programs built elsewhere, from glibc and the libraries of
/// `ids`, made with glibc's `ldconfig`.
fn foreign_files<'a>(
    lab: &'a Lab,
    ids: Vec<&'a str>,
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let mut deps = vec!["glibc"];
    deps.extend(ids.iter().filter(|id| **id != "glibc"));
    let record = action_records(
        &deps,
        packages,
        |deps| json!({"kind": "foreign", "deps": deps, "order": ids}),
    )?;
    let key = key_of(&record);
    Ok(Action {
        origin: "programs.foreign".to_owned(),
        record,
        run: Box::new(move |objects| {
            let glibc = &package(packages, "glibc")?.path;
            let from = lab.on_host(glibc).join("lib/ld-linux-x86-64.so.2");
            let loader = foreign_loader(&fs::read(&from).map_err(with_path(&from))?)?;
            let dir = lab.work.join("foreign").join(&key);
            chain::fresh(&dir)?;
            let mut inputs = chain::runtime_closure(lab, glibc)?;
            let mut conf = String::new();
            for id in &ids {
                let package = package(packages, id)?;
                for path in package.places() {
                    if lab.on_host(path).join("lib").is_dir() {
                        conf.push_str(&format!("{}/lib\n", path.inside()));
                        inputs.extend(chain::runtime_closure(lab, path)?);
                    }
                }
            }
            let build = dir.join("build");
            fs::create_dir_all(&build).map_err(with_path(&build))?;
            whole::draft::write(build.join("ld.so.conf"), conf).map_err(with_path(&build))?;
            let log = dir.join("log");
            let argv = vec![
                format!("{}/bin/ldconfig", glibc.inside()),
                "-X".to_owned(),
                "-f".to_owned(),
                "ld.so.conf".to_owned(),
                "-C".to_owned(),
                "ld.so.cache".to_owned(),
            ];
            let outcome = sandbox::run(
                lab,
                &sandbox::Step {
                    name: "foreign libraries".to_owned(),
                    argv,
                    inputs: inputs.into_iter().collect(),
                    output: None,
                    view: None,
                    build_dir: build.clone(),
                    log: log.clone(),
                    env: BTreeMap::new(),
                    limits: sandbox::Limits::DEFAULT,
                    links: Vec::new(),
                    at: None,
                },
            )?;
            if outcome.status != sandbox::Status::Passed {
                let text = fs::read_to_string(&log).unwrap_or_default();
                return Err(format!(
                    "`ldconfig` failed for the foreign libraries:\n{text}"
                ));
            }
            let cache = build.join("ld.so.cache");
            let cache = fs::read(&cache).map_err(with_path(&cache))?;
            let entries = Entries::from([
                (
                    FOREIGN_LOADER.to_owned(),
                    Entry::File {
                        mode: 0o755,
                        object: objects.put(&loader)?,
                    },
                ),
                (
                    FOREIGN_CACHE.to_owned(),
                    Entry::File {
                        mode: 0o644,
                        object: objects.put(&cache)?,
                    },
                ),
            ]);
            chain::remove(&dir)?;
            Ok(entries)
        }),
    })
}

/// The kernel and an initrd that reaches the root: systemd, which unlocks the disks the model
/// describes, mounts the root under /sysroot and switches to the `init=` on the kernel's command
/// line. Without disks, the root is the one `root=` names.
fn boot_files<'a>(
    lab: &'a Lab,
    model: &'a Value,
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let kernel = &model["base"]["kernel"];
    let mut disks = early::disks(&model["base"]["storage"]);
    // The configuration's own initrd modules, after what the disks need.
    for module in kernel["initrd_modules"].as_array().into_iter().flatten() {
        if let Some(module) = module.as_str()
            && !disks.modules.iter().any(|m| m == module)
        {
            disks.modules.push(module.to_owned());
        }
    }
    let hostname = model["base"]["system"]["hostname"]
        .as_str()
        .unwrap_or_default();
    let modprobe = kernel["modprobe"].as_str().unwrap_or_default();
    let files = initrd_files(&disks, hostname, modprobe);
    // CPU microcode, from a package with it at `kernel/x86/microcode/`.
    let microcode = kernel["microcode"]["package"]
        .as_str()
        .filter(|id| packages.contains_key(*id));
    let initrd_packages = initrd_packages(&disks);
    // Modules built outside the kernel, against it (0058).
    let extra: Vec<&str> = kernel["module_packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| packages.contains_key(*id))
        .collect();
    let mut ids = [initrd_packages.as_slice(), &["linux"], &extra].concat();
    ids.extend(microcode);
    let record = action_records(&ids, packages, |deps| {
        json!({"kind": "boot", "files": files, "rules": DM_RULES,
               "outputs": ["initrd", "kernel", "kernel-modules"], "deps": deps})
    })?;
    Ok(Action {
        origin: "base.boot".to_owned(),
        record,
        run: Box::new(move |_| {
            let linux = &package(packages, "linux")?.path;
            let systemd_path = &package(packages, "systemd")?.path;
            let systemd = systemd_path.inside();
            let mut nodes = initrd::Nodes::new();
            for dir in ["proc", "sys", "dev", "run", "sysroot", "tmp", "var", "root"] {
                initrd::insert(&mut nodes, dir, initrd::Node::Dir);
            }
            let console = initrd::Node::Char { major: 5, minor: 1 };
            initrd::insert(&mut nodes, "dev/console", console);
            let link = |target: String| initrd::Node::Link(target);
            initrd::insert(
                &mut nodes,
                "init",
                link(format!("{systemd}/lib/systemd/systemd")),
            );
            initrd::insert(
                &mut nodes,
                "etc/systemd/system/default.target",
                link(format!("{systemd}/lib/systemd/system/initrd.target")),
            );
            initrd::insert(
                &mut nodes,
                "etc/systemd/system/initrd.target.requires/wrath-root.service",
                link("../wrath-root.service".to_owned()),
            );
            if disks.ssh.is_some() {
                initrd::insert(&mut nodes, "var/empty", initrd::Node::Dir);
                let wants = "etc/systemd/system/initrd.target.wants";
                initrd::insert(
                    &mut nodes,
                    &format!("{wants}/systemd-networkd.service"),
                    link(format!(
                        "{systemd}/lib/systemd/system/systemd-networkd.service"
                    )),
                );
                initrd::insert(
                    &mut nodes,
                    &format!("{wants}/wrath-initrd-ssh.service"),
                    link("../wrath-initrd-ssh.service".to_owned()),
                );
            }
            for (path, mode, template) in &files {
                let bytes = fill(template, &ids, packages)?.into_bytes();
                initrd::insert(&mut nodes, path, initrd::Node::File { mode: *mode, bytes });
            }
            let device_mapper = package(packages, "device-mapper")?.path.inside();
            for rule in DM_RULES {
                let target = format!("{device_mapper}/lib/udev/rules.d/{rule}");
                initrd::insert(
                    &mut nodes,
                    &format!("etc/udev/rules.d/{rule}"),
                    link(target),
                );
            }
            // udev reads its rules from /etc, and systemd's own name the disks, by label among
            // others.
            let rules = lab.on_host(systemd_path).join("lib/udev/rules.d");
            for entry in fs::read_dir(&rules).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let target = format!("{systemd}/lib/udev/rules.d/{name}");
                initrd::insert(
                    &mut nodes,
                    &format!("etc/udev/rules.d/{name}"),
                    link(target),
                );
            }
            // Every program of the packages on the path, the way a system's `bin` has them.
            let mut roots = Vec::new();
            for id in &initrd_packages {
                let path = &package(packages, id)?.path;
                roots.push(path.hash());
                let bin = lab.on_host(path).join("bin");
                for entry in fs::read_dir(&bin).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let target = format!("{}/bin/{name}", path.inside());
                    nodes
                        .entry(format!("bin/{name}"))
                        .or_insert_with(|| link(target));
                }
            }
            initrd::insert(&mut nodes, "bin/sh", link("bash".to_owned()));
            // kmod is one program that behaves by the name it's called, and the kernel calls
            // modprobe.
            for name in ["modprobe", "insmod", "rmmod", "lsmod", "modinfo", "depmod"] {
                initrd::insert(&mut nodes, &format!("bin/{name}"), link("kmod".to_owned()));
            }
            initrd::insert(&mut nodes, "sbin", link("bin".to_owned()));
            initrd::add_programs(&mut nodes, &lab.work.join("store"), &roots)?;
            let tree = kernel_modules(lab, packages, &extra)?;
            let modules = lab.on_host(&tree).join("lib/modules");
            if modules.exists() {
                let to = format!("wrath/store/{}/lib/modules", tree.hash());
                initrd::add_tree(&mut nodes, &modules, &to)?;
                let target = format!("{}/lib/modules", tree.inside());
                initrd::insert(&mut nodes, "lib/modules", link(target));
            }
            // Only what this kernel has, as a module or built in, so none of them fails to load.
            let loaded: String = kernel_has(&modules, &disks.modules)
                .iter()
                .map(|module| format!("{module}\n"))
                .collect();
            let bytes = loaded.into_bytes();
            initrd::insert(
                &mut nodes,
                "etc/modules-load.d/wrath.conf",
                initrd::Node::File { mode: 0o644, bytes },
            );
            let bytes = initrd_deny_list(&modules, &disks.modules).into_bytes();
            initrd::insert(
                &mut nodes,
                "etc/modprobe.d/initrd.conf",
                initrd::Node::File { mode: 0o644, bytes },
            );
            // Roots come from `root=` or the fstab, never from a partition marked as one.
            initrd::insert(
                &mut nodes,
                "etc/systemd/system-generators/systemd-gpt-auto-generator",
                link("/dev/null".to_owned()),
            );
            let mut compressed = Vec::new();
            // The CPU reads its microcode from an uncompressed archive at the very start.
            if let Some(id) = microcode {
                let mut early = initrd::Nodes::new();
                let from = lab.on_host(&package(packages, id)?.path).join("kernel");
                initrd::add_tree(&mut early, &from, "kernel")?;
                compressed = initrd::archive(&early);
            }
            compressed.extend(
                zstd::bulk::compress(&initrd::archive(&nodes), 3)
                    .map_err(|e| format!("compressing the initrd: {e}"))?,
            );
            let path = StorePath::from_hash(&digest(&compressed));
            let directory = lab.on_host(&path);
            fs::create_dir_all(&directory).map_err(with_path(&directory))?;
            let file = directory.join("initrd");
            whole::write(&file, compressed).map_err(with_path(&file))?;
            let link = |target: String| Entry::Link { target };
            Ok(BTreeMap::from([
                (
                    "initrd".to_owned(),
                    link(format!("{}/initrd", path.inside())),
                ),
                (
                    "kernel".to_owned(),
                    link(format!("{}/bzImage", linux.inside())),
                ),
                // Which wrath links at /lib/modules when the system boots.
                ("kernel-modules".to_owned(), link(tree.inside())),
            ]))
        }),
    })
}

/// The packages links can point into, by `@id@`.
const LINKED: [&str; 2] = ["systemd", "linux"];

/// Links every system has, where `@id@` stands for the path of package `id`, one of [`LINKED`].
/// They're part of the action's key, so changing one changes the action.
const FIXED_LINKS: [(&str, &str); 8] = [
    // wrath starts systemd from here at boot.
    ("systemd", "@systemd@"),
    (
        "etc/systemd/system/sockets.target.wants/dbus.socket",
        "../dbus.socket",
    ),
    // Users' homes, once /home is mounted.
    (
        "etc/systemd/system/multi-user.target.wants/wrath-homes.service",
        "../wrath-homes.service",
    ),
    // What boot sets up before systemd, again after a soft reboot.
    (
        "etc/systemd/system/sysinit.target.wants/wrath-soft-reboot.service",
        "../wrath-soft-reboot.service",
    ),
    (
        "etc/systemd/system/default.target",
        "@systemd@/lib/systemd/system/multi-user.target",
    ),
    // It stats /usr to decide whether /etc is up to date, and there is no /usr.
    (
        "etc/systemd/system/systemd-update-done.service",
        "/dev/null",
    ),
    // A login prompt on the screen.
    (
        "etc/systemd/system/getty.target.wants/getty@tty1.service",
        "@systemd@/lib/systemd/system/getty@.service",
    ),
    // And on the other consoles, which logind starts by this name when one is switched to.
    (
        "etc/systemd/system/autovt@.service",
        "@systemd@/lib/systemd/system/getty@.service",
    ),
];

/// Where `/etc/localtime` points for the time zone `zone`, such as `Europe/Stockholm`: into the
/// zones the running system shares from `tzdata`, where glibc, systemd and `timedatectl` read it.
fn zone_file(zone: &str) -> Result<String, String> {
    let plain = !zone.is_empty()
        && zone.split('/').all(|part| {
            !part.is_empty()
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        });
    if !plain {
        return Err(format!(
            "`{zone}` isn't a time zone: name one as tzdata does, such as `Europe/Stockholm`"
        ));
    }
    Ok(format!("/run/system/share/zoneinfo/{zone}"))
}

/// The package of the set the system was built from, which it links as `grapes`, so the machine
/// evaluates its configuration with it, offline, while the lock pins that version.
const GRAPES: &str = "grapes";

/// The `grapes` link, to the set the system was built from.
fn grapes_link(packages: &Packages) -> Result<Action<'_>, String> {
    let record = action_records(
        &[GRAPES],
        packages,
        |deps| json!({"kind": "grapes", "deps": deps}),
    )?;
    let target = package(packages, GRAPES)?.path.inside();
    Ok(Action {
        origin: "base.system".to_owned(),
        record,
        run: Box::new(move |_| {
            let link = Entry::Link {
                target: target.clone(),
            };
            Ok(Entries::from([(GRAPES.to_owned(), link)]))
        }),
    })
}

/// The `base` link, to the system the machine's base partition boots.
fn base_link<'a>(target: &str, packages: &'a Packages) -> Result<Action<'a>, String> {
    let record = action_records(
        &[],
        packages,
        |deps| json!({"kind": "base", "target": target, "deps": deps}),
    )?;
    let target = target.to_owned();
    Ok(Action {
        origin: "base.storage".to_owned(),
        record,
        run: Box::new(move |_| {
            let link = Entry::Link {
                target: target.clone(),
            };
            Ok(Entries::from([("base".to_owned(), link)]))
        }),
    })
}

/// `/etc/localtime`, linking to the configuration's time zone.
fn localtime<'a>(zone: &str, packages: &'a Packages) -> Result<Action<'a>, String> {
    let target = zone_file(zone)?;
    let record = action_records(
        &[],
        packages,
        |deps| json!({"kind": "localtime", "zone": zone, "deps": deps}),
    )?;
    Ok(Action {
        origin: "base.system".to_owned(),
        record,
        run: Box::new(move |_| {
            let link = Entry::Link {
                target: target.clone(),
            };
            Ok(Entries::from([("etc/localtime".to_owned(), link)]))
        }),
    })
}

fn fixed_links(packages: &Packages) -> Result<Action<'_>, String> {
    links_to("base", &FIXED_LINKS, packages)
}

/// Links, each from a path in the generation to a target where `@id@` stands for the path of
/// package `id`, one of [`LINKED`]. They're part of the action's key.
fn links_to<'a>(
    origin: &str,
    links: &'static [(&'static str, &'static str)],
    packages: &'a Packages,
) -> Result<Action<'a>, String> {
    let record = action_records(
        &LINKED,
        packages,
        |deps| json!({"kind": "fixed-links", "links": links, "deps": deps}),
    )?;
    Ok(Action {
        origin: origin.to_owned(),
        record,
        run: Box::new(move |_| {
            links
                .iter()
                .map(|(path, target)| {
                    let target = fill(target, &LINKED, packages)?;
                    Ok(((*path).to_owned(), Entry::Link { target }))
                })
                .collect()
        }),
    })
}

/// What realising a graph did.
#[derive(Debug)]
pub struct Outcome {
    pub generation: String,
    pub actions: usize,
    pub ran: usize,
    pub materialized: bool,
    pub files: usize,
    /// For each path, the action and the part of the model that made it.
    pub made: BTreeMap<String, Value>,
    /// What each action made, by its key, as the action database keeps it.
    pub outputs: BTreeMap<String, String>,
}

fn materialize(
    lab: &Lab,
    objects: &Objects,
    name: &str,
    entries: &Entries,
) -> Result<bool, String> {
    let destination = lab.on_host(&StorePath::from_hash(name));
    if destination.exists() {
        return Ok(false);
    }
    let temporary = destination.with_extension(format!("tmp{}", std::process::id()));
    for (path, entry) in entries {
        let file = temporary.join(path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(with_path(parent))?;
        }
        match entry {
            Entry::File { mode, object } => {
                let from = objects.dir.join(object);
                whole::draft::copy(&from, &file).map_err(with_path(&from))?;
                fs::set_permissions(&file, fs::Permissions::from_mode(*mode))
                    .map_err(with_path(&file))?;
            }
            Entry::Link { target } => symlink(target, &file).map_err(with_path(&file))?,
        }
    }
    whole::tree(&temporary, &destination).map_err(with_path(&destination))?;
    Ok(true)
}

/// The name a tree's file text goes by in [`store_tree`]'s `objects`.
pub fn object_name(text: &[u8]) -> String {
    digest(text)
}

/// The most a tree someone stores may hold, in files and links, and in bytes of what's in them.
const TREE_ENTRIES: usize = 100_000;
const TREE_BYTES: usize = 64 << 20;

/// Puts a tree someone else worked out into the store at `work`, as `<hash>-<kind>`, and says
/// where: `entries` as [`Entries`] has them, each file's text in `objects` by its hash. A tree
/// holds only files and directories with ordinary modes and links into the store, under paths
/// that stay inside it, and its name is the hash of what it holds, so whoever stores it can
/// change nothing anyone else uses. A tree that's there already is left as it is.
pub fn store_tree(
    work: &Path,
    kind: &str,
    entries: &Value,
    objects: &Map<String, Value>,
) -> Result<StorePath, String> {
    if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
        return Err(format!("`{kind}` isn't a kind of tree"));
    }
    let entries: Entries =
        serde_json::from_value(entries.clone()).map_err(|e| format!("not a tree: {e}"))?;
    check_tree(&entries, objects)?;
    let lab = Lab::new(work);
    let held = lab.work.join(format!("e2e/stored.{}", std::process::id()));
    chain::fresh(&held)?;
    let stored = Objects {
        dir: held.clone(),
        kept: false,
    };
    let put = entries.values().try_for_each(|entry| match entry {
        Entry::File { object, .. } => {
            let text = objects[object].as_str().unwrap_or_default();
            stored.put(text.as_bytes()).map(drop)
        }
        Entry::Link { .. } => Ok(()),
    });
    let contents = serde_json::to_string(&entries).map_err(|e| e.to_string())?;
    let name = format!("{}-{kind}", digest(contents.as_bytes()));
    let made = put.and_then(|()| materialize(&lab, &stored, &name, &entries));
    chain::remove(&held)?;
    made.map(|_| StorePath::from_hash(&name))
}

/// Whether a link at `path` in a tree, to `target`, points into the store or at another place
/// in the same tree, as a unit's link from a target's `.wants` does.
fn links_inside(path: &str, target: &str) -> bool {
    let plain = |part: &str| !part.is_empty() && part != "." && part != "..";
    if let Some(rest) = target.strip_prefix(&format!("{STORE_DIR}/")) {
        let mut parts = rest.split('/');
        return parts.next().is_some_and(is_entry) && parts.all(plain);
    }
    if target.starts_with('/') || target.is_empty() {
        return false;
    }
    let mut depth = path.split('/').count() - 1;
    for part in target.split('/') {
        match part {
            ".." if depth == 0 => return false,
            ".." => depth -= 1,
            part if plain(part) => depth += 1,
            _ => return false,
        }
    }
    true
}

/// Why `entries`, with `objects`, isn't a tree [`store_tree`] takes, when it isn't.
fn check_tree(entries: &Entries, objects: &Map<String, Value>) -> Result<(), String> {
    if entries.is_empty() || entries.len() > TREE_ENTRIES {
        return Err(format!(
            "a tree holds between one and {TREE_ENTRIES} files and links"
        ));
    }
    let mut bytes = 0;
    for (path, entry) in entries {
        let inside = path.len() <= 4096
            && !path.contains('\0')
            && path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".." && part.len() <= 255);
        if !inside {
            return Err(format!("`{path}` isn't a path inside the tree"));
        }
        // Writing it would go through that link or fail on that file. A link into the store
        // would have root write in someone else's build.
        let mut parents = path.match_indices('/').map(|(at, _)| &path[..at]);
        if let Some(parent) = parents.find(|parent| entries.contains_key(*parent)) {
            return Err(format!(
                "`{path}` is under `{parent}`, which the tree has as a file or link"
            ));
        }
        match entry {
            Entry::File { mode, object } => {
                if *mode & !0o777 != 0 {
                    return Err(format!(
                        "`{path}` has mode {mode:o}; a tree's files have 0777 at most"
                    ));
                }
                let text = objects
                    .get(object)
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("`{path}` is a file without its text"))?;
                if digest(text.as_bytes()) != *object {
                    return Err(format!("`{path}`'s text isn't what its hash says"));
                }
                bytes += text.len();
            }
            Entry::Link { target } => {
                if !links_inside(path, target) {
                    return Err(format!(
                        "`{path}` links to `{target}`; a tree's links go into {STORE_DIR} or \
                         stay inside the tree"
                    ));
                }
            }
        }
    }
    if bytes > TREE_BYTES {
        return Err(format!("a tree holds {} MiB at most", TREE_BYTES >> 20));
    }
    Ok(())
}

/// Runs what isn't known yet, then puts the generation together. All in one transaction.
fn realise(lab: &Lab, db: &mut Db, actions: Vec<Action>) -> Result<Outcome, String> {
    let objects = objects_of(lab);
    fs::create_dir_all(&objects.dir).map_err(with_path(&objects.dir))?;
    let tx = db.0.transaction().map_err(sql)?;
    let total = actions.len() + 1;
    let (mut ran, mut merged) = (0, Entries::new());
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut made: BTreeMap<String, Value> = BTreeMap::new();
    let mut outputs: BTreeMap<String, String> = BTreeMap::new();
    let mut read = BTreeSet::new();
    let mut generation_parts = Map::new();
    for action in actions {
        packages_in(&action.record, &mut read);
        let key = key_of(&action.record);
        put_action(&tx, &key, &action.record)?;
        // A machine installed from an image has what its actions made beside its store, and no
        // database yet. An output whose objects are gone, as after a crash, is made again.
        let cached = output_of(&tx, &key)?
            .or_else(|| crate::records::action(lab, &key))
            .filter(|text| {
                serde_json::from_str::<Entries>(text).is_ok_and(|entries| objects.hold(&entries))
            });
        let text = match cached {
            Some(text) => text,
            None => {
                ran += 1;
                let text =
                    serde_json::to_string(&(action.run)(&objects)?).map_err(|e| e.to_string())?;
                put_output(&tx, &key, &text)?;
                text
            }
        };
        generation_parts.insert(digest(text.as_bytes()), json!(true));
        outputs.insert(key.clone(), text.clone());
        let entries: Entries = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        for (path, entry) in entries {
            let line = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
            parts.push((path.clone(), line));
            made.entry(path.clone())
                .or_insert_with(|| json!({"action": key, "origin": action.origin}));
            match merged.get(&path) {
                Some(existing) if *existing != entry => {
                    return Err(format!(
                        "`{path}` comes from two actions with different contents"
                    ));
                }
                _ => {
                    merged.insert(path, entry);
                }
            }
        }
    }
    // What the actions read is kept with the generation, though only what made its boot files
    // may read it, so the machine has it to make them again, and an image of it carries it.
    for entry in read {
        let path = format!("inputs/{entry}");
        let link = Entry::Link {
            target: StorePath::from_hash(&entry).inside(),
        };
        let line = serde_json::to_string(&link).map_err(|e| e.to_string())?;
        parts.push((path.clone(), line));
        made.entry(path.clone())
            .or_insert_with(|| json!({"origin": "what the actions read"}));
        merged.entry(path).or_insert(link);
    }
    // A generation's files can't name it, so its name follows from them.
    let contents = serde_json::to_string(&merged).map_err(|e| e.to_string())?;
    let name = format!("{}-system", digest(contents.as_bytes()));
    let generation = json!({"kind": "generation", "parts": generation_parts});
    let generation_key = key_of(&generation);
    put_action(&tx, &generation_key, &generation)?;
    put_output(&tx, &generation_key, &name)?;
    let files = merged.len();
    let materialized = materialize(lab, &objects, &name, &merged)?;
    if materialized {
        ran += 1;
    }
    for (path, entry) in parts {
        tx.prepare_cached("INSERT OR IGNORE INTO parts VALUES (?1, ?2, ?3)")
            .and_then(|mut s| s.execute(params![name, path, entry]))
            .map_err(sql)?;
    }
    tx.commit().map_err(sql)?;
    Ok(Outcome {
        generation: name,
        actions: total,
        ran,
        materialized,
        files,
        made,
        outputs,
    })
}

/// The packages an action's record names, by their paths, such as
/// `<hash>-btrfs-progs-6.17`.
fn packages_in(record: &Value, found: &mut BTreeSet<String>) {
    match record {
        Value::String(text) if text.contains('-') && is_entry(text) => {
            found.insert(text.clone());
        }
        Value::Array(values) => values.iter().for_each(|value| packages_in(value, found)),
        Value::Object(fields) => fields.values().for_each(|value| packages_in(value, found)),
        _ => {}
    }
}

fn objects_of(lab: &Lab) -> Objects {
    Objects {
        dir: lab.work.join("e2e/objects"),
        kept: true,
    }
}

fn db_path(lab: &Lab) -> PathBuf {
    lab.work.join("e2e/graph.sqlite")
}

fn known_packages(built: &Built) -> Packages {
    built
        .paths
        .iter()
        .map(|(id, path)| {
            (
                id.clone(),
                PackageRef {
                    path: path.clone(),
                    key: built
                        .records
                        .get(id)
                        .map_or_else(|| path.hash().to_owned(), |record| record.key.clone()),
                    indexes: built.indexes.get(id).cloned().unwrap_or_default(),
                    outputs: match built.outputs.get(id) {
                        Some(outputs) => [split::Class::Out, split::Class::Lib]
                            .iter()
                            .filter_map(|class| outputs.get(class).cloned())
                            .collect(),
                        None => vec![path.clone()],
                    },
                },
            )
        })
        .collect()
}

fn record_packages(db: &mut Db, built: &Built) -> Result<(), String> {
    let tx = db.0.transaction().map_err(sql)?;
    for (id, record) in &built.records {
        put_action(&tx, &record.key, &record.text)?;
        if let Some(path) = built.paths.get(id) {
            put_output(&tx, &record.key, path.hash())?;
        }
    }
    tx.commit().map_err(sql)
}

/// Lines about recipe files that aren't where anyone would look for them: each is named after
/// one of its packages, under the first two letters of that name, and declares ids no other file
/// does.
pub fn misplaced_recipes(repository: &Path) -> Result<String, String> {
    let mut lines = String::new();
    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    for file in recipe_files(repository)? {
        let packages = chain::load(repository, &file)?;
        let (shard, name) = file.rsplit_once('/').unwrap_or(("", &file));
        let name = name.strip_suffix(".toml").unwrap_or(name);
        if !packages.iter().any(|package| package.id == name) {
            lines.push_str(&format!(
                "recipes/{file}: named after none of its packages; name it after the main one\n"
            ));
        }
        let wanted: String = name
            .chars()
            .take(2)
            .collect::<String>()
            .to_ascii_lowercase();
        if shard != wanted {
            lines.push_str(&format!(
                "recipes/{file}: goes in recipes/{wanted}/, under the first letters of its name\n"
            ));
        }
        for package in packages {
            if let Some(other) = declared.insert(package.id.clone(), file.clone()) {
                lines.push_str(&format!(
                    "`{}` is declared in recipes/{other} and recipes/{file}\n",
                    package.id
                ));
            }
        }
    }
    Ok(lines)
}

/// Lines of recipes and styles under `repository` that write a target's name, such as `x86_64`,
/// where a placeholder or variable says it for whichever target builds (0032): `{arch}`,
/// `{triple}`, `$WRATH_ARCH`, `$WRATH_TRIPLE` or `$WRATH_LOADER`. Comments don't count.
pub fn targets_written(repository: &Path) -> Result<String, String> {
    // How projects spell a target their own way too: Go's `amd64`, gcc's `-march=x86-64`.
    const NAMES: [&str; 6] = ["x86_64", "aarch64", "amd64", "x86-64", "x64", "arm64"];
    let mut files: Vec<PathBuf> = recipe_files(repository)
        .unwrap_or_default()
        .iter()
        .map(|file| repository.join("recipes").join(file))
        .collect();
    if let Ok(entries) = std::fs::read_dir(repository.join("styles")) {
        let styles = entries.flatten().map(|entry| entry.path());
        files.extend(styles.filter(|path| path.extension().is_some_and(|e| e == "star")));
    }
    files.sort();
    let mut lines = String::new();
    for path in files {
        let text = std::fs::read_to_string(&path).map_err(crate::store::with_path(&path))?;
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            // `arch_names` is where a recipe says how its project names each target.
            if code.starts_with('#') || code.starts_with("arch_names") {
                continue;
            }
            if let Some(name) = NAMES.iter().find(|name| names_word(code, name)) {
                let file = path.strip_prefix(repository).unwrap_or(&path);
                lines.push_str(&format!(
                    "{}:{}: names the target `{name}`; write {{arch}} or {{triple}} in a source, \
                     $WRATH_ARCH, $WRATH_TRIPLE or $WRATH_LOADER in a script\n",
                    file.display(),
                    n + 1
                ));
            }
        }
    }
    Ok(lines)
}

/// Whether `code` has `name` as a word of its own, so `x64` in `0x64` doesn't count.
fn names_word(code: &str, name: &str) -> bool {
    code.match_indices(name).any(|(at, _)| {
        let before = code[..at].chars().next_back();
        let after = code[at + name.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Each system recipe's listed dependencies that another dependency it lists already brings,
/// one line per recipe, after building what isn't built yet.
pub fn redundant(repository: &Path, work: &Path, only: &[&str]) -> Result<String, String> {
    let lab = Lab::new(work);
    let wanted = (!only.is_empty()).then_some(only);
    let (mut built, _, mut packages) = building::build_some(&lab, repository, wanted)?;
    if let Some(wanted) = wanted {
        packages.retain(|package| wanted.contains(&package.id.as_str()));
    }
    let mut lines = String::new();
    for (id, deps) in chain::redundant_deps(&lab, &mut built, &packages)? {
        let listed: Vec<String> = deps
            .iter()
            .map(|(dep, by)| format!("{dep} (from {by})"))
            .collect();
        lines.push_str(&format!("{id}: {}\n", listed.join(", ")));
    }
    Ok(lines)
}

/// A system built from a model.
pub struct System {
    pub generation: String,
    /// The generation on the host.
    pub path: PathBuf,
    /// Packages the model names that have no recipe, so the system goes without them.
    pub skipped: Vec<String>,
    /// Units the model enables that no package the system has provides.
    pub unfound: Vec<String>,
    /// What modules say a package must ship that none the system has does, each with why.
    pub unmet: Vec<String>,
    pub outcome: Outcome,
}

/// Lowers `model` with `packages` and realises it.
fn system_from(
    lab: &Lab,
    db: &mut Db,
    packages: &Packages,
    model: &Value,
    kept: &Kept,
) -> Result<System, String> {
    let Lowered {
        actions,
        skipped,
        unfound,
        unmet,
    } = lower(lab, model, kept, packages)?;
    let outcome = realise(lab, db, actions)?;
    Ok(System {
        path: lab.on_host(&StorePath::from_hash(&outcome.generation)),
        generation: outcome.generation.clone(),
        skipped,
        unfound,
        unmet,
        outcome,
    })
}

/// The recipes the model's `builds` start from, such as `locales` for a system's own locales,
/// which nothing the system runs may reach otherwise.
fn build_bases(model: &Value) -> Vec<String> {
    model["builds"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, build)| build["package"].as_str().map(str::to_owned))
        .collect()
}

/// The recipes [`build_bases`] names, with what they reach, for working out the builds made
/// from them without building the recipes themselves.
fn build_base_recipes(
    lab: &Lab,
    repository: &Path,
    model: &Value,
) -> Result<Vec<chain::Package>, String> {
    let bases = build_bases(model);
    if bases.is_empty() {
        return Ok(Vec::new());
    }
    chain::load_reached(
        lab,
        repository,
        &names_of(&recipe_files(repository)?),
        &names_of(&bases),
    )
}

/// The recipes the model's `builds` make: each a recipe under the build's name, with the
/// options and patches it gives, styled again when its recipe has a style.
fn variants(
    lab: &Lab,
    repository: &Path,
    recipes: &[chain::Package],
    model: &Value,
) -> Result<Vec<chain::Package>, String> {
    model["builds"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, build)| {
            let base = str_field(&build["package"], "build's package")?;
            let recipe = recipes
                .iter()
                .find(|recipe| recipe.id == base)
                .ok_or_else(|| {
                    format!("there's no recipe for `{base}`, which the build `{name}` starts from")
                })?;
            let options = build["options"].as_object().cloned().unwrap_or_default();
            let patches: Vec<String> = build["patches"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            recipe
                .variant(name, &options, &patches)
                .and_then(|variant| chain::restyled(lab, repository, variant))
                .map_err(|e| format!("`builds.{name}.options`: {e}"))
        })
        .collect()
}

/// Each package's key, and why each one a system built from other keys builds again, by package.
pub type KeysAndReasons = (BTreeMap<String, String>, BTreeMap<String, String>);

/// The key of each package the system `model` describes builds, the toolchain and its builds
/// among them, as [`PACKAGE_KEYS`] records them: worked out from today's recipes and what the
/// packages they're built with hold. One built with a package that isn't built yet has no key
/// until that is, so it has an empty one, which differs from every key a system was built from.
/// With them, why each package whose key isn't the one in `before` builds again, as far as what
/// its old key was worked out from is kept here.
pub fn package_keys(
    repository: &Path,
    work: &Path,
    model: &Value,
    before: &BTreeMap<String, String>,
) -> Result<KeysAndReasons, String> {
    let lab = Lab::new(work);
    let (dry, _) = worked_out(&lab, repository, model)?;
    let mut keys = keys(&dry.built, |_| true);
    let mut reasons = BTreeMap::new();
    for (id, why) in &dry.missing {
        if let building::Why::BuiltWith(dep) = why {
            keys.entry(id.clone()).or_default();
            reasons.insert(id.clone(), format!("built with {dep}, which builds first"));
        }
    }
    for (id, record) in &dry.built.records {
        let Some(old) = before.get(id).filter(|old| **old != record.key) else {
            continue;
        };
        let old = crate::records::described(&lab, old);
        reasons.insert(id.clone(), why_rebuilt(old.as_ref(), &record.described));
    }
    Ok((keys, reasons))
}

/// Why a build worked out from `new` isn't the one worked out from `old`, both as
/// [`chain::PackageRecord::described`] has them: its recipe, what it's built with, or how wrath
/// builds.
fn why_rebuilt(old: Option<&Value>, new: &Value) -> String {
    let Some(old) = old else {
        return "rebuilt".to_owned();
    };
    let mut reasons = Vec::new();
    if old["recipe"] != new["recipe"] {
        reasons.push("its recipe changed".to_owned());
    }
    let empty = Map::new();
    let old_deps = old["deps"].as_object().unwrap_or(&empty);
    let new_deps = new["deps"].as_object().unwrap_or(&empty);
    let changed: Vec<&String> = new_deps
        .keys()
        .chain(old_deps.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|id| old_deps.get(*id) != new_deps.get(*id))
        .collect();
    if let Some((first, rest)) = changed.split_first() {
        let more = match rest.len() {
            0 => String::new(),
            1 => format!(" and {}", rest[0]),
            n => format!(" and {n} more"),
        };
        reasons.push(format!("{first}{more} changed"));
    }
    let how = [
        ("sandbox", "the sandbox"),
        ("around", "the script around recipes"),
        ("settled", "what's done after a build"),
    ];
    let mut wrath: Vec<&str> = how
        .iter()
        .filter(|(field, _)| old[*field] != new[*field])
        .map(|(_, what)| *what)
        .collect();
    // A dependency's path is in its variables, so they change with it.
    if changed.is_empty() && old["env"] != new["env"] {
        wrath.push("its variables");
    }
    if !wrath.is_empty() {
        reasons.push(format!("wrath builds it differently: {}", wrath.join(", ")));
    }
    if reasons.is_empty() {
        return "rebuilt".to_owned();
    }
    reasons.join("; ")
}

/// The key of every package grapes has a recipe for, and of what builds them, as `build --all`
/// would build them today, that's built here or in a cache.
pub fn every_key(repository: &Path, work: &Path) -> Result<BTreeSet<String>, String> {
    Ok(found_keys(&every_recipe(repository, work)?))
}

/// The packages whose recipes say a cache mustn't hand them on.
pub fn withheld(repository: &Path) -> Result<BTreeSet<String>, String> {
    let mut ids = BTreeSet::new();
    for file in chain::recipe_files(repository)? {
        let packages = chain::load(repository, &file)?;
        ids.extend(
            packages
                .into_iter()
                .filter(|p| !p.redistribute)
                .map(|p| p.id),
        );
    }
    Ok(ids)
}

/// The key each of `ids` has, as `build` would build it today, where it can be worked out.
pub fn keys_of(
    repository: &Path,
    work: &Path,
    ids: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>, String> {
    let wanted: Vec<&str> = ids.iter().map(String::as_str).collect();
    let dry = building::Dry::of(&Lab::new(work), repository, &wanted)?;
    Ok(keys(&dry.built, |id| ids.contains(id)))
}

/// The key of every package the system `model` describes builds that's built here or in a cache,
/// as [`every_key`] has them for grapes: the toolchain, its packages and the builds it asks for.
pub fn configured_keys(
    repository: &Path,
    work: &Path,
    model: &Value,
) -> Result<BTreeSet<String>, String> {
    let (dry, _) = worked_out(&Lab::new(work), repository, model)?;
    Ok(found_keys(&dry))
}

/// The keys of what `dry` found built, here or in a cache.
fn found_keys(dry: &building::Dry) -> BTreeSet<String> {
    keys(&dry.built, |id| !dry.missing.contains_key(id))
        .into_values()
        .collect()
}

/// A dry run of building every package `repository` has a recipe for.
fn every_recipe(repository: &Path, work: &Path) -> Result<building::Dry, String> {
    let ids = recipe_ids(repository)?;
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    building::Dry::of(&Lab::new(work), repository, &ids)
}

/// The key of each package in `built` that `wanted` says, by package.
fn keys(built: &Built, wanted: impl Fn(&str) -> bool) -> BTreeMap<String, String> {
    built
        .records
        .iter()
        .filter(|(id, _)| wanted(id))
        .map(|(id, record)| (id.clone(), record.key.clone()))
        .collect()
}

/// The package graph worked out last, with what it came from.
struct KeptGraph {
    key: String,
    read: memo::Read,
    dry: building::Dry,
    ids: BTreeSet<String>,
}

/// Works out the key of every package the system `model` describes, its builds among them, from
/// the recipes and what the packages they're built with hold, in the store, in the listings kept
/// beside it or in a cache's traces, building nothing (0050). Gives the dry run and the packages
/// the system uses. What no store or cache has is among the dry run's `missing`, as is a package
/// the system runs that's recorded but whose programs nothing could bring into the store.
///
/// A graph with nothing to build is kept while the model asks for the same packages, builds and
/// caches, and no file in the repository, nor any other one working it out read, changes: a
/// watcher works out a system on every save, and one that only changes settings changes none of
/// that. Whether the store still has what was found there is looked at again each time.
fn worked_out(
    lab: &Lab,
    repository: &Path,
    model: &Value,
) -> Result<(building::Dry, BTreeSet<String>), String> {
    static KEPT: Mutex<Option<KeptGraph>> = Mutex::new(None);
    let key = json!({
        "work": lab.work,
        "repository": repository,
        "seed": crate::seed::path(lab)?.hash(),
        "packages": system_packages(model),
        "builds": model["builds"],
        "caches": crate::cache::in_use(),
    })
    .to_string();
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let reused = kept
        .as_ref()
        .filter(|graph| graph.key == key && graph.read.unchanged())
        .map(|graph| (graph.dry.clone(), graph.ids.clone()));
    let (mut dry, ids, read) = match reused {
        Some((dry, ids)) => (dry, ids, None),
        None => {
            *kept = None;
            let reading = memo::Reading::start();
            reading.stamp(&memo::files_under(
                &[repository.to_owned()],
                &[".git", ".jj", "target"],
            ));
            let (dry, ids) = packages_of(lab, repository, model)?;
            (dry, ids, reading.finish())
        }
    };
    for id in &ids {
        let unreachable = dry.built.paths.contains_key(id)
            && !dry.missing.contains_key(id)
            && !dry
                .built
                .run_outputs(id)
                .iter()
                .all(|path| there(lab, path));
        if unreachable {
            dry.missing.insert(id.clone(), building::Why::Nowhere);
        }
    }
    if let Some(read) = read.filter(|_| dry.missing.is_empty()) {
        *kept = Some(KeptGraph {
            key,
            read,
            dry: dry.clone(),
            ids: ids.clone(),
        });
    }
    Ok((dry, ids))
}

/// The package graph a system from `model` has, worked out from the repository.
fn packages_of(
    lab: &Lab,
    repository: &Path,
    model: &Value,
) -> Result<(building::Dry, BTreeSet<String>), String> {
    let wanted = system_packages(model);
    let mut dry = building::Dry::of(lab, repository, &names_of(&wanted))?;
    let mut loaded = dry.loaded.clone();
    loaded.extend(build_base_recipes(lab, repository, model)?);
    let mut ids: BTreeSet<String> = wanted.into_iter().collect();
    for variant in variants(lab, repository, &loaded, model)? {
        if !dry.built.paths.contains_key(&variant.id) {
            dry.add(lab, repository, &variant)?;
        }
        ids.insert(variant.id.clone());
    }
    Ok((dry, ids))
}

/// Builds what the model's `builds` ask for: each a recipe built under the build's name with the
/// options it gives, which the recipe's script reads as `OPTION_<name>`, and its patches.
fn build_variants(
    lab: &Lab,
    repository: &Path,
    recipes: &[chain::Package],
    seed: &StorePath,
    built: &mut Built,
    model: &Value,
) -> Result<(), String> {
    let mut sources = chain::Sources::load(repository)?;
    for variant in variants(lab, repository, recipes, model)? {
        if !built.paths.contains_key(&variant.id) {
            building::build_and_finish(lab, repository, &variant, seed, &mut sources, built)?;
        }
    }
    Ok(())
}

/// The packages a system built from `model` uses: the base system's and the initrd's, its
/// kernel, microcode and firmware, the packages it and its users name, and those its builds start
/// from. A system build builds them and what they depend on, and no other recipe.
fn system_packages(model: &Value) -> Vec<String> {
    let strings = |value: &Value| -> Vec<String> {
        let items = value.as_array().into_iter().flatten();
        items.filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let initrd = initrd_packages(&early::disks(&model["base"]["storage"]));
    let mut ids: BTreeSet<String> = MECHANISM_PACKAGES
        .iter()
        .chain(&initrd)
        .chain(&LINKED)
        .chain(&["dbus"])
        .map(|id| (*id).to_owned())
        .collect();
    ids.extend(strings(&model["packages"]));
    ids.extend(strings(&model["service_packages"]));
    for command in model["commands"]
        .as_object()
        .into_iter()
        .flat_map(|commands| commands.values())
    {
        ids.extend(strings(&command["uses"]));
    }
    for home in model["homes"]
        .as_object()
        .into_iter()
        .flat_map(|homes| homes.values())
    {
        ids.extend(strings(&home["packages"]));
    }
    for build in model["builds"]
        .as_object()
        .into_iter()
        .flat_map(|builds| builds.values())
    {
        ids.extend(build["package"].as_str().map(str::to_owned));
    }
    let kernel = &model["base"]["kernel"];
    ids.extend(kernel["package"].as_str().map(str::to_owned));
    ids.extend(kernel["microcode"]["package"].as_str().map(str::to_owned));
    ids.extend(strings(&kernel["firmware"]));
    ids.extend(strings(&kernel["module_packages"]));
    let foreign = strings(&model["base"]["foreign"]["libraries"]);
    if !foreign.is_empty() {
        ids.insert("glibc".to_owned());
        ids.extend(foreign);
    }
    ids.into_iter().collect()
}

/// Builds the system `model` describes from the recipes in `repository`, which holds `recipes/`,
/// the pins and the `work` directory with the store, building packages it doesn't have yet.
pub fn system(
    repository: &Path,
    work: &Path,
    model: &Value,
    kept: &Kept,
) -> Result<System, String> {
    let lab = Lab::new(work);
    let (dry, _) = worked_out(&lab, repository, model)?;
    let built = if dry.missing.is_empty() {
        dry.built
    } else {
        let wanted = system_packages(model);
        let (mut built, seed, mut recipes) =
            building::build_some(&lab, repository, Some(&names_of(&wanted)))?;
        recipes.extend(build_base_recipes(&lab, repository, model)?);
        build_variants(&lab, repository, &recipes, &seed, &mut built, model)?;
        built
    };
    let mut db = Db::open(&db_path(&lab))?;
    record_packages(&mut db, &built)?;
    let system = system_from(&lab, &mut db, &known_packages(&built), model, kept)?;
    // What it runs is in the store, fetched where a package was found but only traced.
    chain::runtime_closure(&lab, &StorePath::from_hash(&system.generation))?;
    if let Some(name) = system.path.file_name() {
        for record in built.records.values() {
            crate::records::describe(&lab, &record.key, &record.described);
        }
        let keys = built.records.iter().map(|(id, record)| {
            let paths = match built.outputs.get(id) {
                Some(outputs) => outputs.values().cloned().collect(),
                None => vec![built.paths[id].clone()],
            };
            (record.key.as_str(), paths)
        });
        let system_path = StorePath::from_hash(&name.to_string_lossy());
        crate::records::keep(&lab, &system_path, keys, &system.outcome.outputs)?;
    }
    Ok(system)
}

/// What building a system would take: the packages that would be built, and for each cache what
/// would be fetched from it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Takes {
    /// What would be built, and why.
    pub build: BTreeMap<String, building::Why>,
    /// Whether those builds, and those of what unreachable caches have, need the seed prepared
    /// first, or can't have it here.
    pub seed: Seed,
    /// How many store paths, and how many bytes, by the cache they come from.
    pub fetch: BTreeMap<String, (usize, u64)>,
    /// The same of caches that can't be reached this command, whose paths are built instead.
    pub unreachable: BTreeMap<String, (usize, u64)>,
}

/// The seed, as what would be built needs it.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum Seed {
    /// Ready, or nothing is built.
    #[default]
    Ready,
    /// Prepared before the first build.
    Prepare,
    /// Neither here nor downloadable, so nothing can be built.
    Missing,
}

/// What building the system `model` describes would take, building nothing. Caches are asked
/// for traces, and nothing else.
pub fn system_takes(repository: &Path, work: &Path, model: &Value) -> Result<Takes, String> {
    let lab = Lab::new(work);
    let (dry, ids) = worked_out(&lab, repository, model)?;
    // What runs, and what the builds of what's missing build with.
    let present = ids
        .iter()
        .filter(|id| dry.built.paths.contains_key(*id) && !dry.missing.contains_key(*id));
    let mut paths = dry.build_closure.clone();
    for id in present {
        for path in dry
            .built
            .run_outputs(id)
            .into_iter()
            .filter(|path| there(&lab, path))
        {
            paths.extend(chain::traced_closure(&lab, &path)?);
        }
    }
    takes(&lab, dry.missing, &paths)
}

/// What building `build` and getting `paths` takes, where caches that can't be reached leave
/// what they have to be built as well.
fn takes(
    lab: &Lab,
    build: BTreeMap<String, building::Why>,
    paths: &BTreeSet<StorePath>,
) -> Result<Takes, String> {
    let (fetch, unreachable): (BTreeMap<_, _>, BTreeMap<_, _>) = by_cache(lab, paths)
        .into_iter()
        .partition(|(cache, _)| crate::cache::reachable(cache));
    let seed = if (build.is_empty() && unreachable.is_empty()) || crate::seed::ready(lab)? {
        Seed::Ready
    } else if crate::seed::available(lab)? {
        Seed::Prepare
    } else {
        Seed::Missing
    };
    Ok(Takes {
        build,
        seed,
        fetch,
        unreachable,
    })
}

/// Whether `path` is in the store or traced by a cache. The seed, say, is in neither when nothing
/// has built yet, and nothing it holds is fetched.
fn there(lab: &Lab, path: &StorePath) -> bool {
    lab.on_host(path).exists() || crate::cache::traced(lab, path).is_some()
}

/// How many of `paths`, and how many bytes of them, would be fetched from each cache.
fn by_cache<'a>(
    lab: &Lab,
    paths: impl IntoIterator<Item = &'a StorePath>,
) -> BTreeMap<String, (usize, u64)> {
    let mut fetch: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for (cache, size) in paths
        .into_iter()
        .filter(|path| !crate::cache::holds_nothing(lab, path))
        .filter_map(|path| crate::cache::traced(lab, path))
    {
        let (count, bytes) = fetch.entry(cache).or_default();
        *count += 1;
        *bytes += size;
    }
    fetch
}

/// Where one package would come from, as `wrath why` says it.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// In the store already.
    Here,
    /// From caches: how many paths and bytes from each.
    Fetched(BTreeMap<String, (usize, u64)>),
    /// Built: the packages that lead to one no cache has, starting with this one's dependency,
    /// empty when no cache has this one itself.
    Built(Vec<String>),
}

/// What it takes to have package `id`, with its key when one can be worked out: a package built
/// with one that would be built has none until that's built.
pub fn package_check(
    repository: &Path,
    work: &Path,
    id: &str,
) -> Result<(Option<String>, Found), String> {
    let lab = Lab::new(work);
    let dry = building::Dry::of(&lab, repository, &[id])?;
    let key = dry.built.temporary.get(id).map(|key| key.hash().to_owned());
    let mut chain = Vec::new();
    let mut at = id;
    while let Some(building::Why::BuiltWith(dep)) = dry.missing.get(at) {
        chain.push(dep.clone());
        at = dep;
    }
    if dry.missing.contains_key(id) {
        return Ok((key, Found::Built(chain)));
    }
    let mut paths = BTreeSet::new();
    for output in dry.built.run_outputs(id) {
        if there(&lab, &output) {
            paths.extend(chain::traced_closure(&lab, &output)?);
        }
    }
    let fetched = by_cache(&lab, &paths);
    let found = if fetched.is_empty() {
        Found::Here
    } else {
        Found::Fetched(fetched)
    };
    Ok((key, found))
}

/// The key and fix-up rules `id` was built or fetched under here, as a cache files its trace;
/// `None` when it's neither.
pub fn traced_as(
    repository: &Path,
    work: &Path,
    id: &str,
) -> Result<Option<(String, String)>, String> {
    let lab = Lab::new(work);
    let dry = building::Dry::of(&lab, repository, &[id])?;
    let Some(key) = dry.built.temporary.get(id) else {
        return Ok(None);
    };
    let moved = &crate::fixup::rules()[..16];
    Ok([moved, "built"].into_iter().find_map(|rules| {
        let record = lab
            .work
            .join("fixed")
            .join(format!("{}-{rules}", key.hash()));
        record
            .exists()
            .then(|| (key.hash().to_owned(), rules.to_owned()))
    }))
}

/// The key of every package `repository` has a recipe for, and of what builds them, by id, as a
/// build would work it out now. One built with a package that isn't built yet has no key until
/// that is, and isn't among them.
pub fn all_keys(repository: &Path, work: &Path) -> Result<BTreeMap<String, String>, String> {
    Ok(keys(&every_recipe(repository, work)?.built, |_| true))
}

/// Styles every recipe whose lock doesn't record what its style makes now, recording it, and
/// returns their ids. With the locks read only, the first such recipe is an error.
pub fn record_styles(repository: &Path, work: &Path) -> Result<Vec<String>, String> {
    let lab = Lab::new(work);
    let mut styled = Vec::new();
    for file in recipe_files(repository)? {
        styled.extend(
            chain::load_styled(&lab, repository, &file)?
                .into_iter()
                .filter(chain::Package::restyled_now)
                .map(|package| package.id),
        );
    }
    Ok(styled)
}

/// A recipe as people look for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Described {
    pub id: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
}

/// Every recipe in `repository` with what it says about itself, by id.
pub fn described(repository: &Path) -> Result<Vec<Described>, String> {
    let mut found = Vec::new();
    for file in recipe_files(repository)? {
        found.extend(
            chain::load(repository, &file)?
                .into_iter()
                .map(|package| Described {
                    id: package.id,
                    version: package.version,
                    description: package.description,
                    homepage: package.homepage,
                }),
        );
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(found)
}

/// Lines naming the recipes in `repository` that don't say what they are.
pub fn undescribed(repository: &Path) -> Result<String, String> {
    Ok(described(repository)?
        .into_iter()
        .filter(|recipe| recipe.description.as_deref().is_none_or(str::is_empty))
        .map(|recipe| {
            format!(
                "`{}` has no description; say what it is in a line\n",
                recipe.id
            )
        })
        .collect())
}

/// The id of every recipe in `repository`, the names packages can have, read without building
/// anything.
pub fn recipe_ids(repository: &Path) -> Result<BTreeSet<String>, String> {
    let mut ids = BTreeSet::new();
    for file in recipe_files(repository)? {
        ids.extend(
            chain::load(repository, &file)?
                .into_iter()
                .map(|package| package.id),
        );
    }
    Ok(ids)
}

/// Builds the packages `names` from the recipes in `repository`, as [`system`] would, and returns
/// where each one is in the store.
pub fn packages(repository: &Path, work: &Path, names: &[&str]) -> Result<Vec<StorePath>, String> {
    let lab = Lab::new(work);
    building::unknown(names, &recipe_ids(repository)?)?;
    let (built, ..) = building::build_some(&lab, repository, Some(names))?;
    names
        .iter()
        .map(|name| {
            built
                .paths
                .get(*name)
                .cloned()
                .ok_or_else(|| format!("there's no recipe for `{name}`"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_packages_an_action_reads_are_found_in_its_record_and_nothing_else() {
        let btrfs = "0123456789abcdef0123456789abcdef01234567-btrfs-progs-6.17";
        let cryptsetup = "89abcdef0123456789abcdef0123456789abcdef-cryptsetup-2.8";
        let record = json!({
            "packages": {"btrfs-progs": btrfs, "kmod": [cryptsetup, btrfs]},
            "lowering": "f".repeat(64),
            "key": "0123456789abcdef0123456789abcdef01234567",
            "text": "/wrath/store/x and more",
        });
        let mut found = BTreeSet::new();
        packages_in(&record, &mut found);
        assert_eq!(
            found,
            BTreeSet::from([btrfs.to_owned(), cryptsetup.to_owned()])
        );
    }

    #[test]
    fn recipes_that_write_a_targets_name_are_pointed_out() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("recipes")).unwrap();
        fs::write(
            dir.path().join("recipes/a.toml"),
            "# x86_64 in a comment is fine\nsources = [{ url = \"zig-{arch}-{os}.tar.xz\" }]\n\
             script = 'make x86_64_defconfig'\n",
        )
        .unwrap();
        let found = targets_written(dir.path()).unwrap();
        assert!(
            found.starts_with("recipes/a.toml:3: names the target `x86_64`"),
            "{found}"
        );
        assert_eq!(found.lines().count(), 1, "{found}");
    }

    #[test]
    fn a_recipe_file_goes_under_its_name_and_declares_ids_no_other_does() {
        let dir = tempfile::tempdir().unwrap();
        let recipe = |id: &str| format!("[[package]]\nid = \"{id}\"\nscope = \"runtime\"\n");
        for (file, text) in [
            ("jq/jq.toml", recipe("jq")),
            ("gt/gtk4.toml", recipe("gtk4") + &recipe("gtk4-gir")),
            ("gt/tools.toml", recipe("gtk4-gir")),
            ("ripgrep.toml", recipe("ripgrep")),
        ] {
            let path = dir.path().join("recipes").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let found = misplaced_recipes(dir.path()).unwrap();
        let lines: Vec<&str> = found.lines().collect();
        assert_eq!(
            lines,
            [
                "recipes/gt/tools.toml: named after none of its packages; name it after the main \
                 one",
                "recipes/gt/tools.toml: goes in recipes/to/, under the first letters of its name",
                "`gtk4-gir` is declared in recipes/gt/gtk4.toml and recipes/gt/tools.toml",
                "recipes/ripgrep.toml: goes in recipes/ri/, under the first letters of its name",
            ]
        );
    }

    #[test]
    fn a_system_builds_what_it_uses_and_nothing_else() {
        let model = json!({
            "packages": ["jq", "patched"],
            "service_packages": ["polkit"],
            "homes": {"john": {"packages": ["ripgrep"]}},
            "builds": {"patched": {"package": "gnu-hello"}},
            "base": {"kernel": {
                "package": "linux",
                "microcode": {"package": "microcode-amd"},
                "firmware": ["linux-firmware"],
            }},
        });
        let wanted = system_packages(&model);
        for id in [
            "jq",
            "polkit",
            "ripgrep",
            "gnu-hello",
            "linux",
            "microcode-amd",
            "linux-firmware",
            "systemd",
            "dbus",
            "bash",
            "cryptsetup",
        ] {
            assert!(wanted.iter().any(|w| w == id), "{id}");
        }
        assert!(!wanted.iter().any(|w| w == "mesa"));
    }

    fn fake(lab: &Lab, name: &str, programs: &[&str]) -> PackageRef {
        let path = StorePath::derive("test", &[name.as_bytes()]);
        let bin = lab.on_host(&path).join("bin");
        fs::create_dir_all(&bin).unwrap();
        for program in programs {
            fs::write(bin.join(program), "").unwrap();
        }
        PackageRef {
            outputs: vec![path.clone()],
            path,
            key: format!("key-{name}"),
            indexes: Vec::new(),
        }
    }

    #[test]
    fn a_time_zone_is_one_tzdata_names() {
        assert_eq!(
            zone_file("Europe/Stockholm").unwrap(),
            "/run/system/share/zoneinfo/Europe/Stockholm"
        );
        assert!(zone_file("UTC").is_ok());
        assert!(zone_file("Etc/GMT+1").is_ok());
        for wrong in ["", "../../etc/shadow", "/Europe/Stockholm", "Europe//Oslo"] {
            assert!(zone_file(wrong).is_err(), "{wrong}");
        }
    }

    fn setup() -> (tempfile::TempDir, Lab, Packages) {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path().to_str().unwrap());
        fs::create_dir_all(dir.path().join("store")).unwrap();
        let mut packages = Packages::new();
        for id in MECHANISM_PACKAGES
            .iter()
            .chain(INITRD_PACKAGES.iter())
            .chain(["web", "linux"].iter())
        {
            let programs: &[&str] = match *id {
                "web" => &["web"],
                "wrath" => &["wrath"],
                _ => &[],
            };
            packages.insert((*id).to_owned(), fake(&lab, id, programs));
        }
        (dir, lab, packages)
    }

    fn model(port: u32, comment: bool) -> Value {
        let mut options = json!({"web.port": port});
        if comment {
            options["web.note"] = json!("not read by anything");
        }
        json!({
            "options": options,
            "packages": ["web"],
            "base": {"system": {"hostname": "m"}, "users": {}},
            "files": {
                "/etc/web.conf": {"mode": 420, "text": format!("port {port}\n")},
                "/srv/index.html": {"mode": 420, "text": "hello\n"},
            },
            "units": {"web.service": {
                "restart_on": ["/etc/web.conf"],
                "sections": [
                    {"name": "Service", "entries": [["ExecStart", "web -c /etc/web.conf"]]},
                    {"name": "Install", "entries": [["WantedBy", "multi-user.target"]]},
                ],
            }},
        })
    }

    fn realised(lab: &Lab, db: &mut Db, packages: &Packages, model: &Value) -> Outcome {
        realise(
            lab,
            db,
            lower(lab, model, &Kept::plain(model), packages)
                .unwrap()
                .actions,
        )
        .unwrap()
    }

    #[test]
    fn a_second_run_runs_nothing_and_gives_the_same_generation() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let first = realised(&lab, &mut db, &packages, &model(80, false));
        let second = realised(&lab, &mut db, &packages, &model(80, false));
        assert!(first.ran > 0);
        assert_eq!(second.ran, 0);
        assert_eq!(first.generation, second.generation);
    }

    #[test]
    fn changing_a_value_reruns_only_what_it_touches() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        realised(&lab, &mut db, &packages, &model(80, false));
        // The file, the model the generation keeps and its hash, and the generation.
        assert_eq!(realised(&lab, &mut db, &packages, &model(81, false)).ran, 4);
    }

    #[test]
    fn an_option_nothing_reads_changes_only_the_model_the_generation_keeps() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let first = realised(&lab, &mut db, &packages, &model(80, false));
        let second = realised(&lab, &mut db, &packages, &model(80, true));
        let changed: Vec<&str> = first
            .made
            .iter()
            .filter(|(path, made)| second.made[path.as_str()]["action"] != made["action"])
            .map(|(path, _)| path.as_str())
            .collect();
        assert_eq!(changed, ["etc/wrath/model-hash", "etc/wrath/model.json"]);
        assert_eq!(second.ran, 3);
    }

    #[test]
    fn a_package_without_a_recipe_is_skipped_and_named() {
        let (_dir, lab, packages) = setup();
        let mut model = model(80, false);
        model["packages"] = json!(["web", "missing", "polkit.bin"]);
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert_eq!(lowered.skipped, ["missing", "polkit.bin"]);
    }

    #[test]
    fn a_system_with_a_base_links_it_and_changes_with_it() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let model = model(80, false);
        let plain = system_from(&lab, &mut db, &packages, &model, &Kept::plain(&model)).unwrap();
        assert!(fs::symlink_metadata(plain.path.join("base")).is_err());

        let with = |hash: &str| Kept {
            base: Some(format!("{STORE_DIR}/{hash}-system")),
            ..Kept::plain(&model)
        };
        let one = system_from(&lab, &mut db, &packages, &model, &with(&"a".repeat(32))).unwrap();
        assert_eq!(
            fs::read_link(one.path.join("base")).unwrap(),
            Path::new(&format!("{STORE_DIR}/{}-system", "a".repeat(32)))
        );
        let other = system_from(&lab, &mut db, &packages, &model, &with(&"b".repeat(32))).unwrap();
        assert_ne!(one.generation, other.generation);
        assert_ne!(one.generation, plain.generation);
    }

    #[test]
    fn a_system_is_its_generation_and_what_it_skipped() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let mut model = model(80, false);
        model["packages"] = json!(["web", "missing"]);

        let built = system_from(&lab, &mut db, &packages, &model, &Kept::plain(&model)).unwrap();
        assert_eq!(built.skipped, ["missing"]);
        assert_eq!(
            built.path,
            lab.on_host(&StorePath::from_hash(&built.generation))
        );
        assert!(built.path.join("etc/web.conf").exists());

        let again = system_from(&lab, &mut db, &packages, &model, &Kept::plain(&model)).unwrap();
        assert_eq!(again.generation, built.generation);
        assert_eq!(again.outcome.ran, 0);
    }

    #[test]
    fn a_file_a_module_needs_is_unmet_until_a_package_the_system_has_ships_it() {
        let (_dir, lab, packages) = setup();
        let mut model = model(80, false);
        let why = "`mime.defaults` opens `text/html` with `web.desktop`";
        model["needs"] = json!({"share/applications/web.desktop": [why]});
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert_eq!(
            lowered.unmet,
            [format!(
                "{why}, but none of the system's packages ships `share/applications/web.desktop`"
            )]
        );
        let applications = lab
            .on_host(&packages["systemd"].path)
            .join("share/applications");
        fs::create_dir_all(&applications).unwrap();
        fs::write(applications.join("web.desktop"), "[Desktop Entry]\n").unwrap();
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert!(lowered.unmet.is_empty(), "{:?}", lowered.unmet);
    }

    #[test]
    fn a_command_gets_its_program_its_input_and_a_path_of_only_what_it_uses() {
        let (_dir, lab, packages) = setup();
        let mut model = model(80, false);
        model["commands"] = json!({"disks enroll": {
            "module": "disks", "doc": "Enroll again.", "text": "#!/bin/sh\n",
            "uses": ["systemd", "nothing"], "input": {"host": "box"}, "root": true,
            "operation": false,
        }});
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert!(
            lowered.skipped.contains(&"nothing".to_owned()),
            "{:?}",
            lowered.skipped
        );
        let record = |path: &str| {
            let action = lowered
                .actions
                .iter()
                .find(|action| action.record["path"] == path);
            &action
                .unwrap_or_else(|| panic!("nothing makes {path}"))
                .record
        };
        assert_eq!(record("etc/wrath/commands/disks-enroll")["mode"], 0o755);
        let input = record("etc/wrath/commands/disks-enroll.json");
        assert_eq!(input["template"], "{\"host\":\"box\"}\n");
        let listed = record(COMMANDS);
        assert!(listed["deps"].get("systemd").is_some(), "{listed}");
        let list: Value = serde_json::from_str(listed["template"].as_str().unwrap()).unwrap();
        assert_eq!(
            list["disks enroll"],
            json!({
                "module": "disks", "doc": "Enroll again.", "root": true, "operation": false,
                "run": "etc/wrath/commands/disks-enroll",
                "input": "etc/wrath/commands/disks-enroll.json", "path": "@systemd@/bin",
            })
        );
    }

    #[test]
    fn enabled_units_and_instances_go_into_the_targets_named_or_those_they_install_into() {
        let (_dir, lab, packages) = setup();
        let units = lab
            .on_host(&packages["systemd"].path)
            .join("lib/systemd/system");
        fs::create_dir_all(&units).unwrap();
        let install =
            "[Unit]\nWantedBy=nothing.target\n[Install]\nWantedBy=a.target ../../x b.target\n";
        fs::write(units.join("x.service"), install).unwrap();
        fs::write(units.join("y.target"), "[Unit]\n").unwrap();
        fs::write(
            units.join("scrub@.timer"),
            "[Install]\nWantedBy=timers.target\n",
        )
        .unwrap();
        let mut model = model(80, false);
        model["enabled"] = json!({
            "x.service": [], "y.target": ["multi-user.target"], "z.socket": [],
            "scrub@tank.timer": [],
        });
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert!(lowered.skipped.is_empty(), "{:?}", lowered.skipped);
        assert_eq!(lowered.unfound, ["z.socket"]);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realise(&lab, &mut db, lowered.actions).unwrap();
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let systemd = packages["systemd"].path.inside();
        for (link, unit) in [
            ("a.target.wants/x.service", "x.service"),
            ("b.target.wants/x.service", "x.service"),
            ("multi-user.target.wants/y.target", "y.target"),
            ("timers.target.wants/scrub@tank.timer", "scrub@.timer"),
        ] {
            let target = fs::read_link(root.join("etc/systemd/system").join(link)).unwrap();
            assert_eq!(
                target,
                Path::new(&format!("{systemd}/lib/systemd/system/{unit}"))
            );
        }
        assert!(
            !root
                .join("etc/systemd/system/nothing.target.wants")
                .exists()
        );
    }

    #[test]
    fn every_console_gets_a_login_prompt() {
        let (_dir, lab, packages) = setup();
        let model = model(80, false);
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realise(&lab, &mut db, lowered.actions).unwrap();
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let getty = format!(
            "{}/lib/systemd/system/getty@.service",
            packages["systemd"].path.inside()
        );
        for link in ["getty.target.wants/getty@tty1.service", "autovt@.service"] {
            let target = fs::read_link(root.join("etc/systemd/system").join(link)).unwrap();
            assert_eq!(target, Path::new(&getty), "{link}");
        }
    }

    #[test]
    fn each_user_gets_a_home_they_own() {
        let model = json!({"base": {"users": {"ann": {"home": "/home/ann"}}}});
        assert_eq!(homes(&model).unwrap(), "d /home/ann 0700 ann users -\n");
    }

    #[test]
    fn a_prefixed_exec_line_keeps_its_prefix_and_finds_the_program() {
        let (_dir, lab, packages) = setup();
        let web = &packages["web"].path;
        let sections = json!([{"name": "Service", "entries": [
            ["ExecStart", ""],
            ["ExecStart", "-web --once"],
        ]}]);
        let rendered = render_unit(&sections, &[(lab.on_host(web), web.inside())]).unwrap();
        let inside = web.inside();
        assert_eq!(
            rendered,
            format!("[Service]\nExecStart=\nExecStart=-{inside}/bin/web --once\n\n")
        );
    }

    #[test]
    fn a_program_given_by_its_path_is_left_as_it_is() {
        let (_dir, lab, packages) = setup();
        let web = &packages["web"].path;
        let sections = json!([{"name": "Service", "entries": [
            ["ExecStartPre", "/bin/sh -c true"],
            ["ExecStart", "/run/system/bin/web"],
        ]}]);
        let rendered = render_unit(&sections, &[(lab.on_host(web), web.inside())]).unwrap();
        assert_eq!(
            rendered,
            "[Service]\nExecStartPre=/bin/sh -c true\nExecStart=/run/system/bin/web\n\n"
        );
    }

    #[test]
    fn a_program_no_package_has_is_an_error_rather_than_a_unit_that_cant_start() {
        let (_dir, lab, packages) = setup();
        let web = &packages["web"].path;
        let sections = json!([{"name": "Service", "entries": [
            ["ExecStart", "systemd-repart --dry-run=no"],
        ]}]);
        let error = render_unit(&sections, &[(lab.on_host(web), web.inside())]).unwrap_err();
        assert_eq!(
            error,
            "`ExecStart` runs `systemd-repart`, which none of the packages has\n\
             help: add a package with it to `packages`, or give its path"
        );
    }

    #[test]
    fn a_unit_from_a_package_every_system_has_can_be_enabled() {
        let (_dir, lab, packages) = setup();
        let units = lab
            .on_host(&packages["wrath"].path)
            .join("lib/systemd/system");
        fs::create_dir_all(&units).unwrap();
        fs::write(units.join("wrath-agent.service"), "[Service]\n").unwrap();
        let mut model = model(80, false);
        model["enabled"] = json!({"wrath-agent.service": ["multi-user.target"]});
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert!(lowered.unfound.is_empty(), "{:?}", lowered.unfound);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realise(&lab, &mut db, lowered.actions).unwrap();
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let wants = root.join("etc/systemd/system/multi-user.target.wants/wrath-agent.service");
        assert!(fs::symlink_metadata(wants).is_ok());
        // systemd finds a wanted unit by its name, on its own search path.
        let unit = fs::read_link(root.join("etc/systemd/system/wrath-agent.service")).unwrap();
        let wrath = packages["wrath"].path.inside();
        assert_eq!(
            unit,
            Path::new(&format!("{wrath}/lib/systemd/system/wrath-agent.service"))
        );
    }

    #[test]
    fn the_initrd_unlocks_and_mounts_what_the_model_describes_then_readies_the_root() {
        let disks = early::Disks {
            crypttab: "main0-system /dev/disk/by-partlabel/main0-system none luks\n".into(),
            initrd_fstab: "/dev/mapper/main0-system /sysroot/wrath btrfs subvol=@wrath 0 0\n"
                .into(),
            modules: vec!["dm_crypt".into(), "btrfs".into()],
            ..early::Disks::default()
        };
        let files: BTreeMap<String, String> =
            initrd_files(&disks, "w-01", "options nbd nbds_max=2\n")
                .into_iter()
                .map(|(path, _, text)| (path, text))
                .collect();
        assert_eq!(files["etc/crypttab"], disks.crypttab);
        assert_eq!(files["etc/fstab"], disks.initrd_fstab);
        assert_eq!(files["etc/modules-load.d/wrath.conf"], "dm_crypt\nbtrfs\n");
        assert_eq!(files["etc/hostname"], "w-01\n");
        assert!(files["etc/initrd-release"].contains("ID=wrath\n"));
        let root = &files["etc/systemd/system/wrath-root.service"];
        assert!(root.contains("ExecStart=/etc/wrath-root\n"), "{root}");
        assert!(files["etc/wrath-root"].contains("os-release"));
        assert!(!files.contains_key("etc/ssh/sshd_config"));
        assert_eq!(
            files["etc/systemd/system/modprobe@.service.d/wrath.conf"],
            "[Service]\nExecSearchPath=/bin\n"
        );
        // A passphrase someone typed unlocks these disks, so the shell opens as it is.
        assert_eq!(
            files["etc/systemd/system/emergency.service.d/wrath.conf"],
            "[Service]\nExecStart=\nExecStart=-/bin/sh\n"
        );
        assert!(!files.contains_key("etc/wrath-rescue"));
    }

    #[test]
    fn an_initrd_whose_tpm_unlocks_the_disks_opens_a_shell_only_once_it_refuses_them() {
        let disks = early::Disks {
            crypttab: "main0-system /dev/disk/by-partlabel/main0-system none \
                       luks,discard,tpm2-device=auto\n"
                .into(),
            ..early::Disks::default()
        };
        let files: BTreeMap<String, String> = initrd_files(&disks, "", "")
            .into_iter()
            .map(|(path, _, text)| (path, text))
            .collect();
        for unit in ["emergency", "rescue"] {
            assert_eq!(
                files[&format!("etc/systemd/system/{unit}.service.d/wrath.conf")],
                "[Service]\nExecStartPre=/etc/wrath-rescue\nExecStart=\nExecStart=-/bin/sh\n"
            );
        }
        let rescue = &files["etc/wrath-rescue"];
        assert!(rescue.contains("systemd-pcrextend --pcr=$pcr"), "{rescue}");
        assert!(rescue.contains("systemd-cryptsetup detach"), "{rescue}");
    }

    #[test]
    fn an_initrd_with_ssh_lets_its_keys_in_with_a_host_key_from_a_credential() {
        let disks = early::Disks {
            ssh: Some(early::Ssh {
                port: 2022,
                authorized_keys: vec!["ssh-ed25519 AAAA me".into()],
            }),
            ..early::Disks::default()
        };
        let files: BTreeMap<String, String> = initrd_files(&disks, "", "")
            .into_iter()
            .map(|(path, _, text)| (path, text))
            .collect();
        let config = &files["etc/ssh/sshd_config"];
        assert!(
            config.contains("Port 2022\n") && config.contains("UsePAM no\n"),
            "{config}"
        );
        assert_eq!(
            files["etc/ssh/authorized_keys.d/root"],
            "ssh-ed25519 AAAA me\n"
        );
        let unit = &files["etc/systemd/system/wrath-initrd-ssh.service"];
        assert!(
            unit.contains("LoadCredentialEncrypted=wrath.initrd-ssh-key\n")
                && unit.contains("-h %d/wrath.initrd-ssh-key\n"),
            "{unit}"
        );
        assert!(files["etc/systemd/network/10-wired.network"].contains("DHCP=yes"));
        assert!(files["etc/passwd"].contains("\nsshd:x:74:74:"));
        assert!(files["etc/group"].contains("\nsystemd-network:x:152:\n"));
        assert_eq!(initrd_packages(&disks).last(), Some(&"openssh"));
    }

    #[test]
    fn a_systems_initrd_changes_when_its_disks_do() {
        let (_dir, lab, packages) = setup();
        let mut model = model(80, false);
        let key = |model: &Value| boot_files(&lab, model, &packages).unwrap().record;
        let before = key(&model);
        model["base"]["storage"] = json!({
            "partitions": [{"encrypt": true, "label": "main0-system"}],
            "mounts": [], "unlock": {},
        });
        assert_ne!(key(&model), before);
    }

    #[test]
    fn every_action_is_keyed_by_the_code_that_lowers_it_too() {
        let (_dir, lab, packages) = setup();
        let model = model(80, false);
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        for action in &lowered.actions {
            assert_eq!(
                action.record["lowering"],
                json!(lowering()),
                "{}",
                action.origin
            );
        }
    }

    #[test]
    fn a_system_carries_its_encrypted_secrets_and_what_the_machine_fills_in() {
        let (_dir, lab, mut packages) = setup();
        packages.insert("age".to_owned(), fake(&lab, "age", &["age"]));
        let mut model = model(80, false);
        model["base"]["system"]["hostname"] = json!("");
        model["base"]["secrets"] = json!({"identities": ["/etc/ssh/ssh_host_ed25519_key"]});
        model["secrets"] = json!({"token": {"hash": "h", "owner": "web", "mode": 0o440}});
        model["templates"] = json!({
            "/etc/hostname": {"parts": [{"machine": "machine.name"}, {"text": "\n"}],
                "owner": "root", "mode": 0o644},
            "/etc/web/env": {"parts": [{"text": "T="}, {"secret": "token"}],
                "owner": "web", "group": "web", "mode": 0o400},
        });
        let mut kept = Kept::plain(&model);
        kept.secrets
            .insert("token".to_owned(), b"age-encrypted".to_vec());
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let lowered = lower(&lab, &model, &kept, &packages).unwrap();
        let outcome = realise(&lab, &mut db, lowered.actions).unwrap();
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();

        assert_eq!(read("secrets/token.age"), "age-encrypted");
        let spec: Value = serde_json::from_str(&read("templates.json")).unwrap();
        assert_eq!(
            spec["etc_web_env"],
            json!([{"text": "T="}, {"secret": "token"}])
        );
        assert_eq!(
            fs::read_link(root.join("etc/web/env")).unwrap(),
            Path::new("/run/wrath/templates/etc_web_env")
        );
        assert_eq!(
            fs::read_link(root.join("etc/hostname")).unwrap(),
            Path::new("/run/wrath/templates/etc_hostname")
        );
        let activation: Value = serde_json::from_str(&read("activation.json")).unwrap();
        assert_eq!(
            activation["secrets"]["token"],
            json!({"source": "secrets/token.age", "owner": "web", "mode": "0440", "link": "",
                   "machine": ""})
        );
        assert_eq!(activation["secure_boot"], json!(false));
        let age = packages["age"].path.inside();
        assert_eq!(activation["age"], json!(format!("{age}/bin/age")));
        assert_eq!(
            activation["identities"],
            json!(["/etc/ssh/ssh_host_ed25519_key"])
        );
        assert_eq!(activation["hostname_filled"], json!(true));
        assert_eq!(activation["templates_spec"], json!("templates.json"));
        assert!(
            activation["templates"]
                .as_array()
                .unwrap()
                .contains(&json!({"name": "etc_web_env", "owner": "web:web", "mode": "0400"}))
        );
    }

    #[test]
    fn glibc_finds_the_nss_modules_packages_ship_in_the_systems_lib_nss() {
        let (_dir, lab, packages) = setup();
        let nss = lab.on_host(&packages["systemd"].path).join("lib/nss");
        fs::create_dir_all(&nss).unwrap();
        fs::write(nss.join("libnss_systemd.so.2"), "").unwrap();
        // A module in the package's library output, linked by its path in the store, which the
        // host building the system doesn't have.
        std::os::unix::fs::symlink(
            "/wrath/store/0000000000000000000000000000000000000000-lib/lib/libnss_mdns.so.2",
            nss.join("libnss_mdns.so.2"),
        )
        .unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let systemd = packages["systemd"].path.inside();
        for module in ["libnss_systemd.so.2", "libnss_mdns.so.2"] {
            assert_eq!(
                fs::read_link(root.join("lib/nss").join(module)).unwrap(),
                Path::new(&format!("{systemd}/lib/nss/{module}"))
            );
        }
    }

    #[test]
    fn pam_finds_the_modules_packages_ship_in_the_systems_lib_security() {
        let (_dir, lab, packages) = setup();
        let security = lab.on_host(&packages["systemd"].path).join("lib/security");
        fs::create_dir_all(&security).unwrap();
        fs::write(security.join("pam_systemd.so"), "").unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let systemd = packages["systemd"].path.inside();
        assert_eq!(
            fs::read_link(root.join("lib/security/pam_systemd.so")).unwrap(),
            Path::new(&format!("{systemd}/lib/security/pam_systemd.so"))
        );
    }

    #[test]
    fn glib_finds_the_modules_packages_ship_in_the_systems_lib_gio_modules() {
        let (_dir, lab, packages) = setup();
        let modules = lab
            .on_host(&packages["systemd"].path)
            .join("lib/gio/modules");
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join("libdconfsettings.so"), "").unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let systemd = packages["systemd"].path.inside();
        assert_eq!(
            fs::read_link(root.join("lib/gio/modules/libdconfsettings.so")).unwrap(),
            Path::new(&format!("{systemd}/lib/gio/modules/libdconfsettings.so"))
        );
    }

    #[test]
    fn libva_finds_the_video_drivers_packages_ship_in_the_systems_lib_dri() {
        let (_dir, lab, packages) = setup();
        let drivers = lab.on_host(&packages["systemd"].path).join("lib/dri");
        fs::create_dir_all(&drivers).unwrap();
        fs::write(drivers.join("radeonsi_drv_video.so"), "").unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let systemd = packages["systemd"].path.inside();
        assert_eq!(
            fs::read_link(root.join("lib/dri/radeonsi_drv_video.so")).unwrap(),
            Path::new(&format!("{systemd}/lib/dri/radeonsi_drv_video.so"))
        );
    }

    #[test]
    fn cups_finds_the_filters_and_backends_packages_ship_in_the_systems_lib_cups() {
        let (_dir, lab, packages) = setup();
        let filters = lab
            .on_host(&packages["systemd"].path)
            .join("lib/cups/filter");
        fs::create_dir_all(&filters).unwrap();
        fs::write(filters.join("pdftopdf"), "").unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let systemd = packages["systemd"].path.inside();
        assert_eq!(
            fs::read_link(root.join("lib/cups/filter/pdftopdf")).unwrap(),
            Path::new(&format!("{systemd}/lib/cups/filter/pdftopdf"))
        );
    }

    fn with_disks(mut model: Value) -> Value {
        model["base"]["storage"] = json!({
            "partitions": [{"encrypt": true, "label": "main0-system"}],
            "mounts": [
                {"device": "none", "format": "tmpfs", "options": ["mode=755"], "path": "/"},
                {"device": "/dev/mapper/main0-system", "format": "btrfs",
                 "options": ["subvol=@wrath"], "path": "/wrath"},
            ],
            "unlock": {},
        });
        model
    }

    #[test]
    fn a_system_on_disks_mounts_and_unlocks_them_and_finds_its_root_by_its_fstab() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &with_disks(model(80, false)));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
        assert!(read("etc/fstab").contains("/dev/mapper/main0-system /wrath btrfs subvol=@wrath"));
        assert!(
            read("etc/crypttab").starts_with("main0-system /dev/disk/by-partlabel/main0-system")
        );
        assert!(
            !read("kernel-params").contains("root="),
            "{}",
            read("kernel-params")
        );
    }

    #[test]
    fn a_system_says_how_many_tries_the_boot_loader_gives_it_when_its_configuration_does() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert!(!root.join("boot-tries").exists());
        let mut asked = model(80, false);
        asked["base"]["boot"]["tries"] = json!(1);
        let outcome = realised(&lab, &mut db, &packages, &asked);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert_eq!(fs::read_to_string(root.join("boot-tries")).unwrap(), "1\n");
    }

    #[test]
    fn a_system_without_disks_has_no_fstab_and_finds_its_root_by_label() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert!(!root.join("etc/fstab").exists());
        assert!(!root.join("etc/crypttab").exists());
    }

    #[test]
    fn the_initrd_loads_only_modules_the_kernel_has() {
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join("6.16.1");
        fs::create_dir_all(&version).unwrap();
        fs::write(
            version.join("modules.builtin"),
            "kernel/fs/btrfs/btrfs.ko\n",
        )
        .unwrap();
        fs::write(
            version.join("modules.dep"),
            "kernel/drivers/md/dm-crypt.ko.zst: kernel/drivers/md/dm-mod.ko.zst\n",
        )
        .unwrap();
        let wanted = ["btrfs", "dm_crypt", "tmpfs", "af_alg"].map(String::from);
        assert_eq!(kernel_has(dir.path(), &wanted), ["btrfs", "dm_crypt"]);
    }

    #[test]
    fn the_foreign_loader_reads_its_cache_from_run_and_is_otherwise_glibc_s() {
        let loader = b"\x7fELF\0/etc/ld.so.cache\0/etc/ld.so.preload\0";
        let patched = foreign_loader(loader).unwrap();
        assert_eq!(patched, b"\x7fELF\0/run/ld.so.cache\0/etc/ld.so.preload\0");
        let error = foreign_loader(b"\x7fELF\0").unwrap_err();
        assert_eq!(error, "glibc's loader doesn't name `/etc/ld.so.cache` once");
    }

    #[test]
    fn the_initrd_keeps_drivers_that_read_firmware_from_loading_until_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join("7.3.4");
        let modules = [
            ("kernel/drivers/md/dm-mod.ko", ""),
            ("kernel/drivers/block/virtio_blk.ko", ""),
            ("kernel/drivers/block/nvme.ko", ""),
            ("kernel/net/wireless/cfg80211.ko", "firmware=regulatory.db"),
            (
                "kernel/drivers/net/wireless/mt7925e.ko",
                "firmware=mt7925.bin",
            ),
            ("kernel/drivers/scsi/qla2xxx.ko", "firmware=ql2500_fw.bin"),
        ];
        let mut dep = String::new();
        for (path, info) in modules {
            let file = version.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, format!("\x7fELF\0license=GPL\0{info}\0")).unwrap();
            dep.push_str(&format!("{path}:\n"));
        }
        fs::write(version.join("modules.dep"), dep).unwrap();
        // The root's disk can need a driver nobody named, which udev finds for its device.
        let wanted = ["dm_mod", "qla2xxx"].map(String::from);
        assert_eq!(
            initrd_deny_list(dir.path(), &wanted),
            "blacklist cfg80211\nblacklist mt7925e\n"
        );
    }

    #[test]
    fn the_initrd_keeps_drivers_whose_dependencies_read_firmware_from_loading_too() {
        let dir = tempfile::tempdir().unwrap();
        let version = dir.path().join("7.3.4");
        // btusb loads btmtk, which asks for the radio's firmware as btusb sets it up; blocking
        // btmtk alone doesn't stop it loading as btusb's dependency.
        let modules = [
            (
                "kernel/drivers/bluetooth/btmtk.ko",
                "firmware=mt7925.bin",
                "",
            ),
            (
                "kernel/drivers/bluetooth/btusb.ko",
                "",
                "kernel/drivers/bluetooth/btmtk.ko",
            ),
            (
                "kernel/drivers/scsi/qla2xxx.ko",
                "",
                "kernel/drivers/scsi/qla_fw.ko",
            ),
            (
                "kernel/drivers/scsi/qla_fw.ko",
                "firmware=ql2500_fw.bin",
                "",
            ),
            ("kernel/drivers/block/nvme.ko", "", ""),
        ];
        let mut dep = String::new();
        for (path, info, needs) in modules {
            let file = version.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, format!("\x7fELF\0license=GPL\0{info}\0")).unwrap();
            dep.push_str(&format!("{path}: {needs}\n"));
        }
        fs::write(version.join("modules.dep"), dep).unwrap();
        let wanted = ["qla2xxx"].map(String::from);
        assert_eq!(
            initrd_deny_list(dir.path(), &wanted),
            "blacklist btmtk\nblacklist btusb\n",
            "what a wanted module needs still loads"
        );
    }

    #[test]
    fn a_service_packages_units_rules_and_dbus_services_join_the_system() {
        let (_dir, lab, packages) = setup();
        let web = lab.on_host(&packages["web"].path);
        for (dir, file) in [
            ("lib/udev/rules.d", "95-web.rules"),
            ("share/p11-kit/modules", "web.module"),
            ("lib/systemd/system", "web-helper.service"),
        ] {
            fs::create_dir_all(web.join(dir)).unwrap();
            fs::write(web.join(dir).join(file), "").unwrap();
        }
        let mut model = model(80, false);
        model["service_packages"] = json!(["web"]);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let linked = |path: &str| fs::symlink_metadata(root.join(path)).is_ok();
        assert!(linked("etc/udev/rules.d/95-web.rules"));
        assert!(linked("etc/pkcs11/modules/web.module"));
        assert!(linked("etc/systemd/system/web-helper.service"));
        let conf = fs::read_to_string(root.join("etc/dbus-1/system.d/services.conf")).unwrap();
        let web = packages["web"].path.inside();
        assert!(
            conf.contains(&format!("{web}/share/dbus-1/system-services")),
            "{conf}"
        );
        let session = fs::read_to_string(root.join("etc/dbus-1/session.d/services.conf")).unwrap();
        assert!(
            session.contains(&format!("{web}/share/dbus-1/services")),
            "{session}"
        );
    }

    #[test]
    fn a_service_packages_user_units_join_the_system_and_enabled_ones_are_wanted() {
        let (_dir, lab, packages) = setup();
        let units = lab.on_host(&packages["web"].path).join("lib/systemd/user");
        fs::create_dir_all(&units).unwrap();
        fs::write(
            units.join("web-user.service"),
            "[Install]\nWantedBy=default.target\n",
        )
        .unwrap();
        fs::write(
            units.join("web-user.socket"),
            "[Install]\nWantedBy=sockets.target\n",
        )
        .unwrap();
        fs::write(units.join("web-session.service"), "[Unit]\n").unwrap();
        let mut model = model(80, false);
        model["service_packages"] = json!(["web"]);
        model["enabled_user"] =
            json!({"web-user.service": [], "web-user.socket": ["other.target"], "nope.socket": []});
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        assert_eq!(lowered.unfound, ["nope.socket"]);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realise(&lab, &mut db, lowered.actions).unwrap();
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let web = packages["web"].path.inside();
        for (link, unit) in [
            ("web-session.service", "web-session.service"),
            ("web-user.service", "web-user.service"),
            ("default.target.wants/web-user.service", "web-user.service"),
            ("other.target.wants/web-user.socket", "web-user.socket"),
        ] {
            let target = fs::read_link(root.join("etc/systemd/user").join(link)).unwrap();
            assert_eq!(target, Path::new(&format!("{web}/lib/systemd/user/{unit}")));
        }
        assert!(!root.join("etc/systemd/user/sockets.target.wants").exists());
    }

    #[test]
    fn a_system_leaves_its_machine_id_to_the_machine() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert!(!root.join("etc/machine-id").exists());
    }

    #[test]
    fn a_systems_share_merges_its_packages_data_without_translations_or_manuals() {
        let (_dir, lab, packages) = setup();
        let web = lab.on_host(&packages["web"].path);
        for file in [
            "share/fonts/web/a.ttf",
            "share/xdg-desktop-portal/portals/web.portal",
            "share/locale/sv/LC_MESSAGES/web.mo",
            "share/man/man1/web.1",
        ] {
            fs::create_dir_all(web.join(file).parent().unwrap()).unwrap();
            fs::write(web.join(file), "").unwrap();
        }
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let inside = packages["web"].path.inside();
        for file in [
            "share/fonts/web/a.ttf",
            "share/xdg-desktop-portal/portals/web.portal",
        ] {
            let target = fs::read_link(root.join(file)).unwrap();
            assert_eq!(target, Path::new(&format!("{inside}/{file}")));
        }
        assert!(!root.join("share/locale").exists());
        assert!(!root.join("share/man").exists());
    }

    fn with_schemas(lab: &Lab, packages: &Packages, id: &str, names: &[&str]) {
        let dir = lab
            .on_host(&packages[id].path)
            .join("share/glib-2.0/schemas");
        fs::create_dir_all(&dir).unwrap();
        for name in names {
            fs::write(dir.join(name), id).unwrap();
        }
    }

    fn schemas_index(packages: &mut Packages, from: &str) {
        packages.get_mut("dbus").unwrap().indexes = vec![chain::Index {
            from: from.to_owned(),
            run: "bin/glib-compile-schemas share/glib-2.0/schemas".to_owned(),
        }];
    }

    #[test]
    fn an_index_reads_what_packages_share_under_its_from_the_first_package_winning() {
        let (_dir, lab, packages) = setup();
        with_schemas(&lab, &packages, "bash", &["a.gschema.xml", "b.gschema.xml"]);
        with_schemas(&lab, &packages, "web", &["b.gschema.xml", "c.gschema.xml"]);
        let inputs = index_inputs(&lab, &["bash", "web"], &packages, "share/glib-2.0/schemas");
        let from: Vec<(&str, &Path)> = inputs
            .iter()
            .map(|(name, file)| (name.as_str(), file.parent().unwrap()))
            .collect();
        let dir = |id: &str| {
            lab.on_host(&packages[id].path)
                .join("share/glib-2.0/schemas")
        };
        let (bash, web) = (dir("bash"), dir("web"));
        assert_eq!(
            from,
            [
                ("a.gschema.xml", bash.as_path()),
                ("b.gschema.xml", bash.as_path()),
                ("c.gschema.xml", web.as_path())
            ]
        );
    }

    #[test]
    fn an_index_runs_only_when_a_package_has_something_under_its_from() {
        let (_dir, lab, mut packages) = setup();
        schemas_index(&mut packages, "share/glib-2.0/schemas");
        assert!(
            index_actions("packages", &lab, &["bash", "web"], &packages)
                .unwrap()
                .is_empty()
        );
        with_schemas(&lab, &packages, "web", &["a.gschema.xml"]);
        let actions = index_actions("packages", &lab, &["bash", "web"], &packages).unwrap();
        assert_eq!(actions.len(), 1);
        let record = &actions[0].record;
        assert_eq!(record["kind"], "index");
        assert_eq!(record["order"], json!(["web"]));
        let deps: Vec<&String> = record["deps"].as_object().unwrap().keys().collect();
        assert_eq!(deps, ["dbus", "web"]);
    }

    #[test]
    fn an_index_of_something_packages_dont_share_is_an_error() {
        let (_dir, lab, mut packages) = setup();
        schemas_index(&mut packages, "lib/gio/modules");
        assert_eq!(
            index_actions("packages", &lab, &["web"], &packages)
                .err()
                .unwrap(),
            "`dbus` indexes `lib/gio/modules`, which isn't in what packages share"
        );
    }

    /// `libweb`, which no configuration names, ships data and a program, and `web` refers to it.
    fn with_libweb(lab: &Lab, packages: &mut Packages) -> PathBuf {
        let libweb = fake(lab, "libweb", &["libweb-tool"]);
        let root = lab.on_host(&libweb.path);
        fs::create_dir_all(root.join("share/libweb")).unwrap();
        fs::write(root.join("share/libweb/data"), "libweb").unwrap();
        let web = lab.on_host(&packages["web"].path).join("bin/web");
        fs::write(web, format!("{}/lib/libweb.so\n", libweb.path.inside())).unwrap();
        packages.insert("libweb".to_owned(), libweb);
        root
    }

    #[test]
    fn a_system_shares_the_data_of_what_its_packages_run_but_not_its_programs() {
        let (_dir, lab, mut packages) = setup();
        with_libweb(&lab, &mut packages);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let target = fs::read_link(root.join("share/libweb/data")).unwrap();
        let inside = packages["libweb"].path.inside();
        assert_eq!(target, Path::new(&format!("{inside}/share/libweb/data")));
        assert!(fs::symlink_metadata(root.join("bin/libweb-tool")).is_err());
        assert!(fs::symlink_metadata(root.join("bin/web")).is_ok());
    }

    #[test]
    fn data_a_system_shares_is_never_left_out_for_not_being_in_the_store() {
        let (dir, lab, mut packages) = setup();
        let data = with_libweb(&lab, &mut packages);
        // What programs run is in an output of its own, and nothing refers to the one with data.
        let library = fake(&lab, "libweb-lib", &[]);
        let web = lab.on_host(&packages["web"].path).join("bin/web");
        fs::write(web, format!("{}/lib/libweb.so\n", library.path.inside())).unwrap();
        let libweb = packages.get_mut("libweb").unwrap();
        libweb.outputs = vec![libweb.path.clone(), library.path];
        let path = libweb.path.clone();
        let model = model(80, false);
        let lowered = |packages: &Packages| {
            lower(&lab, &model, &Kept::plain(&model), packages).map(|lowered| lowered.actions.len())
        };
        assert!(lowered(&packages).is_ok());

        crate::cache::keep_listing(&lab, &path).unwrap();
        fs::rename(&data, dir.path().join("away")).unwrap();
        let error = lowered(&packages).unwrap_err();
        assert!(error.contains("files of `libweb`"), "{error}");

        // One with only a manual has nothing to share, so a system does without it.
        fs::create_dir_all(data.join("share/man/man1")).unwrap();
        fs::remove_file(crate::cache::kept_listing(&lab, &path)).unwrap();
        crate::cache::keep_listing(&lab, &path).unwrap();
        fs::remove_dir_all(&data).unwrap();
        assert!(lowered(&packages).is_ok());
    }

    /// Takes `path` out of the store, as where only its listing came with a system's records.
    fn listed_only(lab: &Lab, path: &StorePath) {
        assert!(crate::cache::keep_listing(lab, path).unwrap());
        fs::remove_dir_all(lab.on_host(path)).unwrap();
    }

    fn lowered(lab: &Lab, packages: &Packages, model: &Value) -> Result<(), String> {
        lower(lab, model, &Kept::plain(model), packages).map(|_| ())
    }

    #[test]
    fn a_build_is_forgotten_only_when_every_cache_said_it_has_none_of_it() {
        let (_dir, lab, packages) = setup();
        let web = &packages["web"];
        let record = crate::fixup::fixed_record(&lab, &StorePath::from_hash(&web.key), true);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, "out=web").unwrap();
        let error = not_brought(&lab, "web", web, &["https://cache".to_owned()]);
        assert!(error.contains("https://cache can't be reached"), "{error}");
        assert!(record.exists());
        let error = not_brought(&lab, "web", web, &[]);
        assert!(error.contains("built the next time"), "{error}");
        assert!(!record.exists());
    }

    #[test]
    fn a_named_package_known_but_not_in_the_store_is_never_left_out() {
        let (_dir, lab, packages) = setup();
        listed_only(&lab, &packages["web"].path);
        let mut model = model(80, false);
        model["units"] = json!({});
        let error = lowered(&lab, &packages, &model).unwrap_err();
        assert!(error.contains("files of `web`"), "{error}");
    }

    #[test]
    fn what_only_a_home_or_foreign_programs_use_is_never_left_out() {
        let mut home = model(80, false);
        home["homes"] = json!({"ann": {"packages": ["tool"]}});
        let mut foreign = model(80, false);
        foreign["base"]["foreign"] = json!({"libraries": ["tool"]});
        for model in [home, foreign] {
            for traced in [false, true] {
                let (_dir, lab, mut packages) = setup();
                packages.insert("glibc".to_owned(), fake(&lab, "glibc", &[]));
                let tool = fake(&lab, "tool", &["tool"]);
                let path = tool.path.clone();
                fs::create_dir_all(lab.on_host(&path).join("lib")).unwrap();
                packages.insert("tool".to_owned(), tool);
                lowered(&lab, &packages, &model).unwrap();
                if traced {
                    crate::cache::trace_only(&lab, &path);
                } else {
                    listed_only(&lab, &path);
                }
                // There's no cache here to get it from.
                let error = lowered(&lab, &packages, &model).unwrap_err();
                let wanted = if traced {
                    "couldn't be fetched"
                } else {
                    "files of `tool`"
                };
                assert!(error.contains(wanted), "{error}");
            }
        }
    }

    #[test]
    fn a_library_output_rebuilt_alone_is_the_one_the_system_links_to() {
        let (_dir, lab, mut packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        for build in ["one", "two"] {
            let library = fake(&lab, build, &[]).path;
            fs::create_dir_all(lab.on_host(&library).join("share/web")).unwrap();
            fs::write(lab.on_host(&library).join("share/web/data"), build).unwrap();
            let web = packages.get_mut("web").unwrap();
            web.outputs = vec![web.path.clone(), library.clone()];
            let outcome = realised(&lab, &mut db, &packages, &model(80, false));
            let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
            assert_eq!(
                fs::read_link(root.join("share/web/data")).unwrap(),
                Path::new(&format!("{}/share/web/data", library.inside()))
            );
        }
    }

    #[test]
    fn what_a_library_output_shares_is_indexed_and_meets_needs_too() {
        let (_dir, lab, mut packages) = setup();
        let library = fake(&lab, "web-lib", &[]).path;
        let applications = lab.on_host(&library).join("share/applications");
        fs::create_dir_all(&applications).unwrap();
        fs::write(applications.join("web.desktop"), "").unwrap();
        packages.get_mut("web").unwrap().outputs.push(library);
        let inputs = index_inputs(&lab, &["web"], &packages, "share/applications");
        assert_eq!(
            inputs,
            [("web.desktop".to_owned(), applications.join("web.desktop"))]
        );
        let model = json!({"needs": {"share/applications/web.desktop": ["why"]}});
        assert!(unmet_needs(&lab, &model, &["web"], &packages).is_empty());
    }

    #[test]
    fn two_packages_may_share_the_same_file_but_not_two_different_ones() {
        for (contents, clash) in [("libweb", false), ("changed", true)] {
            let (_dir, lab, mut packages) = setup();
            with_libweb(&lab, &mut packages);
            let web = lab.on_host(&packages["web"].path).join("share/libweb");
            fs::create_dir_all(&web).unwrap();
            fs::write(web.join("data"), contents).unwrap();
            let model = model(80, false);
            let actions = lower(&lab, &model, &Kept::plain(&model), &packages)
                .unwrap()
                .actions;
            let mut db = Db::open(&db_path(&lab)).unwrap();
            match realise(&lab, &mut db, actions) {
                Ok(_) => assert!(!clash),
                Err(error) => {
                    assert!(clash);
                    let start = "`share/libweb/data` is in two packages with different contents";
                    assert!(error.starts_with(start), "{error}");
                }
            }
        }
    }

    #[test]
    fn data_a_packages_libraries_refer_to_is_shared_from_its_library_output() {
        let (_dir, lab, mut packages) = setup();
        let lib = StorePath::derive("test", &[b"web-lib"]);
        let presets = lab.on_host(&lib).join("share/web/presets");
        fs::create_dir_all(&presets).unwrap();
        fs::write(presets.join("hinting.conf"), "slight").unwrap();
        packages.get_mut("web").unwrap().outputs.push(lib.clone());
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let link = fs::read_link(root.join("share/web/presets/hinting.conf")).unwrap();
        assert_eq!(
            link,
            Path::new(&format!("{}/share/web/presets/hinting.conf", lib.inside()))
        );
    }

    #[test]
    fn a_service_packages_bus_files_and_units_join_the_system_from_its_library_output() {
        let (_dir, lab, mut packages) = setup();
        let lib = StorePath::derive("test", &[b"web-lib"]);
        for (dir, file) in [
            ("share/dbus-1/system-services", "org.web.service"),
            ("share/dbus-1/system.d", "org.web.conf"),
            ("lib/systemd/system", "web-daemon.service"),
        ] {
            fs::create_dir_all(lab.on_host(&lib).join(dir)).unwrap();
            fs::write(lab.on_host(&lib).join(dir).join(file), "").unwrap();
        }
        packages.get_mut("web").unwrap().outputs.push(lib.clone());
        let mut model = model(80, false);
        model["service_packages"] = json!(["web"]);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let lib = lib.inside();
        assert_eq!(
            fs::read_link(root.join("etc/dbus-1/system.d/org.web.conf")).unwrap(),
            Path::new(&format!("{lib}/share/dbus-1/system.d/org.web.conf"))
        );
        assert!(fs::symlink_metadata(root.join("etc/systemd/system/web-daemon.service")).is_ok());
        let conf = fs::read_to_string(root.join("etc/dbus-1/system.d/services.conf")).unwrap();
        assert!(
            conf.contains(&format!("<servicedir>{lib}/share/dbus-1/system-services<")),
            "{conf}"
        );
    }

    #[test]
    fn an_output_a_machine_never_got_takes_no_part_in_what_it_shares() {
        let (_dir, lab, mut packages) = setup();
        // A main output a split left empty, which a cache never sends, beside the library one.
        let gone = StorePath::derive("test", &[b"web-out-gone"]);
        packages.get_mut("web").unwrap().outputs.insert(0, gone);
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert!(fs::symlink_metadata(root.join("bin/web")).is_ok());
    }

    #[test]
    fn programs_a_package_keeps_in_sbin_are_on_the_path_too() {
        let (_dir, lab, packages) = setup();
        let sbin = lab.on_host(&packages["util-linux"].path).join("sbin");
        fs::create_dir_all(&sbin).unwrap();
        fs::write(sbin.join("useradd"), "").unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert!(fs::symlink_metadata(root.join("bin/useradd")).is_ok());
    }

    /// The model with firmware from `web`, as a machine's hardware.
    fn with_hardware(mut model: Value) -> Value {
        model["base"]["kernel"] = json!({
            "initrd_modules": ["nbd"],
            "modprobe": "options nbd nbds_max=2\n",
            "firmware": ["web"],
        });
        model
    }

    #[test]
    fn firmware_joins_the_system() {
        let (_dir, lab, packages) = setup();
        let firmware = lab
            .on_host(&packages["web"].path)
            .join("lib/firmware/zd1211");
        fs::create_dir_all(&firmware).unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &with_hardware(model(80, false)));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let web = packages["web"].path.inside();
        assert_eq!(
            fs::read_link(root.join("firmware/zd1211")).unwrap(),
            Path::new(&format!("{web}/lib/firmware/zd1211"))
        );
    }

    #[test]
    fn microcode_goes_first_in_the_initrd_uncompressed() {
        let (_dir, lab, packages) = setup();
        let microcode = lab
            .on_host(&packages["kmod"].path)
            .join("kernel/x86/microcode");
        fs::create_dir_all(&microcode).unwrap();
        fs::write(microcode.join("AuthenticAMD.bin"), "ucode").unwrap();
        fs::create_dir_all(lab.on_host(&packages["web"].path).join("lib/firmware")).unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let mut model = with_hardware(model(80, false));
        model["base"]["kernel"]["microcode"] = json!({"package": "kmod", "image": "amd-ucode.img"});
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let inside = fs::read_link(root.join("initrd")).unwrap();
        let host = lab
            .work
            .join("store")
            .join(inside.strip_prefix("/wrath/store").unwrap());
        let initrd = fs::read(host).unwrap();
        let start = String::from_utf8_lossy(&initrd[..2048.min(initrd.len())]).into_owned();
        assert!(start.starts_with("070701"), "an uncompressed archive first");
        assert!(start.contains("kernel/x86/microcode/AuthenticAMD.bin"));
    }

    #[test]
    fn a_kernel_its_firmware_or_modules_without_a_recipe_are_missing() {
        let (_dir, lab, packages) = setup();
        let mut model = with_hardware(model(80, false));
        model["base"]["kernel"]["package"] = json!("linux-latest");
        model["base"]["kernel"]["firmware"] = json!(["nofirmware"]);
        model["base"]["kernel"]["module_packages"] = json!(["nomodules"]);
        let lowered = lower(&lab, &model, &Kept::plain(&model), &packages).unwrap();
        for missing in ["linux-latest", "nofirmware", "nomodules"] {
            assert!(
                lowered.skipped.contains(&missing.to_owned()),
                "{missing}: {:?}",
                lowered.skipped
            );
        }
    }

    #[test]
    fn modules_built_for_another_kernel_are_refused() {
        let (_dir, lab, packages) = setup();
        let kernel = lab
            .on_host(&packages["linux"].path)
            .join("lib/modules/7.3.4");
        fs::create_dir_all(&kernel).unwrap();
        let other = lab
            .on_host(&packages["web"].path)
            .join("lib/modules/7.2.0/extra");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("web.ko"), "module").unwrap();
        let error = kernel_modules(&lab, &packages, &["web"]).unwrap_err();
        assert_eq!(
            error,
            "`web` was built for kernel 7.2.0, and the system's is 7.3.4"
        );
    }

    #[test]
    fn a_module_package_that_has_none_says_so() {
        let (_dir, lab, packages) = setup();
        let kernel = lab
            .on_host(&packages["linux"].path)
            .join("lib/modules/7.3.4");
        fs::create_dir_all(&kernel).unwrap();
        let error = kernel_modules(&lab, &packages, &["web"]).unwrap_err();
        assert_eq!(error, "`web` has no kernel modules in `lib/modules`");
    }

    #[test]
    fn a_module_package_cant_replace_one_of_the_kernels_modules() {
        let (_dir, lab, packages) = setup();
        let kernel = lab
            .on_host(&packages["linux"].path)
            .join("lib/modules/7.3.4/kernel");
        fs::create_dir_all(&kernel).unwrap();
        fs::write(kernel.join("zfs.ko"), "kernel's").unwrap();
        let extra = lab
            .on_host(&packages["web"].path)
            .join("lib/modules/7.3.4/kernel");
        fs::create_dir_all(&extra).unwrap();
        fs::write(extra.join("zfs.ko"), "web's").unwrap();
        let error = kernel_modules(&lab, &packages, &["web"]).unwrap_err();
        assert!(
            error.starts_with("`web` has the kernel module file"),
            "{error}"
        );
        assert!(
            error.ends_with("7.3.4/kernel/zfs.ko`, which another has too"),
            "{error}"
        );
    }

    #[test]
    fn without_module_packages_the_kernels_own_modules_are_used() {
        let (_dir, lab, packages) = setup();
        let tree = kernel_modules(&lab, &packages, &[]).unwrap();
        assert_eq!(tree, packages["linux"].path);
    }

    #[test]
    fn a_pool_is_imported_from_where_its_members_are_once_they_are_there() {
        let pool = early::Pool {
            name: "rpool".to_owned(),
            members: vec![
                "/dev/mapper/main0-system".to_owned(),
                "/dev/mapper/main1-system".to_owned(),
                "/dev/disk/by-partlabel/fast0-cache".to_owned(),
            ],
        };
        let unit = pool_import(&pool);
        assert!(unit.contains(
            "ExecStartPre=-@systemd@/bin/udevadm wait --timeout=30 /dev/mapper/main0-system \
             /dev/mapper/main1-system /dev/disk/by-partlabel/fast0-cache\n"
        ));
        assert!(unit.contains(
            "ExecStart=@zfs@/bin/zpool import -N -o cachefile=none -d /dev/disk/by-partlabel \
             -d /dev/mapper rpool\n"
        ));
        assert!(unit.contains("After=cryptsetup.target "));
    }

    #[test]
    fn compiled_locales_are_where_locpath_points() {
        let (_dir, lab, packages) = setup();
        let locale = lab
            .on_host(&packages["web"].path)
            .join("lib/locale/en_US.UTF-8");
        fs::create_dir_all(&locale).unwrap();
        fs::write(locale.join("LC_CTYPE"), "").unwrap();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let link = root.join("lib/locale/en_US.UTF-8");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    }

    #[test]
    fn a_system_links_the_grapes_it_was_built_from() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert_eq!(
            fs::read_link(root.join("grapes")).unwrap(),
            PathBuf::from(packages["grapes"].path.inside())
        );
    }

    #[test]
    fn a_system_calls_itself_wrath() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let release = fs::read_to_string(root.join("etc/os-release")).unwrap();
        assert_eq!(release, "NAME=wrath\nID=wrath\nPRETTY_NAME=wrath\n");
    }

    #[test]
    fn a_system_whose_modules_name_it_keeps_their_name() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let mut model = model(80, false);
        let named = "NAME=\"Acme\"\nID=acme\nPRETTY_NAME=\"Acme OS\"\n";
        model["files"]["/etc/os-release"] = json!({"mode": 0o644, "text": named});
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        assert_eq!(
            fs::read_to_string(root.join("etc/os-release")).unwrap(),
            named
        );
        assert_eq!(crate::image::release_name(named), "Acme OS");
        assert_eq!(crate::image::release_name("NAME=Acme\n"), "Acme");
        assert_eq!(crate::image::release_name(""), "wrath");
    }

    #[test]
    fn a_generation_keeps_the_model_it_was_built_from() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let model = model(80, false);
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let kept = Kept::plain(&model);
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(read("etc/wrath/model.json"), kept.text);
        assert_eq!(read("etc/wrath/model-hash"), kept.hash);
        let built_from: BTreeMap<String, String> =
            serde_json::from_str(&read(PACKAGE_KEYS)).unwrap();
        assert_eq!(
            built_from.get("web"),
            Some(&packages["web"].key),
            "the generation says which key each package it uses was built under"
        );
        assert!(built_from.contains_key("systemd"));
    }

    #[test]
    fn a_generation_keeps_its_configuration_inside_it() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let model = model(80, false);
        let mut kept = Kept::plain(&model);
        kept.configuration = BTreeMap::from([
            ("system.toml".to_owned(), b"[system]\n".to_vec()),
            ("services/web.toml".to_owned(), b"[services.web]\n".to_vec()),
            ("../shared.toml".to_owned(), b"[shared]\n".to_vec()),
        ]);
        let actions = lower(&lab, &model, &kept, &packages).unwrap().actions;
        let outcome = realise(&lab, &mut db, actions).unwrap();
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let config = root.join(CONFIGURATION);
        let read = |path: &str| fs::read_to_string(config.join(path)).unwrap();
        assert_eq!(read("system.toml"), "[system]\n");
        assert_eq!(read("services/web.toml"), "[services.web]\n");
        let mode = fs::metadata(config.join("system.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o400);
        assert!(!root.join("shared.toml").exists());
    }

    #[test]
    fn a_generation_boots_and_switches_through_wrath() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
        assert!(read("init").contains("/bin/wrath\" activate --mode init \"$self\""));
        let switch = read("bin/switch-to-configuration");
        assert!(switch.contains("/bin/wrath\" activate --mode \"$1\" \"$self\""));
        let wrath = packages["wrath"].path.inside();
        assert_eq!(
            fs::read_link(root.join("bin/wrath")).unwrap(),
            Path::new(&format!("{wrath}/bin/wrath"))
        );
        let systemd = packages["systemd"].path.inside();
        assert_eq!(
            fs::read_link(root.join("systemd")).unwrap(),
            Path::new(&systemd)
        );
        for gone in ["switch", "wrappers", "wrappers.list", "restart-on"] {
            assert!(!root.join(gone).exists(), "{gone}");
        }
    }

    #[test]
    fn the_kernel_and_initrd_are_at_the_top_with_the_kernels_options_beside_them() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let mut model = model(80, false);
        model["base"]["boot"] = json!({"kernel_params": ["quiet", "loglevel=3"]});
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let linux = packages["linux"].path.inside();
        assert_eq!(
            fs::read_link(root.join("kernel")).unwrap(),
            Path::new(&format!("{linux}/bzImage"))
        );
        assert!(
            fs::read_link(root.join("initrd"))
                .unwrap()
                .ends_with("initrd")
        );
        let params = fs::read_to_string(root.join("kernel-params")).unwrap();
        assert_eq!(params, "quiet loglevel=3\n");
    }

    #[test]
    fn activation_lists_the_etc_files_with_a_mode_of_their_own() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let mut model = model(80, false);
        model["files"]["/etc/web.key"] = json!({"mode": 0o600, "text": "key\n"});
        let outcome = realised(&lab, &mut db, &packages, &model);
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let text = fs::read_to_string(root.join("activation.json")).unwrap();
        let activation: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(activation["etc_modes"], json!({"web.key": "0600"}));
        let bash = packages["bash"].path.inside();
        assert_eq!(activation["bash"], json!(format!("{bash}/bin/bash")));
        assert_eq!(activation["homes"], json!([]));
    }

    #[test]
    fn every_file_in_a_generation_says_where_it_came_from() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, true));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let found: Vec<String> = crate::fixup::files_under(&root)
            .unwrap()
            .iter()
            .map(|path| path.strip_prefix(&root).unwrap().display().to_string())
            .collect();
        assert!(found.len() > 10, "{found:?}");
        let unexplained: Vec<&String> = found
            .iter()
            .filter(|path| {
                let made = outcome.made.get(path.as_str());
                made.and_then(|made| made["origin"].as_str()).is_none()
            })
            .collect();
        assert!(unexplained.is_empty(), "no origin for {unexplained:?}");
    }

    #[test]
    fn units_use_the_program_from_the_package_and_are_enabled() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let outcome = realised(&lab, &mut db, &packages, &model(80, false));
        let root = lab.on_host(&StorePath::from_hash(&outcome.generation));
        let unit = fs::read_to_string(root.join("etc/systemd/system/web.service")).unwrap();
        let web = packages["web"].path.inside();
        assert!(
            unit.contains(&format!("ExecStart={web}/bin/web -c /etc/web.conf")),
            "{unit}"
        );
        let wants = root.join("etc/systemd/system/multi-user.target.wants/web.service");
        assert_eq!(fs::read_link(wants).unwrap(), Path::new("../web.service"));
    }

    #[test]
    fn records_and_outputs_carry_no_provenance() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        realised(&lab, &mut db, &packages, &model(80, false));
        for query in ["SELECT record FROM actions", "SELECT output FROM outputs"] {
            let mut statement = db.0.prepare(query).unwrap();
            let rows: Vec<String> = statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(!rows.is_empty());
            for text in rows {
                assert!(!text.contains("files./etc/web.conf"), "{text}");
            }
        }
        for entry in fs::read_dir(&objects_of(&lab).dir).unwrap() {
            let text = fs::read_to_string(entry.unwrap().path()).unwrap();
            assert!(!text.contains("files./etc/web.conf"), "{text}");
        }
    }

    #[test]
    fn an_action_whose_objects_were_lost_is_run_again() {
        let (_dir, lab, packages) = setup();
        let mut db = Db::open(&db_path(&lab)).unwrap();
        let first = realised(&lab, &mut db, &packages, &model(80, false));
        let objects = objects_of(&lab).dir;
        let lost: Vec<PathBuf> = fs::read_dir(&objects)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        for object in &lost {
            fs::remove_file(object).unwrap();
        }
        let generation = lab.on_host(&StorePath::from_hash(&first.generation));
        fs::remove_dir_all(&generation).unwrap();

        let again = realised(&lab, &mut db, &packages, &model(80, false));

        assert_eq!(again.generation, first.generation);
        assert!(lost.iter().all(|object| object.is_file()));
        assert!(generation.join("etc/web.conf").is_file());
        assert!(fs::read_dir(&objects).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp")
        }));
    }

    #[test]
    fn an_action_keeps_its_key_when_it_comes_from_somewhere_else() {
        let (_dir, _lab, packages) = setup();
        let one = text("here", "etc/x", 0o644, "x".into(), &[], &packages).unwrap();
        let two = text("there", "etc/x", 0o644, "x".into(), &[], &packages).unwrap();
        assert_eq!(key_of(&one.record), key_of(&two.record));
    }
}

#[cfg(test)]
mod reason_tests {
    use super::*;

    fn described() -> Value {
        json!({
            "recipe": "r1",
            "deps": {"glibc": "g1", "zlib": "z1", "pcre": "p1", "seed": "s"},
            "env": {"OUT": "o1", "WRATH_DEP_zlib": "z1"},
            "sandbox": "s1",
            "around": "a1",
            "settled": null,
        })
    }

    fn why(change: impl Fn(&mut Value)) -> String {
        let mut new = described();
        change(&mut new);
        why_rebuilt(Some(&described()), &new)
    }

    #[test]
    fn a_rebuild_says_what_changed_of_what_its_key_was_worked_out_from() {
        assert_eq!(why_rebuilt(None, &described()), "rebuilt");
        assert_eq!(why(|_| {}), "rebuilt");
        assert_eq!(why(|d| d["recipe"] = json!("r2")), "its recipe changed");
        assert_eq!(why(|d| d["deps"]["zlib"] = json!("z2")), "zlib changed");
        let two = |d: &mut Value| {
            d["deps"]["zlib"] = json!("z2");
            d["deps"]["glibc"] = json!("g2");
        };
        assert_eq!(why(two), "glibc and zlib changed");
        let three = |d: &mut Value| {
            d["deps"]["zlib"] = json!("z2");
            d["deps"]["glibc"] = json!("g2");
            d["deps"]["pcre"] = json!("p2");
        };
        assert_eq!(why(three), "glibc and 2 more changed");
        assert_eq!(why(|d| d["deps"]["jq"] = json!("j1")), "jq changed");
        assert_eq!(
            why(|d| d["sandbox"] = json!("s2")),
            "wrath builds it differently: the sandbox"
        );
        let wrath = |d: &mut Value| {
            d["around"] = json!("a2");
            d["settled"] = json!("rules");
        };
        assert_eq!(
            why(wrath),
            "wrath builds it differently: the script around recipes, what's done after a build"
        );
        assert_eq!(
            why(|d| d["env"]["OUT"] = json!("o2")),
            "wrath builds it differently: its variables"
        );
        // A dependency's path is in its variables, so they aren't a reason of their own.
        let dep_and_env = |d: &mut Value| {
            d["deps"]["zlib"] = json!("z2");
            d["env"]["WRATH_DEP_zlib"] = json!("z2");
        };
        assert_eq!(why(dep_and_env), "zlib changed");
        let both = |d: &mut Value| {
            d["recipe"] = json!("r2");
            d["sandbox"] = json!("s2");
        };
        assert_eq!(
            why(both),
            "its recipe changed; wrath builds it differently: the sandbox"
        );
    }
}

#[cfg(test)]
mod stored_trees {
    use super::*;

    const HELLO: &str = "0123456789abcdef0123456789abcdef01234567-hello";

    fn tree(files: &[(&str, u32, &str)], links: &[(&str, &str)]) -> (Value, Map<String, Value>) {
        let mut entries = Map::new();
        let mut objects = Map::new();
        for (path, mode, text) in files {
            let object = digest(text.as_bytes());
            entries.insert(
                (*path).into(),
                json!({"kind": "file", "mode": mode, "object": object}),
            );
            objects.insert(object, json!(text));
        }
        for (path, target) in links {
            entries.insert((*path).into(), json!({"kind": "link", "target": target}));
        }
        (Value::Object(entries), objects)
    }

    #[test]
    fn a_tree_is_stored_under_the_hash_of_what_it_holds() {
        let work = tempfile::tempdir().unwrap();
        let hello = format!("{STORE_DIR}/{HELLO}/bin/hello");
        let (entries, objects) = tree(
            &[
                ("files/.config/app.toml", 0o644, "a = 1\n"),
                ("bin/run", 0o755, "#!/bin/sh\n"),
            ],
            &[("bin/hello", &hello)],
        );
        let path = store_tree(work.path(), "home", &entries, &objects).unwrap();
        assert!(path.hash().ends_with("-home"));
        let dir = Lab::new(work.path()).on_host(&path);
        let config = dir.join("files/.config/app.toml");
        assert_eq!(fs::read_to_string(&config).unwrap(), "a = 1\n");
        let mode = |file: &Path| fs::metadata(file).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode(&config), mode(&dir.join("bin/run"))), (0o644, 0o755));
        assert_eq!(
            fs::read_link(dir.join("bin/hello")).unwrap(),
            Path::new(&hello)
        );
        // The same tree again is the same path, and what was made for it is gone.
        assert_eq!(
            store_tree(work.path(), "home", &entries, &objects).unwrap(),
            path
        );
        let e2e: Vec<_> = fs::read_dir(work.path().join("e2e"))
            .unwrap()
            .flatten()
            .collect();
        assert!(e2e.is_empty(), "{e2e:?}");
    }

    #[test]
    fn a_tree_stays_inside_itself_and_links_only_into_the_store() {
        let work = tempfile::tempdir().unwrap();
        let refused = |entries: Value, objects: Map<String, Value>| {
            store_tree(work.path(), "home", &entries, &objects).unwrap_err()
        };
        for path in ["../etc/passwd", "/etc/passwd", "a//b", "a/./b", ""] {
            let (entries, objects) = tree(&[(path, 0o644, "x")], &[]);
            assert!(
                refused(entries, objects).contains("isn't a path inside"),
                "{path}"
            );
        }
        let (entries, objects) = tree(&[("bin/su", 0o4755, "x")], &[]);
        assert!(refused(entries, objects).contains("0777 at most"));
        for target in [
            "/etc/shadow",
            "../../x",
            "a/../../../x",
            "/wrath/store/x/../../etc",
            "/wrath/store/",
        ] {
            let (entries, objects) = tree(&[], &[("dir/link", target)]);
            assert!(
                refused(entries, objects).contains("go into /wrath/store"),
                "{target}"
            );
        }
        for target in ["../inside", "inside", "x/../inside"] {
            assert!(links_inside("dir/link", target), "{target}");
        }
        let (entries, mut objects) = tree(&[("a", 0o644, "x")], &[]);
        let object = objects.keys().next().unwrap().clone();
        objects.insert(object.clone(), json!("y"));
        assert!(refused(entries.clone(), objects.clone()).contains("isn't what its hash says"));
        objects.remove(&object);
        assert!(refused(entries, objects).contains("without its text"));
        assert!(refused(json!({}), Map::new()).contains("between one and"));
        let (entries, objects) = tree(&[("a", 0o644, "x")], &[]);
        assert!(
            store_tree(work.path(), "Home/../x", &entries, &objects)
                .unwrap_err()
                .contains("isn't a kind of tree")
        );
        assert!(!work.path().join("store").exists());
    }

    #[test]
    fn nothing_in_a_tree_is_under_one_of_its_links_or_files() {
        let work = tempfile::tempdir().unwrap();
        let other = work
            .path()
            .join("store/0000000000000000000000000000000000000000-wrath/bin");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("wrath"), "root's").unwrap();
        let target = "/wrath/store/0000000000000000000000000000000000000000-wrath/bin";
        let (entries, objects) = tree(&[("x/wrath", 0o755, "mine")], &[("x", target)]);
        let error = store_tree(work.path(), "home", &entries, &objects).unwrap_err();
        assert!(error.contains("`x/wrath` is under `x`"), "{error}");
        assert_eq!(fs::read_to_string(other.join("wrath")).unwrap(), "root's");
        let (entries, objects) = tree(&[("a", 0o644, "x"), ("a/b", 0o644, "y")], &[]);
        let error = store_tree(work.path(), "home", &entries, &objects).unwrap_err();
        assert!(error.contains("`a/b` is under `a`"), "{error}");
    }
}
