//! `wrath cluster`, run on a person's own machine: making clusters of machines that are running,
//! and changing which are in one. What a machine runs is its configuration's. This only has the
//! machines' own commands make the cluster between them: the one that joins asks, a control plane
//! answers, and this carries both. It reaches them as `wrath --host` does, so nothing here needs
//! more than SSH.

use std::collections::BTreeMap;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::Parser;
use serde::Deserialize;
use wrath_whole as whole;

use crate::machine::{self, Machine};

#[derive(Parser)]
#[command(name = "wrath cluster", bin_name = "wrath cluster")]
struct Cli {
    #[command(subcommand)]
    command: ClusterCommand,
}

#[derive(clap::Subcommand)]
enum ClusterCommand {
    /// Make a cluster of machines that are in none: those whose configuration makes them control
    /// planes first, and then the workers
    Create {
        /// The cluster's name
        name: String,
        /// The machines, each reached through starmole or `ssh MACHINE`
        #[arg(required = true)]
        machines: Vec<String>,
        /// Who keeps a copy of the cluster's keys, which a snapshot is no good without: an age or
        /// SSH public key, or a file with one, such as `~/.ssh/id_ed25519.pub`
        #[arg(long, value_name = "KEY", required = true)]
        keys_for: Vec<String>,
        /// Where to write that copy [default: NAME-keys.age here]
        #[arg(long, value_name = "FILE")]
        keys_to: Option<PathBuf>,
        /// Go ahead without asking
        #[arg(short, long)]
        yes: bool,
    },
    /// Let machines into a cluster
    Add {
        /// The cluster's name
        name: String,
        /// The machines, each reached through starmole or `ssh MACHINE`
        #[arg(required = true)]
        machines: Vec<String>,
        #[command(flatten)]
        at: At,
        /// Take over the name of a machine that had it before, such as a broken one's
        #[arg(long)]
        replace: bool,
        /// Go ahead without asking
        #[arg(short, long)]
        yes: bool,
    },
    /// Take machines out of a cluster, once their pods have moved
    Remove {
        /// The cluster's name
        name: String,
        /// The machines
        #[arg(required = true)]
        machines: Vec<String>,
        #[command(flatten)]
        at: At,
        /// The machines won't be back, so don't ask them; they're named as the cluster knows them
        #[arg(long)]
        gone: bool,
        /// Go ahead without asking
        #[arg(short, long)]
        yes: bool,
    },
    /// Show a cluster's machines, and what isn't well
    Status {
        /// The cluster's name
        name: String,
        #[command(flatten)]
        at: At,
    },
    /// Set kubectl up to use a cluster as you: it has wrath ask a control plane for a certificate
    /// with your names that works for 15 minutes, whenever it needs one
    Login {
        /// The cluster's name
        name: String,
        #[command(flatten)]
        at: At,
    },
    /// Print a certificate for you, as kubectl asks for after `login`
    #[command(hide = true)]
    Credential {
        name: String,
        #[command(flatten)]
        at: At,
    },
    /// Print an admin's kubeconfig that works for 12 hours, for where wrath isn't
    Kubeconfig {
        /// The cluster's name
        name: String,
        #[command(flatten)]
        at: At,
        /// How many hours it works, up to a week
        #[arg(long)]
        hours: Option<u16>,
    },
}

/// Where to find a cluster.
#[derive(clap::Args)]
struct At {
    /// One of the cluster's control planes [default: those this user reached last, or that
    /// starmole knows]
    #[arg(long, value_name = "MACHINE")]
    at: Option<String>,
}

const CONTROL_PLANE: &str = "control-plane";

/// What a machine that wants to join prints of itself, inside its request.
#[derive(Debug, Deserialize)]
struct Asks {
    name: String,
    part: String,
    address: String,
    runs: String,
}

/// What a machine says it's in.
#[derive(Debug, Deserialize)]
struct Membership {
    cluster: Option<String>,
    name: Option<String>,
    part: String,
    #[serde(default)]
    control_planes: BTreeMap<String, String>,
    server: Option<String>,
    ca: Option<String>,
}

/// A machine that asked to join.
struct Joining {
    remote: Machine,
    request: String,
    asks: Asks,
}

