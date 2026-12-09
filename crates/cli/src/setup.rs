//! `wrath setup` (0053): what a Linux machine without a wrath system needs for homes of their
//! own: the store at `/wrath/store`, wrath at `/wrath/bin/wrath`, the agent on the socket people
//! reach, and the home's programs on `PATH`. What it writes is listed in [`MADE`], so
//! `--remove` takes away exactly that and leaves the store.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::{Value, json};

/// Where setup installs wrath, which the agent runs where there's no running system.
pub const WRATH: &str = "/wrath/bin/wrath";
/// What setup made, by path under the machine's root, for `--remove`.
const MADE: &str = "etc/wrath/setup.json";
/// Who may use the agent, and the caches `provide` fetches from where there's no running system.
pub const AGENT_FILE: &str = "etc/wrath/agent.json";
const SOCKET: &str = "etc/systemd/system/wrath-agent-local.socket";
const SERVICE: &str = "etc/systemd/system/wrath-agent-local@.service";
const PROFILE: &str = "etc/profile.d/wrath.sh";
const ENVIRONMENT: &str = "etc/environment.d/60-wrath.conf";
/// The home's programs, from its generation in use.
const HOME_BIN: &str = ".local/state/wrath/home/current/bin";

/// How to set the machine up.
pub struct Setup {
    /// The program to install as wrath, which must be in the store.
    pub wrath: PathBuf,
    /// The people who may ask the agent for packages and to store their homes.
    pub people: Vec<String>,
    /// The caches `provide` fetches from, as `--cache`, with the keys trusted, as `--cache-key`.
    pub caches: Vec<String>,
    pub keys: Vec<String>,
    /// The owner the store is given instead of running an agent, as `uid:gid`, for one person.
    pub single_user: Option<(u32, u32)>,
    /// The grapes bare names such as `jq` come from, as its URL and commit.
    pub grapes: (String, String),
}

/// `wrath setup`: sets up the machine at `root`, `/` but in tests, and says what it did.
pub fn install(root: &Path, setup: &Setup) -> Result<Vec<String>, String> {
    if root.join("run/system").exists() {
        return Err(
            "this machine runs a wrath system, whose configuration sets up the agent and PATH"
                .into(),
        );
    }
    if !setup.wrath.starts_with(wrath_build::store::STORE_DIR) {
        return Err(format!(
            "{} isn't in {}; setup installs a wrath from the store, which a release unpacks there",
            setup.wrath.display(),
            wrath_build::store::STORE_DIR
        ));
    }
    let mut made = Vec::new();
    let mut said = Vec::new();
    let store = root.join("wrath/store");
    let work = root.join("wrath/work");
    for dir in [&store, &work] {
        fs::create_dir_all(dir).map_err(|e| at(dir, e))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).map_err(|e| at(dir, e))?;
    }
    // The agent's store is root's alone, whoever put what was there before setup in it.
    let root_runs = rustix::process::geteuid().is_root().then_some((0, 0));
    if setup.single_user.is_none()
        && let Some((uid, _)) = root_runs
    {
        others_entries(&store, uid)?;
    }
    if let Some((uid, gid)) = setup.single_user.or(root_runs) {
        std::os::unix::fs::chown(&store, Some(uid), Some(gid)).map_err(|e| at(&store, e))?;
    }
    if let Some((uid, _)) = setup.single_user {
        said.push(format!("the store is uid {uid}'s, with no agent"));
    }
    replace_link(wrath_build::store::STORE_DIR, &work.join("store"))?;
    replace_link(&setup.wrath, &root.join(WRATH.trim_start_matches('/')))?;
    made.push(WRATH.trim_start_matches('/').to_owned());
    said.push(format!("wrath at {WRATH}"));
    if setup.single_user.is_none() {
        let rules: Vec<Value> = setup
            .people
            .iter()
            .map(|name| {
                json!({"from": format!("local:{name}"), "verbs": ["hello", "provide", "store"]})
            })
            .collect();
        let agent = json!({
            "allow": rules,
            "provide": {"build": "yes"},
            "caches": setup.caches,
            "keys": setup.keys,
        });
        write(root, AGENT_FILE, &format!("{agent:#}\n"), &mut made)?;
        write(root, SOCKET, socket(), &mut made)?;
        write(root, SERVICE, &service(), &mut made)?;
        said.push(format!("the agent, for {}", setup.people.join(", ")));
    }
    write(
        root,
        PROFILE,
        &format!(
            "# wrath, and the programs of your own home before the system's.\n\
             case \":$PATH:\" in *\":/wrath/bin:\"*) ;; \
             *) export PATH=\"/wrath/bin:$PATH\" ;; esac\n\
             case \":$PATH:\" in *\":$HOME/{HOME_BIN}:\"*) ;; \
             *) export PATH=\"$HOME/{HOME_BIN}:$PATH\" ;; esac\n"
        ),
        &mut made,
    )?;
    write(
        root,
        ENVIRONMENT,
        &format!("PATH=${{HOME}}/{HOME_BIN}:/wrath/bin:${{PATH}}\n"),
        &mut made,
    )?;
    said.push("your home's programs on PATH from your next login".to_owned());
    let (url, rev) = &setup.grapes;
    said.push(format!("packages named alone from {url} at {}", short(rev)));
    let record = json!({ "made": made, "grapes": {"url": url, "rev": rev} });
    write(root, MADE, &format!("{record:#}\n"), &mut Vec::new())?;
    Ok(said)
}

