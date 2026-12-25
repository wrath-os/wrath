#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use generations::Switch;
use release::follow::{For, Next};
use wrath_build::image::INSTALL;
use wrath_build::seed_pack;
use wrath_build::store::Lab;
use wrath_build::whole;
use wrath_check::{Outcome, RunContext, SIGNOFF_DIR, Scenario, Suite};
use wrath_eval::{ConfigKind, Evaluation, OptionPath, Value};
use wrath_model::{LOCK_FILE, Lock, Model, Source, WRATH_SOURCE};

mod activate;
mod agent;
mod answers;
mod apply_lock;
mod apply_record;
mod attest;
mod base;
mod boot_failed;
mod boot_trial;
mod cache;
mod checks;
mod cluster;
mod commands;
mod config_from;
mod edit;
mod editor;
mod environment;
mod facts;
mod fetch;
mod fleet;
mod generations;
mod guard;
mod hardware;
mod home;
mod home_secrets;
mod homes;
mod host;
mod install;
mod kinds;
mod known;
mod machine;
mod machine_keys;
mod machines;
mod notice;
mod on_machine;
mod options;
mod pinned;
mod places;
mod platforms;
mod project;
mod recovery;
mod reference;
mod release;
mod reload;
mod reset;
mod roots;
mod run;
mod schema;
mod search;
mod secret;
mod secure_boot;
mod setup;
mod sign_in;
mod state;
mod style;
mod switching;
mod system;
mod templates;
mod timing;
mod trees;
mod unlock;
mod upgrade;
mod volume_keys;
mod watch;

/// How many times `dev test --determinism` evaluates each configuration.
const DETERMINISM_RUNS: u64 = 5;

/// The system's configuration, which commands act on unless told otherwise.
const SYSTEM_CONFIG: &str = "/etc/wrath";

#[derive(Parser)]
#[command(name = "wrath", version, about = "Declarative system configuration")]
struct Cli {
    /// The configuration to act on: a directory, or a URL such as `github:owner/repo//dir`, read
    /// as it is [default: the system's, in /etc/wrath]
    #[arg(short = 'C', long = "config", global = true, value_name = "DIR|URL")]
    config: Option<PathBuf>,
    /// Act on your home of your own, wherever the command runs
    #[arg(long = "home", global = true, conflicts_with_all = ["config", "system_config"])]
    home_config: bool,
    /// Act on the system's configuration, wherever the command runs
    #[arg(long = "system", global = true, conflicts_with = "config")]
    system_config: bool,
    /// Where the configuration came from, as `apply --host` passes it to the machine
    #[arg(long, global = true, hide = true)]
    config_from: Option<String>,
    /// The role to act as, for a configuration with kinds of machines in `roles/`
    #[arg(long, global = true, value_name = "NAME")]
    role: Option<String>,
    /// The hardware profile to build for, from `hardware/`, or grapes' as `grapes:NAME`
    #[arg(long, global = true, value_name = "NAME")]
    hardware: Option<String>,
    /// Print data as JSON instead of text, where a command supports it
    #[arg(long, global = true)]
    json: bool,
    /// Show everything each build prints, as it prints it, and how long each step took
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Directory of modules [default: modules under the root]
    #[arg(long, global = true, hide = true)]
    modules: Option<PathBuf>,
    /// Repository root containing `acceptance/` and `build/` [default: found, see `find_root`]
    #[arg(long, global = true, hide = true)]
    root: Option<PathBuf>,
    /// A source read from a directory instead of where the lock pins it, for this command only,
    /// such as `grapes=../grapes` to work on grapes beside a configuration
    #[arg(
        id = "source_dirs",
        long = "source",
        global = true,
        value_name = "NAME=DIR"
    )]
    sources: Vec<String>,
    /// Write no lock: fail where the configuration's lock or a recipe's would change, as CI wants
    #[arg(long, global = true)]
    locked: bool,
    /// A binary cache to fetch builds from before building them: a directory or an http(s) URL
    #[arg(long = "cache", global = true, value_name = "URL")]
    caches: Vec<String>,
    /// A key whose signature on what a cache holds is trusted, as `wrath cache key` printed it
    #[arg(long = "cache-key", global = true, value_name = "KEY")]
    cache_keys: Vec<String>,
    /// Ask no cache for anything: build what isn't here, and plan without saying what a cache has
    #[arg(long, global = true, conflicts_with = "caches")]
    offline: bool,
    /// Run a command a module adds on another machine, reached through starmole or `ssh NAME`,
    /// such as `wrath --host web-1 backup now`
    #[arg(long = "host", id = "on", value_name = "NAME")]
    on: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
