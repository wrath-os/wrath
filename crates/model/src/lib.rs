//! The resolved model: a complete description of one machine with no logic, references or
//! defaults left in it. It is what every backend consumes, and its hash identifies the system.
//!
//! The model leaves out provenance (which file or module set what), so moving a value from one
//! file to another doesn't change the system. This is a first draft; the format is versioned.

mod configuration;
mod hardware;
mod lock;
mod networks;
mod plan;
mod read;

use std::collections::{BTreeMap, BTreeSet};

use wrath_eval::{
    Evaluation, Overridden, Reload, RuntimePart, Section, Template, Unit, UnitAction, Value,
    Wrapper, formats,
};

pub use configuration::Configuration;
pub use hardware::Hardware;
pub use lock::{Ids, LOCK_FILE, Lock, Source, WRATH_SOURCE, package_source};
pub use plan::{Activation, Change, ChangeKind, Plan, Tier, plan, rebuilt};

/// The version of the model format, part of the hash.
pub const VERSION: i64 = 14;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Model {
    /// Every option with a value, by dotted path.
    pub options: BTreeMap<String, Value>,
    pub packages: BTreeSet<String>,
    pub files: BTreeMap<String, File>,
    pub units: BTreeMap<String, Unit>,
    /// Settings for the base system the backend provides, such as `audio` or `session`.
    pub base: BTreeMap<String, Value>,
    /// Files that make services the system provides reload or restart, by service and action.
    pub triggers: BTreeMap<(String, UnitAction), BTreeSet<String>>,
    /// Machine values the configuration refers to, such as `facts.cpu.count`, filled in on the
    /// machine.
    pub machine: BTreeSet<String>,
    /// Secrets decrypted on the machine, by name.
    pub secrets: BTreeMap<String, Secret>,
    /// What goes in users' homes, by user.
    pub homes: BTreeMap<String, Home>,
    /// Where packages come from, by name. A source the lock doesn't pin has no hash.
    pub sources: BTreeMap<String, Source>,
    /// The binary caches builds are fetched from, by name, with the keys trusted to sign what
    /// each holds. Which caches and keys a machine trusts is part of what it runs.
    pub caches: BTreeMap<String, Cache>,
    /// Files with secrets in them, by path, filled in on the machine.
    pub templates: BTreeMap<String, Template>,
    /// Files only read when a user logs in, by path as plans show them.
    pub next_login: BTreeSet<String>,
    /// Programs' own settings, which a bad edit can't lock anyone out with, so watching applies
    /// changes to them without asking, by path as plans show them.
    pub setting_files: BTreeSet<String>,
    /// How running programs pick up changes to the files they read, by path as plans show them.
    pub reloads: BTreeMap<String, Reload>,
    /// Files of a program's own that go over files in homes when they're there, by the home
    /// file's path as plans show it.
    pub overridden: BTreeMap<String, Overridden>,
    /// Packages whose units, users, tmpfiles, udev rules and D-Bus services join the system.
    pub service_packages: BTreeSet<String>,
    /// Units the service packages ship that the system enables, with the targets that want each,
    /// or none to follow its [Install] section.
    pub enabled: BTreeMap<String, BTreeSet<String>>,
    /// Likewise for user units, enabled for every user.
    pub enabled_user: BTreeMap<String, BTreeSet<String>>,
    /// Programs in `/run/wrath/wrappers/bin` with their own owner and mode, by name.
    pub wrappers: BTreeMap<String, Wrapper>,
    /// Packages built differently from how their source builds them, by the name they go by.
    pub builds: BTreeMap<String, Build>,
    /// Commands modules add to `wrath`, by name, such as `unlock enroll`.
    pub commands: BTreeMap<String, Command>,
    /// What has a say before and after a switch that disrupts it, by the module that declares it.
    pub guards: BTreeMap<String, Guard>,
    /// Files a package the system has must ship, by their path among what packages share, each
    /// with what needs it.
    pub needs: BTreeMap<String, BTreeSet<String>>,
    /// The source of the platform the system builds on, or `None` for wrath's own modules.
    pub platform: Option<String>,
    /// The hardware profile it's built for, which the machine has to fit.
    pub hardware: Option<Hardware>,
    /// The files of the configuration it came from, for its generation to keep.
    pub configuration: Configuration,
    /// The machine's own configuration as a live system, which its base partition boots, when
    /// its disks have one. Building the generation builds it too, and links it in.
    pub live: Option<Box<Model>>,
}

