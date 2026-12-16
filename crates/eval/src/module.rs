//! The host API between the evaluator and modules, independent of the language modules are
//! written in.
//!
//! A module declares options, names the option prefixes it may set, and renders: it reads
//! options through a [`ConfigReader`] and returns settings for other options plus the files,
//! units and packages it contributes. A module cannot read anything under the prefixes it sets,
//! so contributions only ever flow one way.

use std::collections::{BTreeMap, BTreeSet};

use crate::diag::Diagnostic;
use crate::load::ConfigKind;
use crate::path::OptionPath;
use crate::schema::OptionSpec;
use crate::source::Span;
use crate::value::{RuntimePart, Value};
use crate::walk::Level;

/// A call that reads or writes an option, and where it is when that's in the module's own file.
#[derive(Debug, Clone)]
pub struct OptionUse {
    pub path: OptionPath,
    pub at: Option<Span>,
}

/// The calls in a module's code that read and write options.
#[derive(Debug, Clone, Default)]
pub struct OptionUses {
    pub reads: Vec<OptionUse>,
    pub writes: Vec<OptionUse>,
    /// Fields taken from values read, as `ctx.read("services.ssh")["port"]` is
    /// `services.ssh.port`.
    pub fields: Vec<OptionUse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModuleId(pub(crate) u32);

impl ModuleId {
    pub(crate) fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).expect("fewer than 2^32 modules"))
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

pub trait Module {
    fn name(&self) -> &str;

    /// Options the module declares, by absolute path.
    fn options(&self) -> Vec<(OptionPath, OptionSpec)>;

    /// Option prefixes the module may set.
    fn writes(&self) -> Vec<OptionPath>;

    /// Where the module's code reads and writes options, as far as it can be told before it
    /// runs, so a cycle between modules is found when they load.
    fn option_uses(&self) -> OptionUses {
        OptionUses::default()
    }

    /// The kinds of configuration the module belongs to.
    fn configurations(&self) -> &[ConfigKind] {
        &[ConfigKind::System]
    }

    fn render(&self, config: &mut dyn ConfigReader) -> Result<Output, RenderError>;
}

pub trait ConfigReader {
    /// The value of an option, or a table of everything set under a table of options. `None`
    /// when an option without a default isn't set. `at` is where the module reads it.
    fn read(&mut self, path: &OptionPath, at: Option<Span>) -> Result<Option<Value>, ReadError>;

    /// Where the configuration sets the option at `path`, or the first option under it.
    fn locate(&self, path: &OptionPath) -> Option<Span>;

    /// The uids and gids the lock keeps, as [`crate::Ids::to_value`] gives them.
    fn locked_ids(&self) -> Value {
        crate::Ids::default().to_value()
    }

