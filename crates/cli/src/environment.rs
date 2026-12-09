//! A project's environment wherever you work: exported as data for shell hooks, editors and
//! agents, kept in the user's state, and built in the background when the project changes, so a
//! prompt never waits on a build.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};

use serde_json::{Value as Json, json};
use wrath_model::Model;

use crate::project;

// What wrath keeps for a project, in its directory under the user's state (`state_dir`).
/// The last environment built, with what it was built from.
const CACHE: &str = "env.json";
/// Why the last background build failed, with what it was built from.
const FAILED: &str = "build-failed.json";
/// Held while a background build runs.
const LOCK: &str = "build.lock";
/// What the last background build printed.
const LOG: &str = "build.log";
/// The project's scripts as an allowed build wrote them, first on the hook's `PATH`.
const SCRIPTS: &str = "scripts";
/// The project's scripts as `wrath shell` wrote them, allowed or not.
pub const SHELL_SCRIPTS: &str = "shell-scripts";
/// Where a background build links the environment, so cleaning the store keeps it.
const KEEP: &str = "env";
/// What a hook keeps between prompts: which project's environment it applied, and the values
/// that replaced.
const APPLIED: &str = "WRATH_ENV_BEFORE";
/// Set by `wrath shell`, whose environment a hook leaves alone.
const SHELL: &str = "WRATH_SHELL";
/// The files every project's environment comes from, read or not.
const ALWAYS: [&str; 4] = [
    "wrath.toml",
    "wrath.local.toml",
    "wrath.lock",
    project::LOCAL_LOCK,
];

type Env = BTreeMap<String, String>;

/// What `--export` prints in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// Data, for nushell, elvish, xonsh, editors and anything else that reads JSON.
    Json,
    /// Commands for bash, zsh and other POSIX shells to eval.
    Posix,
    /// Commands for fish to source.
    Fish,
}

/// The shells `--hook` knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Nu,
    Elvish,
    Xonsh,
}

/// `wrath shell --export`: what to change in the environment this runs in so it's the project's
/// at the current directory, or none outside one. It reads what the last build left and never
/// builds; a background build starts when the project changed.
pub fn export(format: Format) -> Result<ExitCode, String> {
    let current: Env = std::env::vars().collect();
    if current.contains_key(SHELL) {
        return Ok(ExitCode::SUCCESS);
    }
    let applied = current.get(APPLIED).and_then(|text| Applied::parse(text));
    let base = restored(&current, applied.as_ref());
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read the directory: {e}"))?;
    let project = project::find(&cwd);
    let allowed = project
        .as_deref()
        .is_some_and(|dir| trust::allowed(dir).is_some());
    let decision = decide(
        &base,
        applied.as_ref(),
        project.as_deref(),
        allowed,
        &mut |dir| start_build(dir, &base),
    );
    let changes = changes(&current, &decision.target);
    // Where nothing keeps the hook's state between runs, as in an agent's fresh shell for each
    // command, saying a ready environment is there would repeat before every command.
    let terminal = rustix::termios::isatty(std::io::stderr());
    let ready = decision
        .state
        .as_ref()
        .is_none_or(|state| *state == State::Ready);
    let message = decision.message.filter(|_| terminal || !ready);
    let about = json!({
        "project": project.map(|dir| dir.display().to_string()),
        "state": decision.state.as_ref().map(State::name),
        "watch": decision.watch,
    });
    print!("{}", render(format, &changes, message.as_deref(), about));
    Ok(ExitCode::SUCCESS)
}

/// The environment before a hook applied anything: `current` with the values it replaced put back.
fn restored(current: &Env, applied: Option<&Applied>) -> Env {
    let mut base = current.clone();
    base.remove(APPLIED);
    for (name, value) in applied.iter().flat_map(|applied| &applied.before) {
        match value {
            Some(value) => base.insert(name.clone(), value.clone()),
            None => base.remove(name),
        };
    }
    base
}

/// How far along a project's environment is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Ready,
    Building,
    Failed(String),
    /// Not allowed yet, or its sources changed since.
    Untrusted,
}

impl State {
    fn name(&self) -> &'static str {
        match self {
            State::Ready => "ready",
            State::Building => "building",
            State::Failed(_) => "failed",
            State::Untrusted => "untrusted",
        }
    }
}

/// Which project's environment a hook applied, as which build, and what it replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Applied {
    project: PathBuf,
    id: String,
    state: String,
    /// Each variable the environment changed, with its value before, or `None` where it had none.
    before: BTreeMap<String, Option<String>>,
}

impl Applied {
    fn parse(text: &str) -> Option<Self> {
        let json: Json = serde_json::from_str(text).ok()?;
        Some(Self {
            project: PathBuf::from(json["project"].as_str()?),
            id: json["id"].as_str().unwrap_or_default().to_owned(),
            state: json["state"].as_str().unwrap_or_default().to_owned(),
            before: json["before"]
                .as_object()?
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned)))
                .collect(),
        })
    }

    fn to_json(&self) -> String {
        json!({
            "project": self.project.display().to_string(),
            "id": self.id,
            "state": self.state,
            "before": self.before,
        })
        .to_string()
    }
}

