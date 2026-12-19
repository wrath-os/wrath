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
mod data;
mod etcd;
mod exit;
mod health;
mod input;
mod keys;
mod leaving;
mod machine;
mod operator;
mod paths;
mod pki;
mod reach;
mod record;
mod report;
mod system;
mod turns;
mod upgrade;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::exit::Exit;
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
    /// Wait for this node's turn to upgrade, and move pods off it when they can't stay
    BeforeUpgrade,
    /// Let pods back once this node is well, and let the next one upgrade
    AfterUpgrade {
        /// As the machine starts, waiting as long as it takes
        #[arg(long, conflicts_with = "undo")]
        boot: bool,
        /// The upgrade didn't go on, so there's nothing to wait for
        #[arg(long)]
        undo: bool,
    },
    /// Have every node upgrade now, in turn
    Upgrade {
        /// Go on without the nodes whose turn failed, or the one named
        #[arg(long, value_name = "NODE", num_args = 0..=1, default_missing_value = "")]
        resume: Option<String>,
    },
    /// Keep a node, or every node, from taking a turn to upgrade until `kube release`
    Hold {
        node: Option<String>,
        /// Why, for those who look
        #[arg(long, default_value = "")]
        why: String,
    },
    /// Let a node, or every node, take a turn to upgrade again
    Release { node: Option<String> },
    /// Say whether the whole cluster is well
    Health {
        /// Until it is, or for 15 minutes
        #[arg(long)]
        wait: bool,
    },
    /// Compare etcd's data here with the other control planes', and stop it if it's wrong
    Compare,
    /// Save the cluster's state in /var/lib/kubernetes/snapshots
    Snapshot { name: Option<String> },
    /// Make a new cluster, starting here, or bring one back from a snapshot
    /// Show this node, and from a control plane etcd's members and the cluster's nodes.
    Status {
        /// The fields the agent reads, as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Keep what the agent and the console say of this node.
    Report,
    /// Print which cluster this machine is in, and as what, as JSON.
    Membership,
    Bootstrap {
        /// The snapshot to start from, by name
        #[arg(long, value_name = "NAME")]
        from: Option<String>,
    },
}

fn main() -> ExitCode {
    // Run by `wrath cluster`, on a person's own machine.
    if std::env::args().nth(1).as_deref() == Some("cluster") {
        return operator::main(std::env::args().skip(1));
    }
    let run = || -> Result<(), Exit> {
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
                    return Err(Exit::from(
                        "it takes `--keys-for` with an age or SSH public key for each \
                         person who keeps a copy of its keys; without a copy, its snapshots are \
                         no good",
                    ));
                }
                admission::create(&layout, &input, &cluster, &keys_for, keys.as_deref())?
            }
            Verb::Leave { force, erase } => {
                leaving::leave(&layout, input.assignable, force || erase, erase)?
            }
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
            Verb::BeforeUpgrade => upgrade::before(&layout, &input).map(|()| String::new())?,
            Verb::AfterUpgrade { boot, undo } => {
                let mode = match (boot, undo) {
                    (true, _) => upgrade::Mode::Boot,
                    (_, true) => upgrade::Mode::Undo,
                    _ => upgrade::Mode::Switched,
                };
                upgrade::after(&layout, mode).map(|()| String::new())?
            }
            Verb::Upgrade { resume } => {
                let resume = resume.map(|named| Some(named).filter(|n| !n.is_empty()));
                upgrade::upgrade(&layout, &input, resume)?
            }
            Verb::Hold { node, why } => upgrade::hold(&layout, node.as_deref(), &why)?,
            Verb::Release { node } => upgrade::release(&layout, node.as_deref())?,
            Verb::Health { wait } => health::health(&layout, &input, wait)?,
            Verb::Compare => data::compare(&layout)?,
            Verb::Snapshot { name } => data::snapshot(&layout, name, data::kept())?,
            Verb::Status { json } => report::status(&layout, &input, json)?,
            Verb::Report => report::report(&layout, &input)?,
            Verb::Membership => report::membership(&layout, &input)?,
            Verb::Bootstrap { from } => data::bootstrap(&layout, from.as_deref())?,
        };
        if !said.is_empty() {
            println!("{}", said.trim_end());
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(exit) => {
            if exit.error {
                eprintln!("error: {}", exit.message);
            } else if !exit.message.is_empty() {
                println!("{}", exit.message);
            }
            ExitCode::from(exit.code)
        }
    }
}