// Made once per run, so a big variant costs nothing.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Show what's running and whether it matches the configuration
    Status {
        /// Show the machine's hardware instead: everything it can tell about itself
        #[arg(long)]
        inventory: bool,
        /// With `--inventory`, a hardware profile for this machine, made from what grapes has for
        /// its parts, for `hardware/NAME.toml`
        #[arg(long, requires = "inventory")]
        profile: bool,
    },
    /// Show what would change going to the configuration from the running system
    Plan {
        /// A configuration, or a `model.json`, to compare against instead of the running system
        #[arg(long, conflicts_with = "fresh")]
        against: Option<PathBuf>,
        /// Compare against nothing, so everything is new
        #[arg(long)]
        fresh: bool,
        /// Compare against what another machine runs, reached through starmole or `ssh NAME`
        #[arg(long, value_name = "NAME", conflicts_with_all = ["against", "fresh"])]
        host: Option<String>,
    },
    /// Switch to the configuration, locking its packages first, and say when it takes effect
    Apply {
        /// A system that is already built, such as one `build` made for this machine elsewhere
        system: Option<PathBuf>,
        /// Build here and switch another machine, reached through starmole or `ssh NAME`
        #[arg(long, value_name = "NAME", conflicts_with = "system")]
        host: Option<String>,
        /// Switch without asking first
        #[arg(short, long)]
        yes: bool,
        /// Keep watching: try each save, by itself when it only changes settings (for a home, its
        /// files), until Ctrl-C
        #[arg(long, conflicts_with_all = ["system", "yes", "boot"])]
        watch: bool,
        /// Make it the system booted next, without switching to it now
        #[arg(long)]
        boot: bool,
        /// Upgrade from what the system follows, as `updates.switch` says, and keep how it went;
        /// what `wrath-upgrade.timer` runs
        #[arg(long, conflicts_with_all = ["system", "host", "watch", "boot"])]
        automatic: bool,
        /// Switch without asking the modules that have a say first, such as Kubernetes, which
        /// waits for other nodes
        #[arg(long, conflicts_with_all = ["automatic", "watch", "boot"])]
        no_guards: bool,
        /// Switch even though this machine doesn't fit its hardware profile's `[matches]`
        #[arg(long)]
        ignore_hardware: bool,
    },
    /// Switch to the configuration for a while, then back unless you `wrath keep` it
    Try {
        /// A system that is already built
        system: Option<PathBuf>,
        /// Build here and try it on another machine, reached through starmole or `ssh NAME`
        #[arg(long, value_name = "NAME", conflicts_with = "system")]
        host: Option<String>,
        /// How long to try it, such as 90s, 5m or 1h
        #[arg(long = "for", value_name = "DURATION", default_value = "5m")]
        duration: String,
        /// Try it at the next boot instead: the boot loader starts it once, and the boot after
        /// starts the current generation again unless you `wrath keep` it
        #[arg(long, conflicts_with = "duration")]
        boot: bool,
        /// Switch without asking first
        #[arg(short, long)]
        yes: bool,
        /// Switch even though this machine doesn't fit its hardware profile's `[matches]`
        #[arg(long)]
        ignore_hardware: bool,
    },
    /// Keep the system being tried as the current generation
    Keep {
        /// Keep what another machine tries, reached through starmole or `ssh NAME`
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
    },
    /// Build the configuration's system, or the packages you name, and print where each is;
    /// `--role` builds another of the configuration's roles
    Build {
        /// Packages to build instead of the system, such as `jq`
        packages: Vec<String>,
        /// Every package grapes has a recipe for, instead of the system, as a cache's builder does
        #[arg(long, conflicts_with_all = ["packages", "image", "netboot"])]
        all: bool,
        /// A disk image of the system, to write to a USB stick or boot in a VM
        #[arg(long, group = "boots", conflicts_with = "packages")]
        image: bool,
        /// What a machine boots the system from over the network, running it from memory: a
        /// directory with a kernel, an initrd and an iPXE script that starts them
        #[arg(long, group = "boots", conflicts_with_all = ["packages", "image"])]
        netboot: bool,
        /// Link what was built at this path, or in this directory under its own name; an image,
        /// or what boots over the network, is moved there instead
        #[arg(short = 'o', long = "link", value_name = "PATH")]
        link: Option<PathBuf>,
        /// Then check each package: no build logs among what it installs, its smoke commands, and
        /// its own tests in a build of it thrown away
        #[arg(long, requires = "packages")]
        check: bool,
        /// The variant the VM tests drive
        #[arg(long, hide = true)]
        test: bool,
        /// A kernel option for what boots, instead of the screen and serial consoles
        #[arg(long = "kernel-option", requires = "boots")]
        kernel_options: Vec<String>,
        /// Put the configuration in /etc/wrath of what boots, so wrath on it can plan
        #[arg(long, requires = "boots")]
        with_configuration: bool,
    },
    /// Show the system's generations; with one, what changed in it, and with two, between them
    History {
        /// A generation, or two to compare
        #[arg(num_args = 0..=2, value_name = "GENERATION")]
        generations: Vec<u32>,
    },
    /// Remove old generations and what only they used, and what builds left behind, such as
    /// disk images
    Clean {
        /// How many generations before the current one to keep
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// Keep what builds used within this long on a builder, and on a machine the packages
        /// people asked for, such as 14d or 12h
        #[arg(long, default_value = "14d", value_name = "DURATION")]
        unused_for: String,
        /// Remove them without asking first
        #[arg(short, long)]
        yes: bool,
        /// Also remove what packages still in use were built from before their fix-ups; a newer
        /// wrath then builds them again where it would have fixed them up again
        #[arg(long)]
        raw: bool,
    },
    /// Switch back to the previous generation, or to generation N
    Rollback {
        /// The generation, as `wrath history` numbers it
        #[arg(value_name = "N")]
        generation: Option<u32>,
        /// Switch another machine back, reached through starmole or `ssh NAME`
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
    },
    /// Run a package's program without installing it
    Run {
        /// The package, such as `jq`
        package: String,
        /// Arguments for the program, after `--`
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run a project's services until you stop them
    Up,
    /// Start a shell with packages, without installing them; in a project, with its packages and
    /// environment too
    Shell {
        /// The packages, such as `jq` and `ripgrep`
        packages: Vec<String>,
        /// Print what to change for the project's environment here, for a shell hook, an editor
        /// or an agent; it never waits on a build
        #[arg(long, value_name = "FORMAT", group = "mode")]
        export: Option<environment::Format>,
        /// Print a hook for a shell's startup file that loads the project's environment at each
        /// prompt
        #[arg(long, value_name = "SHELL", group = "mode")]
        hook: Option<environment::Shell>,
        /// Print one short line for a prompt: the project, and whether its environment is building
        #[arg(long, group = "mode")]
        status: bool,
        /// Let hooks load this project's environment, with the sources it has now
        #[arg(long, group = "mode")]
        allow: bool,
        /// Stop hooks loading this project's environment
        #[arg(long, group = "mode")]
        revoke: bool,
        #[arg(long, hide = true, group = "mode")]
        build_in_background: bool,
        /// A command to run with the packages instead of a shell, after `--`
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Add packages to the configuration and lock them
    Add {
        /// The packages, such as `jq` and `ripgrep`
        #[arg(required = true)]
        packages: Vec<String>,
        /// Add them to this user's packages in the system's configuration
        #[arg(long, value_name = "USER")]
        user: Option<String>,
    },
    /// Remove packages from the configuration
    Remove {
        /// The packages, as the configuration names them
        #[arg(required = true)]
        packages: Vec<String>,
        /// Remove them from this user's packages in the system's configuration
        #[arg(long, value_name = "USER")]
        user: Option<String>,
    },
    /// Lay out a machine's disks and install the configuration on them, from a live system
    Install {
        /// Answers to install from, in place of a configuration: the machine's name, disk and user,
        /// from which install writes a configuration of the machine's own
        #[arg(long, value_name = "FILE", conflicts_with_all = ["disks", "name", "system"])]
        answers: Option<PathBuf>,
        /// A disk to install on, as `NAME=/dev/...` for the configuration's disk NAME, or just
        /// the device when it has one disk. Repeat it for a disk with several devices. Without
        /// it, the machine's disks are matched to what the configuration describes
        #[arg(long = "disk", value_name = "DEVICE")]
        disks: Vec<String>,
        /// The machine's name, recorded on it
        #[arg(long)]
        name: Option<String>,
        /// A file with the disks' passphrase, instead of asking for it
        #[arg(long, value_name = "FILE")]
        passphrase_file: Option<PathBuf>,
        /// An age identity that decrypts the machine's keys under `secrets/machines/NAME`; without
        /// it, install asks for the passphrase `wrath secret machine` encrypted them to
        #[arg(long, value_name = "FILE")]
        identity: Option<PathBuf>,
        /// A file with that passphrase, instead of asking for it
        #[arg(long, value_name = "FILE")]
        key_passphrase_file: Option<PathBuf>,
        /// A starmole invite, from `starmole invite --name NAME --replace`, that the new system
        /// joins its network with when it first starts
        #[arg(long, value_name = "FILE")]
        join: Option<PathBuf>,
        /// Install another machine, booted from a live system and reached through starmole or
        /// `ssh NAME`: the system is built here and sent with the machine's keys, decrypted here
        #[arg(long, value_name = "NAME", conflicts_with_all = ["answers", "system", "release"])]
        host: Option<String>,
        /// The machine's keys, decrypted already, each in a file named as the key
        #[arg(long, value_name = "DIR", hide = true, conflicts_with = "host")]
        keys: Option<PathBuf>,
        /// Nobody watches this install, so recovery keys are kept but never shown
        #[arg(long, hide = true, conflicts_with = "host")]
        unattended: bool,
        /// Where the new system is mounted while it's installed
        #[arg(long, default_value = "/mnt")]
        target: PathBuf,
        /// Erase disks that have partitions already
        #[arg(long)]
        wipe: bool,
        /// A system already built and in /wrath/store, to install instead of building one [default:
        /// the one an image of a configuration with disks carries to install]
        #[arg(long = "built", value_name = "PATH")]
        system: Option<PathBuf>,
        /// Reboot the machine once it's installed, into what was installed
        #[arg(long, requires = "host")]
        reboot: bool,
        /// Go ahead without asking
        #[arg(short, long)]
        yes: bool,
        /// Install a test generation, which the scenario harness can reach once it boots
        #[arg(long, hide = true)]
        test: bool,
        /// Install the newest signed release of the configuration `-C URL` names that passes for
        /// this machine, which then takes nothing older; checked against the keys the system this
        /// runs lists in `updates.signed_by`, or `--signed-by`
        #[arg(long, conflicts_with = "system")]
        release: bool,
        /// A file of public keys, one per line, to check releases against instead
        #[arg(long, value_name = "FILE", requires = "release")]
        signed_by: Option<PathBuf>,
        /// How many of those keys must have signed a release
        #[arg(long, default_value_t = 1, requires = "signed_by")]
        signatures: usize,
        /// Where releases are kept, when it isn't the releases branch of the GitHub repository
        /// and the system this runs doesn't say
        #[arg(long, value_name = "URL", requires = "release")]
        releases: Option<String>,
    },
    /// Move sources to their newest versions and lock them
    Update {
        /// Sources to update, such as `wrath` [default: all of them]
        sources: Vec<String>,
        /// Only show each source: what it follows, where it's pinned and how old that is
        #[arg(long, conflicts_with = "sources")]
        list: bool,
    },
    /// Check the configuration for errors, without building it, and pin what's new in it
    Check,
    /// Show the options there are, with their types, defaults and docs
    Options {
        /// Only the options under this one, such as `services.nginx` or `users.john`
        prefix: Option<String>,
        /// Print them as a JSON Schema for editors, of the whole configuration or of a file whose
        /// options start at the prefix, such as `users.john` for `users/john.toml`
        #[arg(long)]
        schema: bool,
        /// Set editors up to complete, check and explain this configuration's files: write its
        /// schemas to `.wrath-schema` and name them in each file's first line. Needs an editor that
        /// runs a TOML language server, such as taplo
        #[arg(long, conflicts_with_all = ["schema", "project", "prefix"])]
        editor: bool,
        /// The options of a project, `wrath.toml`, instead of a system's
        #[arg(long)]
        project: bool,
    },
    /// Find packages by name and description, in the grapes the configuration pins
    Search {
        /// Words each package found has in its name or description [default: list them all]
        terms: Vec<String>,
    },
    /// Show where an option's value, a file, a package or the caches (`caches`) come from
    Why {
        /// Explain every option
        #[arg(long, conflicts_with = "option", required_unless_present = "option")]
        all: bool,
        /// An option or table of options, a file such as `/etc/nginx/main.conf`, a package, or
        /// `caches` or `caches.NAME`
        option: Option<String>,
    },
    /// Edit secrets and encrypt them to the machine and the people who manage it
    Secret {
        #[command(subcommand)]
        command: secret::SecretCommand,
    },
    /// A command a module adds, as `wrath --help` lists the running system's
    #[command(external_subcommand)]
    External(Vec<String>),
    /// Make clusters of machines that are running, and let machines in or take them out
    #[command(disable_help_flag = true)]
    Cluster {
        /// What `wrath cluster --help` lists
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// How the machine's encrypted disks unlock, such as enrolling its TPM again
    Unlock {
        #[command(subcommand)]
        command: unlock::UnlockCommand,
    },
    /// Make signed releases, which machines that list signers follow
    Release {
        #[command(subcommand)]
        command: release::ReleaseCommand,
    },
    /// Sign and push builds to a binary cache, which machines then fetch from
    Cache {
        #[command(subcommand)]
        command: cache::CacheCommand,
    },
    /// Say how each machine is and what it runs, or accept, reset and remove them
    ///
    /// On its own it asks every machine `machines.toml` lists, or without one those starmole knows,
    /// all at once, and says how the clusters they make are.
    #[command(args_conflicts_with_subcommands = true)]
    Machines {
        #[command(subcommand)]
        command: Option<MachinesCommand>,
    },
    /// Commands for working on wrath itself
    Dev {
        #[command(subcommand)]
        command: DevCommand,
    },
    /// Act on the reset request the agent left for base, as base starts
    #[command(hide = true)]
    Base,
    /// Answer requests from another machine on standard input and output, for `--host`. With
    /// `--host NAME` before it, pass them on to that machine's agent instead
    #[command(hide = true)]
    Agent {
        /// What opened the stream, and so who calls
        #[arg(long, value_enum, default_value = "root")]
        front: agent::Front,
        /// Record how operation ID ended, as its unit's `ExecStopPost`
        #[arg(long, hide = true, value_name = "ID")]
        ended: Option<String>,
    },
    /// Set up a Linux machine without a wrath system for homes of their own: the store, wrath at
    /// /wrath/bin/wrath, the agent, and PATH. Run it with sudo; again to upgrade
    Setup {
        /// Take away what setup made, leaving the store
        #[arg(long, conflicts_with_all = ["single_user", "allow"])]
        remove: bool,
        /// Give the store to whoever ran sudo, with no agent
        #[arg(long)]
        single_user: bool,
        /// Someone else who may get packages and keep a home through the agent
        #[arg(long, value_name = "USER")]
        allow: Vec<String>,
        /// The grapes packages named alone, such as `jq`, come from: a URL, at its newest commit, or
        /// `URL/COMMIT` [default: the one pinned already, or the newest grapes]
        #[arg(long, value_name = "URL", conflicts_with = "remove")]
        grapes: Option<String>,
    },
    /// Decrypt the secrets of the home in use, as its unit does at login
    #[command(hide = true)]
    HomeSecrets,
    /// Fetch or build packages from the running system's grapes into its store for someone, as
    /// the agent asks, and say where each is as JSON
    #[command(hide = true)]
    Provide {
        /// The packages, such as `jq`
        packages: Vec<String>,
        /// Whose they are, for `clean`
        #[arg(long)]
        uid: u32,
        /// A link that keeps them while it points at them
        #[arg(long)]
        keep: Option<PathBuf>,
        /// Only fetch from the caches the running system trusts; build nothing
        #[arg(long)]
        fetch_only: bool,
    },
    /// Switch the machine to a built system
    #[command(hide = true)]
    Activate {
        /// The built system
        system: PathBuf,
        #[arg(long, value_enum, default_value = "switch")]
        mode: activate::Mode,
        /// The machine's root, such as a disk being installed
        #[arg(long, default_value = "/")]
        root: PathBuf,
    },
}

#[derive(Subcommand)]
enum MachinesCommand {
    /// List the machines that joined starmole with an enrolment invite, with their hardware and
    /// the machine in `machines.toml` each looks like
    Pending,
    /// Give a machine a name and a role in `machines.toml`, with the firmware UUID its agent
    /// reports; `--role` picks the role, and `--hardware` a profile instead of one made from what
    /// the machine has, in `hardware/`
    Accept {
        /// The machine, as starmole names it, such as `pending-3f9a12bc04`
        machine: String,
        /// Its name in `machines.toml`
        #[arg(long = "as", value_name = "NAME")]
        name: String,
    },
    /// Revoke a machine's starmole key and take it out of `machines.toml`; `--wipe` has it erase
    /// its disks and its sealed identity through base first
    Remove {
        name: String,
        /// Leave its starmole key alone, for a machine starmole doesn't know
        #[arg(long)]
        keep_key: bool,
        /// Have the machine erase its disks and its sealed identity, and power off
        #[arg(long)]
        wipe: bool,
        #[command(flatten)]
        signing: Signing,
    },
    /// Have a machine erase its data disks and come back through base, keeping its identity and
    /// name: as a pending machine for `install --host`, or with `--install` installed by base
    Reset {
        /// The machine, by its name or as SSH reaches it
        host: String,
        /// Discard every block of the data disks, not only their keys
        #[arg(long)]
        clean: bool,
        /// Have base install the system the machine runs now, which signs in by its identity
        #[arg(long)]
        install: bool,
        #[command(flatten)]
        signing: Signing,
    },
    /// What starmole runs to sign a machine in by its identity: `--prove` on the machine, as its
    /// credential helper, and `--verify` on the auth service, as the verifier for `wrath`
    #[command(hide = true)]
    SignIn {
        #[arg(long, conflicts_with = "verify", required_unless_present = "verify")]
        prove: bool,
        #[arg(long)]
        verify: bool,
    },
}

/// How `machines reset` and `remove --wipe` sign their request.
#[derive(clap::Args)]
struct Signing {
    /// The SSH key to sign the request with, one the machine lists in
    /// `agent.reset_signed_by`
    #[arg(long, value_name = "FILE", default_value = "~/.ssh/id_ed25519")]
    signing_key: String,
    /// Go ahead without asking
    #[arg(short, long)]
    yes: bool,
}

impl Signing {
    fn key(&self) -> PathBuf {
        match self.signing_key.strip_prefix("~/") {
            Some(rest) => std::env::home_dir().unwrap_or_default().join(rest),
            None => PathBuf::from(&self.signing_key),
        }
    }
}

#[derive(Subcommand)]
enum DevCommand {
    /// Run scenario files, compare bad configs with their golden errors, check module renders, or
    /// show which acceptance scenarios pass
    Test {
        /// Scenario files to run; directories of bad configs or module cases to compare with what
        /// they expect; or `acceptance`, or one milestone in it such as `acceptance/m2`
        #[arg(required_unless_present = "determinism")]
        files: Vec<PathBuf>,
        #[command(flatten)]
        test: TestOptions,
    },
    /// Write the reference pages in docs/reference from the code: commands, options, module API
    Docs {
        /// Fail when a page differs from what the code says, instead of writing it
        #[arg(long)]
        check: bool,
    },
    /// Point out recipes that write a target's name, such as `x86_64`, where a placeholder says it,
    /// and record what each recipe's style makes where its lock doesn't yet
    Lint {
        /// Also list dependencies another listed one already brings, for information; this builds
        /// what isn't built yet
        #[arg(long)]
        redundant: bool,
        /// With `--redundant`, only these recipes [default: every recipe]
        #[arg(requires = "redundant")]
        packages: Vec<String>,
    },
    /// Build packages a second time, in a VM whose clock is a year ahead, as another user on
    /// fewer cores, and say which come out different [default: every recipe, writing a report
    /// to grapes' results/reproduce.md]
    Repro {
        /// Only these recipes
        packages: Vec<String>,
        /// Build the second time here, with libfaketime's clock where a build can load it, for a
        /// machine that can't run a VM
        #[arg(long)]
        here: bool,
        /// Build the second time here, whose clock is a year ahead already, as in the VM
        #[arg(long, hide = true)]
        clock_ahead: bool,
    },
    /// Work on the seed, the prebuilt compilers every build starts from
    Seed {
        #[command(subcommand)]
        command: SeedCommand,
    },
    /// Compare each recipe's version with upstream's newest release
    Outdated {
        /// List every recipe, including those that are current or couldn't be checked
        #[arg(long)]
        all: bool,
    },
    /// Print every recipe's key, as `ID KEY` lines, to compare what a change to recipes or the
    /// builder rebuilds
    Keys,
    /// Print the configuration's model as JSON
    Model,
    /// Print what an apply keeps of the configuration, as JSON
    #[command(hide = true)]
    ApplyRecord,
}

#[derive(Subcommand)]
enum SeedCommand {
    /// Build the toolchain and check it stands on its own: nothing refers to the seed, and a C
    /// and a C++ program run without /usr
    Check,
    /// Pack the toolchain and what it needs into a new seed, and print its hash for seed.pin
    Pack,
    /// Print where every package lands, to compare what two seeds build
    Addresses,
}

#[derive(clap::Args)]
struct TestOptions {
    /// Check that the modules in this directory [default: the set in use's] render the fixture
    /// configs byte for byte the same across fresh interpreters and module orders
    #[arg(long, num_args = 0..=1, value_name = "DIR", conflicts_with = "files")]
    determinism: Option<Option<PathBuf>>,
    /// Configurations for --determinism
    #[arg(long, default_value = "fixtures/configs")]
    configs: PathBuf,
    /// Write the actual errors of bad configs as their expected errors
    #[arg(long)]
    bless: bool,
    /// Run VM scenarios against this built image instead of building one
    #[arg(long)]
    image: Option<PathBuf>,
    /// After a failure, run the printed reproduction and report whether it fails the same way
    #[arg(long)]
    run_reproduction: bool,
}

fn main() -> ExitCode {
    timing::start();
    let code = run();
    timing::report();
    code
}

fn run() -> ExitCode {
    let mut command = Cli::command();
    if let Some(listed) = commands::help() {
        command = command.after_help(listed);
    }
    let mut cli = match Cli::from_arg_matches(&command.get_matches()) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    // These run at every prompt, so they read what's kept and nothing else.
    let quick = match &cli.command {
        Command::Shell {
            export: Some(format),
            ..
        } => Some(environment::export(*format)),
        Command::Shell {
            hook: Some(shell), ..
        } => Some(environment::hook(*shell)),
        Command::Shell { status: true, .. } => Some(environment::status()),
        _ => None,
    };
    if let Some(result) = quick {
        return result.unwrap_or_else(|message| {
            style::error(&message);
            ExitCode::FAILURE
        });
    }
    if cli.on.is_some() && !matches!(cli.command, Command::External(_) | Command::Agent { .. }) {
        style::error(
            "`--host` before a command is for those modules add; `plan`, `apply` and `try` take \
             their own, as in `wrath apply --host NAME`",
        );
        return ExitCode::FAILURE;
    }
    ROLE.set(cli.role.clone()).expect("the role is set once");
    if let Command::Apply {
        ignore_hardware: true,
        ..
    }
    | Command::Try {
        ignore_hardware: true,
        ..
    } = cli.command
    {
        IGNORE_HARDWARE.set(()).expect("set once");
    }
    HARDWARE
        .set(cli.hardware.clone())
        .expect("the hardware is set once");
    let wanted = match (cli.home_config, cli.system_config) {
        (true, _) => Wanted::Home,
        (_, true) => Wanted::System,
        _ => Wanted::Found,
    };
    WANTED
        .set(wanted)
        .expect("the configuration wanted is set once");
    if let Some(given) = &cli.config_from {
        match config_from::ConfigFrom::from_arg(given) {
            Some(from) => config_from::set(from),
            None => {
                style::error("--config-from isn't what `apply --host` passes");
                return ExitCode::FAILURE;
            }
        }
    }
    // A wrath this command was handed over to acts on the release the other one chose.
    let handed = match release::follow::handed(std::env::var_os(HANDED_OVER).is_some()) {
        Ok(handed) => handed,
        Err(message) => {
            style::error(&message);
            return ExitCode::FAILURE;
        }
    };
    // With no configuration given, a machine that follows a URL acts on it.
    let given = cli.config.is_some() && handed.is_none();
    let follows = (!given && current_project().is_none() && !acts_on_home())
        .then(config_from::running_follows)
        .flatten();
    if let Some(follows) = &follows {
        let changing = match &cli.command {
            Command::Add { .. } => Some("add"),
            Command::Remove { .. } => Some("remove"),
            Command::Update { list: false, .. } => Some("update"),
            _ => None,
        };
        if let Some(verb) = changing {
            style::error(&config_from::changed_elsewhere(follows, verb));
            return ExitCode::FAILURE;
        }
    }
    // Commands that only explain read the configuration the running system was built from, which
    // it carries: nothing to fetch, no token to read, and what they explain is what runs.
    let explains = matches!(cli.command, Command::Why { .. } | Command::Options { .. });
    let running = match &follows {
        Some(follows) if explains => places::running_configuration().inspect(|_| {
            eprintln!(
                "reading what the running system was built from; `-C {follows}` reads its newest"
            );
        }),
        _ => None,
    };
    if running.is_some() {
        cli.config = running.clone();
    }
    let fetches_follows = running.is_none()
        && matches!(
            cli.command,
            Command::Plan {
                against: None,
                fresh: false,
                ..
            } | Command::Apply { system: None, .. }
                | Command::Try { system: None, .. }
                | Command::Check
                | Command::Build { .. }
                | Command::Why { .. }
                | Command::Options { .. }
                | Command::Update { list: true, .. }
        );
    // A configuration from a URL is fetched once, then acted on like a directory, read-only.
    let given_url = cli
        .config
        .as_deref()
        .and_then(Path::to_str)
        .filter(|given| config_from::is_url(given))
        .map(str::to_owned);
    // A machine that follows releases acts on the configuration of the release it takes.
    let releases = follows
        .as_ref()
        .filter(|_| given_url.is_none() && fetches_follows && handed.is_none())
        .and_then(|_| switching::running_model())
        .and_then(|path| read_model(&path).ok())
        .filter(release::follow::follows_releases);
    let url = given_url.or_else(|| {
        follows
            .clone()
            .filter(|_| fetches_follows && handed.is_none())
    });
    let automatic = matches!(
        cli.command,
        Command::Apply {
            automatic: true,
            ..
        }
    );
    if automatic && follows.is_none() {
        style::error(
            "the running system names nothing to upgrade from; its configuration says where with \
             `updates.from`",
        );
        return ExitCode::FAILURE;
    }
    if let Some(url) = &url {
        let fetched = match (&releases, &cli.command) {
            (Some(running), command) => {
                let what = if automatic {
                    For::Automatic
                } else if matches!(command, Command::Apply { .. } | Command::Try { .. }) {
                    For::Applying
                } else {
                    For::Reading
                };
                match release::follow::resolve(running, url, what) {
                    Ok(Next::Config(dir)) => Ok(dir),
                    Ok(Next::Done(code)) => return code,
                    Err(message) => Err(message),
                }
            }
            (
                None,
                Command::Install {
                    release: true,
                    name,
                    signed_by,
                    signatures,
                    releases,
                    ..
                },
            ) => {
                let trust = release::follow::Trust {
                    keys: signed_by.as_deref(),
                    signatures: *signatures,
                    releases: releases.as_deref(),
                };
                release::follow::for_install(url, name.as_deref(), &trust)
            }
            (None, _) => config_from::fetch(url),
        };
        match fetched {
            Ok(dir) => {
                timing::done("fetching the configuration");
                cli.config = Some(dir);
            }
            Err(message) => {
                if automatic {
                    let _ = upgrade::keep(Path::new("/"), upgrade::Kind::Failed, &message);
                }
                style::error(&message);
                return ExitCode::FAILURE;
            }
        }
    }
    if cli.locked || url.is_some() || running.is_some() {
        LOCKED.set(true).expect("`--locked` is set once");
        wrath_build::chain::read_only_locks();
    }
    if cli.offline {
        cache::go_offline();
    } else if let Err(message) = cache::use_caches(&cli.caches, &cli.cache_keys) {
        style::error(&message);
        return ExitCode::FAILURE;
    }
    wrath_build::progress::set(wrath_build::progress::chosen(
        cli.verbose,
        std::io::IsTerminal::is_terminal(&std::io::stderr()),
    ));
    fetch::set(match &cli.command {
        _ if cli.locked => fetch::Fetching::Pinned,
        Command::Update {
            sources,
            list: false,
        } => fetch::Fetching::Newest(sources.clone()),
        Command::Check
        | Command::Apply { .. }
        | Command::Try { .. }
        | Command::Add { .. }
        | Command::Remove { .. }
        | Command::Shell { allow: true, .. } => fetch::Fetching::Missing,
        _ => fetch::Fetching::Pinned,
    });
    let json = cli.json;
    if json
        && !matches!(
            cli.command,
            Command::Plan { .. }
                | Command::Status { .. }
                | Command::History { .. }
                | Command::Search { .. }
                | Command::Machines { command: None }
                | Command::Update { list: true, .. }
        )
    {
        style::error(
            "--json works with plan, status, history, search, machines and update --list so far",
        );
        return ExitCode::FAILURE;
    }
    let root = find_root(cli.root, std::env::var_os("WRATH_ROOT").map(PathBuf::from));
    let mut dirs = match source_dirs(&cli.sources) {
        Ok(dirs) => dirs,
        Err(message) => {
            style::error(&message);
            return ExitCode::FAILURE;
        }
    };
    let asking = asks_for_answers(&cli.command, cli.config.is_some());
    let answered = matches!(
        &cli.command,
        Command::Install {
            answers: Some(_),
            ..
        }
    );
    // Answers name no configuration, so they're built with the grapes the installer carries.
    if (asking || answered) && dirs.grapes.is_none() && std::env::var_os("WRATH_GRAPES").is_none() {
        dirs.grapes = places::carried_grapes();
    }
    SOURCES
        .set(cli.sources.clone())
        .expect("the sources are set once");
    // A following machine runs packages as its running system has them, from the grapes it was
    // built with, so nothing is fetched where it follows. What the agent provides always comes
    // from there.
    let providing = matches!(cli.command, Command::Provide { .. });
    let running_system = (providing
        || follows.is_some()
            && matches!(
                cli.command,
                Command::Run { .. } | Command::Shell { .. } | Command::Search { .. }
            ))
    .then(places::running_system)
    .flatten()
    .map(|(model, grapes)| {
        if providing {
            dirs.grapes = Some(grapes);
        } else {
            dirs.grapes.get_or_insert(grapes);
        }
        model
    });
    let configured = find_config(cli.config.as_deref())
        .ok()
        .filter(|_| running_system.is_none());
    places::init(
        &root,
        dirs.grapes,
        configured.as_deref(),
        cli.config.is_some(),
    );
    let running = std::path::absolute(&root).unwrap_or_else(|_| root.clone());
    // A configuration whose lock pins another wrath than this one is evaluated by that wrath,
    // which its grapes is written for.
    let hands_over = dirs.wrath.is_none()
        && evaluates_here(&cli.command)
        && std::env::var_os(HANDED_OVER).is_none();
    let pinned_instead = configured
        .as_deref()
        .filter(|_| hands_over)
        .and_then(|config| {
            places::pinned_instead(config, &running).map(|pin| (config.to_path_buf(), pin))
        });
    wrath_build::chain::set_wrath_tree(move || {
        places::wrath_tree(dirs.wrath.as_deref(), configured.as_deref(), &running)
    });
    if let Some((config, pin)) = pinned_instead {
        return hand_over(&config, &pin);
    }
    // Only commands that evaluate read the modules, so only they find grapes.
    let given_modules = cli.modules;
    let modules = std::cell::LazyCell::new(move || given_modules.unwrap_or_else(places::modules));
    let root = root.as_path();
    REPOSITORY
        .set(root.to_path_buf())
        .expect("the repository is set once");
    let config = || config_dir(cli.config.as_deref());
    // tpm2-tools' `tpm2`, for proving a machine's TPM: installed, or built from the recipes.
    let tpm2 = || {
        attest::tpm2(|| package_context(cli.config.as_deref(), &modules).map(|(model, _)| model))
    };
    // Commands that switch the machine, which a project has nothing to do with.
    let machine = || config().and_then(|config| refuse_project(&config).map(|()| config));
    // A home has its own generations, so the verbs about them act on its.
    let on_home = match cli.config.as_deref() {
        Some(config) => is_home(config),
        None => acts_on_home(),
    };
    // One change to the machine at a time, from before it plans until it's done (0067).
    let _changing = if changes_machine(&cli.command, on_home) {
        match apply_lock::take(Path::new("/")) {
            Ok(held) => Some(held),
            Err(message) if automatic => {
                let why = message.lines().next().unwrap_or_default().to_owned();
                let waited = Ok(upgrade::not_yet(why));
                return upgrade::finish(Path::new("/"), "", waited).unwrap_or(ExitCode::FAILURE);
            }
            Err(message) => {
                style::error(&message);
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    if matches!(cli.command, Command::Plan { host: None, .. })
        && let Some(holder) = apply_lock::holder_now(Path::new("/"))
    {
        style::note(&format!(
            "{holder} is changing this machine, so what runs is about to move"
        ));
    }
    let result = match cli.command {
        Command::Plan { .. } if on_home => {
            machine().and_then(|config| match model(&config, &modules) {
                Some(model) => home::plan(&config, &model),
                None => Ok(ExitCode::FAILURE),
            })
        }
        Command::Status {
            inventory: true,
            profile: true,
        } => places::grapes().and_then(|grapes| {
            print!("{}", hardware::profile(&hardware::inventory(), &grapes)?);
            Ok(ExitCode::SUCCESS)
        }),
        Command::Status {
            inventory: true, ..
        } => {
            let report = hardware::inventory();
            if json {
                print_serde(&report)
            } else {
                print!("{}", hardware::describe(&report));
                Ok(ExitCode::SUCCESS)
            }
        }
        Command::Status { .. } if on_home => machine().and_then(|config| home::status(&config)),
        Command::History { generations } if on_home && generations.is_empty() => {
            machine().and_then(|config| home::history(&config))
        }
        Command::Rollback {
            generation,
            host: None,
        } if on_home => machine().and_then(|config| home::rollback(&config, generation)),
        // Stays offline: what the newest commit would change is for `plan`.
        Command::Status { .. } if let Some(follows) = &follows => {
            generations::warn_degraded();
            if json {
                print_serde(&generations::following_json(follows))
            } else {
                generations::following(follows)
            }
        }
        Command::Status { .. } => {
            let config = machine().inspect_err(|e| style::error(e)).ok();
            generations::warn_degraded();
            match config.and_then(|config| model(&config, &modules)) {
                Some(model) if json => print_serde(&generations::status_json(Some(&model))),
                Some(model) => generations::status(&model),
                // Without a configuration that can be read, what runs at least, as a boot that
                // fell back needs. stderr has the error already.
                None if json => {
                    print_serde(&generations::status_json(None)).map(|_| ExitCode::FAILURE)
                }
                None => Ok(generations::status_unread()),
            }
        }
        Command::Plan {
            against,
            fresh,
            host,
        } => {
            let against = match (against, fresh, host) {
                (_, true, _) => Against::Nothing,
                (Some(path), false, _) => Against::Path(path),
                (None, false, Some(host)) => Against::Host(host),
                (None, false, None) => Against::Running,
            };
            // A plan reads grapes' locks and fetches nothing to pin what they lack.
            wrath_build::chain::planned_locks();
            machine().and_then(|config| plan(&config, against, &modules, json))
        }
        Command::Apply {
            watch: true, host, ..
        } => watching(host.as_deref(), &machine, &modules),
        Command::Apply {
            automatic: true, ..
        } => {
            let follows = follows.as_deref().unwrap_or_default();
            let result = switch(None, Switch::Automatic, true, &machine, &modules);
            upgrade::finish(Path::new("/"), follows, result)
        }
        Command::Apply {
            system,
            host,
            yes,
            boot,
            no_guards,
            ..
        } => {
            if no_guards {
                guard::skip();
            }
            let how = if boot { Switch::Boot } else { Switch::Apply };
            match host {
                Some(host) => on_host(&host, how, yes, &machine, &modules),
                None => {
                    let result = switch(system, how, yes, &machine, &modules);
                    if let Ok(ExitCode::SUCCESS) = &result
                        && let Err(message) = release::follow::accepted()
                    {
                        style::warning(&message);
                    }
                    if let (Some(follows), Ok(ExitCode::SUCCESS)) = (&follows, &result) {
                        let from = generations::current_generation().and_then(|g| g.from);
                        let _ = upgrade::applied_by_hand(Path::new("/"), follows, from.as_ref());
                    }
                    result
                }
            }
        }
        Command::Try {
            system,
            host,
            duration,
            boot,
            yes,
            ..
        } => generations::parse_duration(&duration).and_then(|seconds| {
            let how = if boot {
                Switch::TryBoot
            } else {
                Switch::Try(seconds)
            };
            match host {
                Some(host) => on_host(&host, how, yes, &machine, &modules),
                None => switch(system, how, yes, &machine, &modules),
            }
        }),
        Command::Keep { host: None } => generations::keep(),
        Command::Keep { host: Some(host) } => host::Remote::new(&host)
            .and_then(|remote| remote.roll_back_or_keep("keep", None))
            .map(|()| ExitCode::SUCCESS),
        Command::Build {
            packages,
            all,
            link,
            check,
            ..
        } if all || !packages.is_empty() => package_context(cli.config.as_deref(), &modules)
            .and_then(|(model, _)| {
                let packages = if all {
                    wrath_build::graph::recipe_ids(&places::grapes()?)?
                        .into_iter()
                        .collect()
                } else {
                    packages
                };
                run::built(&model, &packages, None)
            })
            .and_then(|built| {
                let paths = built.paths.iter().map(|path| built.store.join(path.hash()));
                let named: Vec<_> = built.packages.iter().cloned().zip(paths).collect();
                let code = generations::show_built(&named, link.as_deref())?;
                if !check {
                    return Ok(code);
                }
                let ids: Vec<&str> = built.packages.iter().map(String::as_str).collect();
                show_checked(&wrath_build::building::check_packages(
                    &places::grapes()?,
                    &places::work(),
                    &ids,
                )?)
            }),
        Command::Build {
            image,
            netboot,
            link,
            test,
            kernel_options,
            with_configuration,
            ..
        } => machine().and_then(|config| match model(&config, &modules) {
            Some(model) => {
                let name = role(&config).unwrap_or("system");
                let built = if image || netboot {
                    let keep = with_configuration.then_some(config.as_path());
                    // A system with disks waits for them as it boots, and they're only there once
                    // it's installed: the image boots the configuration without them and carries
                    // the configured system to install.
                    let live = if model.base.contains_key("storage") {
                        let Some(live) = live_model(&config, &modules) else {
                            return Ok(ExitCode::FAILURE);
                        };
                        Some(live)
                    } else {
                        None
                    };
                    let (boots, install) = match &live {
                        Some(live) => (live, Some(&model)),
                        None => (&model, None),
                    };
                    let path = generations::build_image(
                        keep,
                        boots,
                        install,
                        &kernel_options,
                        netboot,
                        test,
                    )?;
                    let kind = if netboot { generations::NETBOOT } else { "img" };
                    (format!("{name}.{kind}"), path)
                } else {
                    let path = generations::build_generation(&model, test)?;
                    (name.to_owned(), path)
                };
                generations::show_built(&[built], link.as_deref())
            }
            None => Ok(ExitCode::FAILURE),
        }),
        Command::History { generations } => match generations.as_slice() {
            [] if json => generations::history_json().and_then(|v| print_serde(&v)),
            [] => generations::history(),
            [number] => generations::changes_in(*number),
            [from, to, ..] => generations::diff(*from, *to),
        },
        Command::Clean {
            keep,
            unused_for,
            yes,
            raw,
        } => generations::parse_duration(&unused_for)
            .and_then(|unused_for| generations::clean(keep, unused_for, yes, raw)),
        Command::Rollback {
            generation,
            host: None,
        } => generations::rollback(generation),
        Command::Rollback {
            generation,
            host: Some(host),
        } => host::Remote::new(&host)
            .and_then(|remote| remote.roll_back_or_keep("rollback", generation))
            .map(|()| ExitCode::SUCCESS),
        Command::Run { package, args } => {
            package_context_with(running_system, cli.config.as_deref(), &modules)
                .and_then(|(model, _)| run::run(model, &package, &args))
        }
        Command::Search { terms } => {
            package_context_with(running_system, cli.config.as_deref(), &modules)
                .and_then(|(model, _)| search::run(&model, &terms, json))
        }
        Command::Up => {
            package_context(cli.config.as_deref(), &modules).and_then(|(model, project)| {
                let project =
                    project.ok_or("only a project has services to run; `wrath up` runs in one")?;
                run::up(model, &project)
            })
        }
        Command::Shell {
            build_in_background: true,
            ..
        } => current_project()
            .ok_or_else(|| "not in a project".to_owned())
            .and_then(|dir| {
                environment::build_in_background(&dir, |dir| {
                    package_context(Some(dir), &modules).map(|(model, _)| model)
                })
            }),
        Command::Shell { revoke: true, .. } => current_project()
            .ok_or_else(|| "not in a project".to_owned())
            .and_then(|dir| environment::trust::revoke(&dir)),
        Command::Shell { allow: true, .. } => package_context(cli.config.as_deref(), &modules)
            .and_then(|(model, project)| {
                let dir = project.ok_or("only a project has an environment to allow")?;
                // What it uses and the lock doesn't pin yet is pinned now, as `check` would.
                if generations::needs_locking(&dir, &model)? {
                    lock(&dir, &modules, None)?;
                }
                environment::trust::allow(&dir, &model)
            }),
        Command::Shell {
            packages, command, ..
        } => package_context_with(running_system, cli.config.as_deref(), &modules).and_then(
            |(model, project)| run::shell(model, &packages, project.as_deref(), &command),
        ),
        Command::HomeSecrets => home::unlock_current(),
        Command::Setup {
            remove,
            single_user,
            allow,
            grapes,
        } => setup::run(
            remove,
            single_user,
            &allow,
            grapes.as_deref(),
            &cli.caches,
            &cli.cache_keys,
        ),
        Command::Provide {
            packages,
            uid,
            keep,
            fetch_only,
        } => match running_system {
            Some(model) => {
                cache::use_running(&model.caches);
                run::provide(&model, &packages, uid, keep.as_deref(), fetch_only)
            }
            // Set up by `wrath setup`, packages come by URL, from the caches it was given, and bare
            // names from the grapes it pinned.
            None if !Path::new("/run/system").exists() => {
                let (caches, keys) = setup::agent_caches(Path::new("/"));
                cache::use_caches(&caches, &keys).and_then(|()| {
                    run::provide(
                        &Model::default(),
                        &packages,
                        uid,
                        keep.as_deref(),
                        fetch_only,
                    )
                })
            }
            None => Err("the running system has no grapes to provide packages from".to_owned()),
        },
        Command::Add { packages, user } => {
            config().and_then(|config| edit::add(&config, &modules, user.as_deref(), &packages))
        }
        Command::Remove { packages, user } => {
            config().and_then(|config| edit::remove(&config, &modules, user.as_deref(), &packages))
        }
        Command::Install {
            answers: given,
            passphrase_file,
            target,
            yes,
            test,
            ..
        } if asking || answered => match given {
            Some(file) => answers::read(&file).map(|answers| (answers, None)),
            None => install::list_blocks().and_then(|blocks| {
                answers::ask(&blocks, Path::new(ANSWERS_FILE), passphrase_file.is_some())
            }),
        }
        .and_then(|(answers, passphrase)| {
            let kept = passphrase.as_deref().map(answers::kept).transpose()?;
            let passphrase = kept
                .as_ref()
                .map(|file| file.path())
                .or(passphrase_file.as_deref());
            let how = (passphrase, target.as_path(), yes, test);
            install_answers(&answers, &modules, how)
        }),
        Command::Install {
            host: Some(host),
            disks,
            name,
            passphrase_file,
            identity,
            key_passphrase_file,
            join,
            wipe,
            yes,
            test,
            reboot,
            ..
        } => machine().and_then(|config| {
            let remote = machines::reach(&host)?;
            // Without `--name`, it's the machine `machines.toml` lists with its UUID, with the
            // role given there.
            let name = match name {
                Some(name) => Some(name),
                None => machines::listed_for(&config, &remote, &tpm2)?,
            };
            let listed = name
                .as_deref()
                .and_then(|name| machine::listed(&config, name));
            let role = given_role().or(listed.as_ref().map(|listed| listed.role.as_str()));
            let config = with_hardware(config, name.as_deref(), true, &|| remote.hardware())?;
            let Some(model) = model_as(&config, &modules, role) else {
                return Ok(ExitCode::FAILURE);
            };
            let model = generations::locked(&config, model)?;
            let how = host::Installing {
                name: name.as_deref(),
                role,
                hardware: given_hardware(),
                disks: &disks,
                wipe,
                passphrase: passphrase_file.as_deref(),
                identity: identity.as_deref(),
                key_passphrase: key_passphrase_file.as_deref(),
                join: join.as_deref(),
                yes,
                test,
                reboot,
            };
            host::install(&config, model, &remote, &how)
        }),
        Command::Install {
            disks,
            name,
            passphrase_file,
            identity,
            key_passphrase_file,
            join,
            keys,
            unattended,
            target,
            wipe,
            yes,
            system,
            test,
            release,
            ..
        } => machine().and_then(|config| {
            let system = system.or_else(|| fs::read_link(Path::new("/").join(INSTALL)).ok());
            // What's built already says its own hardware.
            let config = match system {
                Some(_) => config,
                None => {
                    with_hardware(
                        config,
                        name.as_deref(),
                        false,
                        &|| Ok(hardware::inventory()),
                    )?
                }
            };
            if release && !release::follow::chosen() {
                return Err("`--release` installs from a URL; give it with `-C URL`".to_owned());
            }
            // A system built already is installed as it is, with the disks its own model
            // describes: nothing to evaluate, lock or build, as on an image, and no grapes needed.
            let model = match &system {
                Some(system) => {
                    // Evaluating would have asked which role; the machine needs to know it too.
                    let roles: Vec<String> = all_roles(&config)?.into_iter().flatten().collect();
                    if roles.len() > 1 && role(&config).is_none() {
                        return Err(format!(
                            "the configuration has the roles {}; say which this machine is with \
                             `--role`",
                            roles.join(", ")
                        ));
                    }
                    let path = system.join(switching::MODEL);
                    Some(read_model(&path).map_err(|e| {
                        format!("{} isn't a system wrath built: {e}", system.display())
                    })?)
                }
                None => model(&config, &modules)
                    .map(|model| generations::locked(&config, model))
                    .transpose()?,
            };
            let Some(model) = model else {
                return Ok(ExitCode::FAILURE);
            };
            install::install(
                model,
                &install::Install {
                    config: &config,
                    disks: install::disks(&disks),
                    name: name.as_deref(),
                    role: given_role(),
                    hardware: given_hardware(),
                    passphrase: passphrase_file.as_deref(),
                    identity: identity.as_deref(),
                    key_passphrase: key_passphrase_file.as_deref(),
                    target: &target,
                    wipe,
                    yes,
                    prebuilt: system.as_deref(),
                    test,
                    answers: None,
                    join: join.as_deref(),
                    keys: keys.as_deref(),
                    unattended,
                },
            )
        }),
        // The machine signing in proves it with what it has, and needs no configuration.
        Command::Machines {
            command: Some(MachinesCommand::SignIn { prove: true, .. }),
        } => sign_in::prove_here(),
        // Without a configuration, starmole says which machines there are.
        Command::Machines { command: None } => {
            let given = cli.config.is_some();
            match config() {
                Err(e) if given => Err(e),
                config => fleet::show(config.ok().as_deref(), json),
            }
        }
        Command::Machines {
            command: Some(command),
        } => config().and_then(|config| match command {
            MachinesCommand::Pending => machines::pending(&config, &tpm2),
            MachinesCommand::Accept { machine, name } => {
                let roles: Vec<String> = all_roles(&config)?.into_iter().flatten().collect();
                let role = match (given_role(), roles.as_slice()) {
                    (None, [only]) => Some(only.as_str()),
                    (given, _) => given,
                };
                let make = |inventory: &serde_json::Value| {
                    hardware::profile(inventory, &places::grapes()?)
                };
                let hardware = match HARDWARE.get().and_then(Option::as_deref) {
                    Some(given) => machines::Hardware::Given(given),
                    None if names_hardware(&config, role) => machines::Hardware::Named,
                    None => machines::Hardware::Made(&make),
                };
                machines::accept(&config, &machine, &name, role, hardware, &roles, &tpm2)
            }
            MachinesCommand::Remove {
                name,
                keep_key,
                wipe,
                signing,
            } => {
                if wipe {
                    let key = signing.key();
                    let how = machines::Resetting::wipe(&key, signing.yes);
                    if !machines::reset(&config, &name, &how)? {
                        return Ok(ExitCode::SUCCESS);
                    }
                }
                machines::remove(&config, &name, keep_key)
            }
            MachinesCommand::Reset {
                host,
                clean,
                install,
                signing,
            } => {
                let key = signing.key();
                let how = machines::Resetting::reset(&key, clean, install, signing.yes);
                machines::reset(&config, &host, &how).map(|_| ExitCode::SUCCESS)
            }
            MachinesCommand::SignIn { .. } => sign_in::verify_here(&config),
        }),
        Command::Update {
            sources,
            list: false,
        } => config().and_then(|config| {
            let code = lock(&config, &modules, Some(&sources))?;
            editor::refresh(&config, &modules);
            Ok(code)
        }),
        // What the lock pins, read without evaluating or fetching anything.
        Command::Update { list: true, .. } => config().and_then(|config| {
            let mut model = Model {
                sources: read_lock(&config)?.unwrap_or_default().sources,
                ..Model::default()
            };
            model
                .sources
                .entry(places::GRAPES_SOURCE.to_owned())
                .or_insert_with(|| Source::follow(&places::grapes_url(&config)));
            if json {
                print_serde(&generations::sources_json(&model))
            } else {
                generations::sources(&model)
            }
        }),
        Command::Check => config().and_then(|config| {
            let code = check_config(&config, &modules)?;
            editor::refresh(&config, &modules);
            Ok(code)
        }),
        Command::Options { editor: true, .. } => {
            config().and_then(|config| editor::set_up(&config, &modules))
        }
        Command::Options {
            prefix,
            schema,
            project,
            ..
        } => {
            let kind = if project {
                ConfigKind::Project
            } else {
                ConfigKind::System
            };
            if schema {
                options::schema(&modules, kind, prefix.as_deref())
            } else {
                options::options(&modules, kind, prefix.as_deref())
            }
        }
        Command::Why { all: _, option } => {
            // Where a package would come from reads locks as a plan does.
            wrath_build::chain::planned_locks();
            config().and_then(|config| why(&config, &modules, option.as_deref()))
        }
        Command::Secret { command } => {
            config().and_then(|config| secret::run(command, &config, &modules))
        }
        Command::Cluster { args } => cluster::run(&args, || {
            package_context_with(running_system, cli.config.as_deref(), &modules)
                .map(|(model, _)| model)
        }),
        Command::Unlock { command } => unlock::run(command),
        Command::External(args) => match &cli.on {
            Some(host) => host::Remote::new(host)
                .and_then(|remote| remote.command(&args))
                .map(|()| ExitCode::SUCCESS),
            None => commands::run(&args),
        },
        Command::Release { command } => match command {
            release::ReleaseCommand::Make { into, urgent } => {
                machine().and_then(|config| release_make(&config, &modules, &into, urgent))
            }
            release::ReleaseCommand::Halt { file, why } => release::halt::halt(&file, &why),
            release::ReleaseCommand::Check { file } => release::make::check(&file),
        },
        Command::Cache { command } => {
            // A builder for a configuration pushes what it builds too, such as wrath at its pin.
            let current = matches!(
                command,
                cache::CacheCommand::Push { current: true, .. } | cache::CacheCommand::Clean { .. }
            );
            let configured = if cli.config.is_some() && current {
                config().and_then(|config| {
                    model(&config, &modules)
                        .map(Some)
                        .ok_or_else(|| "the configuration doesn't evaluate".to_owned())
                })
            } else {
                Ok(None)
            };
            configured.and_then(|model| cache::run(command, &places::work(), model.as_ref()))
        }
        Command::Dev { command } => match command {
            DevCommand::Test { files, test } => tested_checkout(root)
                .and_then(|checkout| dev_test(&checkout, &files, test, &modules)),
            DevCommand::Lint {
                redundant,
                packages,
            } => lint(&packages, redundant),
            DevCommand::Docs { check } => reference::write(
                root,
                &modules,
                &<Cli as clap::CommandFactory>::command(),
                check,
            ),
            DevCommand::Repro {
                packages,
                here,
                clock_ahead,
            } if here || clock_ahead => {
                let only: Vec<&str> = packages.iter().map(String::as_str).collect();
                builder()
                    .and_then(|(lab, repository)| {
                        let report =
                            wrath_build::repro::reproduce(&lab, &repository, &only, clock_ahead)?;
                        keep_report(&repository, &report, clock_ahead || !only.is_empty())
                    })
                    .map(|()| ExitCode::SUCCESS)
            }
            DevCommand::Repro { packages, .. } => repro_in_vm(root, &packages),
            DevCommand::Seed { command } => builder()
                .and_then(|(lab, repository)| match command {
                    SeedCommand::Check => seed_pack::check_toolchain(&lab, &repository),
                    SeedCommand::Pack => seed_pack::pack(&lab, &repository),
                    SeedCommand::Addresses => seed_pack::addresses(&lab, &repository),
                })
                .map(|()| ExitCode::SUCCESS),
            DevCommand::Outdated { all } => outdated(all),
            DevCommand::Keys => places::grapes()
                .and_then(|grapes| wrath_build::graph::all_keys(&grapes, &places::work()))
                .map(|keys| {
                    for (id, key) in keys {
                        println!("{id} {key}");
                    }
                    ExitCode::SUCCESS
                }),
            DevCommand::Model => config().and_then(|config| print_model(&config, &modules)),
            DevCommand::ApplyRecord => {
                config().and_then(|config| print_apply_record(&config, &modules))
            }
        },
        Command::Base => base::run().map(|()| ExitCode::SUCCESS),
        Command::Agent {
            ended: Some(id), ..
        } => {
            agent::forget_install(Path::new("/"), &id);
            agent::operation::end(
                Path::new("/"),
                &id,
                std::env::var("SERVICE_RESULT").ok().as_deref(),
                std::env::var("EXIT_STATUS").ok().as_deref(),
            )
            .map(|()| ExitCode::SUCCESS)
        }
        Command::Agent { front, .. } => match &cli.on {
            Some(host) => {
                host::say_nothing_of_how();
                host::Remote::new(host)
                    .and_then(|remote| {
                        remote.relay(std::io::stdin().lock(), std::io::stdout().lock())
                    })
                    .map(|()| ExitCode::SUCCESS)
            }
            None => agent::run(front),
        },
        Command::Activate { system, mode, root } => {
            activate::activate(&system, mode, &root).map(|()| ExitCode::SUCCESS)
        }
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            style::error(&message);
            ExitCode::FAILURE
        }
    }
}

/// The role given with `--role`, set once when the command line is read.
static ROLE: OnceLock<Option<String>> = OnceLock::new();
/// Whether `--locked` was given, so no lock is written.
static LOCKED: OnceLock<bool> = OnceLock::new();
/// The repository wrath runs from, whose recipes name the packages there are.
static REPOSITORY: OnceLock<PathBuf> = OnceLock::new();
/// The `--source` arguments, which every `wrath` a scenario runs gets too.
static SOURCES: OnceLock<Vec<String>> = OnceLock::new();
/// The role this machine runs, looked up the first time a command needs it.
static MACHINE_ROLE: OnceLock<Option<String>> = OnceLock::new();
/// Set when `--ignore-hardware` says to switch to a profile this machine doesn't fit.
static IGNORE_HARDWARE: OnceLock<()> = OnceLock::new();
/// The hardware profile given with `--hardware`, set once when the command line is read.
static HARDWARE: OnceLock<Option<String>> = OnceLock::new();
/// The hardware profile install made or picked for this machine, when the configuration names
/// none, or the one another machine is when building for it with `--host`.
static MADE_HARDWARE: OnceLock<Option<String>> = OnceLock::new();

/// Which configuration `--home` or `--system` asked for, when one did.
static WANTED: OnceLock<Wanted> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Found,
    Home,
    System,
}

/// Whether, with no configuration given and outside a project, the command acts on the home of
/// whoever runs it: with `--home`, or for anyone but root who has one (0053).
fn acts_on_home() -> bool {
    match WANTED.get().copied().unwrap_or(Wanted::Found) {
        Wanted::Home => true,
        Wanted::System => false,
        Wanted::Found => {
            current_project().is_none()
                && !rustix::process::getuid().is_root()
                && home::find().is_some()
        }
    }
}

pub(crate) fn locked() -> bool {
    LOCKED.get().copied().unwrap_or(false)
}

fn given_role() -> Option<&'static str> {
    ROLE.get().and_then(Option::as_deref)
}

/// The role to act as: the one given, or else this machine's, when the configuration has more
/// than one.
fn role(config: &Path) -> Option<&'static str> {
    given_role().or_else(|| MACHINE_ROLE.get_or_init(|| machine_role(config)).as_deref())
}

/// The role this machine runs in `config`: its only role, the one it was installed as, or else
/// its entry in `machines.toml`.
fn machine_role(config: &Path) -> Option<String> {
    match all_roles(config).as_deref() {
        Ok([_, _, ..]) => {}
        Ok([only]) => return only.clone(),
        Ok([]) | Err(_) => return None,
    }
    let given = machine::Given::read(Path::new(machine::MACHINE_FILE))
        .inspect_err(|message| style::warning(message))
        .unwrap_or_default();
    let listed = machine::name(&given).and_then(|name| machine::listed(config, &name));
    let role = machine::role(&given, listed.as_ref())?;
    eprintln!("role {role}, this machine's");
    Some(role)
}

/// Where the answers asked for are written, to install again with `--answers`.
const ANSWERS_FILE: &str = "/tmp/wrath-answers.toml";

/// Whether `wrath install` asks for answers: on a terminal, given no configuration, answers or
/// system, on a machine whose own configuration describes no disks, such as the installer.
fn asks_for_answers(command: &Command, configured: bool) -> bool {
    let Command::Install {
        answers: None,
        system: None,
        host: None,
        ..
    } = command
    else {
        return false;
    };
    let running = Path::new("/run/system").join(switching::MODEL);
    !configured
        && fs::symlink_metadata(Path::new("/").join(INSTALL)).is_err()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && read_model(&running).is_ok_and(|model| !model.base.contains_key("storage"))
}

/// Installs a configuration written from `answers`: the passphrase file, the target, whether to
/// go ahead without asking and whether to build a test generation, in `how`.
fn install_answers(
    answers: &answers::Answers,
    modules: &Path,
    how: (Option<&Path>, &Path, bool, bool),
) -> Result<ExitCode, String> {
    let (passphrase, target, yes, test) = how;
    let dir = std::env::temp_dir().join(format!("wrath-answers-{}", std::process::id()));
    let files = answers::configuration(answers, &places::grapes()?, &hardware::inventory())?;
    answers::write(&dir, &files, places::running_sources())?;
    let Some(model) = model(&dir, modules) else {
        return Ok(ExitCode::FAILURE);
    };
    let model = generations::locked(&dir, model)?;
    install::install(
        model,
        &install::Install {
            config: &dir,
            disks: install::disks(std::slice::from_ref(&answers.disk)),
            name: Some(&answers.hostname),
            role: None,
            hardware: Some(&answers.hostname),
            passphrase,
            identity: None,
            key_passphrase: None,
            target,
            wipe: true,
            yes,
            prebuilt: None,
            test,
            answers: Some(answers),
            join: None,
            keys: None,
            unattended: false,
        },
    )
}

/// The hardware profile given with `--hardware`, or else the one install made.
fn given_hardware() -> Option<&'static str> {
    let set = |hardware: &'static OnceLock<Option<String>>| hardware.get()?.as_deref();
    set(&HARDWARE).or_else(|| set(&MADE_HARDWARE))
}