impl Joining {
    fn new(machine: &str) -> Result<Self, String> {
        let remote = Machine::new(machine)?;
        let request = remote.kube(&["request"])?.trim().to_owned();
        let asks = read_request(&request).ok_or_else(|| {
            format!("{machine} answered with something that isn't a request to join")
        })?;
        Ok(Self {
            remote,
            request,
            asks,
        })
    }

    fn controls(&self) -> bool {
        self.asks.part == CONTROL_PLANE
    }

    /// Has `by`, a control plane, let this machine in, and this machine join.
    fn join(&self, by: &Machine, replace: bool) -> Result<(), String> {
        let admit = if self.controls() {
            "admit-control-plane"
        } else {
            "admit"
        };
        let mut words = vec![admit];
        words.extend(replace.then_some("--replace"));
        words.push(&self.request);
        let answer = by.kube(&words)?;
        let said = self.remote.kube(&["join", answer.trim()])?;
        eprint!("{said}");
        Ok(())
    }
}

/// Runs `wrath cluster`, as `args` say, `wrath` among the first.
pub fn main(args: impl Iterator<Item = String>) -> ExitCode {
    match run(Cli::parse_from(args).command) {
        Ok(code) => code,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: ClusterCommand) -> Result<ExitCode, String> {
    match command {
        ClusterCommand::Create {
            name,
            machines,
            keys_for,
            keys_to,
            yes,
        } => {
            let copy = keys_to.unwrap_or_else(|| PathBuf::from(format!("{name}-keys.age")));
            create(&name, &machines, &keys_for, &copy, yes)
        }
        ClusterCommand::Add {
            name,
            machines,
            at,
            replace,
            yes,
        } => add(&name, &machines, &at, replace, yes),
        ClusterCommand::Remove {
            name,
            machines,
            at,
            gone,
            yes,
        } => remove(&name, &machines, &at, gone, yes),
        ClusterCommand::Status { name, at } => {
            let by = find(&name, &at, &[])?;
            by.show(&["status"])?;
            println!();
            by.show(&["health"])?;
            Ok(ExitCode::SUCCESS)
        }
        ClusterCommand::Login { name, at } => login(&name, &at),
        ClusterCommand::Credential { name, at } => {
            println!("{}", credential(&name, &at)?.trim_end());
            Ok(ExitCode::SUCCESS)
        }
        ClusterCommand::Kubeconfig { name, at, hours } => {
            let by = find(&name, &at, &[])?;
            let hours = hours.map(|hours| hours.to_string());
            let mut asked = vec!["kubeconfig"];
            asked.extend(hours.iter().flat_map(|hours| ["--hours", hours]));
            print!("{}", by.kube(&asked)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn create(
    name: &str,
    machines: &[String],
    keys_for: &[String],
    copy: &Path,
    yes: bool,
) -> Result<ExitCode, String> {
    let people = keys_for
        .iter()
        .map(|key| public_key(key))
        .collect::<Result<Vec<_>, _>>()?;
    if copy.exists() {
        return Err(format!(
            "{} is there already, and may be another cluster's keys; `--keys-to` names another file",
            copy.display()
        ));
    }
    let joining = asked(machines)?;
    let controls = joining.iter().filter(|machine| machine.controls()).count();
    let Some(first) = joining.iter().find(|machine| machine.controls()) else {
        return Err(
            "none of these can be a control plane; its configuration says so with \
             `services.kubernetes.control_plane = true`"
                .into(),
        );
    };
    eprintln!("{name} will have:");
    show(&joining);
    if controls == 2 {
        eprintln!("  with two control planes, losing either one stops it; one or three do better");
    }
    eprintln!("a copy of its keys goes to {}", copy.display());
    if !confirmed(yes, &format!("make {name}?"))? {
        return Ok(ExitCode::FAILURE);
    }

    // Opened first, so there's nowhere for the keys to be lost once they're made.
    let mut file =
        whole::draft::create_private(copy).map_err(|e| format!("{}: {e}", copy.display()))?;
    let mut asked = vec!["create", name];
    asked.extend(people.iter().flat_map(|key| ["--keys-for", key]));
    let saved = first.remote.kube(&asked).and_then(|keys| {
        file.write_all(keys.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| {
                format!(
                    "{}: {e}; `wrath --host {} kube leave --erase` takes back what was made",
                    copy.display(),
                    first.remote.name()
                )
            })
    });
    if let Err(why) = saved {
        let _ = fs::remove_file(copy);
        return Err(why);
    }
    remember(name, &[&first.remote]);
    first.remote.show(&["bootstrap"]).map_err(|why| {
        format!(
            "{why}; `wrath --host {} kube bootstrap` tries again",
            first.remote.name()
        )
    })?;
    let rest: Vec<&Joining> = in_order(&joining)
        .into_iter()
        .filter(|machine| !std::ptr::eq(*machine, first))
        .collect();
    join_all(name, &rest, &first.remote, false)?;
    let planes = joining.iter().filter(|machine| machine.controls());
    remember(name, &planes.map(|plane| &plane.remote).collect::<Vec<_>>());
    eprintln!(
        "{name} is up. Keep {} somewhere safe, with whoever can decrypt it: with a snapshot, it \
         brings {name} back when every control plane is gone",
        copy.display()
    );
    eprintln!("`wrath cluster kubeconfig {name}` prints what kubectl needs");
    Ok(ExitCode::SUCCESS)
}

fn add(
    name: &str,
    machines: &[String],
    at: &At,
    replace: bool,
    yes: bool,
) -> Result<ExitCode, String> {
    let by = find(name, at, machines)?;
    let joining = asked(machines)?;
    eprintln!("{name} gets:");
    show(&joining);
    if !confirmed(yes, "let them in?")? {
        return Ok(ExitCode::FAILURE);
    }
    join_all(name, &in_order(&joining), &by, replace)?;
    let controls = joining.iter().filter(|machine| machine.controls());
    let planes: Vec<&Machine> = std::iter::once(&by)
        .chain(controls.map(|machine| &machine.remote))
        .collect();
    remember(name, &planes);
    Ok(ExitCode::SUCCESS)
}

/// Has each of `machines` join in turn, as etcd takes one control plane at a time.
fn join_all(name: &str, machines: &[&Joining], by: &Machine, replace: bool) -> Result<(), String> {
    for (done, machine) in machines.iter().enumerate() {
        machine.join(by, replace).map_err(|why| {
            let left: Vec<&str> = machines[done..]
                .iter()
                .map(|machine| machine.remote.name())
                .collect();
            format!(
                "{why}\n  {name} goes on without it; `wrath cluster add {name} {}` tries again",
                left.join(" ")
            )
        })?;
    }
    Ok(())
}

fn remove(
    name: &str,
    machines: &[String],
    at: &At,
    gone: bool,
    yes: bool,
) -> Result<ExitCode, String> {
    let by = find(name, at, machines)?;
    let listed = machines.join(", ");
    let question = if gone {
        format!("take {listed} out of {name} for good?")
    } else {
        format!("move pods off {listed} and take it out of {name}?")
    };
    if !confirmed(yes, &question)? {
        return Ok(ExitCode::FAILURE);
    }
    for machine in machines {
        let known_as = if gone {
            machine.clone()
        } else {
            let remote = Machine::new(machine)?;
            let member = membership(&remote)?;
            let known_as = match (member.cluster, member.name) {
                (Some(cluster), Some(known_as)) if cluster == name => known_as,
                (Some(cluster), _) => return Err(format!("{machine} is in {cluster}")),
                (None, _) => {
                    return Err(format!(
                        "{machine} is in no cluster; if {name} still lists it, `--gone` takes it out"
                    ));
                }
            };
            eprint!("{}", remote.kube(&["leave"])?);
            known_as
        };
        by.kube(&["forget", &known_as])?;
        eprintln!("{name} no longer has {known_as}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Adds the cluster to this user's kubeconfig, through kubectl, which knows where that is and what
/// else is in it.
fn login(name: &str, at: &At) -> Result<ExitCode, String> {
    let by = find(name, at, &[])?;
    remember(name, &[&by]);
    let member = membership(&by)?;
    let (Some(server), Some(ca)) = (member.server, member.ca) else {
        return Err(format!("{} doesn't say where {name}'s API is", by.name()));
    };
    let _ = fs::remove_file(kept_credential(name)?);
    credential(name, at)?;
    let authority = tempfile::NamedTempFile::new().map_err(|e| format!("a file: {e}"))?;
    whole::draft::write(authority.path(), ca).map_err(|e| format!("the cluster's CA: {e}"))?;
    // By its name where that leads here, as a path into the store goes with its generation.
    let wrath = match std::env::var_os("WRATH") {
        Some(wrath) if !on_path("wrath") => wrath.to_string_lossy().into_owned(),
        _ => "wrath".to_owned(),
    };
    let authority = format!("--certificate-authority={}", authority.path().display());
    let mut set_user = vec![
        format!("--exec-command={wrath}"),
        "--exec-api-version=client.authentication.k8s.io/v1".into(),
        "--exec-interactive-mode=IfAvailable".into(),
    ];
    let mut args = vec!["cluster", "credential", name];
    args.extend(at.at.iter().flat_map(|machine| ["--at", machine]));
    set_user.extend(args.iter().map(|arg| format!("--exec-arg={arg}")));
    let set_user: Vec<&str> = set_user.iter().map(String::as_str).collect();
    let server = format!("--server={server}");
    kubectl_config(&[
        "set-cluster",
        name,
        &server,
        &authority,
        "--embed-certs=true",
    ])?;
    kubectl_config(&[&["set-credentials", name], &set_user[..]].concat())?;
    let cluster = format!("--cluster={name}");
    kubectl_config(&["set-context", name, &cluster, &format!("--user={name}")])?;
    kubectl_config(&["use-context", name])?;
    eprintln!("kubectl now uses {name}, as you");
    Ok(ExitCode::SUCCESS)
}

fn kubectl_config(args: &[&str]) -> Result<(), String> {
    let ran = Command::new("kubectl").arg("config").args(args).output();
    let ran = ran.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "kubectl isn't installed here".to_owned(),
        _ => format!("kubectl: {e}"),
    })?;
    if ran.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&ran.stderr);
    Err(format!("`kubectl config {}`: {}", args[0], said.trim()))
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// What kubectl signs in to the cluster with: the one it got last, for as long as that works, or
/// a new one from any control plane that answers.
fn credential(name: &str, at: &At) -> Result<String, String> {
    let file = kept_credential(name)?;
    if fresh(&file)
        && let Ok(kept) = fs::read_to_string(&file)
    {
        return Ok(kept);
    }
    let made = find(name, at, &[])?.kube(&["credential"])?;
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    whole::replace(&file, &made, 0o600).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(made)
}

/// Whether the credential in `file` was made so lately that it still works: they do for 15 minutes.
/// Going by the file's age, it doesn't matter whether the clocks here and there agree.
fn fresh(file: &Path) -> bool {
    let made = fs::metadata(file).and_then(|file| file.modified()).ok();
    made.and_then(|made| made.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(600))
}

/// Where a cluster's credential is kept for its few minutes: in memory, for this user alone.
fn kept_credential(name: &str) -> Result<PathBuf, String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("wrath"))
        .or_else(|| Some(state_home()?.join("wrath")))
        .ok_or("neither XDG_RUNTIME_DIR nor HOME is set, to keep a certificate in")?;
    if name.is_empty() || name.contains(['/', '.']) {
        return Err(format!("`{name}` isn't a cluster's name"));
    }
    Ok(dir.join(format!("cluster-{name}.json")))
}

/// Each of `machines`, asked what it is and for its request.
fn asked(machines: &[String]) -> Result<Vec<Joining>, String> {
    let joining = machines
        .iter()
        .map(|machine| Joining::new(machine))
        .collect::<Result<Vec<_>, _>>()?;
    for (at, machine) in joining.iter().enumerate() {
        let same = |other: &&Joining| other.asks.name == machine.asks.name;
        if let Some(other) = joining[..at].iter().find(same) {
            return Err(format!(
                "{} and {} both say they're called `{}`",
                other.remote.name(),
                machine.remote.name(),
                machine.asks.name
            ));
        }
    }
    Ok(joining)
}

/// Control planes before workers, which have more of them to reach then.
fn in_order(joining: &[Joining]) -> Vec<&Joining> {
    let (controls, workers): (Vec<_>, Vec<_>) =
        joining.iter().partition(|machine| machine.controls());
    controls.into_iter().chain(workers).collect()
}

fn show(joining: &[Joining]) {
    let width = joining
        .iter()
        .map(|machine| machine.asks.name.len())
        .max()
        .unwrap_or(0);
    for machine in in_order(joining) {
        let asks = &machine.asks;
        let part = asks.part.replace('-', " ");
        eprintln!(
            "  {:width$}  {part:13}  {}  Kubernetes {}",
            asks.name, asks.address, asks.runs
        );
    }
}

/// A control plane of the cluster `name` that answers and isn't one of `but`: the one given, or
/// else the first of those remembered and those starmole knows.
fn find(name: &str, at: &At, but: &[String]) -> Result<Machine, String> {
    if let Some(machine) = &at.at {
        let remote = Machine::new(machine)?;
        return match plane_of(name, &remote)? {
            None => Ok(remote),
            Some(why) => Err(why),
        };
    }
    let mut known = remembered(name);
    known.retain(|machine| !but.contains(machine));
    for machine in &known {
        match Machine::new(machine).and_then(|remote| Ok((plane_of(name, &remote)?, remote))) {
            Ok((None, remote)) => return Ok(remote),
            Ok((Some(_), _)) => {}
            Err(why) => eprintln!("{why}"),
        }
    }
    // Most machines of a network have nothing to do with it, so nothing is said of those.
    for peer in machine::starmole_peers() {
        if known.contains(&peer) || but.contains(&peer) || !machine::offers_agent(&peer) {
            continue;
        }
        let quiet = Machine::quietly(&peer);
        if quiet.is_ok_and(|remote| matches!(plane_of(name, &remote), Ok(None))) {
            return Machine::new(&peer);
        }
    }
    Err(format!(
        "no control plane of {name} answers that this machine knows of; `--at MACHINE` names one"
    ))
}

/// Why `remote` isn't a control plane of the cluster `name`, when it isn't.
fn plane_of(name: &str, remote: &Machine) -> Result<Option<String>, String> {
    let member = membership(remote)?;
    let machine = remote.name();
    Ok(match member.cluster {
        None => Some(format!("{machine} is in no cluster")),
        Some(cluster) if cluster != name => Some(format!("{machine} is in {cluster}")),
        Some(_) if member.part != CONTROL_PLANE => {
            let planes: Vec<&str> = member.control_planes.keys().map(String::as_str).collect();
            Some(format!(
                "{machine} is a worker in {name}, whose control planes are {}",
                planes.join(", ")
            ))
        }
        Some(_) => None,
    })
}

fn membership(remote: &Machine) -> Result<Membership, String> {
    let said = remote.kube(&["membership"])?;
    serde_json::from_str(&said).map_err(|e| format!("{}: what it's in: {e}", remote.name()))
}

/// What `kube request` printed says of the machine. The control plane is who checks it.
fn read_request(request: &str) -> Option<Asks> {
    let sent: serde_json::Value = serde_json::from_slice(&BASE64.decode(request).ok()?).ok()?;
    serde_json::from_str(sent["request"].as_str()?).ok()
}

/// The public key `given` is, or the one in the file it names.
fn public_key(given: &str) -> Result<String, String> {
    let is_key = |text: &str| text.starts_with("age1") || text.starts_with("ssh-");
    if is_key(given) {
        return Ok(given.to_owned());
    }
    let text = fs::read_to_string(given).map_err(|e| format!("{given}: {e}"))?;
    let key = text.lines().map(str::trim).find(|line| is_key(line));
    key.map(str::to_owned)
        .ok_or_else(|| format!("{given} has no age or SSH public key"))
}

/// Where this user's state is kept, as XDG says.
fn state_home() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
}

/// Whether to go ahead: yes with `-y`, else the person at the terminal says, with one key. Without
/// a terminal there's nobody to ask, so it's an error instead of a guess.
fn confirmed(yes: bool, question: &str) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "nobody to answer `{question}`; pass -y to go ahead without asking"
        ));
    }
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let yes = key().map_err(|e| format!("reading the answer: {e}"))?;
    eprintln!("{}", if yes { "yes" } else { "no" });
    Ok(yes)
}

