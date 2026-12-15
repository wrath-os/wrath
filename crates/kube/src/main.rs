//! What a Kubernetes node does to get into a cluster, stay in it and leave it. The module's
//! commands run this, each as `wrath kube VERB`, with what the module read in `WRATH_INPUT`.

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

mod access;
mod admission;
mod cluster;
mod converge;
mod etcd;
mod input;
mod keys;
mod leaving;
mod paths;
mod pki;
mod record;
mod system;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::input::Input;
use crate::paths::Layout;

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
    /// Print what `kube admit` needs on a control plane, to let this machine in
    Request,
    /// Let in the machine whose `kube request` printed what this is given
    #[command(alias = "admit-control-plane")]
    Admit {
        /// Also when its name was another machine's
        #[arg(long)]
        replace: bool,
        /// What `kube request` printed
        request: String,
    },
    /// Join the cluster whose `kube admit` printed what this is given
    Join {
        /// What `kube admit` printed
        answer: String,
    },
    /// Begin a cluster here, and print its keys encrypted to whom `--keys-for` names
    Create {
        /// The cluster's name
        cluster: String,
        /// An age or SSH public key of a person who keeps a copy of its keys
        #[arg(long = "keys-for", value_name = "KEY")]
        keys_for: Vec<String>,
        /// The keys of a cluster that's lost, as `--keys-for` encrypted them to this machine
        #[arg(long)]
        keys: Option<String>,
    },
    /// Take this machine out of its cluster, once its pods moved
    Leave {
        /// Don't wait for its pods to move
        #[arg(long, conflicts_with = "erase")]
        force: bool,
        /// Also when it's the last control plane, which ends the cluster
        #[arg(long)]
        erase: bool,
    },
    /// Take a machine that's gone for good out of the cluster, by its name
    Forget { name: String },
    /// Let nodes renew their certificates, but not those taken out
    Approve,
    /// Apply the access nodes and admins have, as the API does when it starts
    Access,
    /// Join the cluster's etcd, as etcd does when it starts with nothing
    JoinEtcd {
        /// Give this machine's member its vote once it has caught up
        #[arg(long)]
        promote: bool,
    },
    /// Make a cluster's keys in the directory this runs in
    Keys,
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
        let layout = Layout::system();
        let said = match Cli::parse_from(args).verb {
            Verb::Prepare { restart, follow } => {
                converge::converge(&input, &converge::Options { restart, follow })?;
                String::new()
            }
            Verb::Request => admission::request(&layout, &input)?.1,
            Verb::Admit { replace, request } => {
                admission::admit(&layout, &input, &request, replace)?
            }
            Verb::Join { answer } => admission::join(&layout, &input, &answer)?,
            Verb::Create {
                cluster,
                keys_for,
                keys,
            } => {
                if keys_for.is_empty() && keys.is_none() {
                    return Err(
                        "it takes `--keys-for` with an age or SSH public key for each \
                         person who keeps a copy of its keys; without a copy, its snapshots are \
                         no good"
                            .into(),
                    );
                }
                admission::create(&layout, &input, &cluster, &keys_for, keys.as_deref())?
            }
            Verb::Leave { force, erase } => leaving::leave(&layout, force || erase, erase)?,
            Verb::Forget { name } => leaving::forget(&layout, &name)?,
            Verb::Approve => access::approve(&layout).map(|()| String::new())?,
            Verb::Access => access::access(&layout).map(|()| String::new())?,
            Verb::JoinEtcd { promote: false } => etcd::start(&layout).map(|()| String::new())?,
            Verb::JoinEtcd { promote: true } => etcd::promote(&layout).map(|()| String::new())?,
            Verb::Keys => {
                let here = std::env::current_dir().map_err(|e| format!("here: {e}"))?;
                keys::generate(&input.cluster, &here)?;
                String::new()
            }
        };
        if !said.is_empty() {
            println!("{}", said.trim_end());
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::from(2)
        }
    }
}