/// The hardware profile to evaluate `config` for: the one given with `--hardware` or made at
/// install, or else this machine's as it was installed or `machines.toml` lists it, unless
/// `--role` asks for another kind of machine. A profile `system.toml` names comes before this
/// machine's, and this machine's only counts when `config` has it, so another configuration
/// evaluated here isn't taken for this machine's.
pub(crate) fn hardware(config: &Path) -> Option<String> {
    if let Some(given) = given_hardware() {
        return Some(given.to_owned());
    }
    let given = machine::Given::read(Path::new(machine::MACHINE_FILE)).unwrap_or_default();
    let listed = machine::name(&given).and_then(|name| machine::listed(config, &name));
    let ours = machine::role(&given, listed.as_ref());
    if given_role().is_some_and(|role| ours.as_deref() != Some(role)) {
        return None;
    }
    let name = machine::hardware(&given, listed.as_ref())?;
    let has = name.starts_with("grapes:") || config.join(format!("hardware/{name}.toml")).is_file();
    if !has && listed.is_none() {
        style::warning(&format!(
            "this machine was installed as the hardware `{name}`, which {} doesn't have; add \
             `hardware/{name}.toml` from /etc/wrath to it",
            config.display()
        ));
    }
    (has || listed.is_some()).then_some(name)
}