/// A binary cache a system fetches builds from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    /// A directory, or an `http(s)://` URL.
    pub url: String,
    /// The keys trusted to sign what it holds, as `name:hex`.
    pub keys: Vec<String>,
}

/// A command a module adds to `wrath`, which runs a program from the module's source with a `PATH`
/// of only the packages it uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    /// The module that adds it.
    pub module: String,
    pub doc: String,
    /// The program, a script starting with `#!`.
    pub text: String,
    pub uses: BTreeSet<String>,
    /// What it gets in the file `WRATH_INPUT` names.
    pub input: Value,
    pub root: bool,
    pub operation: bool,
}

impl Command {
    fn to_value(&self) -> Value {
        let uses = self.uses.iter().cloned().map(Value::Str).collect();
        table([
            ("module", Value::Str(self.module.clone())),
            ("doc", Value::Str(self.doc.clone())),
            ("text", Value::Str(self.text.clone())),
            ("uses", Value::List(uses)),
            ("input", self.input.clone()),
            ("root", Value::Bool(self.root)),
            ("operation", Value::Bool(self.operation)),
        ])
    }
}

/// Commands that run around a switch which stops or restarts one of `units`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guard {
    pub units: BTreeSet<String>,
    pub before: String,
    pub after: Option<String>,
}

impl Guard {
    fn to_value(&self) -> Value {
        let units = self.units.iter().cloned().map(Value::Str).collect();
        let mut fields = vec![
            ("units", Value::List(units)),
            ("before", Value::Str(self.before.clone())),
        ];
        fields.extend(self.after.clone().map(|after| ("after", Value::Str(after))));
        Value::Table(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }
}

/// A package built with other options or patches than its source's.
#[derive(Debug, Clone, PartialEq)]
pub struct Build {
    /// The package it starts from.
    pub package: String,
    /// Values for the options the package's build takes, by name.
    pub options: BTreeMap<String, Value>,
    /// The text of each patch, in the order they apply.
    pub patches: Vec<String>,
}

impl Build {
    pub(crate) fn to_value(&self) -> Value {
        table([
            ("package", Value::Str(self.package.clone())),
            ("options", Value::Table(self.options.clone())),
            (
                "patches",
                Value::List(self.patches.iter().cloned().map(Value::Str).collect()),
            ),
        ])
    }

    /// What identifies this build in the lock. Changes when the build's description does.
    pub fn hash(&self) -> String {
        let canonical = formats::json(&self.to_value())
            .expect("a build without runtime values renders as JSON");
        blake3::hash(canonical.as_bytes()).to_hex().to_string()
    }
}

/// A user's files, by path as `~/.config/git/config`, packages and user units.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Home {
    pub files: BTreeMap<String, File>,
    pub packages: BTreeSet<String>,
    pub units: BTreeMap<String, Unit>,
    /// Files with secrets in them, by path as `~/.netrc`.
    pub templates: BTreeMap<String, Template>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub mode: u32,
    pub text: String,
}

/// A secret, decrypted on the machine to `/run/wrath/secrets/<name>`.
#[derive(Debug, Clone, Eq)]
pub struct Secret {
    /// The encrypted file where the system is built. It isn't part of the hash, so moving the
    /// configuration doesn't change the system.
    pub source: String,
    /// The BLAKE3 hash of the encrypted contents, which changes when the secret does.
    pub hash: String,
    pub owner: String,
    /// The owner's group when unset.
    pub group: Option<String>,
    pub mode: u32,
    /// Another path linked to the decrypted file.
    pub link: Option<String>,
    /// The one machine that decrypts it, when only one does, such as its Secure Boot keys. The
    /// switch decrypts it itself, when it needs it.
    pub machine: Option<String>,
}