/// Whether the one key pressed at the terminal is y, without waiting for enter. Keys pressed
/// before the question was shown are dropped, so they can't answer it. Ctrl-C answers no, and the
/// terminal is put back as it was either way.
fn key() -> std::io::Result<bool> {
    use rustix::termios::{LocalModes, OptionalActions, QueueSelector, SpecialCodeIndex};
    use rustix::termios::{tcflush, tcgetattr, tcsetattr};
    let stdin = std::io::stdin();
    let shown = tcgetattr(&stdin)?;
    let mut one_key = shown.clone();
    one_key
        .local_modes
        .remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG);
    one_key.special_codes[SpecialCodeIndex::VMIN] = 1;
    one_key.special_codes[SpecialCodeIndex::VTIME] = 0;
    let _ = tcflush(&stdin, QueueSelector::IFlush);
    tcsetattr(&stdin, OptionalActions::Now, &one_key)?;
    let mut byte = [0u8];
    let read = stdin.lock().read(&mut byte);
    let _ = tcsetattr(&stdin, OptionalActions::Now, &shown);
    Ok(read? == 1 && matches!(byte[0], b'y' | b'Y'))
}

/// Where the control planes someone reached are kept, by cluster. It only says where to ask
/// first: what's true is what the machine then answers.
fn memory() -> Option<PathBuf> {
    Some(state_home()?.join("wrath/clusters.json"))
}

