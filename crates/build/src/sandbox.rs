//! The sandbox one step of a build runs in: rootless, its root empty apart from what the step
//! declares, with no network and a fixed environment. Everything here goes into every build's key
//! (see [`fixed`]), so what shapes what a build sees belongs here, and only that: running a step
//! and showing it is in [`crate::running`].

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

pub use crate::running::{Limits, Outcome, Status, run, run_shown};
use crate::store::{Lab, StorePath, with_path};

/// A composed view, mounted at `/usr` in the sandbox.
#[derive(Debug, Clone)]
pub struct View {
    pub dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub name: String,
    pub argv: Vec<String>,
    /// Store paths the step can read.
    pub inputs: Vec<StorePath>,
    /// The store path the step writes.
    pub output: Option<StorePath>,
    pub view: Option<View>,
    /// A directory on the host, shown as `/build`, where the step runs.
    pub build_dir: PathBuf,
    /// The file that gets everything the step prints.
    pub log: PathBuf,
    /// Variables on top of the fixed environment.
    pub env: BTreeMap<String, String>,
    pub limits: Limits,
    /// Links to make in the sandbox, as (where it points, the link).
    pub links: Vec<(String, String)>,
    /// A path the step sees somewhere else, as (the path, where it's mounted): a package being
    /// built, at the path its build saw, as an output and when its tests read it.
    pub at: Option<(StorePath, StorePath)>,
}

impl Step {
    /// Where the step sees `path`.
    fn inside(&self, path: &StorePath) -> String {
        match &self.at {
            Some((from, to)) if from == path => to.inside(),
            _ => path.inside(),
        }
    }
}

/// Who a build runs as, which a build shouldn't be able to tell from any other.
#[derive(Debug, Clone)]
pub struct Identity {
    pub uid: u32,
    pub hostname: String,
    pub jobs: u32,
    /// libfaketime, preloaded to run the build a year ahead, so one that writes the time in
    /// doesn't reproduce.
    pub clock: Option<StorePath>,
}

/// How far ahead a build's clock runs when shifted, in libfaketime's words.
const SHIFTED_CLOCK: &str = "+365d";

static IDENTITY: Mutex<Option<Identity>> = Mutex::new(None);

impl Identity {
    pub fn standard() -> Self {
        Self {
            uid: 1000,
            hostname: "build".to_owned(),
            jobs: 32,
            clock: None,
        }
    }

    /// The identity builds run with now.
    pub fn current() -> Self {
        IDENTITY
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(Self::standard)
    }

    /// Makes the builds from now on run as this one.
    pub fn set(identity: Identity) {
        *IDENTITY.lock().unwrap() = Some(identity);
    }
}

const PASSWD: &str = "root:x:0:0::/build:/bin/sh\nbuild:x:1000:1000::/build:/bin/sh\n";
const GROUP: &str = "root:x:0:\nbuild:x:1000:\n";
const HOSTS: &str = "127.0.0.1 localhost\n::1 localhost\n";

/// The environment every step starts from. Perl and Python order their hashes at random unless
/// told a seed, and what a build writes in that order would differ each build.
const FIXED_ENVIRONMENT: [(&str, &str); 11] = [
    ("HOME", "/build"),
    ("LANG", "C"),
    ("LC_ALL", "C"),
    ("PATH", "/usr/bin"),
    ("PERL_HASH_SEED", "0"),
    ("PERL_PERTURB_KEYS", "0"),
    ("PYTHONHASHSEED", "0"),
    ("SHELL", "/bin/sh"),
    ("SOURCE_DATE_EPOCH", "1"),
    ("TERM", "dumb"),
    ("TZ", "UTC"),
];

/// How every step runs besides what it's given, for the keys of what steps make: the digest of the
/// code that sets up its sandbox and composes its view, this file, [`crate::syscalls`] and
/// [`crate::view`], so a change to how a step runs changes every key, with nothing to remember.
/// Comments and tests are left out, since they change nothing that runs. Who it runs as isn't in
/// the code's text, as builds mustn't depend on it.
pub(crate) fn fixed() -> &'static str {
    static FIXED: OnceLock<String> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut hasher = Sha256::new();
        for text in [
            include_str!("sandbox.rs"),
            include_str!("syscalls.rs"),
            include_str!("view.rs"),
        ] {
            hasher.update(code(text));
        }
        crate::store::hex(&hasher.finalize())
    })
}

/// The code in a Rust source's `text`: its lines up to its tests, without comments or trailing
/// space.
fn code(text: &str) -> String {
    let before_tests = text.split("\n#[cfg(test)]").next().unwrap_or(text);
    before_tests
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim_start().starts_with("//"))
        .fold(String::new(), |code, line| code + line + "\n")
}