    /// The text of a file in the project, by its path relative to the project, or `None` when
    /// there's no such file. Only a project's modules read its files.
    fn project_file(&mut self, _path: &str) -> Result<Option<String>, ReadError> {
        Err(ReadError::Invalid(
            "only a project's modules read its files".into(),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The read itself is wrong, such as an unknown option. The module should fail with this.
    Invalid(String),
    /// The option failed to evaluate and the error is already reported. The module should stop
    /// with [`RenderError::Failed`].
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// Stopped because something it read failed; already reported.
    Failed,
    Error(Diagnostic),
}

/// The source wrath itself comes from, pinned in the lock like the others. Packages come from
/// it when their name doesn't say otherwise, and so does the base system.
pub const WRATH_SOURCE: &str = "wrath";

/// The source a package comes from and its name there: `stable#git` is `git` from `stable`, and
/// a name without a source comes from [`WRATH_SOURCE`].
pub fn package_source(name: &str) -> (&str, &str) {
    name.split_once('#').unwrap_or((WRATH_SOURCE, name))
}

/// What a module contributes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    pub settings: Vec<Setting>,
    pub packages: BTreeSet<String>,
    /// Files by absolute path.
    pub files: BTreeMap<String, File>,
    /// systemd units by name, such as `syncthing.service`.
    pub units: BTreeMap<String, Unit>,
    /// Settings for the base system the backend provides, by top-level key, such as `audio`.
    /// Each key belongs to one module.
    pub base: BTreeMap<String, Value>,
    /// Services the system provides that act when files change, such as networkd reloading
    /// when a `.network` file does. Several modules can trigger the same service.
    pub triggers: BTreeMap<(String, UnitAction), BTreeSet<String>>,
    /// Secrets decrypted on the machine, by name.
    pub secrets: BTreeMap<String, Secret>,
    /// What goes in users' homes, by user.
    pub homes: BTreeMap<String, Home>,
    /// Files with secrets in them, by absolute path, filled in on the machine.
    pub templates: BTreeMap<String, Template>,
    /// Files read when a user logs in, so changing them takes effect at the next login, by path
    /// as plans show it: absolute, or as `~user/.profile`.
    pub next_login: BTreeSet<String>,
    /// Programs' own settings, which a bad edit can't lock anyone out with, so watching applies
    /// changes to them without asking, by path as plans show them.
    pub setting_files: BTreeSet<String>,
    /// How running programs pick up changes to the files they read, by path as plans show them.
    pub reloads: BTreeMap<String, Reload>,
    /// Files of a program's own that go over files in homes when they're there, by the home
    /// file's path as plans show it.
    pub overridden: BTreeMap<String, Overridden>,
    /// Packages whose units, users, tmpfiles, udev rules and D-Bus services join the system, such
    /// as `dbus`. Other packages only add programs.
    pub service_packages: BTreeSet<String>,
    /// Units the service packages ship that the system enables, each with the targets that want
    /// it, or none to enable it as `systemctl enable` does, by its [Install] section.
    pub enabled: BTreeMap<String, BTreeSet<String>>,
    /// Likewise for user units, enabled for every user.
    pub enabled_user: BTreeMap<String, BTreeSet<String>>,
    /// Programs that run with more privilege than their caller, in `/run/wrath/wrappers/bin`, by
    /// name.
    pub wrappers: BTreeMap<String, Wrapper>,
    /// Packages built differently from how their source builds them, by the name they go by.
    pub builds: BTreeMap<String, Build>,
    /// Files a package the system has must ship, by their path among what packages share, such
    /// as `share/applications/firefox.desktop`, each with what needs it.
    pub needs: BTreeMap<String, BTreeSet<String>>,
    /// Commands the module adds to `wrath`, by name, such as `unlock enroll`.
    pub commands: BTreeMap<String, Command>,
    /// What has a say before and after a switch that disrupts what the module runs.
    pub guard: Option<Guard>,
    /// How secrets nobody has to pick are made.
    pub generators: Vec<Generator>,
    /// What the module found the configuration may not mean, which doesn't stop it.
    pub warnings: Vec<Diagnostic>,
}

/// A command a module adds to `wrath`: a program from the module's source, run with a `PATH` of
/// only the packages it uses and its input, values the module read, in a JSON file.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    /// The one line `wrath --help` shows.
    pub doc: String,
    /// The program's text, a script starting with `#!`.
    pub text: String,
    /// The packages whose programs it calls.
    pub uses: BTreeSet<String>,
    /// What it gets in the file `WRATH_INPUT` names.
    pub input: Value,
    /// It needs root, so `wrath` runs nothing without it.
    pub root: bool,
    /// Through the agent it runs as an operation, outliving the call, with an id and a record.
    pub operation: bool,
    /// Where the module adds it.
    pub at: Option<Span>,
}

/// Commands of the module that run around a switch which stops or restarts one of `units`, and
/// before a reboot wrath does itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guard {
    pub units: BTreeSet<String>,
    /// The command that says whether to go on, by how it exits.
    pub before: String,
    /// The command that runs once the switch is done.
    pub after: Option<String>,
    /// Where the module declares it.
    pub at: Option<Span>,
}

/// A program that makes secrets, for whoever edits the configuration to run once. It runs with a
/// `PATH` of only the packages it uses, its input in a JSON file, and writes a file named after
/// each secret where it's started.
#[derive(Debug, Clone, PartialEq)]
pub struct Generator {
    /// The secrets it makes, all at once, since they can depend on each other.
    pub secrets: BTreeSet<String>,
    /// The program's text, a script starting with `#!`.
    pub text: String,
    pub uses: BTreeSet<String>,
    pub input: Value,
}

/// A package built with other options or patches than its source's.
#[derive(Debug, Clone, PartialEq)]
pub struct Build {
    /// The package it starts from, such as `whisper-cpp` or `stable#jq`.
    pub package: String,
    /// Values for the options the package's build takes, by name.
    pub options: BTreeMap<String, Value>,
    /// Patches to apply, as paths inside the configuration.
    pub patches: Vec<String>,
}

/// A program copied into `/run/wrath/wrappers/bin` with its own owner and mode, such as setuid
/// root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapper {
    /// The program, such as `/run/system/bin/sudo`.
    pub source: String,
    pub owner: String,
    pub group: String,
    pub mode: u32,
}

/// A file with secrets in it. The text around the secrets is known when the system is built;
/// the machine fills in the secrets and keeps the result off disk, readable by its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub parts: Vec<RuntimePart>,
    pub owner: String,
    /// The owner's group when unset.
    pub group: Option<String>,
    pub mode: u32,
}

/// A user's files, packages and the units their systemd user manager runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Home {
    /// Files by path relative to the home directory, as `~/.config/git/config`.
    pub files: BTreeMap<String, File>,
    pub packages: BTreeSet<String>,
    /// User units by name, such as `notes-sync.service`.
    pub units: BTreeMap<String, Unit>,
    /// Files with secrets in them, by path as `~/.netrc`, filled in on the machine.
    pub templates: BTreeMap<String, Template>,
}