/// Secrets are the same when everything but where the encrypted file is matches.
impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
            && self.owner == other.owner
            && self.group == other.group
            && self.mode == other.mode
            && self.link == other.link
            && self.machine == other.machine
    }
}

impl Model {
    pub fn from_evaluation(evaluation: &Evaluation) -> Self {
        let mut model = Self {
            options: evaluation
                .options()
                .iter()
                .map(|(path, resolved)| (path.to_string(), resolved.value.clone()))
                .collect(),
            machine: evaluation
                .options()
                .values()
                .flat_map(|resolved| machine_values(&resolved.value))
                .collect(),
            sources: evaluation
                .declared_sources()
                .iter()
                .map(|(name, source)| (name.clone(), Source::follow(&source.url)))
                .collect(),
            caches: evaluation
                .declared_caches()
                .iter()
                .map(|(name, cache)| {
                    let cache = Cache {
                        url: cache.url.clone(),
                        keys: cache.keys.clone(),
                    };
                    (name.clone(), cache)
                })
                .collect(),
            platform: match evaluation.platform() {
                wrath_eval::Platform::Grapes => None,
                wrath_eval::Platform::Source { name, .. } => Some(name.clone()),
            },
            hardware: Hardware::from_evaluation(evaluation),
            ..Self::default()
        };
        for rendered in evaluation.modules() {
            let output = &rendered.output;
            model.packages.extend(output.packages.iter().cloned());
            model.files.extend(files_of(&output.files));
            for (user, home) in &output.homes {
                let ours = model.homes.entry(user.clone()).or_default();
                ours.files.extend(files_of(&home.files));
                ours.packages.extend(home.packages.iter().cloned());
                ours.units.extend(home.units.clone());
                ours.templates.extend(home.templates.clone());
            }
            model.base.extend(output.base.clone());
            model.units.extend(output.units.clone());
            model.templates.extend(output.templates.clone());
            model.next_login.extend(output.next_login.clone());
            model.setting_files.extend(output.setting_files.clone());
            model.reloads.extend(output.reloads.clone());
            model.overridden.extend(output.overridden.clone());
            model
                .service_packages
                .extend(output.service_packages.clone());
            for (name, build) in &output.builds {
                let patches = build
                    .patches
                    .iter()
                    .map(|path| evaluation.patches()[path].clone());
                let build = Build {
                    package: build.package.clone(),
                    options: build.options.clone(),
                    patches: patches.collect(),
                };
                model.builds.insert(name.clone(), build);
            }
            for (ours, theirs) in [
                (&mut model.enabled, &output.enabled),
                (&mut model.enabled_user, &output.enabled_user),
                (&mut model.needs, &output.needs),
            ] {
                for (unit, targets) in theirs {
                    ours.entry(unit.clone())
                        .or_default()
                        .extend(targets.iter().cloned());
                }
            }
            model.wrappers.extend(output.wrappers.clone());
            model
                .commands
                .extend(output.commands.iter().map(|(name, command)| {
                    let command = Command {
                        module: rendered.name.clone(),
                        doc: command.doc.clone(),
                        text: command.text.clone(),
                        uses: command.uses.clone(),
                        input: command.input.clone(),
                        root: command.root,
                        operation: command.operation,
                    };
                    (name.clone(), command)
                }));
            model.guards.extend(output.guard.iter().map(|guard| {
                let guard = Guard {
                    units: guard.units.clone(),
                    before: guard.before.clone(),
                    after: guard.after.clone(),
                };
                (rendered.name.clone(), guard)
            }));
            model
                .secrets
                .extend(output.secrets.iter().map(|(name, declared)| {
                    let file = &evaluation.secret_files()[name];
                    let secret = Secret {
                        source: file.source.clone(),
                        hash: file.hash.clone(),
                        owner: declared.owner.clone(),
                        group: declared.group.clone(),
                        mode: declared.mode,
                        link: declared.link.clone(),
                        machine: None,
                    };
                    (name.clone(), secret)
                }));
            for (trigger, paths) in &output.triggers {
                model
                    .triggers
                    .entry(trigger.clone())
                    .or_default()
                    .extend(paths.iter().cloned());
            }
        }
        model
            .secrets
            .extend(evaluation.machine_secrets().iter().map(|(name, secret)| {
                let secret = Secret {
                    source: secret.file.source.clone(),
                    hash: secret.file.hash.clone(),
                    owner: "root".to_owned(),
                    group: None,
                    mode: 0o400,
                    link: None,
                    machine: Some(secret.machine.clone()),
                };
                (name.clone(), secret)
            }));
        // A file that restarts a unit the configuration renders is one more file the unit reads.
        model.triggers.retain(|(unit, action), paths| {
            let restarted = model
                .units
                .get_mut(unit)
                .filter(|_| *action == UnitAction::Restart);
            let Some(unit) = restarted else {
                return true;
            };
            unit.restart_on.append(paths);
            false
        });
        let templates = model.templates.values().chain(
            model
                .homes
                .values()
                .flat_map(|home| home.templates.values()),
        );
        model
            .machine
            .extend(templates.flat_map(|template| machine_parts(&template.parts)));
        let mut hidden = BTreeSet::new();
        hide_noting(&mut model.to_value(), &mut hidden);
        model.configuration = configuration::kept(evaluation, &hidden);
        model
    }