/// Whether `config` names the hardware it's for in the starting file of `role`.
fn names_hardware(config: &Path, role: Option<&str>) -> bool {
    let fs = wrath_eval::DirFs::new(config);
    let starting = wrath_eval::starting_file(&fs, role).ok();
    let text = starting
        .and_then(|path| wrath_eval::ConfigFs::read(&fs, &path).ok())
        .unwrap_or_default();
    text.parse::<toml_edit::DocumentMut>()
        .ok()
        .is_some_and(|doc| {
            doc.get("machine")
                .and_then(|machine| machine.get(wrath_eval::HARDWARE))
                .is_some()
        })
}

/// `config`, or when it doesn't say what hardware it's for, a copy with a profile of what the
/// machine being installed has, from its `inventory`. The machine's entry in `machines.toml`
/// names the profile, or else its `name` does. A signed release is installed as it is, since a
/// profile made here would build another system than the one it pins. `another` is when it isn't
/// this machine that's installed.
fn with_hardware(
    config: PathBuf,
    name: Option<&str>,
    another: bool,
    inventory: &dyn Fn() -> Result<serde_json::Value, String>,
) -> Result<PathBuf, String> {
    let listed = name.and_then(|name| machine::listed(&config, name));
    let role = given_role()
        .map(str::to_owned)
        .or_else(|| listed.as_ref().map(|listed| listed.role.clone()))
        .or_else(|| role(&config).map(str::to_owned));
    let listed = listed
        .and_then(|listed| listed.hardware)
        .filter(|_| HARDWARE.get().and_then(Option::as_deref).is_none());
    match listed {
        _ if names_hardware(&config, role.as_deref()) => Ok(config),
        Some(listed) if config.join(format!("hardware/{listed}.toml")).is_file() => {
            MADE_HARDWARE.set(Some(listed)).expect("made once");
            Ok(config)
        }
        _ if given_hardware().is_some() => Ok(config),
        // What this machine is says nothing about another.
        _ if !another && hardware(&config).is_some() => Ok(config),
        _ if release::follow::chosen() => Ok(config),
        Some(listed) => with_made_profile(&config, &listed, true, inventory),
        None => with_made_profile(&config, name.unwrap_or("this-machine"), false, inventory),
    }
}