/// A home file's path as `~user/.config/git/config`, from `~/.config/git/config`.
pub fn home_path(user: &str, path: &str) -> String {
    format!("~{user}{}", &path[1..])
}

/// Where decrypted secrets are on the machine, one file per secret.
pub const SECRETS_DIR: &str = "/run/wrath/secrets";

/// Where a system's wrappers are on the machine: `bin` holds the programs that run with more
/// privileges than their callers, which `PATH` names first.
pub const WRAPPERS_DIR: &str = "/run/wrath/wrappers";

/// Where a home of its own decrypts its secrets, which the user can do without root.
pub const HOME_SECRETS_DIR: &str = "~/.local/state/wrath/secrets";

/// A secret kept encrypted in the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Secret {
    /// The encrypted file, relative to the configuration or absolute.
    pub file: String,
    pub owner: String,
    /// The owner's group when unset.
    pub group: Option<String>,
    pub mode: u32,
    /// Another path linked to the decrypted file.
    pub link: Option<String>,
    /// Who it's encrypted to, when not everyone `secret_recipients` names.
    pub recipients: Option<Vec<String>>,
}

/// What a service does when a file it reads changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnitAction {
    Reload,
    Restart,
}

impl UnitAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reload => "reload",
            Self::Restart => "restart",
        }
    }

    /// The action as a verb in a sentence, such as "reloads".
    pub fn verb(self) -> &'static str {
        match self {
            Self::Reload => "reloads",
            Self::Restart => "restarts",
        }
    }
}

/// How a program that's running picks up a changed file it reads. A file without one is read
/// again when the program starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reload {
    /// The program watches the file and reads it again on its own.
    Watched,
    /// A command run in the user's session after a switch changes the file, such as
    /// `["makoctl", "reload"]`.
    Command(Vec<String>),
    /// A signal, such as `USR1`, sent to the user's processes named `program`.
    Signal { signal: String, program: String },
}

/// The signals a program can be told to read its settings again with.
pub const RELOAD_SIGNALS: [&str; 3] = ["HUP", "USR1", "USR2"];

impl Reload {
    /// What a plan says about a change to the file, as "read again with `makoctl reload`".
    pub fn describe(&self) -> String {
        match self {
            Self::Watched => "read again on its own".to_owned(),
            Self::Command(command) => format!("read again with `{}`", command.join(" ")),
            Self::Signal { signal, program } => {
                format!("read again when {program} gets SIG{signal}")
            }
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Watched => Value::Str("watched".to_owned()),
            Self::Command(command) => Value::Table(BTreeMap::from([(
                "command".to_owned(),
                Value::List(command.iter().cloned().map(Value::Str).collect()),
            )])),
            Self::Signal { signal, program } => Value::Table(BTreeMap::from([
                ("signal".to_owned(), Value::Str(signal.clone())),
                ("program".to_owned(), Value::Str(program.clone())),
            ])),
        }
    }

    /// The reload [`Reload::to_value`] made `value` from.
    pub fn from_value(value: &Value) -> Option<Self> {
        let text = |value: Option<&Value>| match value {
            Some(Value::Str(text)) => Some(text.clone()),
            _ => None,
        };
        match value {
            Value::Str(word) if word == "watched" => Some(Self::Watched),
            Value::Table(fields) => match fields.get("command") {
                Some(Value::List(items)) => {
                    let command = items.iter().map(|item| text(Some(item)));
                    Some(Self::Command(command.collect::<Option<_>>()?))
                }
                _ => Some(Self::Signal {
                    signal: text(fields.get("signal"))?,
                    program: text(fields.get("program"))?,
                }),
            },
            _ => None,
        }
    }
}

/// Files a program keeps of its own that go over one in a home, such as what its settings window
/// saved, so a change to the home's file may not show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overridden {
    /// Paths in the same home, as `~/.local/state/noctalia/settings.toml`.
    pub by: Vec<String>,
    /// How to see or undo what they hold, said along with them.
    pub hint: Option<String>,
}

impl Overridden {
    pub fn to_value(&self) -> Value {
        let by = self.by.iter().cloned().map(Value::Str).collect();
        let mut fields = BTreeMap::from([("by".to_owned(), Value::List(by))]);
        if let Some(hint) = &self.hint {
            fields.insert("hint".to_owned(), Value::Str(hint.clone()));
        }
        Value::Table(fields)
    }