    /// The model with the sources `lock` pins. A source the configuration names gets the lock's
    /// pin while its URL is the one locked; a different URL stays unpinned until it's locked
    /// again. Wrath's own source, which the configuration needn't name, keeps the lock's pin.
    pub fn with_lock(mut self, lock: &Lock) -> Self {
        for (name, locked) in &lock.sources {
            match self.sources.get_mut(name) {
                Some(source) if source.url == locked.url => *source = locked.clone(),
                None if name == WRATH_SOURCE => {
                    self.sources.insert(name.clone(), locked.clone());
                }
                _ => {}
            }
        }
        self
    }

    /// Whether wrath and every source the configuration names are pinned, so nothing needs
    /// fetching.
    pub fn is_locked(&self) -> bool {
        self.sources.contains_key(WRATH_SOURCE) && self.sources.values().all(Source::is_locked)
    }

    /// The uids and gids the accounts were given, for the lock to keep, as a module recorded them
    /// in the base setting `ids`.
    pub fn ids(&self) -> crate::Ids {
        self.base
            .get("ids")
            .and_then(crate::Ids::from_value)
            .unwrap_or_default()
    }

    /// The system's and every user's packages, each once.
    pub fn all_packages(&self) -> impl Iterator<Item = &str> {
        let users = self.homes.values().flat_map(|home| &home.packages);
        self.packages
            .iter()
            .chain(users)
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            .into_iter()
    }