/// Copies the configuration at `config` to the directory `copy`, without the store this command may
/// have in it.
fn copy_config(config: &Path, copy: &Path) -> Result<(), String> {
    let failed = format!("cannot copy {} to {}", config.display(), copy.display());
    let packed = wrath_build::process::output(
        std::process::Command::new("tar")
            .args(places::without_work(config))
            .args(["-cf", "-", "-C"])
            .arg(config)
            .arg("."),
        &failed,
    )?;
    tar::Archive::new(packed.as_slice())
        .unpack(copy)
        .map_err(|e| format!("{failed}: {e}"))
}

/// A copy of `config` with the hardware profile `name` for this machine, made from what grapes has
/// for its parts, for install to build with and copy to the machine. `listed` is when its entry in
/// `machines.toml` names the profile already.
fn with_made_profile(
    config: &Path,
    name: &str,
    listed: bool,
    inventory: &dyn Fn() -> Result<serde_json::Value, String>,
) -> Result<PathBuf, String> {
    let copy = std::env::temp_dir().join(format!("wrath-install-{}", std::process::id()));
    copy_config(config, &copy)?;
    let file = copy.join(format!("hardware/{name}.toml"));
    if !file.exists() {
        let profile = hardware::profile(&inventory()?, &places::grapes()?)?;
        std::fs::create_dir_all(copy.join("hardware")).map_err(|e| e.to_string())?;
        wrath_build::whole::write(&file, profile)
            .map_err(|e| format!("{}: {e}", file.display()))?;
    }
    style::note(&if listed {
        format!(
            "the configuration has no `hardware/{name}.toml`, which `machines.toml` names, so \
             it's made from what this machine has; add it to the configuration's repository"
        )
    } else {
        format!(
            "the configuration names no hardware, so this machine gets `hardware/{name}.toml`, \
             made from what it has; add it to the configuration's repository, and name it with \
             `hardware = \"{name}\"` in the machine's entry in `machines.toml`, or under \
             `[machine]` in a configuration of one machine"
        )
    });
    MADE_HARDWARE.set(Some(name.to_owned())).expect("made once");
    Ok(copy)
}

/// Checks this machine fits the hardware profile `model` is built for, before switching to it.
/// With `--ignore-hardware` it only warns.
pub(crate) fn fits_hardware(model: &Model) -> Result<(), String> {
    let Some(hardware) = &model.hardware else {
        return Ok(());
    };
    match facts::fits(hardware, &facts::inventory()) {
        Err(message) if IGNORE_HARDWARE.get().is_some() => {
            style::warning(&message);
            Ok(())
        }
        Err(message) => Err(format!(
            "{message}\nhelp: `--ignore-hardware` switches anyway"
        )),
        Ok(()) => Ok(()),
    }
}

/// The configuration a command acts on, as [`find_config`] finds it.
/// The context goes to stderr first, so output always says which configuration it's about.
fn config_dir(given: Option<&Path>) -> Result<PathBuf, String> {
    let config = find_config(given)?;
    // A URL said so already, and its tree's place in the cache means nothing to anyone.
    if let Ok(dir) = std::path::absolute(&config) {
        config_from::set(config_from::ConfigFrom::Dir(dir));
    }
    let shown = match config_from::get() {
        Some(from @ config_from::ConfigFrom::Url { .. }) => from.to_string(),
        _ => config.display().to_string(),
    };
    if is_project(&config) {
        eprintln!("{}", project::header(&config));
    } else {
        let kind = match given {
            _ if is_home(&config) => "home",
            Some(_) => "config",
            None => "system",
        };
        match given_role() {
            Some(role) => eprintln!("{kind} {shown}, role {role}"),
            None => eprintln!("{kind} {shown}"),
        }
    }
    Ok(config)
}

/// The configuration a command acts on: the one given, the project it runs in, the home of
/// whoever runs it (see [`acts_on_home`]), or the system's. `--home` and `--system` skip the
/// project.
fn find_config(given: Option<&Path>) -> Result<PathBuf, String> {
    let wanted = WANTED.get().copied().unwrap_or(Wanted::Found);
    if wanted == Wanted::Home && rustix::process::getuid().is_root() {
        return Err("root has no home of its own; `--home` is for the person running wrath".into());
    }
    if given.is_none() && acts_on_home() {
        return home::find().ok_or_else(|| {
            format!(
                "you have no home of your own here; `~/{}/home.toml` starts one",
                home::DEFAULT
            )
        });
    }
    let found = match given {
        Some(_) => None,
        None if wanted == Wanted::System => None,
        None => current_project(),
    };
    let config = given
        .or(found.as_deref())
        .unwrap_or(Path::new(SYSTEM_CONFIG));
    if !config.is_dir() {
        return Err(match given {
            Some(_) => format!("{}: no such configuration directory", config.display()),
            None => no_system_configuration(),
        });
    }
    let none_here = !config_from::holds_configuration(config)
        && wrath_eval::kind_of(&wrath_eval::DirFs::new(config)) == wrath_eval::ConfigKind::System;
    if found.is_none() && none_here {
        return Err(match given {
            Some(dir) if dir != Path::new(SYSTEM_CONFIG) => format!(
                "{}: there's no configuration here; a system's starts from `system.toml`",
                dir.display()
            ),
            _ => no_system_configuration(),
        });
    }
    Ok(config.to_path_buf())
}

fn no_system_configuration() -> String {
    let current = generations::current_generation();
    config_from::none_in(
        Path::new(SYSTEM_CONFIG),
        current.as_ref().and_then(|g| g.from.as_ref()),
    )
}

pub(crate) fn is_home(config: &Path) -> bool {
    wrath_eval::kind_of(&wrath_eval::DirFs::new(config)) == wrath_eval::ConfigKind::Home
}

fn current_project() -> Option<PathBuf> {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| project::find(&cwd))
}

fn is_project(config: &Path) -> bool {
    wrath_eval::kind_of(&wrath_eval::DirFs::new(config)) == wrath_eval::ConfigKind::Project
}

/// Refuses a project for commands about the machine and its generations.
fn refuse_project(config: &Path) -> Result<(), String> {
    if is_project(config) {
        return Err("a project has no generations to switch; `wrath shell` enters it".into());
    }
    Ok(())
}

/// The model packages come from for `run` and `shell`, and the project when the context is one:
/// the configuration's, or with none, an empty one, whose packages come from this wrath.
fn package_context(
    given: Option<&Path>,
    modules: &Path,
) -> Result<(Model, Option<PathBuf>), String> {
    package_context_with(None, given, modules)
}

/// [`package_context`], or the running system's model, `running`, when packages come from it.
fn package_context_with(
    running: Option<Model>,
    given: Option<&Path>,
    modules: &Path,
) -> Result<(Model, Option<PathBuf>), String> {
    if let Some(model) = running {
        cache::use_running(&model.caches);
        return Ok((model, None));
    }
    if given.is_none()
        && current_project().is_none()
        && !config_from::holds_configuration(Path::new(SYSTEM_CONFIG))
    {
        return Ok((Model::default(), None));
    }
    let config = config_dir(given)?;
    // Every role has the same recipes, by the one lock, so when nobody says which, any will do.
    let role = match role(&config) {
        Some(role) => Some(role.to_owned()),
        None => all_roles(&config)?.into_iter().next().flatten(),
    };
    let model =
        model_as(&config, modules, role.as_deref()).ok_or("the configuration has errors")?;
    Ok((model, is_project(&config).then_some(config)))
}

/// Prints the model of `config`, for tools that work from one.
fn print_model(config: &Path, modules: &Path) -> Result<ExitCode, String> {
    let Some(model) = model(config, modules) else {
        return Ok(ExitCode::FAILURE);
    };
    println!("{}", model.canonical());
    Ok(ExitCode::SUCCESS)
}

/// Prints what an apply of `config` keeps, for tools that record applies.
fn print_apply_record(config: &Path, modules: &Path) -> Result<ExitCode, String> {
    let Some(evaluation) = evaluate_as(config, modules, role(config)) else {
        return Ok(ExitCode::FAILURE);
    };
    println!("{}", apply_record::record(&evaluation, config)?);
    Ok(ExitCode::SUCCESS)
}

/// Checks every role, or the one `--role` names, then pins what's new in the lock, or with
/// `--locked` fails when something isn't pinned.
fn check_config(config: &Path, modules: &Path) -> Result<ExitCode, String> {
    let roles = match given_role() {
        Some(role) => vec![Some(role.to_owned())],
        None => all_roles(config)?,
    };
    let mut models = Vec::new();
    for role in &roles {
        if roles.len() > 1
            && let Some(role) = role
        {
            eprintln!("role {role}");
        }
        match check_role(config, modules, role.as_deref()) {
            Some(model) => models.push(model),
            None => return Ok(ExitCode::FAILURE),
        }
    }
    if let Some(lock) = read_lock(config)?
        && let Some(apart) = places::pinned_apart(&lock.sources, places::pinned_api)?
    {
        return Err(apart);
    }
    let mut unpinned = false;
    for model in &models {
        unpinned |= generations::needs_locking(config, model)?;
    }
    match (unpinned, locked()) {
        (false, _) => Ok(ExitCode::SUCCESS),
        (true, true) => Err(match config_from::fetched_url() {
            Some(url) => config_from::unpinned(url),
            None => "the lock doesn't pin everything the configuration uses; `wrath check` pins it"
                .into(),
        }),
        (true, false) => lock(config, modules, None),
    }
}