/// `wrath setup --remove`: takes away what setup made at `root`, but the store and what's in it.
pub fn remove(root: &Path) -> Result<Vec<String>, String> {
    let record = root.join(MADE);
    let text = fs::read_to_string(&record)
        .map_err(|_| "wrath setup hasn't set this machine up, so there's nothing to remove")?;
    let made: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", record.display()))?;
    let mut said = Vec::new();
    for path in made["made"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        // Only what setup itself writes, whatever the record says.
        if !known(path) {
            continue;
        }
        let file = root.join(path);
        match fs::remove_file(&file) {
            Ok(()) => said.push(format!("removed /{path}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(at(&file, e)),
        }
    }
    fs::remove_file(&record).map_err(|e| at(&record, e))?;
    // The directories setup made for those files, when nothing else is in them now.
    for dir in ["wrath/bin", "etc/wrath"] {
        let _ = fs::remove_dir(root.join(dir));
    }
    said.push(format!(
        "the store is left in {}",
        wrath_build::store::STORE_DIR
    ));
    Ok(said)
}

/// Whether setup writes `path`.
fn known(path: &str) -> bool {
    [
        WRATH.trim_start_matches('/'),
        AGENT_FILE,
        SOCKET,
        SERVICE,
        PROFILE,
        ENVIRONMENT,
    ]
    .contains(&path)
}

const SOCKET_UNIT: &str = "wrath-agent-local.socket";

fn systemctl(args: &[&str]) -> Result<(), String> {
    let status = Command::new("systemctl")
        .args(args)
        .status()
        .map_err(|e| format!("cannot run systemctl: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`systemctl {}` failed", args.join(" ")))
    }
}

/// `wrath setup` from the command line: as root, for whoever ran sudo and anyone `allow` names.
pub fn run(
    remove: bool,
    single_user: bool,
    allow: &[String],
    grapes: Option<&str>,
    caches: &[String],
    keys: &[String],
) -> Result<ExitCode, String> {
    if !rustix::process::geteuid().is_root() {
        return Err("setup changes the machine; run it with sudo".into());
    }
    let root = Path::new("/");
    if remove {
        let had_agent = root.join(SOCKET).exists();
        if had_agent {
            // Stopped already is fine.
            let _ = systemctl(&["disable", "--now", SOCKET_UNIT]);
        }
        for line in self::remove(root)? {
            println!("{line}");
        }
        if had_agent {
            systemctl(&["daemon-reload"])?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let invoker = std::env::var("SUDO_USER")
        .ok()
        .filter(|user| user != "root");
    let mut people: Vec<String> = invoker.into_iter().chain(allow.iter().cloned()).collect();
    people.dedup();
    if people.is_empty() && !single_user {
        return Err(
            "nobody to set up for; run it with sudo as yourself, or name people with --allow"
                .into(),
        );
    }
    let owner = |name: &str| std::env::var(name).ok().and_then(|id| id.parse().ok());
    let single_user = if single_user {
        Some(
            owner("SUDO_UID")
                .zip(owner("SUDO_GID"))
                .ok_or("--single-user gives the store to whoever ran sudo, and sudo didn't say")?,
        )
    } else {
        None
    };
    let wrath = std::env::current_exe().map_err(|e| format!("where wrath is: {e}"))?;
    let setup = Setup {
        wrath,
        people,
        caches: caches.to_vec(),
        keys: keys.to_vec(),
        single_user,
        grapes: grapes_to_pin(root, grapes)?,
    };
    let said = install(root, &setup)?;
    if setup.single_user.is_none() {
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--now", SOCKET_UNIT])?;
    }
    for line in said {
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

/// The grapes `wrath setup` pinned at `root`, as its URL and commit: where bare names such as
/// `jq` come from on a machine without a wrath system.
pub fn machine_grapes(root: &Path) -> Option<(String, String)> {
    let record: Value = serde_json::from_str(&fs::read_to_string(root.join(MADE)).ok()?).ok()?;
    let field = |name: &str| record["grapes"][name].as_str().map(str::to_owned);
    field("url").zip(field("rev"))
}

/// The grapes to pin: `given` as `URL` or `URL/COMMIT`, or else the one pinned already, or else
/// the newest grapes. A URL without a commit is pinned at its newest.
fn grapes_to_pin(root: &Path, given: Option<&str>) -> Result<(String, String), String> {
    if let Some((url, rev)) = given.and_then(|given| given.rsplit_once('/'))
        && rev.len() == 40
        && rev.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Ok((url.to_owned(), rev.to_owned()));
    }
    if given.is_none()
        && let Some(pinned) = machine_grapes(root)
    {
        return Ok(pinned);
    }
    let url = given.unwrap_or(wrath_eval::GRAPES_URL);
    let (source, _) = crate::trees::follow(url)?;
    let rev = source
        .rev
        .ok_or_else(|| format!("{url} has no commit to pin; give one as `{url}/COMMIT`"))?;
    Ok((url.to_owned(), rev))
}

fn short(rev: &str) -> &str {
    &rev[..rev.len().min(7)]
}

/// The caches and keys `wrath setup` gave the agent at `root`, for `provide` where there's no
/// running system.
pub fn agent_caches(root: &Path) -> (Vec<String>, Vec<String>) {
    let text = fs::read_to_string(root.join(AGENT_FILE)).unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or_default();
    let strings = |key: &str| -> Vec<String> {
        let items = value[key].as_array().into_iter().flatten();
        items.filter_map(Value::as_str).map(str::to_owned).collect()
    };
    (strings("caches"), strings("keys"))
}

fn socket() -> &'static str {
    "[Unit]\nDescription=wrath agent (local)\n\n\
     [Socket]\nListenStream=/run/wrath-agent-local.sock\n\
     Accept=yes\nSocketMode=0666\nMaxConnections=16\n\n[Install]\nWantedBy=sockets.target\n"
}

fn service() -> String {
    format!(
        "[Unit]\nDescription=wrath agent for a caller (local)\n\n[Service]\n\
         ExecStart={WRATH} agent --front local\nStandardInput=socket\nStandardOutput=socket\n\
         StandardError=journal\nNice=10\nCPUWeight=20\nIOWeight=20\n"
    )
}

/// Writes `text` to `path` under `root`, readable by everyone, and lists it in `made`.
fn write(root: &Path, path: &str, text: &str, made: &mut Vec<String>) -> Result<(), String> {
    let file = root.join(path);
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| at(dir, e))?;
    }
    fs::write(&file, text).map_err(|e| at(&file, e))?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).map_err(|e| at(&file, e))?;
    made.push(path.to_owned());
    Ok(())
}