fn arg(args: &mut Vec<String>, parts: &[&str]) {
    args.extend(parts.iter().map(|part| (*part).to_owned()));
}

fn host(path: &Path) -> String {
    path.display().to_string()
}

/// What to pass `bwrap` for `step`.
fn bwrap_args(lab: &Lab, step: &Step, etc: &Path) -> Vec<String> {
    let mut args = Vec::new();
    let identity = Identity::current();
    let uid = identity.uid.to_string();
    arg(
        &mut args,
        &[
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--uid",
            &uid,
            "--gid",
            &uid,
            "--hostname",
            &identity.hostname,
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--dir",
            crate::store::STORE_DIR,
            "--dir",
            "/etc",
            "--ro-bind",
            &host(&etc.join("passwd")),
            "/etc/passwd",
            "--ro-bind",
            &host(&etc.join("group")),
            "/etc/group",
            "--ro-bind",
            &host(&etc.join("hosts")),
            "/etc/hosts",
            "--bind",
            &host(&step.build_dir),
            "/build",
            "--chdir",
            "/build",
        ],
    );
    for input in &step.inputs {
        arg(
            &mut args,
            &["--ro-bind", &host(&lab.on_host(input)), &step.inside(input)],
        );
    }
    if let Some(output) = &step.output {
        arg(
            &mut args,
            &["--bind", &host(&lab.on_host(output)), &step.inside(output)],
        );
    }
    if let Some(view) = &step.view {
        arg(&mut args, &["--ro-bind", &host(&view.dir), "/usr"]);
        arg(
            &mut args,
            &[
                "--dir",
                "/bin",
                "--symlink",
                "/usr/bin/bash",
                "/bin/sh",
                "--symlink",
                "/usr/bin/bash",
                "/bin/bash",
            ],
        );
    }
    for (target, link) in &step.links {
        arg(&mut args, &["--symlink", target, link]);
    }
    for (name, value) in FIXED_ENVIRONMENT {
        arg(&mut args, &["--setenv", name, value]);
    }
    for (name, value) in &step.env {
        arg(&mut args, &["--setenv", name, value]);
    }
    if let Some(faketime) = &identity.clock {
        let inside = faketime.inside();
        let library = format!("{inside}/lib/faketime/libfaketime.so.1");
        arg(
            &mut args,
            &["--ro-bind", &host(&lab.on_host(faketime)), &inside],
        );
        arg(&mut args, &["--setenv", "LD_PRELOAD", &library]);
        arg(&mut args, &["--setenv", "FAKETIME", SHIFTED_CLOCK]);
        // Only the wall clock moves: timeouts and waits keep to real time.
        arg(
            &mut args,
            &["--setenv", "FAKETIME_DONT_FAKE_MONOTONIC", "1"],
        );
    }
    args.push("--".to_owned());
    args.extend(step.argv.iter().cloned());
    args
}