fn all_remembered() -> BTreeMap<String, Vec<String>> {
    memory()
        .and_then(|file| fs::read(file).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn remembered(name: &str) -> Vec<String> {
    all_remembered().remove(name).unwrap_or_default()
}

/// Remembers `planes` first among the cluster's. Not being able to only means asking again.
fn remember(name: &str, planes: &[&Machine]) {
    let Some(file) = memory() else { return };
    let mut all = all_remembered();
    let known = all.entry(name.to_owned()).or_default();
    let mut now: Vec<String> = planes.iter().map(|plane| plane.name().to_owned()).collect();
    now.extend(
        known
            .drain(..)
            .filter(|old| !planes.iter().any(|plane| plane.name() == old)),
    );
    *known = now;
    let Ok(text) = serde_json::to_vec_pretty(&all) else {
        return;
    };
    let _ = file.parent().map(fs::create_dir_all);
    let _ = whole::write(&file, text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_says_what_its_machine_is() {
        // {"request":"{\"name\":\"w1\",\"part\":\"worker\",...}","signature":"s"}
        let request = "eyJyZXF1ZXN0Ijoie1wibmFtZVwiOlwidzFcIixcInBhcnRcIjpcIndvcmtlclwiLFwiYWRkcm\
                       Vzc1wiOlwiMTAuMC4wLjlcIixcInJ1bnNcIjpcIjEuMzdcIn0iLCJzaWduYXR1cmUiOiJzIn0=";
        let asks = read_request(request).unwrap();
        assert_eq!(
            (&*asks.name, &*asks.part, &*asks.address, &*asks.runs),
            ("w1", "worker", "10.0.0.9", "1.37")
        );
        assert!(read_request("not a request").is_none());
        assert!(read_request("e30=").is_none());
    }

    #[test]
    fn a_credential_is_kept_for_ten_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kept");
        assert!(!fresh(&file));
        fs::write(&file, "{}").unwrap();
        assert!(fresh(&file));
        let old = std::time::SystemTime::now() - Duration::from_secs(601);
        let opened = fs::File::options().write(true).open(&file).unwrap();
        opened.set_modified(old).unwrap();
        assert!(!fresh(&file));
    }

    #[test]
    fn a_public_key_is_given_or_read_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("id.pub");
        fs::write(&file, "# mine\nssh-ed25519 AAAA ann@desk\n").unwrap();
        assert_eq!(public_key("age1abc").unwrap(), "age1abc");
        assert_eq!(
            public_key(file.to_str().unwrap()).unwrap(),
            "ssh-ed25519 AAAA ann@desk"
        );
        fs::write(&file, "nothing\n").unwrap();
        assert!(public_key(file.to_str().unwrap()).is_err());
    }
}
