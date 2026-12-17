//! `wrath cluster`: making clusters of machines that are running, and changing which are in one.
//! The Kubernetes module's program does that, reaching each machine through
//! `wrath --host NAME agent`; this starts it, installed or not.

use std::process::{Command, ExitCode};

use wrath_model::Model;

const PROGRAM: &str = "wrath-kube";

/// Runs `wrath-kube cluster` with `args`, in place of this process: the one installed, or else
/// the one the running system's recipes make, from its `model`.
pub fn run(
    args: &[String],
    model: impl FnOnce() -> Result<Model, String>,
) -> Result<ExitCode, String> {
    let wrath = std::env::current_exe().map_err(|e| format!("where wrath is: {e}"))?;
    let mut command = match crate::run::installed(PROGRAM) {
        Some(program) => Command::new(program),
        None => crate::run::program(&model()?, PROGRAM)?,
    };
    command.arg("cluster").args(args).env("WRATH", wrath);
    Err(crate::run::exec(&mut command))
}