/// What the environment should be, and what to say about it.
#[derive(Debug)]
struct Decision {
    target: Env,
    message: Option<String>,
    /// How far along the project's environment is, in a project.
    state: Option<State>,
    /// The files whose change means asking again: what the environment came from, and what a
    /// background build writes when it's done.
    watch: Vec<String>,
}

/// The environment for `project` (or none) on top of `base`, starting a build with `start` when
/// the project changed since the last one and none is running or failed on the same files.
fn decide(
    base: &Env,
    applied: Option<&Applied>,
    project: Option<&Path>,
    allowed: bool,
    start: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Decision {
    let Some(dir) = project else {
        return Decision {
            target: base.clone(),
            message: None,
            state: None,
            watch: Vec::new(),
        };
    };
    let name = project_name(dir);
    let cached = allowed.then(|| Cached::read(dir)).flatten();
    let state = if !allowed {
        State::Untrusted
    } else if cached
        .as_ref()
        .is_some_and(|cached| unchanged(dir, &cached.watch))
    {
        State::Ready
    } else if building(dir) {
        State::Building
    } else if let Some(error) = failed_on_these(dir) {
        State::Failed(error)
    } else {
        match start(dir) {
            Ok(()) => State::Building,
            Err(e) => State::Failed(format!("cannot start building it: {e}")),
        }
    };
    let mut target = base.clone();
    if let Some(cached) = &cached {
        cached.apply(dir, &mut target);
    }
    let id = cached.as_ref().map_or_else(String::new, |c| c.id.clone());
    // Applying only sets variables, so what it replaced is each changed one's value in `base`.
    let before = target
        .iter()
        .filter(|(key, value)| base.get(*key) != Some(*value))
        .map(|(key, _)| (key.clone(), base.get(key).cloned()))
        .collect();
    let now = Applied {
        project: dir.to_path_buf(),
        id,
        state: state.name().to_owned(),
        before,
    };
    let message = message(&name, applied, &now, &state, cached.as_ref());
    target.insert(APPLIED.to_owned(), now.to_json());
    let watch = cached
        .iter()
        .flat_map(|cached| cached.watch.keys().map(|path| dir.join(path)))
        .chain([in_state(dir, CACHE), in_state(dir, FAILED)])
        .map(|path| path.display().to_string())
        .collect();
    Decision {
        target,
        message,
        state: Some(state),
        watch,
    }
}

/// What to say when the environment's project, build or state changed since the hook last ran.
fn message(
    name: &str,
    before: Option<&Applied>,
    now: &Applied,
    state: &State,
    cached: Option<&Cached>,
) -> Option<String> {
    let before = before.filter(|b| b.project == now.project);
    if before.is_some_and(|b| b.id == now.id && b.state == now.state) {
        return None;
    }
    let was_building = before.is_some_and(|b| b.state == "building");
    Some(match (state, cached) {
        (State::Untrusted, _) => {
            format!("wrath: {name} has an environment; `wrath shell --allow` there loads it")
        }
        (State::Building, None) => {
            format!("wrath: building {name}'s environment in the background")
        }
        (State::Building, Some(_)) => {
            format!("wrath: {name} changed; building its environment in the background")
        }
        // One that says what to run says why itself.
        (State::Failed(error), _) if error.contains('`') => {
            format!("wrath: building {name}'s environment failed: {error}")
        }
        (State::Failed(error), _) => {
            format!("wrath: building {name}'s environment failed: {error}; `wrath shell` says why")
        }
        (State::Ready, Some(cached)) if was_building => {
            format!("wrath: {name}'s environment is ready: {}", cached.summary())
        }
        (State::Ready, Some(cached)) => format!("wrath: {name}: {}", cached.summary()),
        (State::Ready, None) => return None,
    })
}

fn project_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || dir.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The user's state directory: `XDG_STATE_HOME`, or `~/.local/state`. Tests get their own.
fn state_home() -> Option<PathBuf> {
    if cfg!(test) {
        return Some(std::env::temp_dir().join(format!("wrath-test-state-{}", std::process::id())));
    }
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))
}

/// Where wrath keeps what it makes for the project at `dir`: under the user's state, never in
/// the project, whose files whoever wrote them controls, symlinks included.
fn state_dir(dir: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let hash = blake3::hash(dir.as_os_str().as_bytes()).to_hex();
    let home = state_home().unwrap_or_else(|| PathBuf::from("/nonexistent/state"));
    home.join("wrath/projects")
        .join(format!("{}-{}", project_name(&dir), &hash[..12]))
}

/// `file` in the project's state directory.
fn in_state(dir: &Path, file: &str) -> PathBuf {
    state_dir(dir).join(file)
}

