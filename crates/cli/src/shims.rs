//! Shims: one small script for each program an allowed project's environment has, in a directory
//! last on everyone's `PATH`. Running one finds the project from the current directory and runs
//! its program with its environment, or else the next program of that name on the `PATH`. They
//! give editors, agents and anything else no shell hook reaches the project's programs.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::environment::{self, Cached, Env};
use crate::project;

/// What each shim holds, with the program's name in place of `{}`.
const SHIM: &str = "#!/bin/sh\n# A wrath shim: the project's {} where there is one.\n\
                    exec wrath shell --shim -- {} \"$@\"\n";

/// Where the shims are: `~/.local/share/wrath/shims`, which the system puts last on `PATH`.
pub fn dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))?;
    Some(data.join("wrath/shims"))
}

/// Makes the shims match the programs and scripts of every allowed project's last environment.
pub fn refresh() -> io::Result<()> {
    let Some(shims) = dir() else {
        return Ok(());
    };
    let mut wanted = BTreeSet::new();
    for project in environment::trust::projects() {
        for path in Cached::read(&project)
            .iter()
            .flat_map(|cached| &cached.path)
        {
            let Ok(entries) = fs::read_dir(path) else {
                continue;
            };
            for entry in entries.flatten() {
                wanted.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    // wrath runs every shim.
    wanted.remove("wrath");
    write(&shims, &wanted)
}

/// Makes `shims` hold one shim for each of `wanted` and nothing else.
fn write(shims: &Path, wanted: &BTreeSet<String>) -> io::Result<()> {
    fs::create_dir_all(shims)?;
    for entry in fs::read_dir(shims)?.flatten() {
        if !wanted.contains(&*entry.file_name().to_string_lossy()) {
            fs::remove_file(entry.path())?;
        }
    }
    for name in wanted {
        let shim = shims.join(name);
        let text = SHIM.replace("{}", name);
        if fs::read_to_string(&shim).ok().as_deref() == Some(&text) {
            continue;
        }
        let partial = shims.join(format!(".{name}.partial"));
        fs::write(&partial, text)?;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755))?;
        fs::rename(&partial, &shim)?;
    }
    Ok(())
}

/// `wrath shell --shim -- PROGRAM ARGS`, which a shim runs: `PROGRAM` from the environment of the
/// allowed project here, or else the next one on the `PATH` after the shims. A project changed
/// since its last build has that build's program meanwhile; one never built is built first, since
/// whatever ran the shim is waiting for the program.
pub fn run(command: &[String]) -> Result<ExitCode, String> {
    let (name, args) = command
        .split_first()
        .ok_or("name the program the shim runs")?;
    let current: Env = std::env::vars().collect();
    let base = environment::without_hook(&current);
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read the directory: {e}"))?;
    let project = project::find(&cwd).filter(|dir| environment::trust::allowed(dir).is_some());
    if let Some(dir) = project
        && let Some((program, env)) = from_project(&dir, name, &base)?
    {
        return Err(exec(&program, name, args, Some(&env)));
    }
    let shims = dir().and_then(|d| d.canonicalize().ok());
    let found = current
        .get("PATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|d| d.canonicalize().ok() != shims)
        .map(|d| d.join(name))
        .find(|candidate| executable(candidate));
    match found {
        Some(program) => Err(exec(&program, name, args, None)),
        None => Err(format!(
            "{name} comes from a wrath project's environment, and no allowed project here has it"
        )),
    }
}

/// `name` from the environment of the project at `dir`, with that environment, building it first
/// when there's none yet.
fn from_project(dir: &Path, name: &str, base: &Env) -> Result<Option<(PathBuf, Env)>, String> {
    let cached = match Cached::read(dir) {
        Some(cached) => {
            environment::refresh_in_background(dir, base);
            Some(cached)
        }
        None => {
            eprintln!(
                "wrath: building {}'s environment for {name}",
                environment::project_name(dir)
            );
            environment::build_and_wait(dir, base)?;
            Cached::read(dir)
        }
    };
    let Some(cached) = cached else {
        return Ok(None);
    };
    let program = cached
        .path
        .iter()
        .map(|d| Path::new(d).join(name))
        .find(|candidate| executable(candidate));
    Ok(program.map(|program| {
        let mut env = base.clone();
        cached.apply(dir, &mut env);
        (program, env)
    }))
}

/// Replaces this process with `program` run as `name`, in `env` if given or else in this one.
/// Returns why it couldn't.
fn exec(program: &Path, name: &str, args: &[String], env: Option<&Env>) -> String {
    let mut command = std::process::Command::new(program);
    command.arg0(name).args(args);
    if let Some(env) = env {
        command.env_clear().envs(env);
    }
    let error = command.exec();
    format!("cannot run {}: {error}", program.display())
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shims_match_what_is_wanted() {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path().join("shims");
        let wanted: BTreeSet<String> = ["cargo".to_owned(), "check".to_owned()].into();
        write(&shims, &wanted).unwrap();
        let cargo = fs::read_to_string(shims.join("cargo")).unwrap();
        assert!(
            cargo.ends_with("exec wrath shell --shim -- cargo \"$@\"\n"),
            "{cargo}"
        );
        assert!(executable(&shims.join("check")));

        let fewer: BTreeSet<String> = ["cargo".to_owned()].into();
        write(&shims, &fewer).unwrap();
        assert!(!shims.join("check").exists());
        assert!(shims.join("cargo").exists());
    }
}