/// `count` of `noun`, in the plural unless there's one.
pub(crate) fn counted(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Checks one role and says what it holds, or prints why it can't be evaluated.
fn check_role(config: &Path, modules: &Path, role: Option<&str>) -> Option<Model> {
    let model = model_as(config, modules, role)?;
    let packages = model.all_packages().count();
    let all_pinned = model.sources.values().all(|source| source.is_locked());
    let pinned = match (model.sources.contains_key(WRATH_SOURCE), all_pinned) {
        (_, false) => "sources not pinned yet",
        (true, true) => "sources pinned",
        (false, true) => "wrath unpinned until `wrath update wrath`",
    };
    println!(
        "no errors: {}, {}, {pinned}, model {}",
        counted(model.options.len(), "option"),
        counted(packages, "package"),
        &model.hash()[..16]
    );
    Some(model)
}

fn dev_test(
    root: &Path,
    files: &[PathBuf],
    test: TestOptions,
    modules: &Path,
) -> Result<ExitCode, String> {
    match test.determinism {
        Some(dir) => checks::determinism(
            &dir.map_or_else(|| modules.to_path_buf(), |dir| under_root(root, &dir)),
            &under_root(root, &test.configs),
            DETERMINISM_RUNS,
        )
        .map(exit_code),
        None => check(
            root,
            files,
            modules,
            test.bless,
            test.image,
            test.run_reproduction,
        ),
    }
}

/// The wrath checkout `dev test` tests, its scenarios and fixtures too: the one
/// `--source wrath=DIR` names, built with the root's store, or else the root.
fn tested_checkout(root: &Path) -> Result<PathBuf, String> {
    let sources = SOURCES.get().map(Vec::as_slice).unwrap_or_default();
    Ok(source_dirs(sources)?
        .wrath
        .unwrap_or_else(|| root.to_path_buf()))
}

/// Where scenarios in the checkout at `root` run, with the store of the repository wrath runs from.
fn context(root: &Path, image_override: Option<PathBuf>) -> Result<RunContext, String> {
    let sources: Vec<String> = SOURCES
        .get()
        .into_iter()
        .flatten()
        .map(|source| absolute_source(source))
        .collect();
    let repository = REPOSITORY.get().map_or(root, PathBuf::as_path);
    Ok(RunContext {
        workdir: root.to_path_buf(),
        work: repository.join("build/work"),
        wrath_exe: std::env::current_exe()
            .map_err(|e| format!("cannot locate the wrath binary: {e}"))?,
        signoff_dir: root.join("acceptance").join(SIGNOFF_DIR),
        run_root: root.join("target/wrath-check/runs"),
        image_override,
        sources,
    })
}

/// A `--source NAME=DIR` argument with its directory made absolute, since a scenario runs `wrath`
/// in its own working directory rather than where it was given.
fn absolute_source(source: &str) -> String {
    let Some((name, dir)) = source.split_once('=') else {
        return source.to_owned();
    };
    match std::path::absolute(dir) {
        Ok(dir) => format!("{name}={}", dir.display()),
        Err(_) => source.to_owned(),
    }
}

/// Prints each check `build --check` ran, and fails when any did.
fn show_checked(checked: &[wrath_build::building::Checked]) -> Result<ExitCode, String> {
    let mut failed = false;
    for check in checked {
        if check.passed {
            println!("  ok      {}  {}", check.id, check.what);
        } else {
            failed = true;
            println!("  FAILED  {}  {}, see {}", check.id, check.what, check.log);
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// The builder's work directory and grapes, where its recipes are.
fn builder() -> Result<(Lab, PathBuf), String> {
    Ok((Lab::new(places::work()), places::grapes()?))
}

/// Writes a reproduction's `report` to grapes' `results/reproduce.md`, or prints it when it
/// covers only some recipes or is made in the VM, which hands it back on its output.
fn keep_report(repository: &Path, report: &str, print: bool) -> Result<(), String> {
    if print {
        print!("{report}");
        return Ok(());
    }
    let path = repository.join("results/reproduce.md");
    whole::draft::write(&path, report).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(())
}

/// The configuration the VM that builds a second time boots: a plain system, which builds.
const REPRO_CONFIG: &str = "fixtures/configs/native";

/// Builds `packages`, or every recipe, here, then each a second time in a VM whose clock is a
/// year ahead, from what's built here, and says which came out different, keeping both copies of
/// each file that did in the work directory's `diffs`.
fn repro_in_vm(root: &Path, packages: &[String]) -> Result<ExitCode, String> {
    let wrath = std::env::current_exe().map_err(|e| format!("cannot locate wrath: {e}"))?;
    let mut first = std::process::Command::new(&wrath);
    first.arg("build");
    if packages.is_empty() {
        first.arg("--all");
    } else {
        first.args(packages);
    }
    if !first.status().is_ok_and(|status| status.success()) {
        return Err("the first build failed, so there's nothing to build a second time".into());
    }
    // The VM's work directory is this one, read-only, with what it changes kept apart.
    let mount = "trans=virtio,version=9p2000.L,msize=1048576";
    let steps = [
        format!(
            "mkdir -p /run/host-work /run/out /var/repro && \
             mount -t tmpfs -o size=90% tmpfs /var/repro && mkdir /var/repro/up /var/repro/wk && \
             mount -t 9p -o {mount},ro wrath-work /run/host-work && \
             mount -t 9p -o {mount} wrath-out /run/out && \
             mount -t overlay overlay -o lowerdir=/run/host-work,upperdir=/var/repro/up,\
             workdir=/var/repro/wk /wrath/work && echo mounted"
        ),
        format!(
            "wrath --source grapes=/run/system/grapes dev repro --clock-ahead {} \
             > /run/out/repro.log 2>&1; \
             cp -r /var/repro/up/diffs /var/repro/up/logs /run/out/ 2>/dev/null; \
             echo finished",
            packages.join(" ")
        ),
    ];
    let text = format!(
        "title = \"packages built again in a VM a year ahead come out the same\"\n\
         [vm]\nconfig = \"{REPRO_CONFIG}\"\nbuilder = true\n\
         wait_for = [\"agent\", \"unit:multi-user.target\"]\n\
         steps = [\n  {{ run = {:?}, stdout_contains = \"mounted\" }},\n  \
         {{ run = {:?}, stdout_contains = \"finished\" }},\n]\n\
         timeout_secs = 604800\n",
        steps[0], steps[1]
    );
    let source = places::work().join("repro.toml");
    let scenario =
        wrath_check::parse_scenario(&source, "repro", "", &text).map_err(|e| e.to_string())?;
    let ctx = context(root, None)?;
    let outcome = wrath_check::run(&scenario, &ctx);
    let out = ctx.run_root.join("repro/out");
    let log = fs::read_to_string(out.join("repro.log")).unwrap_or_default();
    if let Outcome::Fail(failure) = &outcome {
        print!("{log}");
        return Err(format!("building in the VM failed: {}", failure.reason));
    }
    let report_at = log.find("# Reproduction").unwrap_or(log.len());
    print!("{}", &log[..report_at]);
    // What the packages compared now differed in before goes, so only this run's is kept.
    let diffs = places::work().join("diffs");
    let stale: Vec<PathBuf> = if packages.is_empty() {
        vec![diffs.clone()]
    } else {
        packages.iter().map(|id| diffs.join(id)).collect()
    };
    for path in &stale {
        let removed = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(_) => Ok(()),
        };
        removed.map_err(|e| format!("{}: {e}", path.display()))?;
    }
    copy_tree(&out.join("diffs"), &diffs)?;
    if out.join("logs").is_dir() {
        println!(
            "the second builds' logs are in {}",
            out.join("logs").display()
        );
    }
    keep_report(&places::grapes()?, &log[report_at..], !packages.is_empty())?;
    Ok(ExitCode::SUCCESS)
}

/// Copies the directories and files in `from`, a directory that may not be there, into `to`.
/// Anything else is left out, such as the device a VM's overlay leaves where it removed a
/// directory.
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    if !from.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let entries = fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", from.display()))?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", source.display()))?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_file() {
            // A copy kept before is read-only, and copying over it would fail.
            let _ = fs::remove_file(&target);
            whole::draft::copy(&source, &target)
                .map_err(|e| format!("{}: {e}", source.display()))?;
        }
    }
    Ok(())
}

/// Points out recipes that write a target's name where a placeholder says it, which fails lint;
/// with `redundant`, also lists dependencies another listed one brings, for information only.
fn lint(packages: &[String], redundant: bool) -> Result<ExitCode, String> {
    let grapes = places::grapes()?;
    let recorded = wrath_build::graph::record_styles(&grapes, &places::work())?;
    if !recorded.is_empty() {
        println!(
            "recorded what the style makes for {}",
            counted(recorded.len(), "recipe")
        );
    }
    let mut found = wrath_build::graph::misplaced_recipes(&grapes)?;
    found.push_str(&wrath_build::graph::targets_written(&grapes)?);
    found.push_str(&wrath_build::graph::undescribed(&grapes)?);
    if redundant {
        let only: Vec<&str> = packages.iter().map(String::as_str).collect();
        let listed = wrath_build::graph::redundant(&grapes, &places::work(), &only)?;
        if !listed.is_empty() {
            println!("listed, though another dependency brings them:\n{listed}");
        }
    }
    if found.is_empty() {
        println!("nothing to point out");
        return Ok(ExitCode::SUCCESS);
    }
    print!("{found}");
    Ok(ExitCode::FAILURE)
}

/// Prints the recipes upstream has released something newer of, and those it couldn't check, and
/// fails when a download no cache stands in for is gone.
fn outdated(all: bool) -> Result<ExitCode, String> {
    let reports = wrath_build::upstream::outdated(&places::grapes()?, &wrath_build::upstream::run)?;
    let width = reports.iter().map(|r| r.id.len()).max().unwrap_or(0);
    let (mut newer, mut held, mut unchecked) = (0, 0, Vec::new());
    for report in &reports {
        let outdated = report.is_outdated();
        newer += usize::from(outdated);
        if let Some(error) = &report.error {
            unchecked.push(report.id.as_str());
            if all {
                println!(
                    "{:width$}  {}  couldn't check: {error}",
                    report.id, report.version
                );
            }
            continue;
        }
        if outdated || all {
            let latest = report.latest.as_deref().unwrap_or("no releases found");
            let arrow = if outdated { "->" } else { "  " };
            println!(
                "{:width$}  {} {arrow} {latest}  ({})",
                report.id, report.version, report.place
            );
        }
        if let Some((release, reason)) = &report.held {
            held += 1;
            println!(
                "{:width$}  {} held back from {release}: {reason}",
                report.id, report.version
            );
        }
    }
    println!(
        "{newer} of {} recipes have a newer release upstream; {held} held back; {} couldn't be \
         checked{}",
        reports.len(),
        unchecked.len(),
        if unchecked.is_empty() || all {
            String::new()
        } else {
            format!(": {}", unchecked.join(", "))
        }
    );
    // What no cache stands in for fails to build anywhere new until its recipe moves on.
    let gone: Vec<(&wrath_build::upstream::Report, &str)> = reports
        .iter()
        .filter_map(|report| Some((report, report.gone.as_deref()?)))
        .collect();
    for (report, url) in &gone {
        crate::style::warning(&format!(
            "{} {}: its download is gone, and no cache carries it: {url}",
            report.id, report.version
        ));
    }
    Ok(if gone.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The file that makes a directory a suite of acceptance scenarios, grouped by milestone.
const MILESTONES: &str = "milestones.toml";

/// The suite `dir` is, or the suite and milestone when it's one milestone's directory in one.
fn acceptance_suite(dir: &Path) -> Option<(&Path, Option<&str>)> {
    if dir.join(MILESTONES).is_file() {
        return Some((dir, None));
    }
    let suite = dir.parent()?;
    let milestone = dir.file_name()?.to_str()?;
    suite
        .join(MILESTONES)
        .is_file()
        .then_some((suite, Some(milestone)))
}

/// Runs the acceptance scenarios in `suite_dir`, or of one milestone there, and shows which pass.
/// Scenarios start out failing until their milestone is done, so failures don't fail the run.
fn acceptance(
    root: &Path,
    suite_dir: &Path,
    milestone: Option<&str>,
    image: Option<PathBuf>,
) -> Result<(), String> {
    // Loading refuses a directory that isn't a milestone the suite lists.
    let suite = Suite::load(suite_dir).map_err(|e| e.to_string())?;
    let ctx = context(root, image)?;
    let results: Vec<_> = suite
        .scenarios
        .iter()
        .filter(|s| milestone.is_none_or(|id| s.milestone == id))
        .map(|s| (s, wrath_check::run(s, &ctx)))
        .collect();
    print!("{}", wrath_check::render(&suite.milestones, &results));
    Ok(())
}

fn check(
    root: &Path,
    files: &[PathBuf],
    modules: &Path,
    bless: bool,
    image: Option<PathBuf>,
    run_reproduction: bool,
) -> Result<ExitCode, String> {
    let (dirs, files): (Vec<&PathBuf>, Vec<&PathBuf>) = files
        .iter()
        .partition(|file| under_root(root, file).is_dir());
    let scenarios = files
        .iter()
        .map(|file| load_scenario(root, file))
        .collect::<Result<Vec<_>, _>>()?;

    let mut all_passed = true;
    for dir in dirs {
        let dir = under_root(root, dir);
        match acceptance_suite(&dir) {
            Some((suite, milestone)) => acceptance(root, suite, milestone, image.clone())?,
            None => all_passed &= checks::cases(&dir, modules, bless)?,
        }
    }
    let ctx = context(root, image)?;
    for scenario in &scenarios {
        let outcome = wrath_check::run(scenario, &ctx);
        all_passed &= outcome.is_pass();
        print!(
            "{}",
            wrath_check::render_list(&[(scenario, outcome.clone())])
        );
        if run_reproduction && let Outcome::Fail(failure) = &outcome {
            println!("        {}", reproduce(scenario, failure, &ctx));
        }
    }
    Ok(exit_code(all_passed))
}

/// Whether `command` changes what this machine runs, which only one command at a time may do.
fn changes_machine(command: &Command, on_home: bool) -> bool {
    let on_this_machine = match command {
        Command::Apply { host, .. } | Command::Try { host, .. } => host.is_none(),
        Command::Rollback { host, .. } | Command::Keep { host } => host.is_none(),
        _ => false,
    };
    on_this_machine && !on_home && rustix::process::geteuid().is_root()
}

/// Set for a wrath another handed its command to, so it doesn't hand it on again.
const HANDED_OVER: &str = "WRATH_HANDED_OVER";

/// Whether `command` evaluates the configuration's modules on this machine, which a wrath other
/// than the one the lock pins may not be able to. Commands that only act on what's built, or that
/// build on another machine, don't.
fn evaluates_here(command: &Command) -> bool {
    match command {
        Command::Plan { host, .. } => host.is_none(),
        Command::Apply { host, system, .. } | Command::Try { host, system, .. } => {
            host.is_none() && system.is_none()
        }
        Command::Status {
            inventory: false, ..
        }
        | Command::Build { .. }
        | Command::Check
        | Command::Options { .. }
        | Command::Why { .. } => true,
        Command::Status {
            inventory: true, ..
        }
        | Command::Keep { .. }
        | Command::History { .. }
        | Command::Clean { .. }
        | Command::Rollback { .. }
        | Command::Search { .. }
        | Command::Run { .. }
        | Command::Up
        | Command::Base
        | Command::Shell { .. }
        | Command::Add { .. }
        | Command::Remove { .. }
        | Command::Install { .. }
        | Command::Machines { .. }
        | Command::Update { .. }
        | Command::Secret { .. }
        | Command::Cluster { .. }
        | Command::Unlock { .. }
        | Command::External(_)
        | Command::Cache { .. }
        | Command::Release { .. }
        | Command::Dev { .. }
        | Command::Agent { .. }
        | Command::Provide { .. }
        | Command::HomeSecrets
        | Command::Setup { .. }
        | Command::Activate { .. } => false,
    }
}

/// Runs this command again with the wrath `pin` names, fetched from a cache or built. Returns only
/// when that can't be done.
fn hand_over(config: &Path, pin: &Source) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let named = match pin.rev.as_deref() {
        Some(rev) => &rev[..12.min(rev.len())],
        None => pin.url.as_str(),
    };
    eprintln!("the lock pins wrath {named}, which this isn't; running that one");
    // Caches are known once the configuration is evaluated, which the lock's wrath does, so the
    // ones it declares are read first: a machine that can't build gets that wrath from them.
    let declared = wrath_eval::declared_caches(&wrath_eval::DirFs::new(config), None);
    cache::use_configured(&declared, Some(config));
    let work = places::work();
    // A cache that says which build is that wrath gives it without reading recipes, which may
    // call what only it has. Otherwise this wrath builds it from grapes, if it can read them.
    let fetched = wrath_build::cache::fetch_wrath(&Lab::new(&work), &pin.hash)
        .inspect_err(|e| style::warning(&format!("fetching the lock's wrath: {e}")))
        .ok()
        .flatten();
    let wrath = match fetched {
        Some(wrath) => Ok(wrath),
        None => places::grapes_for_wrath().and_then(|grapes| {
            let built = wrath_build::graph::packages(&grapes, &work, &["wrath"])?;
            built
                .into_iter()
                .next()
                .ok_or_else(|| "building wrath made nothing".to_owned())
        }),
    };
    let program = wrath
        .map(|wrath| {
            cache::say_fetched();
            work.join("store").join(wrath.hash()).join("bin/wrath")
        })
        .map(|program| {
            let mut command = std::process::Command::new(&program);
            let mut given: Vec<_> = std::env::args_os().skip(1).collect();
            // The release chosen goes along, so the other wrath acts on it.
            if let Some((args, (name, value))) = release::follow::handing_over() {
                command.args(args).env(name, value);
                given = without_config(given);
            }
            let error = command.args(given).env(HANDED_OVER, "1").exec();
            format!("cannot run {}: {error}", program.display())
        });
    style::error(&match program {
        Ok(message) | Err(message) => format!("{message}; the lock's wrath couldn't take over"),
    });
    ExitCode::FAILURE
}

/// `args` without the configuration they gave, `-C X`, `-CX`, `--config X` or `--config=X`.
fn without_config(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut kept = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-C" | "--config") => {
                args.next();
            }
            Some(text) if text.starts_with("--config=") || text.starts_with("-C") => {}
            _ => kept.push(arg),
        }
    }
    kept
}