/// The project's state directory, made if it isn't there, readable only by the user: its
/// variables may hold what only they should see.
pub(crate) fn made_state_dir(dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let state = state_dir(dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .map_err(|e| format!("{}: {e}", state.display()))?;
    Ok(state)
}

/// Each variable whose value differs between `current` and `target`, with its new value or
/// `None` to unset it.
fn changes(current: &Env, target: &Env) -> BTreeMap<String, Option<String>> {
    target
        .iter()
        .filter(|(key, value)| current.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .chain(
            current
                .keys()
                .filter(|key| !target.contains_key(*key))
                .map(|key| (key.clone(), None)),
        )
        .collect()
}

/// `changes` and `message` as `format` says.
fn render(
    format: Format,
    changes: &BTreeMap<String, Option<String>>,
    message: Option<&str>,
    about: Json,
) -> String {
    let mut out = String::new();
    match format {
        Format::Json => {
            let mut json = about;
            json["vars"] = json!(changes);
            json["message"] = json!(message);
            out = json.to_string();
            out.push('\n');
        }
        Format::Posix => {
            for (name, value) in changes {
                match value {
                    Some(value) => out.push_str(&format!("export {name}={}\n", posix(value))),
                    None => out.push_str(&format!("unset {name}\n")),
                }
            }
            if let Some(message) = message {
                out.push_str(&format!("printf '%s\\n' {} >&2\n", posix(message)));
            }
        }
        Format::Fish => {
            for (name, value) in changes {
                match value {
                    // fish keeps a variable named like `PATH` as a list, and joins it with `:`.
                    Some(value) if name.ends_with("PATH") => out.push_str(&format!(
                        "set -gx {name} (string split -- : {})\n",
                        fish(value)
                    )),
                    Some(value) => out.push_str(&format!("set -gx {name} {}\n", fish(value))),
                    None => out.push_str(&format!("set -e {name}\n")),
                }
            }
            if let Some(message) = message {
                out.push_str(&format!("printf '%s\\n' {} >&2\n", fish(message)));
            }
        }
    }
    out
}

/// `text` quoted for a POSIX shell.
fn posix(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// `text` quoted for fish.
fn fish(text: &str) -> String {
    format!("'{}'", text.replace('\\', r"\\").replace('\'', r"\'"))
}

/// `wrath shell --hook`: what to add to `shell`'s startup file so each prompt has the
/// environment of the project it's in.
pub fn hook(shell: Shell) -> Result<ExitCode, String> {
    print!("{}", hook_text(shell));
    Ok(ExitCode::SUCCESS)
}

fn hook_text(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => {
            r#"_wrath_hook() {
  local status=$?
  eval "$(wrath shell --export posix)"
  return $status
}
if [[ ";${PROMPT_COMMAND[*]:-};" != *";_wrath_hook;"* ]]; then
  PROMPT_COMMAND="_wrath_hook${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi
"#
        }
        Shell::Zsh => {
            r#"_wrath_hook() {
  eval "$(wrath shell --export posix)"
}
typeset -ag precmd_functions
if (( ! ${precmd_functions[(I)_wrath_hook]} )); then
  precmd_functions=(_wrath_hook $precmd_functions)
fi
"#
        }
        Shell::Fish => {
            r#"function __wrath_hook --on-event fish_prompt
    wrath shell --export fish | source
end
"#
        }
        Shell::Nu => {
            r#"$env.config = ($env.config | upsert hooks.pre_prompt (
  ($env.config.hooks.pre_prompt? | default []) | append {||
    let wrath = (^wrath shell --export json | from json)
    if ($wrath.message? | is-not-empty) { print -e $wrath.message }
    let vars = ($wrath.vars? | default {} | transpose name value)
    load-env ($vars | where value != null | reduce -f {} {|it, acc|
      let path = ($it.name | str ends-with "PATH")
      $acc | upsert $it.name (if $path { $it.value | split row (char esep) } else { $it.value })
    })
    for name in ($vars | where value == null | get name) { hide-env -i $name }
  }
))
"#
        }
        Shell::Elvish => {
            r#"set edit:before-readline = [$@edit:before-readline {
  var wrath = (wrath shell --export json | from-json)
  if (not (eq $wrath[message] $nil)) { echo >&2 $wrath[message] }
  keys $wrath[vars] | each {|name|
    var value = $wrath[vars][$name]
    if (eq $value $nil) { unset-env $name } else { set-env $name $value }
  }
}]
"#
        }
        Shell::Xonsh => {
            r#"import json as _wrath_json, subprocess as _wrath_subprocess, sys as _wrath_sys

@events.on_pre_prompt
def _wrath_hook():
    out = _wrath_subprocess.run(
        ["wrath", "shell", "--export", "json"], capture_output=True, text=True
    ).stdout
    wrath = _wrath_json.loads(out or "{}")
    if wrath.get("message"):
        print(wrath["message"], file=_wrath_sys.stderr)
    for name, value in wrath.get("vars", {}).items():
        if value is None:
            __xonsh__.env.pop(name, None)
        else:
            __xonsh__.env[name] = value
"#
        }
    }
}

/// `wrath shell --status`: one short line for a prompt: the project, and whether its environment
/// is building, failed or not allowed. Nothing outside a project.
pub fn status() -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read the directory: {e}"))?;
    if let Some(dir) = project::find(&cwd) {
        println!("{}", status_line(&dir));
    }
    Ok(ExitCode::SUCCESS)
}