    /// The model as one value, with runtime values spelled out as tables.
    pub fn to_value(&self) -> Value {
        let packages = self
            .packages
            .iter()
            .map(|name| Value::Str(name.clone()))
            .collect();
        let homes = self
            .homes
            .iter()
            .map(|(user, home)| {
                let packages = home.packages.iter().cloned().map(Value::Str).collect();
                let home = table([
                    ("files", files_value(&home.files)),
                    ("packages", Value::List(packages)),
                    ("units", units_value(&home.units)),
                    ("templates", templates_value(&home.templates)),
                ]);
                (user.clone(), home)
            })
            .collect();
        let mut triggers: BTreeMap<String, Value> = BTreeMap::new();
        for ((unit, action), paths) in &self.triggers {
            let Value::Table(actions) = triggers
                .entry(unit.clone())
                .or_insert_with(|| Value::Table(BTreeMap::new()))
            else {
                unreachable!("each unit's entry is a table");
            };
            let paths = paths.iter().cloned().map(Value::Str).collect();
            actions.insert(action.as_str().to_owned(), Value::List(paths));
        }
        let secrets = self
            .secrets
            .iter()
            .map(|(name, secret)| {
                let mut entries = BTreeMap::from([
                    ("hash".to_owned(), Value::Str(secret.hash.clone())),
                    ("owner".to_owned(), Value::Str(secret.owner.clone())),
                    ("mode".to_owned(), Value::Int(i64::from(secret.mode))),
                ]);
                if let Some(group) = &secret.group {
                    entries.insert("group".to_owned(), Value::Str(group.clone()));
                }
                if let Some(link) = &secret.link {
                    entries.insert("link".to_owned(), Value::Str(link.clone()));
                }
                if let Some(machine) = &secret.machine {
                    entries.insert("machine".to_owned(), Value::Str(machine.clone()));
                }
                (name.clone(), Value::Table(entries))
            })
            .collect();
        let sources = self
            .sources
            .iter()
            .map(
                |(
                    name,
                    Source {
                        url,
                        rev,
                        hash,
                        date,
                    },
                )| {
                    let mut entry = BTreeMap::from([
                        ("url".to_owned(), Value::Str(url.clone())),
                        ("hash".to_owned(), Value::Str(hash.clone())),
                    ]);
                    if let Some(rev) = rev {
                        entry.insert("rev".to_owned(), Value::Str(rev.clone()));
                    }
                    if let Some(date) = date {
                        entry.insert("date".to_owned(), Value::Str(date.clone()));
                    }
                    (name.clone(), Value::Table(entry))
                },
            )
            .collect();
        let next_login = self.next_login.iter().cloned().map(Value::Str).collect();
        let service_packages = self
            .service_packages
            .iter()
            .cloned()
            .map(Value::Str)
            .collect();
        let mut model = table([
            ("version", Value::Int(VERSION)),
            ("sources", Value::Table(sources)),
            ("templates", templates_value(&self.templates)),
            ("next_login", Value::List(next_login)),
            ("service_packages", Value::List(service_packages)),
            ("enabled", enabled_value(&self.enabled)),
            ("enabled_user", enabled_value(&self.enabled_user)),
            ("wrappers", wrappers_value(&self.wrappers)),
            ("builds", builds_value(&self.builds)),
            ("secrets", Value::Table(secrets)),
            ("triggers", Value::Table(triggers)),
            ("options", spell_out_entries(&self.options)),
            ("packages", Value::List(packages)),
            ("files", files_value(&self.files)),
            ("homes", Value::Table(homes)),
            ("units", units_value(&self.units)),
            ("base", spell_out_entries(&self.base)),
            (
                "machine",
                Value::List(self.machine.iter().cloned().map(Value::Str).collect()),
            ),
        ]);
        // Settings, reloads, what goes over files, commands, guards, caches, a platform other
        // than wrath's and a hardware profile are only written when there are any, so models built
        // before them keep their hash.
        if !self.setting_files.is_empty()
            && let Value::Table(fields) = &mut model
        {
            let settings = self.setting_files.iter().cloned().map(Value::Str).collect();
            fields.insert("setting_files".to_owned(), Value::List(settings));
        }
        if !self.commands.is_empty()
            && let Value::Table(fields) = &mut model
        {
            let commands = self.commands.iter();
            let commands = commands.map(|(name, command)| (name.clone(), command.to_value()));
            fields.insert("commands".to_owned(), Value::Table(commands.collect()));
        }
        if !self.reloads.is_empty()
            && let Value::Table(fields) = &mut model
        {
            let reloads = self.reloads.iter();
            let reloads = reloads.map(|(path, reload)| (path.clone(), reload.to_value()));
            fields.insert("reloads".to_owned(), Value::Table(reloads.collect()));
        }
        if !self.overridden.is_empty()
            && let Value::Table(fields) = &mut model
        {
            let overridden = self.overridden.iter();
            let overridden = overridden.map(|(path, by)| (path.clone(), by.to_value()));
            fields.insert("overridden".to_owned(), Value::Table(overridden.collect()));
        }
        if !self.guards.is_empty()
            && let Value::Table(fields) = &mut model
        {
            let guards = self.guards.iter();
            let guards = guards.map(|(module, guard)| (module.clone(), guard.to_value()));
            fields.insert("guards".to_owned(), Value::Table(guards.collect()));
        }
        if !self.needs.is_empty()
            && let Value::Table(fields) = &mut model
        {
            fields.insert("needs".to_owned(), enabled_value(&self.needs));
        }
        if !self.caches.is_empty()
            && let Value::Table(fields) = &mut model
        {
            let caches = self.caches.iter().map(|(name, cache)| {
                let keys = cache.keys.iter().cloned().map(Value::Str).collect();
                let entry = table([
                    ("url", Value::Str(cache.url.clone())),
                    ("keys", Value::List(keys)),
                ]);
                (name.clone(), entry)
            });
            fields.insert("caches".to_owned(), Value::Table(caches.collect()));
        }
        if let (Value::Table(fields), Some(platform)) = (&mut model, &self.platform) {
            fields.insert("platform".to_owned(), Value::Str(platform.clone()));
        }
        if let (Value::Table(fields), Some(hardware)) = (&mut model, &self.hardware) {
            fields.insert("hardware".to_owned(), hardware.to_value());
        }
        model
    }