fn exit_code(passed: bool) -> ExitCode {
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// A path relative to the root, without a leading `./` so locations in messages stay short.
fn under_root(root: &Path, path: &Path) -> PathBuf {
    let joined = root.join(path);
    joined
        .strip_prefix(".")
        .map(Path::to_path_buf)
        .unwrap_or(joined)
}

/// The directory with wrath's own files for the binary at `exe`: the checkout it was built in,
/// or the `share/wrath` beside it in the store.
fn files_beside(exe: &Path) -> Option<PathBuf> {
    exe.ancestors().find_map(|dir| {
        if dir.join("crates/cli").is_dir() {
            return Some(dir.to_path_buf());
        }
        let package = dir.join("share/wrath");
        package.is_dir().then_some(package)
    })
}

/// Reruns a failed scenario against the image of the failed run and reports whether it fails
/// with the same reason.
fn reproduce(scenario: &Scenario, failure: &wrath_check::Failure, ctx: &RunContext) -> String {
    let Some(reproduction) = &failure.reproduction else {
        return "reproduced: no reproduction available for this scenario".into();
    };
    let ctx = RunContext {
        image_override: Some(reproduction.image.clone()),
        ..ctx.clone()
    };
    match wrath_check::run(scenario, &ctx) {
        Outcome::Fail(again) if again.reason == failure.reason => "reproduced: yes".into(),
        Outcome::Fail(again) => format!("reproduced: no, it failed differently: {}", again.reason),
        Outcome::Pass => "reproduced: no, it passed".into(),
        Outcome::Pending(reason) => format!("reproduced: no, it is pending: {reason}"),
    }
}

/// Loads a scenario file that is not part of the acceptance suite. Its ID is the file name.
fn load_scenario(root: &Path, file: &Path) -> Result<Scenario, String> {
    let path = root.join(file);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let id = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A scenario's milestone is the directory it's in, such as `acceptance/m2`.
    let milestone = file
        .parent()
        .and_then(Path::file_name)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    wrath_check::parse_scenario(&path, &id, &milestone, &text).map_err(|e| e.to_string())
}

/// The directories `--source` arguments give, `NAME=DIR` each, for grapes and for wrath itself,
/// the only sources read from a directory so far.
#[derive(Debug, Default, PartialEq, Eq)]
struct SourceDirs {
    grapes: Option<PathBuf>,
    wrath: Option<PathBuf>,
}

fn source_dirs(given: &[String]) -> Result<SourceDirs, String> {
    let mut dirs = SourceDirs::default();
    for source in given {
        let Some((name, dir)) = source.split_once('=') else {
            return Err(format!(
                "`--source {source}` needs a name and a directory, NAME=DIR"
            ));
        };
        let slot = match name {
            places::GRAPES_SOURCE => &mut dirs.grapes,
            WRATH_SOURCE => &mut dirs.wrath,
            _ => {
                return Err(format!(
                    "only grapes and wrath can be read from a directory so far, not `{name}`"
                ));
            }
        };
        *slot = Some(PathBuf::from(dir));
    }
    Ok(dirs)
}

/// Evaluates a configuration for the role to act as, printing what its modules warn of, or prints
/// why it can't and returns `None`.
fn evaluate(config: &Path, modules: &Path) -> Option<Evaluation> {
    evaluate_as(config, modules, role(config))
}

/// The names of wrath's own commands, which a module's command can't start with.
pub(crate) fn builtin_commands() -> Vec<String> {
    let cli = Cli::command();
    let names = cli
        .get_subcommands()
        .flat_map(|command| std::iter::once(command.get_name()).chain(command.get_all_aliases()));
    names.chain(["help"]).map(str::to_owned).collect()
}

fn evaluate_as(config: &Path, modules: &Path, role: Option<&str>) -> Option<Evaluation> {
    system::evaluate_dir(config, modules, system::ModuleOrder::Sorted, role)
        .inspect(|evaluation| {
            let warnings = evaluation.warnings();
            if !warnings.is_empty() {
                style::print_report(&ending_a_line(&warnings));
            }
        })
        .inspect_err(|errors| {
            style::print_report(&ending_a_line(errors));
            if errors.contains("unknown option `")
                && let Some(note) = places::unknown_option_note(config)
            {
                style::note(&note);
            }
        })
        .ok()
}

/// Builds every machine of `config`, fetched from the URL machines follow, and writes a release
/// of them into `into`.
fn release_make(
    config: &Path,
    modules: &Path,
    into: &Path,
    urgent: bool,
) -> Result<ExitCode, String> {
    let Some(config_from::ConfigFrom::Url { url, rev, .. }) = config_from::get() else {
        return Err("a release is made from the URL machines follow, as \
                    `wrath -C github:owner/repo//dir release make`, so it hashes what they fetch"
            .into());
    };
    let (repository, dir) = config_from::split_dir(url);
    let dir = dir.unwrap_or_default();
    let mut root = config.to_path_buf();
    for _ in Path::new(dir).components() {
        root.pop();
    }
    let tree = trees::tree_hash(&root)?;
    let commit = rev.clone().unwrap_or_else(|| tree.clone());
    let build = |role: Option<&str>| -> Result<(PathBuf, wrath_model::Model), String> {
        let model = model_as(config, modules, role).ok_or("the configuration doesn't evaluate")?;
        Ok((generations::build_generation(&model, false)?, model))
    };
    let mut built = Vec::new();
    if let [None] = all_roles(config)?.as_slice() {
        let (system, model) = build(None)?;
        let name = match model.options.get("system.hostname") {
            Some(wrath_eval::Value::Str(name)) => name.clone(),
            _ => {
                return Err(
                    "the configuration sets no `system.hostname` to name its machine by".into(),
                );
            }
        };
        built.push(release::make::Built {
            name,
            system,
            model,
        });
    } else {
        let machines = machine::all_listed(config);
        if machines.is_empty() {
            return Err(
                "a configuration with roles names the machines a release covers in \
                        `machines.toml`"
                    .into(),
            );
        }
        let mut roles = std::collections::BTreeMap::new();
        for listed in machines {
            if !roles.contains_key(&listed.role) {
                roles.insert(listed.role.clone(), build(Some(&listed.role))?);
            }
            let (system, model) = roles[&listed.role].clone();
            built.push(release::make::Built {
                name: listed.name,
                system,
                model,
            });
        }
    }
    release::make::make(into, repository, &commit, &tree, dir, urgent, &built)
}

/// Every role of a configuration, or `[None]` for one that describes one machine.
pub(crate) fn all_roles(config: &Path) -> Result<Vec<Option<String>>, String> {
    let roles = wrath_eval::roles(&wrath_eval::DirFs::new(config))
        .map_err(|e| format!("cannot list the roles in {}: {e}", config.display()))?;
    Ok(if roles.is_empty() {
        vec![None]
    } else {
        roles.into_iter().map(Some).collect()
    })
}

/// The configuration's model, with its lock when it has one, or prints why it can't and
/// returns `None`.
fn model(config: &Path, modules: &Path) -> Option<Model> {
    model_as(config, modules, role(config))
}

fn model_as(config: &Path, modules: &Path, role: Option<&str>) -> Option<Model> {
    let model = model_of(config, evaluate_as(config, modules, role)?)?;
    with_base(config, modules, role, model)
}

/// `model` with the live system its base partition boots, when its disks have one.
fn with_base(config: &Path, modules: &Path, role: Option<&str>, model: Model) -> Option<Model> {
    if install::base_partition(&model).is_none() {
        return Some(model);
    }
    let evaluation = system::evaluate_live(config, modules, role)
        .inspect_err(|errors| style::print_report(&ending_a_line(errors)))
        .ok()?;
    let live = model_of(config, evaluation)?;
    Some(Model {
        live: Some(Box::new(live)),
        ..model
    })
}

/// The model of the system an image of the configuration boots, without its disks
/// (`image.live`), or prints why there's none and returns `None`.
fn live_model(config: &Path, modules: &Path) -> Option<Model> {
    let evaluation = system::evaluate_live(config, modules, role(config))
        .inspect_err(|errors| style::print_report(&ending_a_line(errors)))
        .ok()?;
    model_of(config, evaluation)
}

fn model_of(config: &Path, evaluation: Evaluation) -> Option<Model> {
    let model = with_lock(config, Model::from_evaluation(&evaluation))?;
    packages_known(&evaluation, &model).then_some(model)
}

/// Whether every package `model` installs has a recipe or a build, printing an error for each one
/// that doesn't, at where the configuration names it.
fn packages_known(evaluation: &Evaluation, model: &Model) -> bool {
    // Without recipes, as on a machine, there's nothing to check names against; what would build
    // them says so itself.
    if !known::recipes_here() {
        return true;
    }
    let names = match known::names(model) {
        Ok(names) => names,
        Err(message) => {
            style::error(&message);
            return false;
        }
    };
    let unknown = known::unknown(evaluation, model, &names);
    if !unknown.is_empty() {
        let text = wrath_eval::render(&unknown, evaluation.sources());
        style::print_report(&ending_a_line(&text));
    }
    unknown.is_empty()
}

/// `model` with the lock next to `config`, when it has one, or prints why it can't be read and
/// returns `None`.
fn with_lock(config: &Path, model: Model) -> Option<Model> {
    let mut model = match read_lock(config) {
        Ok(Some(lock)) => model.with_lock(&lock),
        Ok(None) => model,
        Err(message) => {
            style::error(&message);
            return None;
        }
    };
    // Files were included from these versions, which the lock gets when it's written.
    model.sources.extend(fetch::fetched());
    // Grapes from a directory given for the command isn't the version the lock pins, so the model,
    // which a generation keeps, doesn't say it is.
    if places::given() {
        model.sources.remove(places::GRAPES_SOURCE);
    }
    Some(model)
}

/// The lock next to `config`, if there is one. A project's local file adds the sources it pins
/// on its own, and a home has the system's version of the sources it follows.
pub(crate) fn read_lock(config: &Path) -> Result<Option<Lock>, String> {
    let lock = read_lock_file(&config.join(LOCK_FILE))?;
    let followed = home::followed_here(config);
    if !followed.is_empty() {
        let mut lock = lock.unwrap_or_default();
        lock.sources.extend(followed);
        return Ok(Some(lock));
    }
    if !(is_project(config) && project::has_local(config)) {
        return Ok(lock);
    }
    let Some(local) = read_lock_file(&config.join(project::LOCAL_LOCK))? else {
        return Ok(lock);
    };
    let mut lock = lock.unwrap_or_default();
    for (name, source) in local.sources {
        lock.sources.entry(name).or_insert(source);
    }
    Ok(Some(lock))
}

fn read_lock_file(path: &Path) -> Result<Option<Lock>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Lock::parse(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn lock(config: &Path, modules: &Path, update: Option<&[String]>) -> Result<ExitCode, String> {
    if is_project(config) && project::has_local(config) {
        let shared = system::evaluate_shared(config, modules)
            .inspect_err(|errors| style::print_report(&ending_a_line(errors)))
            .ok()
            .and_then(|evaluation| with_lock(config, Model::from_evaluation(&evaluation)));
        let (Some(shared), Some(mut model)) = (shared, model(config, modules)) else {
            return Ok(ExitCode::FAILURE);
        };
        // What the local file removes is still locked for everyone else.
        model.packages.extend(shared.packages.iter().cloned());
        return generations::lock(config, &[(None, model)], update, Some(&shared));
    }
    // One lock serves every role, so every role is locked, whichever `--role` says.
    let mut models = Vec::new();
    for role in all_roles(config)? {
        let Some(model) = model_as(config, modules, role.as_deref()) else {
            return Ok(ExitCode::FAILURE);
        };
        models.push((role, model));
    }
    generations::lock(config, &models, update, None)
}

/// What a plan compares a configuration against.
enum Against {
    Nothing,
    /// A configuration directory, or a model as `model.json`.
    Path(PathBuf),
    /// The running system's model, or nothing when wrath didn't build it.
    Running,
    /// What another machine runs.
    Host(String),
}

fn plan(config: &Path, against: Against, modules: &Path, json: bool) -> Result<ExitCode, String> {
    // Another machine is planned for as the role it has, as `apply --host` builds it.
    let role = match &against {
        Against::Host(name) => remote_role(config, &host::Remote::new(name)?)?,
        _ => role(config).map(str::to_owned),
    };
    let Some(after) = model_as(config, modules, role.as_deref()) else {
        return Ok(ExitCode::FAILURE);
    };
    timing::done("evaluating");
    let running = matches!(against, Against::Running);
    // What the system compared against was built from, for a system that was built.
    let (before, compared, built_from) = match against {
        Against::Nothing => (Model::default(), None, None),
        Against::Path(path) if path.is_file() => {
            let keys = path.with_file_name("packages.json");
            let built_from = Some(std::fs::read_to_string(keys).ok());
            (
                read_model(&path)?,
                Some(path.display().to_string()),
                built_from,
            )
        }
        Against::Path(path) => match model(&path, modules) {
            Some(before) => (before, None, None),
            None => return Ok(ExitCode::FAILURE),
        },
        Against::Host(name) => {
            let remote = host::Remote::new(&name)?;
            let model = remote.running_model()?.unwrap_or_default();
            (model, Some(name), Some(remote.running_built_from()?))
        }
        Against::Running => match switching::running_model() {
            Some(path) => (
                read_model(&path)
                    .map_err(|e| format!("{e}; plan with --against or --fresh instead"))?,
                Some("the running system".to_owned()),
                Some(switching::running_built_from()),
            ),
            None => (Model::default(), None, None),
        },
    };
    let rebuilt = built_from.and_then(|text| generations::rebuilt(&after, text.as_deref()));
    timing::done("comparing what was built");
    let plan = generations::with_rebuilt(wrath_model::plan(&before, &after), rebuilt);
    if json {
        let Value::Table(mut fields) = plan.to_value() else {
            unreachable!("a plan is a table")
        };
        fields.insert("format".into(), Value::Int(generations::JSON_FORMAT.into()));
        fields.insert("model".into(), Value::Str(after.hash()));
        fields.insert("against".into(), Value::Str(before.hash()));
        return print_json(&Value::Table(fields));
    }
    println!("model {}", &after.hash()[..16]);
    if let Some(compared) = compared {
        println!("against {compared} (model {})", &before.hash()[..16]);
    }
    crate::print_plan(&plan);
    if running {
        for note in config_from::where_notes(Some(&before), &after, Path::new(SYSTEM_CONFIG)) {
            style::note(&note);
        }
        if let Some(hardware) = &after.hardware {
            match facts::fits(hardware, &facts::inventory()) {
                Ok(()) => println!("this machine is the hardware `{}`", hardware.name),
                Err(message) => style::warning(&format!(
                    "{message}\napply and try refuse it without `--ignore-hardware`"
                )),
            }
        }
    }
    if let Err(e) = generations::print_takes(&after, true) {
        style::warning(&e);
    }
    timing::done("working out what it takes");
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn read_model(path: &Path) -> Result<Model, String> {
    std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|json| Model::from_json(&json))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Explains an option or table of options, a file such as `/etc/nginx/main.conf`, or a package.
fn why(config: &Path, modules: &Path, thing: Option<&str>) -> Result<ExitCode, String> {
    let Some(evaluation) = evaluate(config, modules) else {
        return Ok(ExitCode::FAILURE);
    };
    let Some(thing) = thing else {
        print!("{}", wrath_eval::explain(&evaluation, None)?);
        return Ok(ExitCode::SUCCESS);
    };
    let cache = match thing {
        "caches" => Some(None),
        _ => thing.strip_prefix("caches.").map(Some),
    };
    if let Some(name) = cache {
        print!("{}", wrath_eval::explain_caches(&evaluation, name)?);
        return Ok(ExitCode::SUCCESS);
    }
    let as_option =
        OptionPath::parse(thing).and_then(|option| wrath_eval::explain(&evaluation, Some(&option)));
    let message = match as_option {
        Ok(explained) => {
            print!("{explained}");
            return Ok(ExitCode::SUCCESS);
        }
        Err(message) => message,
    };
    if thing.starts_with(['/', '~']) {
        let explained = wrath_eval::explain_output(&evaluation, thing)
            .ok_or_else(|| format!("no module writes `{thing}`"))?;
        print!("{explained}");
        return Ok(ExitCode::SUCCESS);
    }
    // A package: what it is, why it's installed, if it is, and where it would come from.
    let installed = wrath_eval::explain_output(&evaluation, thing);
    let recipe = wrath_build::graph::described(&places::grapes()?)?
        .into_iter()
        .find(|recipe| recipe.id == thing);
    match (&installed, &recipe) {
        (None, None) => {
            return Err(format!(
                "`{thing}` isn't a package there's a recipe for, and {message}"
            ));
        }
        (Some(explained), _) => print!("{explained}"),
        (None, Some(_)) => println!("{thing}: no module installs it"),
    }
    if let Some(recipe) = recipe {
        for line in [recipe.description, recipe.homepage].into_iter().flatten() {
            println!("  {line}");
        }
        cache::where_from(thing, &places::work())?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Where wrath's own files are: `modules`, and in a checkout `build` and `acceptance` too.
/// It's `--root`, else `$WRATH_ROOT`, else the checkout the running binary was built in or the
/// copy an installed binary keeps in `share/wrath`, else the current directory. Inside that
/// checkout it's `.`, so paths in messages stay short.
fn find_root(given: Option<PathBuf>, from_env: Option<PathBuf>) -> PathBuf {
    if let Some(root) = given.or(from_env) {
        return root;
    }
    let Some(checkout) = std::env::current_exe()
        .ok()
        .and_then(|exe| files_beside(&exe))
    else {
        return PathBuf::from(".");
    };
    let here = std::env::current_dir()
        .and_then(|dir| dir.canonicalize())
        .ok();
    if here.is_some_and(|here| checkout.canonicalize().is_ok_and(|c| c == here)) {
        PathBuf::from(".")
    } else {
        checkout
    }
}

/// Switches to `system`, already built, or else builds the configuration and switches to it.
fn switch(
    system: Option<PathBuf>,
    how: Switch,
    yes: bool,
    config: &impl Fn() -> Result<PathBuf, String>,
    modules: &Path,
) -> Result<ExitCode, String> {
    if let Some(system) = system {
        return generations::apply_built(&system, how, yes);
    }
    let config = config()?;
    let role = role(&config);
    let Some(evaluation) = evaluate(&config, modules) else {
        return Ok(ExitCode::FAILURE);
    };
    let what = role.map_or("the configuration".to_owned(), |role| {
        format!("the role {role}")
    });
    facts::check(
        evaluation.requirements(),
        evaluation.sources(),
        &facts::detect(),
        &what,
    )?;
    let Some(model) = with_lock(&config, Model::from_evaluation(&evaluation))
        .and_then(|model| with_base(&config, modules, role, model))
    else {
        return Ok(ExitCode::FAILURE);
    };
    fits_hardware(&model)?;
    if !packages_known(&evaluation, &model) {
        return Ok(ExitCode::FAILURE);
    }
    if is_home(&config) {
        return match how {
            Switch::Apply => home::apply(&config, &model, yes),
            _ => Err(
                "a home switches with `wrath apply`; `try` and `--boot` are for the system"
                    .to_owned(),
            ),
        };
    }
    let record = machine::prepare(
        &config,
        Path::new(machine::MACHINE_FILE),
        role,
        &model.machine,
        templates::facts(),
    )?;
    generations::apply(&config, model, how, yes, record)
}

/// Builds the configuration here and switches the machine `host` to it, as `how` says.
fn on_host(
    host: &str,
    how: Switch,
    yes: bool,
    config: &impl Fn() -> Result<PathBuf, String>,
    modules: &Path,
) -> Result<ExitCode, String> {
    let config = config()?;
    let remote = host::Remote::new(host)?;
    let role = remote_role(&config, &remote)?;
    let Some(model) = model_as(&config, modules, role.as_deref()) else {
        return Ok(ExitCode::FAILURE);
    };
    host::apply(&config, model, &remote, how, yes)
}

/// Watches the configuration and tries each save on this machine, or `host`, or applies it when
/// it's a home.
fn watching(
    host: Option<&str>,
    config: &impl Fn() -> Result<PathBuf, String>,
    modules: &Path,
) -> Result<ExitCode, String> {
    let config = config()?;
    let watched = watch::watched(&config, modules);
    if is_home(&config) {
        if host.is_some() {
            return Err("a home is watched where it's applied, without `--host`".into());
        }
        return home::watch(&config, &watched, || {
            model_as(&config, modules, role(&config))
        });
    }
    match host {
        Some(host) => {
            let remote = host::Remote::new(host)?.quietly();
            // sudo on the machine asks once for the whole watch.
            remote.reach()?;
            let role = remote_role(&config, &remote)?;
            let evaluate = || model_as(&config, modules, role.as_deref());
            watch::watch(&config, &watched, watch::Machine::Remote(&remote), evaluate)
        }
        None => {
            let evaluate = || model_as(&config, modules, role(&config));
            watch::watch(&config, &watched, watch::Machine::Here, evaluate)
        }
    }
}

/// The role to build for another machine: `--role`, the configuration's only role, or the one the
/// machine recorded when it was installed or `machines.toml` lists for it, never this machine's.
/// Its hardware profile is picked the same way, unless `--hardware` names one.
fn remote_role(config: &Path, remote: &host::Remote) -> Result<Option<String>, String> {
    let given = remote.given()?;
    let name = given.name.as_deref().unwrap_or(remote.host_name());
    let listed = machine::listed(config, name);
    let hardware = machine::hardware(&given, listed.as_ref()).filter(|hardware| {
        listed.is_some()
            || hardware.starts_with("grapes:")
            || config.join(format!("hardware/{hardware}.toml")).is_file()
    });
    if HARDWARE.get().and_then(Option::as_deref).is_none()
        && let Some(hardware) = hardware
    {
        MADE_HARDWARE.set(Some(hardware)).expect("picked once");
    }
    if let Some(role) = given_role() {
        return Ok(Some(role.to_owned()));
    }
    let roles = all_roles(config)?;
    if let [only] = roles.as_slice() {
        return Ok(only.clone());
    }
    let role = machine::role(&given, listed.as_ref()).ok_or_else(|| {
        format!("{name} has no role on record and machines.toml doesn't list it: pass --role")
    })?;
    eprintln!("role {role}, {name}'s");
    Ok(Some(role))
}

/// Prints `plan`, in color on a terminal.
pub(crate) fn print_plan(plan: &wrath_model::Plan) {
    print!("{}", plan.styled(style::stdout()));
}

/// Prints `value` as JSON, for `--json`.
fn print_json(value: &Value) -> Result<ExitCode, String> {
    print!("{}", wrath_eval::formats::json(value)?);
    Ok(ExitCode::SUCCESS)
}

/// Prints data built with serde as JSON, for `--json`.
fn print_serde(value: &serde_json::Value) -> Result<ExitCode, String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    println!("{text}");
    Ok(ExitCode::SUCCESS)
}

/// `text` ending in a newline, so the shell's prompt starts on a line of its own after it.
fn ending_a_line(text: &str) -> std::borrow::Cow<'_, str> {
    if text.ends_with('\n') {
        text.into()
    } else {
        format!("{text}\n").into()
    }
}

/// Writes the script `text` as a program at `path`. Written by this process, its file would be open
/// for writing in any child another test's thread forks meanwhile, and running it would fail with
/// "Text file busy" until that child execs; `install` writes it in a process of its own.
#[cfg(test)]
pub(crate) fn fake_program(path: &Path, text: &str) {
    let draft = path.with_file_name(format!(
        ".{}.draft",
        path.file_name().unwrap().to_string_lossy()
    ));
    fs::write(&draft, text).unwrap();
    let status = std::process::Command::new("install")
        .args(["-m", "755"])
        .arg(&draft)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "install {}", path.display());
    fs::remove_file(&draft).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_is_copied_with_everything_it_has() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir_all(from.path().join("roles")).unwrap();
        fs::write(from.path().join("roles/node.toml"), "a = 1\n").unwrap();
        std::os::unix::fs::symlink("roles/node.toml", from.path().join("system.toml")).unwrap();
        let copy = to.path().join("copy");
        copy_config(from.path(), &copy).unwrap();
        let link = fs::read_link(copy.join("system.toml")).unwrap();
        assert_eq!(link, Path::new("roles/node.toml"));
        assert_eq!(fs::read_to_string(copy.join(link)).unwrap(), "a = 1\n");
    }

    #[test]
    fn handing_over_leaves_out_the_configuration_given() {
        let args =
            |list: &[&str]| -> Vec<std::ffi::OsString> { list.iter().map(Into::into).collect() };
        let given = args(&[
            "-C",
            "github:a/b",
            "--config=x",
            "-Cy",
            "--config",
            "z",
            "install",
            "--release",
        ]);
        assert_eq!(without_config(given), args(&["install", "--release"]));
    }

    #[test]
    fn copying_diffs_keeps_directories_and_files_and_leaves_out_the_rest() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir_all(from.path().join("jq/first")).unwrap();
        fs::write(from.path().join("jq/first/bin"), "one").unwrap();
        // Stands in for the device an overlay leaves where it removed a directory.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            from.path().join("gone"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR,
            0,
        )
        .unwrap();
        fs::create_dir_all(to.path().join("jq/first")).unwrap();
        fs::write(to.path().join("jq/first/bin"), "before").unwrap();

        copy_tree(from.path(), to.path()).unwrap();
        assert_eq!(
            fs::read_to_string(to.path().join("jq/first/bin")).unwrap(),
            "one"
        );
        assert!(fs::symlink_metadata(to.path().join("gone")).is_err());
    }

    #[test]
    fn the_sources_update_names_are_apart_from_the_directories_given_with_source() {
        let cli =
            Cli::try_parse_from(["wrath", "update", "small", "--source", "grapes=../g"]).unwrap();
        assert_eq!(cli.sources, ["grapes=../g"]);
        let Command::Update { sources, .. } = cli.command else {
            panic!("not update");
        };
        assert_eq!(sources, ["small"]);
    }

    #[test]
    fn grapes_and_wrath_can_be_read_from_directories_and_nothing_else_yet() {
        let given = ["grapes=../grapes".to_owned(), "wrath=.".to_owned()];
        assert_eq!(
            source_dirs(&given),
            Ok(SourceDirs {
                grapes: Some(PathBuf::from("../grapes")),
                wrath: Some(PathBuf::from(".")),
            })
        );
        assert_eq!(source_dirs(&[]), Ok(SourceDirs::default()));
        assert!(source_dirs(&["acme=.".to_owned()]).is_err());
        assert!(source_dirs(&["grapes".to_owned()]).is_err());
    }

    #[test]
    fn a_source_a_scenario_passes_on_names_its_directory_from_anywhere() {
        let here = std::env::current_dir().unwrap();
        assert_eq!(
            absolute_source("wrath=../w"),
            format!("wrath={}", here.join("../w").display())
        );
        assert_eq!(absolute_source("grapes=/g"), "grapes=/g");
        assert_eq!(absolute_source("grapes"), "grapes");
    }

    #[test]
    fn a_binary_in_the_store_finds_its_files_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("store/abc");
        fs::create_dir_all(package.join("bin")).unwrap();
        fs::create_dir_all(package.join("share/wrath")).unwrap();
        assert_eq!(
            files_beside(&package.join("bin/wrath")),
            Some(package.join("share/wrath"))
        );
    }

    #[test]
    fn a_binary_built_in_a_checkout_finds_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("wrath");
        fs::create_dir_all(checkout.join("target/release")).unwrap();
        fs::create_dir_all(checkout.join("crates/cli")).unwrap();
        assert_eq!(
            files_beside(&checkout.join("target/release/wrath")),
            Some(checkout)
        );
    }

    #[test]
    fn an_error_ends_its_line() {
        assert_eq!(ending_a_line("no modules"), "no modules\n");
        assert_eq!(ending_a_line("two\nlines\n"), "two\nlines\n");
    }
}