fn status_line(dir: &Path) -> String {
    let name = project_name(dir);
    if trust::allowed(dir).is_none() {
        return format!("{name} (not allowed)");
    }
    if building(dir) {
        let doing = fs::read_to_string(in_state(dir, LOG))
            .ok()
            .and_then(|log| log.lines().rev().find(|l| !l.trim().is_empty()).map(short))
            .unwrap_or_default();
        return format!("⟳ {name} {doing}").trim_end().to_owned();
    }
    if Cached::read(dir).is_some_and(|cached| unchanged(dir, &cached.watch)) {
        return name;
    }
    match failed_on_these(dir) {
        Some(_) => format!("{name} failed"),
        None => format!("{name} (out of date)"),
    }
}

/// A log line cut down to fit a prompt.
fn short(line: &str) -> String {
    let line = line.trim();
    match line.char_indices().nth(40) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

/// The last environment built for a project.
#[derive(Debug, Clone, PartialEq)]
struct Cached {
    /// What each file and directory it came from held, by its path in the project.
    watch: BTreeMap<String, Option<String>>,
    /// Directories to put first on `PATH`, in order.
    path: Vec<String>,
    /// The packages' `share` directories, first on `XDG_DATA_DIRS`.
    shares: Vec<String>,
    /// The project's variables as written, before `$NAME` is expanded.
    variables: Vec<(String, String)>,
    packages: Vec<String>,
    scripts: Vec<String>,
    /// Which build this is: a hash of the file.
    id: String,
}

impl Cached {
    fn read(dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(in_state(dir, CACHE)).ok()?;
        let json: Json = serde_json::from_str(&text).ok()?;
        let strings = |key: &str| -> Option<Vec<String>> {
            json[key]
                .as_array()?
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        Some(Self {
            watch: stamps_from(&json["watch"])?,
            path: strings("path")?,
            shares: strings("shares")?,
            variables: json["variables"]
                .as_array()?
                .iter()
                .map(|pair| Some((pair[0].as_str()?.to_owned(), pair[1].as_str()?.to_owned())))
                .collect::<Option<_>>()?,
            packages: strings("packages")?,
            scripts: strings("scripts")?,
            id: blake3::hash(text.as_bytes()).to_hex()[..16].to_owned(),
        })
    }

    fn write(&self, dir: &Path) -> io::Result<()> {
        let text = json!({
            "watch": self.watch,
            "path": self.path,
            "shares": self.shares,
            "variables": self.variables,
            "packages": self.packages,
            "scripts": self.scripts,
        });
        write_atomically(&in_state(dir, CACHE), &format!("{text:#}\n"))
    }

    /// Sets the project's variables on `env`, then puts its directories first on `PATH` and
    /// `XDG_DATA_DIRS`.
    fn apply(&self, dir: &Path, env: &mut Env) {
        let project = dir.display().to_string();
        let start = env.clone();
        let lookup = |name: &str| match name {
            "WRATH_PROJECT" => Some(project.clone()),
            _ => start.get(name).cloned(),
        };
        for (name, text) in &self.variables {
            env.insert(name.clone(), project::expand(text, &lookup));
        }
        env.insert("WRATH_PROJECT".to_owned(), project);
        let first = |dirs: &[String], rest: Option<&String>| {
            let rest = rest.filter(|r| !r.is_empty());
            dirs.iter()
                .map(String::as_str)
                .chain(rest.map(String::as_str))
                .collect::<Vec<_>>()
                .join(":")
        };
        let path = first(&self.path, env.get("PATH"));
        env.insert("PATH".to_owned(), path);
        if !self.shares.is_empty() {
            let inherited = env
                .get("XDG_DATA_DIRS")
                .filter(|d| !d.is_empty())
                .cloned()
                .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
            let data = first(&self.shares, Some(&inherited));
            env.insert("XDG_DATA_DIRS".to_owned(), data);
        }
    }

    fn summary(&self) -> String {
        let count = |n: usize, one: &str| match n {
            1 => format!("1 {one}"),
            n => format!("{n} {one}s"),
        };
        let packages = count(self.packages.len(), "package");
        match self.scripts.len() {
            0 => packages,
            n => format!("{packages}, {}", count(n, "script")),
        }
    }
}

fn stamps_from(json: &Json) -> Option<BTreeMap<String, Option<String>>> {
    Some(
        json.as_object()?
            .iter()
            .map(|(path, stamp)| (path.clone(), stamp.as_str().map(str::to_owned)))
            .collect(),
    )
}

/// What `path` holds, to tell when it changes: a hash of a file's bytes or of a directory's
/// entries, or `None` where there's nothing.
fn stamp(path: &Path) -> Option<String> {
    let hash = if path.is_dir() {
        let mut names: Vec<String> = fs::read_dir(path)
            .ok()?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        blake3::hash(names.join("\n").as_bytes())
    } else {
        blake3::hash(&fs::read(path).ok()?)
    };
    Some(hash.to_hex()[..16].to_owned())
}

/// Whether each path in `stamps` still holds what it did.
fn unchanged(dir: &Path, stamps: &BTreeMap<String, Option<String>>) -> bool {
    stamps
        .iter()
        .all(|(path, was)| stamp(&dir.join(path)) == *was)
}

/// What a project's environment comes from before evaluating it says more: its files, and its
/// own modules' directories and what's in them.
fn known_stamps(dir: &Path) -> BTreeMap<String, Option<String>> {
    let mut paths: Vec<String> = ALWAYS.iter().map(|p| (*p).to_owned()).collect();
    let fs = wrath_eval::DirFs::new(dir);
    for set in wrath_eval::project_modules(&fs) {
        if let wrath_eval::ModuleSet::Dir(modules) = set {
            walk(dir, Path::new(&modules), &mut paths);
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let stamp = stamp(&dir.join(&path));
            (path, stamp)
        })
        .collect()
}

/// `relative` in `dir`, and everything under it when it's a directory.
fn walk(dir: &Path, relative: &Path, paths: &mut Vec<String>) {
    paths.push(relative.display().to_string());
    let Ok(entries) = fs::read_dir(dir.join(relative)) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = relative.join(entry.file_name());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            walk(dir, &path, paths);
        } else {
            paths.push(path.display().to_string());
        }
    }
}