    /// The secrets a unit uses: those whose decrypted path it mentions, and those in files with
    /// secrets that it restarts on. The unit restarts when one changes.
    pub fn secrets_of(&self, unit: &Unit) -> BTreeSet<&str> {
        let text = unit.text();
        let mentioned = self.secrets.keys().filter(|name| {
            let path = format!("{}/{name}", wrath_eval::SECRETS_DIR);
            text.match_indices(&path).any(|(at, _)| {
                !text[at + path.len()..]
                    .starts_with(|c: char| c.is_alphanumeric() || "-_.".contains(c))
            })
        });
        let in_templates = unit
            .restart_on
            .iter()
            .filter_map(|path| self.templates.get(path))
            .flat_map(|template| &template.parts)
            .filter_map(|part| match part {
                RuntimePart::Secret(name) | RuntimePart::QuotedSecret(name) => Some(name),
                RuntimePart::Text(_) | RuntimePart::Machine(_) | RuntimePart::QuotedMachine(_) => {
                    None
                }
            });
        mentioned.chain(in_templates).map(String::as_str).collect()
    }

    /// The canonical serialization: JSON with sorted keys, everything in it, which only the
    /// builder reads.
    pub fn canonical(&self) -> String {
        formats::json(&self.to_value()).expect("a model without runtime values renders as JSON")
    }

    /// The canonical serialization with what only root may read hidden, as a generation keeps
    /// it where anyone can read it: password hashes, and the text of files only their owner may
    /// read. Each becomes its hash, which changes when it does.
    pub fn shown(&self) -> String {
        let mut value = self.to_value();
        hide(&mut value);
        formats::json(&value).expect("a model without runtime values renders as JSON")
    }

    /// The model as [`Model::shown`] keeps it, for comparing with one read back from a
    /// generation.
    pub fn redacted(&self) -> Self {
        Self::from_json(&self.shown()).expect("a shown model reads back")
    }

    /// The BLAKE3 hash of [`Model::shown`], in hex: the same for a model and the one read back
    /// from its generation.
    pub fn hash(&self) -> String {
        blake3::hash(self.shown().as_bytes()).to_hex().to_string()
    }
}