fn replace_link(target: impl AsRef<Path>, link: &Path) -> Result<(), String> {
    if let Some(dir) = link.parent() {
        fs::create_dir_all(dir).map_err(|e| at(dir, e))?;
    }
    if fs::read_link(link).is_ok_and(|now| now == target.as_ref()) {
        return Ok(());
    }
    let partial = link.with_extension("new");
    let _ = fs::remove_file(&partial);
    symlink(target, &partial).map_err(|e| at(&partial, e))?;
    fs::rename(&partial, link).map_err(|e| at(link, e))
}

fn at(path: &Path, e: std::io::Error) -> String {
    format!("{}: {e}", path.display())
}

/// Refuses a store with entries `uid` doesn't own, as one set up with `--single-user` has:
/// whoever owns them can change them, and the agent would build on them and hand them out.
fn others_entries(store: &Path, uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let entries = fs::read_dir(store).map_err(|e| at(store, e))?;
    let others = entries
        .flatten()
        .filter(|entry| entry.metadata().is_ok_and(|meta| meta.uid() != uid))
        .count();
    if others == 0 {
        return Ok(());
    }
    let (entries, are) = if others == 1 {
        ("entry", "isn't")
    } else {
        ("entries", "aren't")
    };
    Err(format!(
        "{others} {entries} in {} {are} root's, as a store set up with `--single-user` has, and \
         the agent can't trust them\nhelp: move it aside, as `sudo mv /wrath/store \
         /wrath/store.old`, and run setup again; what's needed is fetched or built again",
        wrath_build::store::STORE_DIR
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(single_user: Option<(u32, u32)>) -> Setup {
        Setup {
            wrath: PathBuf::from("/wrath/store/abc-wrath-1/bin/wrath"),
            people: vec!["ada".to_owned()],
            caches: vec!["https://cache.example.org".to_owned()],
            keys: vec!["example-1:aa".to_owned()],
            single_user,
            grapes: ("github:acme/grapes".to_owned(), "a".repeat(40)),
        }
    }

    #[test]
    fn setup_installs_the_agent_and_path_and_remove_takes_them_away_but_the_store() {
        let root = tempfile::tempdir().unwrap();
        let said = install(root.path(), &setup(None)).unwrap();
        assert!(said.contains(&"the agent, for ada".to_owned()), "{said:?}");
        assert_eq!(
            fs::read_link(root.path().join("wrath/bin/wrath")).unwrap(),
            Path::new("/wrath/store/abc-wrath-1/bin/wrath")
        );
        assert_eq!(
            fs::read_link(root.path().join("wrath/work/store")).unwrap(),
            Path::new("/wrath/store")
        );
        let agent: Value =
            serde_json::from_str(&fs::read_to_string(root.path().join(AGENT_FILE)).unwrap())
                .unwrap();
        assert_eq!(agent["allow"][0]["from"], "local:ada");
        assert_eq!(
            agent["allow"][0]["verbs"],
            json!(["hello", "provide", "store"])
        );
        assert_eq!(
            agent_caches(root.path()),
            (
                vec!["https://cache.example.org".to_owned()],
                vec!["example-1:aa".to_owned()]
            )
        );
        let service = fs::read_to_string(root.path().join(SERVICE)).unwrap();
        assert!(service.contains("ExecStart=/wrath/bin/wrath agent --front local"));
        let profile = fs::read_to_string(root.path().join(PROFILE)).unwrap();
        assert!(profile.contains("$HOME/.local/state/wrath/home/current/bin"));
        assert!(profile.contains("export PATH=\"/wrath/bin:$PATH\""));
        // Again, as an upgrade, is fine.
        install(root.path(), &setup(None)).unwrap();

        fs::write(root.path().join("wrath/store/kept"), "").unwrap();
        let said = remove(root.path()).unwrap();
        assert!(
            said.contains(&"removed /etc/wrath/agent.json".to_owned()),
            "{said:?}"
        );
        for path in [
            WRATH.trim_start_matches('/'),
            AGENT_FILE,
            SOCKET,
            SERVICE,
            PROFILE,
            ENVIRONMENT,
            MADE,
        ] {
            assert!(!root.path().join(path).exists(), "{path}");
        }
        assert!(!root.path().join("etc/wrath").exists());
        assert!(root.path().join("wrath/store/kept").exists());
        assert!(
            remove(root.path())
                .unwrap_err()
                .contains("nothing to remove")
        );
    }

    #[test]
    fn the_agent_takes_no_store_with_entries_someone_else_owns() {
        use std::os::unix::fs::MetadataExt;
        let store = tempfile::tempdir().unwrap();
        let mine = fs::metadata(store.path()).unwrap().uid();
        assert!(others_entries(store.path(), mine).is_ok());
        fs::create_dir(store.path().join("0000-hello")).unwrap();
        assert!(others_entries(store.path(), mine).is_ok());
        let error = others_entries(store.path(), mine + 1).unwrap_err();
        assert!(
            error.contains("1 entry in /wrath/store isn't root's"),
            "{error}"
        );
        assert!(error.contains("sudo mv /wrath/store"), "{error}");
    }

    #[test]
    fn a_single_user_store_has_no_agent() {
        let root = tempfile::tempdir().unwrap();
        let me = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        install(root.path(), &setup(Some(me))).unwrap();
        assert!(!root.path().join(AGENT_FILE).exists());
        assert!(!root.path().join(SOCKET).exists());
        assert!(root.path().join(PROFILE).exists());
    }

    #[test]
    fn setup_is_for_machines_without_a_wrath_system_and_a_wrath_in_the_store() {
        let root = tempfile::tempdir().unwrap();
        let mut outside = setup(None);
        outside.wrath = PathBuf::from("/usr/local/bin/wrath");
        assert!(
            install(root.path(), &outside)
                .unwrap_err()
                .contains("isn't in /wrath/store")
        );
        fs::create_dir_all(root.path().join("run/system")).unwrap();
        assert!(
            install(root.path(), &setup(None))
                .unwrap_err()
                .contains("runs a wrath system")
        );
    }

    #[test]
    fn setup_pins_grapes_as_given_and_keeps_the_pin_when_given_none() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(machine_grapes(root.path()), None);
        let said = install(root.path(), &setup(None)).unwrap();
        let line = "packages named alone from github:acme/grapes at aaaaaaa".to_owned();
        assert!(said.contains(&line), "{said:?}");
        let pinned = ("github:acme/grapes".to_owned(), "a".repeat(40));
        assert_eq!(machine_grapes(root.path()), Some(pinned.clone()));
        assert_eq!(grapes_to_pin(root.path(), None), Ok(pinned));
        let given = format!("github:other/grapes/{}", "b".repeat(40));
        assert_eq!(
            grapes_to_pin(root.path(), Some(&given)),
            Ok(("github:other/grapes".to_owned(), "b".repeat(40)))
        );
    }
}