    /// The one [`Overridden::to_value`] made `value` from.
    pub fn from_value(value: &Value) -> Option<Self> {
        let Value::Table(fields) = value else {
            return None;
        };
        let Some(Value::List(by)) = fields.get("by") else {
            return None;
        };
        let by = by.iter().map(|path| match path {
            Value::Str(path) => Some(path.clone()),
            _ => None,
        });
        let hint = match fields.get("hint") {
            None => None,
            Some(Value::Str(hint)) => Some(hint.clone()),
            Some(_) => return None,
        };
        Some(Self {
            by: by.collect::<Option<_>>()?,
            hint,
        })
    }
}

/// What a plan says about a changed setting file nothing tells the running program about.
pub const READ_AT_START: &str = "running programs read it again when they start";

/// A value a module sets for an option, or for a table of options.
#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub path: OptionPath,
    pub value: Value,
    pub level: Level,
    pub at: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub text: String,
    pub mode: u32,
}

/// A unit file as ordered sections of ordered entries. Keys may repeat, as in `ExecStartPre`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unit {
    pub sections: Vec<Section>,
    /// Files the unit reads. When one changes, the unit restarts even if its own file didn't.
    pub restart_on: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub entries: Vec<(String, String)>,
}

impl Unit {
    /// The unit file's text, with a blank line between sections.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for section in &self.sections {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[{}]\n", section.name));
            for (key, value) in &section.entries {
                out.push_str(&format!("{key}={value}\n"));
            }
        }
        out
    }

    /// A unit from a table of sections, each a table of keys. A list value repeats its key.
    /// `[Unit]` (or `[Match]`, in network files) comes first and `[Install]` last; other sections
    /// and all keys are sorted, so the result doesn't depend on how a module built the table.
    pub fn from_value(value: &Value) -> Result<Self, String> {
        let unit = Self::from_table(value)?;
        for section in &unit.sections {
            for (key, text) in &section.entries {
                if text.contains('\n') {
                    return Err(format!(
                        "`{}.{key}` has a line break, which would start a setting of its own",
                        section.name
                    ));
                }
            }
        }
        Ok(unit)
    }

    fn from_table(value: &Value) -> Result<Self, String> {
        let Value::Table(sections) = value else {
            return Err(format!("a unit is a table of sections, found {value}"));
        };
        let rank = |name: &str| match name {
            "Unit" | "Match" => 0,
            "Install" => 2,
            _ => 1,
        };
        let mut names: Vec<&String> = sections.keys().collect();
        names.sort_by_key(|name| (rank(name), name.as_str()));
        let sections = names
            .into_iter()
            .map(|name| {
                let Value::Table(keys) = &sections[name] else {
                    return Err(format!("section `{name}` must be a table of keys"));
                };
                let mut entries = Vec::new();
                for (key, value) in keys {
                    let values = match value {
                        Value::List(values) => values.as_slice(),
                        single => std::slice::from_ref(single),
                    };
                    for value in values {
                        entries.push((
                            key.clone(),
                            unit_value(value).map_err(|e| format!("`{name}.{key}`: {e}"))?,
                        ));
                    }
                }
                Ok(Section {
                    name: name.clone(),
                    entries,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            sections,
            restart_on: BTreeSet::new(),
        })
    }
}

fn unit_value(value: &Value) -> Result<String, String> {
    match value {
        Value::Str(text) => Ok(text.clone()),
        Value::Int(int) => Ok(int.to_string()),
        Value::Float(float) => Ok(float.to_string()),
        Value::Bool(b) => Ok(if *b { "yes" } else { "no" }.to_owned()),
        Value::List(_) | Value::Table(_) | Value::Runtime(_) => Err(format!(
            "expected a string, number or boolean, found {value}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn table<const N: usize>(entries: [(&str, Value); N]) -> Value {
        Value::Table(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    #[test]
    fn units_have_a_canonical_section_and_key_order() {
        let value = table([
            (
                "Install",
                table([("WantedBy", Value::Str("multi-user.target".into()))]),
            ),
            (
                "Service",
                table([
                    (
                        "ExecStartPre",
                        Value::List(vec![Value::Str("a".into()), Value::Str("b".into())]),
                    ),
                    ("Restart", Value::Bool(true)),
                ]),
            ),
            ("Unit", table([("Description", Value::Str("x".into()))])),
        ]);

        let unit = Unit::from_value(&value).unwrap();
        let rendered: Vec<String> = unit
            .sections
            .iter()
            .flat_map(|section| {
                section
                    .entries
                    .iter()
                    .map(move |(key, value)| format!("{}.{key}={value}", section.name))
            })
            .collect();
        assert_eq!(
            rendered,
            [
                "Unit.Description=x",
                "Service.ExecStartPre=a",
                "Service.ExecStartPre=b",
                "Service.Restart=yes",
                "Install.WantedBy=multi-user.target",
            ]
        );
        assert_eq!(
            Unit::from_value(&table([("Service", table([("X", table([]))]))])).unwrap_err(),
            "`Service.X`: expected a string, number or boolean, found {}"
        );
    }
}
