//! What a Kubernetes node does to get into a cluster, stay in it and leave it. The module's
//! commands run this, each as `wrath kube VERB`, with what the module read in `WRATH_INPUT`.

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

mod converge;
mod input;
mod paths;
mod pki;
mod record;
mod system;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::input::Input;

#[derive(Parser)]
#[command(name = "wrath kube")]
struct Cli {
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Subcommand)]
enum Verb {
    /// Write what this node's parts start from, and replace certificates about to end
    Prepare {
        /// Start again the parts whose files changed
        #[arg(long)]
        restart: bool,
        /// Ask the cluster which control planes it has first, and follow them
        #[arg(long)]
        follow: bool,
    },
}

fn main() -> ExitCode {
    let run = || -> Result<(), String> {
        let Some(path) = std::env::var_os("WRATH_INPUT").map(PathBuf::from) else {
            // Run by hand, it can still say what it does.
            Cli::parse();
            return Err("`WRATH_INPUT` names no file; `wrath kube` runs this".into());
        };
        let input = Input::read(&path)?;
        let args = ["wrath kube".to_owned(), input.verb.clone()]
            .into_iter()
            .chain(std::env::args().skip(1));
        match Cli::parse_from(args).verb {
            Verb::Prepare { restart, follow } => {
                converge::converge(&input, &converge::Options { restart, follow })
            }
        }
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}