/// What a hidden value starts with, before its hash.
const HIDDEN: &str = "hidden:blake3:";

/// Whether `text` is a value [`hide`] made: [`HIDDEN`] and a hash, nothing else, so a secret
/// that only starts the same way is still hidden.
fn is_hidden(text: &str) -> bool {
    text.strip_prefix(HIDDEN)
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn hidden_form(text: &str) -> String {
    format!("{HIDDEN}{}", blake3::hash(text.as_bytes()).to_hex())
}

/// Hides what only root may read in `value`, a model as [`Model::to_value`] makes it: password
/// hashes, under keys ending in `hashed_password`, and the text of each file whose mode doesn't
/// let everyone read it. The same text anywhere else, such as the option it was set by, is
/// hidden too.
fn hide(value: &mut Value) {
    let mut hidden = BTreeSet::new();
    hide_noting(value, &mut hidden);
    hidden.remove("");
    hide_copies(value, &hidden);
}

fn hide_copies(value: &mut Value, hidden: &BTreeSet<String>) {
    match value {
        Value::Str(text) if hidden.contains(text.as_str()) => {
            *text = hidden_form(text);
        }
        Value::Table(fields) => fields
            .values_mut()
            .for_each(|field| hide_copies(field, hidden)),
        Value::List(items) => items.iter_mut().for_each(|item| hide_copies(item, hidden)),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) | Value::Runtime(_) => {}
    }
}

/// [`hide`], adding to `hidden` each text it hides.
fn hide_noting(value: &mut Value, hidden: &mut BTreeSet<String>) {
    match value {
        Value::Table(fields) => {
            let private = matches!(fields.get("mode"), Some(Value::Int(mode)) if mode & 0o004 == 0);
            for (key, field) in fields.iter_mut() {
                let secret = key.ends_with("hashed_password") || (private && key == "text");
                match field {
                    Value::Str(text) if secret && !is_hidden(text) => {
                        hidden.insert(text.clone());
                        *text = hidden_form(text);
                    }
                    _ => hide_noting(field, hidden),
                }
            }
        }
        Value::List(items) => items.iter_mut().for_each(|item| hide_noting(item, hidden)),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) | Value::Runtime(_) => {}
    }
}

fn files_of(
    files: &BTreeMap<String, wrath_eval::File>,
) -> impl Iterator<Item = (String, File)> + '_ {
    files.iter().map(|(path, file)| {
        let file = File {
            mode: file.mode,
            text: file.text.clone(),
        };
        (path.clone(), file)
    })
}

fn files_value(files: &BTreeMap<String, File>) -> Value {
    Value::Table(
        files
            .iter()
            .map(|(path, file)| {
                let file = table([
                    ("mode", Value::Int(i64::from(file.mode))),
                    ("text", Value::Str(file.text.clone())),
                ]);
                (path.clone(), file)
            })
            .collect(),
    )
}

fn units_value(units: &BTreeMap<String, Unit>) -> Value {
    Value::Table(
        units
            .iter()
            .map(|(name, unit)| {
                let sections = unit.sections.iter().map(section_value).collect();
                let restart_on = unit.restart_on.iter().cloned().map(Value::Str).collect();
                let unit = table([
                    ("sections", Value::List(sections)),
                    ("restart_on", Value::List(restart_on)),
                ]);
                (name.clone(), unit)
            })
            .collect(),
    )
}

/// Each enabled unit with the targets that want it.
pub fn enabled_value(enabled: &BTreeMap<String, BTreeSet<String>>) -> Value {
    Value::Table(
        enabled
            .iter()
            .map(|(unit, targets)| {
                let targets = targets.iter().cloned().map(Value::Str).collect();
                (unit.clone(), Value::List(targets))
            })
            .collect(),
    )
}

/// The builds as the model and the backend read them.
pub fn builds_value(builds: &BTreeMap<String, Build>) -> Value {
    Value::Table(
        builds
            .iter()
            .map(|(name, build)| (name.clone(), build.to_value()))
            .collect(),
    )
}