/// Gets the sandbox ready for `step` and gives the command that runs it there, set up in full:
/// all a runner may do is start it and read what it prints. With its memory at the same
/// addresses each time, as `setarch -R` arranges, an interpreter that orders things by where they
/// are in memory orders them the same way every build. The shell between them opens the filter of
/// system calls, which bwrap takes already open.
pub(crate) fn command(lab: &Lab, step: &Step) -> Result<Command, String> {
    let etc = lab.work.join("sandbox-etc");
    fs::create_dir_all(&etc).map_err(with_path(&etc))?;
    let uid = Identity::current().uid.to_string();
    for (name, text) in [("passwd", PASSWD), ("group", GROUP), ("hosts", HOSTS)] {
        keep(&etc.join(name), text.replace("1000", &uid).as_bytes())?;
    }
    let filter = etc.join("syscalls");
    keep(&filter, &crate::syscalls::filter())?;
    crate::store::usual_umask();
    fs::create_dir_all(&step.build_dir).map_err(with_path(&step.build_dir))?;
    if let Some(output) = &step.output {
        let dir = lab.on_host(output);
        fs::create_dir_all(&dir).map_err(with_path(&dir))?;
    }
    let mut command = Command::new("setarch");
    if let Some(uid) = host_uid(step) {
        for dir in written(lab, step) {
            own(&dir, uid)?;
        }
        command.uid(uid).gid(uid);
    }
    command
        .args(["-R", "/bin/sh", "-c"])
        .arg("exec bwrap --seccomp 3 \"$@\" 3<\"$0\"")
        .arg(&filter)
        .args(bwrap_args(lab, step, &etc))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// Makes `file` hold `bytes`, leaving alone one that does: builds already running see these files.
fn keep(file: &Path, bytes: &[u8]) -> Result<(), String> {
    static KEEPING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = KEEPING.lock().unwrap();
    if fs::read(file).is_ok_and(|there| there == bytes) {
        return Ok(());
    }
    let new = file.with_extension(format!("{}.new", std::process::id()));
    fs::write(&new, bytes)
        .and_then(|()| fs::rename(&new, file))
        .map_err(with_path(file))
}

/// Where the uids builds run as start when root builds, and how many there are: a range nothing
/// else hands out, with no accounts, above where containers' ranges end.
const BUILD_UIDS: u32 = 0x7000_0000;
const BUILD_UID_COUNT: u32 = 1 << 24;

/// The uid `step` runs as on the host when root builds, so a build that got out of its sandbox
/// owns nothing but what it's making. Builds side by side almost always get different ones, and
/// two that share one still can't reach each other from their own namespaces. A build run by
/// anyone else runs as them.
fn host_uid(step: &Step) -> Option<u32> {
    rustix::process::geteuid()
        .is_root()
        .then(|| build_uid(&step.build_dir))
}

/// The uid a build in `dir` gets from [`BUILD_UIDS`].
fn build_uid(dir: &Path) -> u32 {
    use std::os::unix::ffi::OsStrExt;
    let digest = Sha256::digest(dir.as_os_str().as_bytes());
    let slot = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    BUILD_UIDS + slot % BUILD_UID_COUNT
}

/// What `step` writes on the host: where it runs, and its output.
fn written(lab: &Lab, step: &Step) -> Vec<PathBuf> {
    let output = step.output.as_ref().map(|output| lab.on_host(output));
    [Some(step.build_dir.clone()), output]
        .into_iter()
        .flatten()
        .collect()
}

/// Gives `path` and everything under it to `uid`, never following a link.
fn own(path: &Path, uid: u32) -> Result<(), String> {
    std::os::unix::fs::lchown(path, Some(uid), Some(uid)).map_err(with_path(path))?;
    if path.symlink_metadata().map_err(with_path(path))?.is_dir() {
        for entry in fs::read_dir(path).map_err(with_path(path))? {
            own(&entry.map_err(with_path(path))?.path(), uid)?;
        }
    }
    Ok(())
}

/// Gives back to root what `step` wrote as its own uid, once it has stopped.
pub(crate) fn reclaim(lab: &Lab, step: &Step) -> Result<(), String> {
    if host_uid(step).is_none() {
        return Ok(());
    }
    written(lab, step).iter().try_for_each(|dir| own(dir, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_uid_is_one_nothing_else_hands_out() {
        let uids: std::collections::BTreeSet<u32> = (0..1000)
            .map(|n| build_uid(Path::new(&format!("/wrath/work/build/{n}"))))
            .collect();
        assert_eq!(uids.len(), 1000);
        // Above containers' ranges, below the foreign image range and 2^31.
        assert!(
            uids.iter()
                .all(|uid| (0x7000_0000..0x7FFE_0000).contains(uid))
        );
        assert_eq!(build_uid(Path::new("/b/x")), build_uid(Path::new("/b/x")));
    }

    #[test]
    fn the_code_a_key_has_leaves_out_comments_and_tests_and_nothing_else() {
        let text = "fn run() {\n    // why\n    go(1);   \n}\n/// docs\n#[cfg(test)]\nmod t {}\n";
        assert_eq!(code(text), "fn run() {\n    go(1);\n}\n");
        assert_eq!(code(text), code(&text.replace("why", "because")));
        assert_ne!(code(text), code(&text.replace("go(1)", "go(2)")));
    }

    /// What runs a step isn't in its key, so it may only start the command made here, read what it
    /// prints and keep its log outside the sandbox, by its name, log and limits: anything that
    /// changes what a step sees has to be here, where it is.
    #[test]
    fn running_a_step_changes_nothing_it_sees() {
        let running = code(include_str!("running.rs"));
        let shapes = [
            "Command",
            ".arg",
            ".env",
            "current_dir",
            "Stdio",
            "umask",
            "pre_exec",
            "setenv",
            "Identity",
            "sandbox-etc",
        ];
        for word in shapes {
            assert!(!running.contains(word), "running.rs shouldn't use {word}");
        }
        for (at, _) in running.match_indices("step.") {
            let field: String = running[at + "step.".len()..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            assert!(
                ["name", "log", "limits"].contains(&field.as_str()),
                "running.rs reads step.{field}"
            );
        }
        assert!(running.contains("sandbox::command(lab, step)?"));
    }
}