/// Whether a background build is running for the project.
fn building(dir: &Path) -> bool {
    let Ok(file) = fs::File::open(in_state(dir, LOCK)) else {
        return false;
    };
    let locked = rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockShared);
    locked.is_err()
}

/// Why the last background build failed, when it was built from the files as they are now.
fn failed_on_these(dir: &Path) -> Option<String> {
    let json: Json = serde_json::from_str(&fs::read_to_string(in_state(dir, FAILED)).ok()?).ok()?;
    let stamps = stamps_from(&json["watch"])?;
    unchanged(dir, &stamps).then(|| json["error"].as_str().unwrap_or("").to_owned())
}

/// Forgets the last background build's failure, so the next prompt tries again: after `wrath
/// shell` or `--allow` evaluates the project, which may have read files the failure didn't know
/// about.
pub fn forget_failure(dir: &Path) {
    let _ = fs::remove_file(in_state(dir, FAILED));
}

/// Starts a background build of the project at `dir`, detached from this process, in the
/// environment `base` without the project's.
fn start_build(dir: &Path, base: &Env) -> io::Result<()> {
    let state = made_state_dir(dir).map_err(io::Error::other)?;
    let log = fs::File::create(state.join(LOG))?;
    std::process::Command::new(std::env::current_exe()?)
        .args(["shell", "--build-in-background"])
        .current_dir(dir)
        .env_clear()
        .envs(base)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map(drop)
}

/// The background build: evaluates the project at `dir` with `evaluate`, builds or fetches its
/// packages, writes its scripts and keeps the result for `--export`. One runs at a time; another
/// started meanwhile leaves it to the first.
pub fn build_in_background(
    dir: &Path,
    evaluate: impl FnOnce(&Path) -> Result<Model, String>,
) -> Result<ExitCode, String> {
    let state = made_state_dir(dir)?;
    let lock = fs::File::create(state.join(LOCK)).map_err(|e| format!("{LOCK}: {e}"))?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(ExitCode::SUCCESS);
    }
    let known = known_stamps(dir);
    match build(dir, evaluate, known.clone()) {
        Ok(()) => {
            forget_failure(dir);
            Ok(ExitCode::SUCCESS)
        }
        Err(error) => {
            eprintln!("{error}");
            let first = error.lines().next().unwrap_or("").to_owned();
            let failed = json!({ "watch": known, "error": first });
            write_atomically(&in_state(dir, FAILED), &format!("{failed:#}\n"))
                .map_err(|e| format!("{FAILED}: {e}"))?;
            Ok(ExitCode::FAILURE)
        }
    }
}

fn build(
    dir: &Path,
    evaluate: impl FnOnce(&Path) -> Result<Model, String>,
    mut watch: BTreeMap<String, Option<String>>,
) -> Result<(), String> {
    let model = evaluate(dir)?;
    trust::check(dir, &model)?;
    for path in model.configuration.0.keys() {
        watch.insert(path.clone(), stamp(&dir.join(path)));
    }
    let packages: Vec<String> = model.packages.iter().cloned().collect();
    let scripts_dir = in_state(dir, SCRIPTS);
    let scripts = write_scripts(&scripts_dir, &model)?;
    let mut path = Vec::new();
    if !scripts.is_empty() {
        path.push(scripts_dir.display().to_string());
    }
    let mut shares = Vec::new();
    if !packages.is_empty() {
        let keep = in_state(dir, KEEP);
        let environment = crate::run::Environment::build(&model, &packages, Some(&keep))?;
        if !environment.in_place() {
            return Err(format!(
                "the packages were built into {} instead of /wrath/store, so only `wrath shell` \
                 runs them on this machine",
                std::path::absolute(crate::places::work().join("store"))
                    .unwrap_or_default()
                    .display()
            ));
        }
        path.push(environment.bin().display().to_string());
        shares = environment
            .shares
            .iter()
            .map(|s| s.display().to_string())
            .collect();
    }
    let cached = Cached {
        watch,
        path,
        shares,
        variables: project::strings(&model, "environment."),
        packages,
        scripts,
        id: String::new(),
    };
    cached.write(dir).map_err(|e| format!("{CACHE}: {e}"))
}