fn wrappers_value(wrappers: &BTreeMap<String, Wrapper>) -> Value {
    Value::Table(
        wrappers
            .iter()
            .map(|(name, wrapper)| {
                let entry = table([
                    ("source", Value::Str(wrapper.source.clone())),
                    ("owner", Value::Str(wrapper.owner.clone())),
                    ("group", Value::Str(wrapper.group.clone())),
                    ("mode", Value::Int(i64::from(wrapper.mode))),
                ]);
                (name.clone(), entry)
            })
            .collect(),
    )
}

fn templates_value(templates: &BTreeMap<String, Template>) -> Value {
    Value::Table(
        templates
            .iter()
            .map(|(path, template)| {
                let mut entries = BTreeMap::from([
                    ("parts".to_owned(), spell_out_parts(&template.parts)),
                    ("owner".to_owned(), Value::Str(template.owner.clone())),
                    ("mode".to_owned(), Value::Int(i64::from(template.mode))),
                ]);
                if let Some(group) = &template.group {
                    entries.insert("group".to_owned(), Value::Str(group.clone()));
                }
                (path.clone(), Value::Table(entries))
            })
            .collect(),
    )
}

fn table<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Table(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

/// A unit section as `{ name, entries = [[key, value], ...] }`.
fn section_value(section: &Section) -> Value {
    let entries = section
        .entries
        .iter()
        .map(|(key, value)| Value::List(vec![Value::Str(key.clone()), Value::Str(value.clone())]))
        .collect();
    table([
        ("name", Value::Str(section.name.clone())),
        ("entries", Value::List(entries)),
    ])
}

/// Runtime parts as a list of tables like `{ text = ".." }`, `{ secret = ".." }` and
/// `{ machine = "facts.cpu.count" }`.
pub fn spell_out_parts(parts: &[RuntimePart]) -> Value {
    Value::List(
        parts
            .iter()
            .map(|part| {
                let (kind, text) = match part {
                    RuntimePart::Text(text) => ("text", text),
                    RuntimePart::Secret(name) => ("secret", name),
                    RuntimePart::QuotedSecret(name) => ("quoted_secret", name),
                    RuntimePart::Machine(path) => ("machine", path),
                    RuntimePart::QuotedMachine(path) => ("quoted_machine", path),
                };
                table([(kind, Value::Str(text.clone()))])
            })
            .collect(),
    )
}

/// Replaces runtime values with tables naming their parts, so the model renders as plain data.
fn spell_out(value: &Value) -> Value {
    match value {
        Value::Runtime(parts) => table([("runtime", spell_out_parts(parts))]),
        Value::List(items) => Value::List(items.iter().map(spell_out).collect()),
        Value::Table(entries) => spell_out_entries(entries),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) => value.clone(),
    }
}

fn spell_out_entries(entries: &BTreeMap<String, Value>) -> Value {
    Value::Table(
        entries
            .iter()
            .map(|(key, value)| (key.clone(), spell_out(value)))
            .collect(),
    )
}

#[cfg(test)]
mod tests;

/// The machine values in `value`, such as `machine.name`, by dotted path.
fn machine_values(value: &Value) -> Vec<String> {
    match value {
        Value::Runtime(parts) => machine_parts(parts),
        Value::List(items) => items.iter().flat_map(machine_values).collect(),
        Value::Table(entries) => entries.values().flat_map(machine_values).collect(),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_) => Vec::new(),
    }
}

fn machine_parts(parts: &[RuntimePart]) -> Vec<String> {
    parts
        .iter()
        .filter_map(|part| match part {
            RuntimePart::Machine(path) | RuntimePart::QuotedMachine(path) => Some(path.clone()),
            RuntimePart::Text(_) | RuntimePart::Secret(_) | RuntimePart::QuotedSecret(_) => None,
        })
        .collect()
}