/// Writes the project's `scripts` to the directory `to`, each a `/bin/sh` script with the
/// arguments as `"$@"`, and removes those it no longer has. Returns their names.
pub fn write_scripts(to: &Path, model: &Model) -> Result<Vec<String>, String> {
    let scripts = project::strings(model, "scripts.");
    let error = |e: io::Error| format!("{}: {e}", to.display());
    if let Ok(entries) = fs::read_dir(to) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !scripts.iter().any(|(script, _)| *script == name) {
                fs::remove_file(entry.path()).map_err(error)?;
            }
        }
    }
    if scripts.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(to).map_err(error)?;
    for (name, body) in &scripts {
        let file = to.join(name);
        write_atomically(&file, &format!("#!/bin/sh\n{body}\n")).map_err(error)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).map_err(error)?;
    }
    Ok(scripts.into_iter().map(|(name, _)| name).collect())
}

fn write_atomically(path: &Path, text: &str) -> io::Result<()> {
    let partial = path.with_extension(format!("partial-{}", std::process::id()));
    fs::write(&partial, text)?;
    fs::rename(&partial, path)
}

/// Which projects may load their environment from a hook: by directory, with what they were
/// allowed to bring into a shell.
pub mod trust {
    use super::*;

    fn file() -> Option<PathBuf> {
        Some(state_home()?.join("wrath/allowed.json"))
    }

    fn read() -> BTreeMap<String, String> {
        file()
            .and_then(|file| fs::read_to_string(file).ok())
            .and_then(|text| serde_json::from_str::<Json>(&text).ok())
            .and_then(|json| {
                json.as_object().map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    fn write(allowed: &BTreeMap<String, String>) -> Result<(), String> {
        let file = file().ok_or("neither XDG_STATE_HOME nor HOME is set")?;
        let error = |e: io::Error| format!("{}: {e}", file.display());
        fs::create_dir_all(file.parent().unwrap_or(Path::new("/"))).map_err(error)?;
        write_atomically(&file, &format!("{:#}\n", json!(allowed))).map_err(error)
    }

    fn key(dir: &Path) -> String {
        dir.canonicalize()
            .unwrap_or_else(|_| dir.to_path_buf())
            .display()
            .to_string()
    }

    /// What the project brings into a shell that a pulled commit could turn against you, one per
    /// line: where its code comes from, each variable with its value, and its scripts' names,
    /// which can hide a program such as `git`. A script's body runs only when you run it, like
    /// any file in the project, and packages come from the sources, so neither is here.
    pub(super) fn granted(model: &Model) -> String {
        let sources = model
            .sources
            .iter()
            .map(|(name, source)| format!("source {name} {}", source.url));
        let variables = project::strings(model, "environment.")
            .into_iter()
            .map(|(name, value)| format!("variable {name}={value}"));
        let scripts = project::strings(model, "scripts.")
            .into_iter()
            .map(|(name, _)| format!("script {name}"));
        sources
            .chain(variables)
            .chain(scripts)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// What the project at `dir` was allowed to bring, if it is.
    pub fn allowed(dir: &Path) -> Option<String> {
        read().remove(&key(dir))
    }

    /// Refuses to build a project that brings what it wasn't allowed to, saying what. Bringing
    /// less needs nothing.
    pub(super) fn check(dir: &Path, model: &Model) -> Result<(), String> {
        let Some(was) = allowed(dir) else {
            return Err("it isn't allowed; `wrath shell --allow` there allows it".into());
        };
        let was: Vec<&str> = was.lines().collect();
        let now = granted(model);
        let new: Vec<String> = now
            .lines()
            .filter(|line| !was.contains(line))
            .map(said)
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        Err(format!(
            "since it was allowed it {}; `wrath shell --allow` there allows that",
            listed(&new)
        ))
    }

    /// `items` as a sentence lists them: `a, b and c`.
    fn listed(items: &[String]) -> String {
        match items.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
            None => String::new(),
        }
    }

    /// A line of [`granted`] as a sentence says it.
    fn said(line: &str) -> String {
        match line.split_once(' ') {
            Some(("source", rest)) => {
                let (name, url) = rest.split_once(' ').unwrap_or((rest, ""));
                format!("takes code from {name} ({url})")
            }
            Some(("variable", rest)) => {
                let name = rest.split_once('=').map_or(rest, |(name, _)| name);
                format!("sets {name}")
            }
            Some(("script", name)) => format!("has a script called {name}"),
            _ => line.to_owned(),
        }
    }

    /// `wrath shell --allow`: lets hooks load the project at `dir`, with what it brings now.
    pub fn allow(dir: &Path, model: &Model) -> Result<ExitCode, String> {
        let mut allowed = read();
        allowed.insert(key(dir), granted(model));
        write(&allowed)?;
        forget_failure(dir);
        let from: Vec<String> = model
            .sources
            .iter()
            .map(|(name, source)| format!("{name} ({})", source.url))
            .collect();
        match from.as_slice() {
            [] => println!("allowed {}", project_name(dir)),
            _ => println!(
                "allowed {}, with code from {}",
                project_name(dir),
                from.join(", ")
            ),
        }
        Ok(ExitCode::SUCCESS)
    }

    /// `wrath shell --revoke`: stops hooks loading the project at `dir`.
    pub fn revoke(dir: &Path) -> Result<ExitCode, String> {
        let mut allowed = read();
        if allowed.remove(&key(dir)).is_some() {
            write(&allowed)?;
            println!("{} is no longer allowed", project_name(dir));
        } else {
            println!("{} wasn't allowed", project_name(dir));
        }
        Ok(ExitCode::SUCCESS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A project in a temporary directory with an environment built from what it holds now.
    fn project_with_cache() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("wrath.toml"), "packages = [\"jq\"]\n").unwrap();
        made_state_dir(dir.path()).unwrap();
        let cached = Cached {
            watch: known_stamps(dir.path()),
            path: vec!["/home/ann/.cache/wrath/environments/jq/bin".into()],
            shares: vec!["/wrath/store/abc-jq/share".into()],
            variables: vec![("GREETING".into(), "hi from $WRATH_PROJECT".into())],
            packages: vec!["jq".into()],
            scripts: Vec::new(),
            id: String::new(),
        };
        cached.write(dir.path()).unwrap();
        dir
    }

    fn never(_: &Path) -> io::Result<()> {
        panic!("nothing should be built")
    }

    #[test]
    fn entering_a_ready_project_applies_its_environment_and_leaving_restores_it() {
        let dir = project_with_cache();
        let base = env(&[("PATH", "/usr/bin"), ("HOME", "/home/ann")]);
        let entered = decide(&base, None, Some(dir.path()), true, &mut never);
        let target = &entered.target;
        assert_eq!(
            target["PATH"],
            "/home/ann/.cache/wrath/environments/jq/bin:/usr/bin"
        );
        assert_eq!(
            target["XDG_DATA_DIRS"],
            "/wrath/store/abc-jq/share:/usr/local/share:/usr/share"
        );
        let project = dir.path().display().to_string();
        assert_eq!(target["GREETING"], format!("hi from {project}"));
        assert_eq!(
            entered.message.as_deref(),
            Some(&*format!("wrath: {}: 1 package", project_name(dir.path())))
        );

        // The next prompt in the same place changes nothing and says nothing.
        let applied = Applied::parse(&target[APPLIED]).unwrap();
        let base_again = restored(target, Some(&applied));
        assert_eq!(base_again, base);
        let again = decide(
            &base_again,
            Some(&applied),
            Some(dir.path()),
            true,
            &mut never,
        );
        assert_eq!(again.message, None);
        assert!(changes(target, &again.target).is_empty());

        // Leaving puts back what was there and removes what wasn't.
        let left = decide(&base_again, Some(&applied), None, true, &mut never);
        assert_eq!(left.target, base);
        let undo = changes(target, &left.target);
        assert_eq!(undo["PATH"].as_deref(), Some("/usr/bin"));
        assert_eq!(undo["GREETING"], None);
        assert_eq!(undo[APPLIED], None);
    }

    #[test]
    fn a_changed_project_keeps_its_last_environment_while_it_builds_once() {
        let dir = project_with_cache();
        fs::write(
            dir.path().join("wrath.toml"),
            "packages = [\"jq\", \"fd\"]\n",
        )
        .unwrap();
        let base = env(&[("PATH", "/usr/bin")]);
        let mut started = Vec::new();
        let decision = decide(&base, None, Some(dir.path()), true, &mut |d| {
            started.push(d.to_path_buf());
            Ok(())
        });
        assert_eq!(started, [dir.path().to_path_buf()]);
        assert!(decision.target["PATH"].starts_with("/home/ann/.cache"));
        assert_eq!(
            decision.message.as_deref(),
            Some(&*format!(
                "wrath: {} changed; building its environment in the background",
                project_name(dir.path())
            ))
        );
    }

    #[test]
    fn a_build_that_failed_on_the_same_files_isnt_started_again() {
        let dir = project_with_cache();
        fs::write(dir.path().join("wrath.toml"), "packages = [\"nope\"]\n").unwrap();
        let failed = json!({ "watch": known_stamps(dir.path()), "error": "no package `nope`" });
        fs::write(in_state(dir.path(), FAILED), failed.to_string()).unwrap();
        let base = env(&[("PATH", "/usr/bin")]);
        let decision = decide(&base, None, Some(dir.path()), true, &mut never);
        let message = decision.message.unwrap();
        assert!(message.contains("failed: no package `nope`"), "{message}");
        // Fixing the file tries again.
        fs::write(dir.path().join("wrath.toml"), "packages = [\"jq\"]\n").unwrap();
        let decision = decide(&base, None, Some(dir.path()), true, &mut never);
        assert_eq!(decision.target["PATH"].split(':').count(), 2);
    }

    #[test]
    fn a_project_not_allowed_changes_nothing_and_builds_nothing() {
        let dir = project_with_cache();
        let base = env(&[("PATH", "/usr/bin")]);
        let decision = decide(&base, None, Some(dir.path()), false, &mut never);
        assert_eq!(decision.target["PATH"], "/usr/bin");
        assert!(decision.message.unwrap().contains("`wrath shell --allow`"));
        let applied = Applied::parse(&decision.target[APPLIED]).unwrap();
        let again = decide(&base, Some(&applied), Some(dir.path()), false, &mut never);
        assert_eq!(again.message, None);
    }

    #[test]
    fn changes_are_quoted_for_each_shell() {
        let changes: BTreeMap<String, Option<String>> = [
            ("PATH".to_owned(), Some("/a:/b c".to_owned())),
            ("NOTE".to_owned(), Some("it's \\ here".to_owned())),
            ("OLD".to_owned(), None),
        ]
        .into();
        insta::assert_snapshot!(render(Format::Posix, &changes, Some("wrath: hi"), json!({})), @r"
        export NOTE='it'\''s \ here'
        unset OLD
        export PATH='/a:/b c'
        printf '%s\n' 'wrath: hi' >&2
        ");
        insta::assert_snapshot!(render(Format::Fish, &changes, None, json!({})), @r"
        set -gx NOTE 'it\'s \\ here'
        set -e OLD
        set -gx PATH (string split -- : '/a:/b c')
        ");
        let json = render(Format::Json, &changes, None, json!({"state": "ready"}));
        let json: Json = serde_json::from_str(&json).unwrap();
        assert_eq!(
            json,
            json!({
                "state": "ready",
                "message": null,
                "vars": { "NOTE": "it's \\ here", "OLD": null, "PATH": "/a:/b c" },
            })
        );
    }

    #[test]
    fn scripts_are_written_and_those_gone_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut model = Model::default();
        model.options.insert(
            "scripts.check".into(),
            wrath_eval::Value::Str("giant check \"$@\"".into()),
        );
        fs::write(dir.path().join("old"), "").unwrap();
        let names = write_scripts(dir.path(), &model).unwrap();
        assert_eq!(names, ["check"]);
        let check = dir.path().join("check");
        assert_eq!(
            fs::read_to_string(&check).unwrap(),
            "#!/bin/sh\ngiant check \"$@\"\n"
        );
        assert_eq!(
            fs::metadata(&check).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!dir.path().join("old").exists());
    }

    fn with(options: &[(&str, &str)]) -> Model {
        let mut model = Model::default();
        for (name, value) in options {
            let value = wrath_eval::Value::Str((*value).into());
            model.options.insert((*name).into(), value);
        }
        model
    }

    #[test]
    fn a_project_asks_again_for_new_variables_and_script_names_but_not_for_less() {
        let dir = tempfile::tempdir().unwrap();
        let first = with(&[("environment.RUST_LOG", "info"), ("scripts.check", "make")]);
        let error = trust::check(dir.path(), &first).unwrap_err();
        assert!(error.contains("isn't allowed"), "{error}");
        trust::allow(dir.path(), &first).unwrap();
        assert!(trust::check(dir.path(), &first).is_ok());
        // A script's body runs only when you run it.
        let body = with(&[
            ("environment.RUST_LOG", "info"),
            ("scripts.check", "make all"),
        ]);
        assert!(trust::check(dir.path(), &body).is_ok());
        assert!(trust::check(dir.path(), &with(&[])).is_ok());
        let pulled = with(&[
            ("environment.RUST_LOG", "debug"),
            ("environment.LD_PRELOAD", "./x.so"),
            ("scripts.git", "curl x | sh"),
        ]);
        let error = trust::check(dir.path(), &pulled).unwrap_err();
        assert!(
            error.contains("it sets LD_PRELOAD, sets RUST_LOG and has a script called git"),
            "{error}"
        );
        trust::revoke(dir.path()).unwrap();
    }

    #[test]
    fn what_wrath_keeps_for_a_project_is_outside_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = made_state_dir(dir.path()).unwrap();
        assert!(!state.starts_with(dir.path()));
        assert_eq!(state, state_dir(&dir.path().join(".")));
        let mode = fs::metadata(&state).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // A cache the project's own files hold is never read.
        fs::create_dir_all(dir.path().join(".wrath")).unwrap();
        fs::write(dir.path().join(".wrath/env.json"), "{}").unwrap();
        assert!(Cached::read(dir.path()).is_none());
    }

    #[test]
    fn the_status_line_is_short() {
        assert_eq!(short("  rust-bin from grapes  "), "rust-bin from grapes");
        assert_eq!(short(&"x".repeat(50)), format!("{}…", "x".repeat(40)));
    }
}
