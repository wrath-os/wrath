//! `wrath cache`: the keys that sign what goes into a binary cache, pushing builds to one, and
//! serving it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use wrath_build::cache::{Location, SigningKeyFile, TrustedKey};
use wrath_build::store::Lab;
use wrath_build::whole;
use wrath_eval::DeclaredCache;

#[derive(Debug, clap::Subcommand)]
pub enum CacheCommand {
    /// Make a key to sign builds with, and print the public key machines trust it by
    Key {
        /// The key's name, which a cache files what it signs under, such as `home-1`
        name: String,
        /// Where to keep the key, which only whoever pushes should be able to read; a key
        /// already there is kept, and its table printed again
        file: PathBuf,
        /// Where machines will fetch from, for the configuration this prints
        #[arg(long)]
        url: Option<String>,
    },
    /// Push everything built here to a cache, signed, that it doesn't have yet
    Push {
        /// The cache: a directory
        cache: String,
        /// The key to sign with, as `wrath cache key` made it
        #[arg(long)]
        key: PathBuf,
        /// Only what grapes builds today, as `build --all` would, and its seed; a cache's builder
        /// pushes this, leaving out older builds still kept here
        #[arg(long)]
        current: bool,
    },
    /// Remove from a cache what `push --current` wouldn't push now and wasn't pushed lately,
    /// keeping what those builds refer to
    Clean {
        /// The cache: a directory `wrath cache push` filled
        cache: PathBuf,
        /// Also keep what was pushed within this long, such as 30d
        #[arg(long, default_value = "30d", value_name = "DURATION")]
        newer_than: String,
        /// Remove it without asking first
        #[arg(short, long)]
        yes: bool,
    },
    /// Serve a cache in a directory over HTTP, for machines on the network to fetch from
    Serve {
        /// The cache: a directory `wrath cache push` filled
        cache: PathBuf,
        /// The address and port to listen on
        #[arg(long, default_value = "0.0.0.0:8080")]
        listen: String,
    },
}

/// `configured` is the model of a configuration `-C` named, whose builds `push --current` adds.
pub fn run(
    command: CacheCommand,
    work: &Path,
    configured: Option<&wrath_model::Model>,
) -> Result<ExitCode, String> {
    match command {
        CacheCommand::Key { name, file, url } => {
            if file.exists() {
                // Asked again, for the table it printed then, which holds nothing secret.
                let key = SigningKeyFile::read(&file)?;
                if key.name() != name {
                    return Err(format!(
                        "{} holds the key {}, so it can't be {name}",
                        file.display(),
                        key.name()
                    ));
                }
                eprintln!(
                    "{} has this key already; machines trust it with:\n",
                    file.display()
                );
                print!("{}", paste_ready(&name, url.as_deref(), &key.public()));
                return Ok(ExitCode::SUCCESS);
            }
            let key = SigningKeyFile::generate(&name)?;
            write_private(&file, &key.secret())?;
            eprintln!(
                "wrote the key to {}; only whoever pushes should be able to read it. A machine \
                 fetches what it signs with this in its configuration:\n",
                file.display()
            );
            print!("{}", paste_ready(&name, url.as_deref(), &key.public()));
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Push {
            cache,
            key,
            current,
        } => {
            let key = SigningKeyFile::read(&key)?;
            // The wrath the configuration pins, which machines on an older one fetch by its source.
            let (only, wrath) = if current {
                let (keys, wrath) = current_keys(work, configured)?;
                (Some(keys), wrath)
            } else {
                (None, None)
            };
            let cache = Location::parse(&cache);
            let withheld = wrath_build::graph::withheld(&crate::places::grapes()?)?;
            let pushed = wrath_build::cache::push_withholding(
                &Lab::new(work),
                &cache,
                &key,
                only.as_ref(),
                &withheld,
            )?;
            if let Some((source, (built, rules))) = &wrath
                && wrath_build::cache::push_wrath(&cache, &key, source, built, rules)?
            {
                println!("the cache says which build is wrath {source}");
            }
            let seeds = match pushed.seeds {
                0 => String::new(),
                n => format!(", and {}", crate::counted(n, "seed")),
            };
            println!(
                "pushed {} and {}{seeds}",
                crate::counted(pushed.traces, "build"),
                crate::counted(pushed.archives, "store path")
            );
            if !pushed.disagreeing.is_empty() {
                crate::style::warning(&format!(
                    "the cache has {} signed by {} that say something else, kept as they were: {}",
                    crate::counted(pushed.disagreeing.len(), "build"),
                    key.public(),
                    pushed.disagreeing.join(", ")
                ));
            }
            if !pushed.private.is_empty() {
                crate::style::warning(&format!(
                    "left out {} carrying a configuration, as systems do, \
                     which a cache would give anyone: {}",
                    crate::counted(pushed.private.len(), "build"),
                    pushed.private.join(", ")
                ));
            }
            if !pushed.withheld.is_empty() {
                println!(
                    "left out {} whose makers don't let a cache hand them on, which machines \
                     fetch from them: {}",
                    crate::counted(pushed.withheld.len(), "build"),
                    pushed.withheld.join(", ")
                );
            }
            // What no cache carries is built on each machine from what this one holds, when it's
            // given all that grapes builds.
            if current {
                build_as_a_machine(&cache, &key, &withheld, work)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Clean {
            cache,
            newer_than,
            yes,
        } => {
            let within = crate::generations::parse_duration(&newer_than)?;
            let (keys, _) = current_keys(work, configured)?;
            let seed = wrath_build::seed::pin(&Lab::new(work))?.0;
            let within_time = std::time::Duration::from_secs(within);
            let unused = wrath_build::cache::unused_in(&cache, &keys, Some(&seed), within_time)?;
            if unused.is_empty() {
                println!("the cache has nothing to remove");
                return Ok(ExitCode::SUCCESS);
            }
            let bytes: u64 = unused
                .iter()
                .filter_map(|file| std::fs::metadata(cache.join(file)).ok())
                .map(|meta| meta.len())
                .sum();
            println!(
                "removes {}, {}, that grapes doesn't build now and weren't pushed within {}",
                crate::counted(unused.len(), "file"),
                wrath_build::progress::size(bytes),
                crate::generations::duration(within)
            );
            if !crate::generations::confirmed(yes, "remove them?")? {
                println!("nothing changed");
                return Ok(ExitCode::SUCCESS);
            }
            wrath_build::cache::remove_from(&cache, &unused)?;
            println!("freed {}", wrath_build::progress::size(bytes));
            Ok(ExitCode::SUCCESS)
        }
        CacheCommand::Serve { cache, listen } => serve(&cache, &listen),
    }
}

/// Builds each of `ids`, packages no cache carries, as a machine fetching from `cache` does: in a
/// work directory of its own, starting empty, with nothing but what `cache` holds. A push that
/// leaves one of them unbuildable fails here rather than on the machines it's published to. A
/// build key that passed once is remembered: the same key builds the same way again.
fn build_as_a_machine(
    cache: &Location,
    key: &SigningKeyFile,
    ids: &BTreeSet<String>,
    work: &Path,
) -> Result<(), String> {
    // It runs in a directory of its own, where paths from here wouldn't lead.
    let absolute =
        |path: &Path| std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()));
    let grapes = absolute(&crate::places::grapes()?)?;
    let keys = wrath_build::graph::keys_of(&grapes, work, ids)?;
    let passed = work.join("built-as-a-machine");
    let unchecked: Vec<&String> = ids
        .iter()
        .filter(|id| keys.get(*id).is_none_or(|key| !passed.join(key).is_file()))
        .collect();
    if unchecked.is_empty() {
        return Ok(());
    }
    let root = absolute(&work.join("as-a-machine"))?;
    let cache = match cache {
        Location::Dir(dir) => Location::Dir(absolute(dir)?),
        url @ Location::Http(_) => url.clone(),
    };
    let fresh = || match std::fs::remove_dir_all(&root) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", root.display()))
        }
        _ => Ok(()),
    };
    fresh()?;
    let lab = root.join("build/work");
    let made =
        |dir: &Path| std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()));
    made(&lab)?;
    made(&passed)?;
    // Downloads are kept by their hash, so a machine's fetch of a vendor's file finds ours.
    let sources = absolute(&work.join("sources"))?;
    made(&sources)?;
    let shared = lab.join("sources");
    std::os::unix::fs::symlink(&sources, &shared)
        .map_err(|e| format!("{}: {e}", shared.display()))?;
    let wrath = std::env::current_exe().map_err(|e| format!("finding wrath itself: {e}"))?;
    for id in unchecked {
        println!("building {id} as a machine fetching from this cache does");
        let built = std::process::Command::new(&wrath)
            .args(["build", id, "--cache", &cache.shown()])
            .args(["--cache-key", &key.public()])
            .env("WRATH_ROOT", &root)
            .env("WRATH_GRAPES", &grapes)
            .current_dir(&root)
            .status()
            .map_err(|e| format!("running {}: {e}", wrath.display()))?;
        if !built.success() {
            return Err(format!(
                "`{id}` doesn't build from this cache as a machine would build it, so don't \
                 publish it yet; its log is under {}",
                lab.join("logs").display()
            ));
        }
        if let Some(key) = keys.get(id) {
            let file = passed.join(key);
            whole::write(&file, "").map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    fresh()
}

type WrathPin = Option<(String, (String, String))>;

/// The keys of what grapes builds today, as `build --all` would, with what the configuration
/// `configured` builds, and the build of wrath its lock pins, if that's built here, with its
/// source's hash.
fn current_keys(
    work: &Path,
    configured: Option<&wrath_model::Model>,
) -> Result<(std::collections::BTreeSet<String>, WrathPin), String> {
    let grapes = crate::places::grapes()?;
    let mut keys = wrath_build::graph::every_key(&grapes, work)?;
    let mut wrath = None;
    if let Some(model) = configured {
        let value = serde_json::from_str(&model.canonical())
            .map_err(|e| format!("the configuration's model: {e}"))?;
        keys.extend(wrath_build::graph::configured_keys(&grapes, work, &value)?);
        let source = model.sources.get(wrath_model::WRATH_SOURCE);
        if let Some(source) = source.filter(|source| source.is_locked()) {
            wrath = wrath_build::graph::traced_as(&grapes, work, "wrath")?
                .map(|traced| (source.hash.clone(), traced));
        }
        if wrath.is_none() {
            crate::style::warning(
                "the wrath the lock pins isn't built here, so machines on an older \
                 wrath can't fetch it without reading recipes; `wrath build wrath` \
                 with this configuration builds it",
            );
        }
        keys.extend(wrath.iter().map(|(_, (key, _))| key.clone()));
    } else {
        crate::style::warning(
            "with no configuration, the cache doesn't say which build is wrath, so machines on \
             an older wrath can't move to a newer one from it; `-C CONFIG` says which build is \
             the wrath its lock pins",
        );
    }
    Ok((keys, wrath))
}

/// Serves `cache` on `listen` until stopped.
fn serve(cache: &Path, listen: &str) -> Result<ExitCode, String> {
    if !cache.join("traces").is_dir() {
        return Err(format!(
            "{} isn't a cache: `wrath cache push` fills one",
            cache.display()
        ));
    }
    let listener =
        std::net::TcpListener::bind(listen).map_err(|e| format!("listening on {listen}: {e}"))?;
    println!(
        "serving {} on http://{listen} until stopped",
        cache.display()
    );
    wrath_build::http::serve_dir(listener, cache);
    Ok(ExitCode::SUCCESS)
}

/// Makes builds fetch from `caches` what a key in `keys` signed, or a key a configuration this
/// command reads trusts.
pub fn use_caches(caches: &[String], keys: &[String]) -> Result<(), String> {
    let trusted = keys
        .iter()
        .map(|key| TrustedKey::parse(key))
        .collect::<Result<_, _>>()?;
    wrath_build::cache::use_caches(
        caches.iter().map(|url| Location::parse(url)).collect(),
        trusted,
    );
    Ok(())
}

/// Whether this command asks no cache for anything, as `--offline` says.
static OFFLINE: AtomicBool = AtomicBool::new(false);

/// The names configurations give caches, by where each one is, for saying where things come from.
static NAMES: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// Makes this command ask no cache for anything, whatever the configuration lists.
pub fn go_offline() {
    OFFLINE.store(true, Ordering::Relaxed);
}

pub fn offline() -> bool {
    OFFLINE.load(Ordering::Relaxed)
}

/// The name a configuration gives the cache at `shown`, or `shown` itself.
pub fn name_of(shown: &str) -> String {
    let names = NAMES.lock().expect("the cache names are readable");
    names
        .get(shown)
        .cloned()
        .unwrap_or_else(|| shown.to_owned())
}

/// Makes builds fetch from the caches a configuration declares, trusting the keys it gives them.
/// A cache's directory is relative to the configuration at `config`, when it has one.
pub fn use_configured(declared: &BTreeMap<String, DeclaredCache>, config: Option<&Path>) {
    let caches = declared
        .iter()
        .map(|(name, cache)| (name, cache.url.as_str(), cache.keys.as_slice()));
    use_these(caches, config);
}

/// Makes builds fetch from the caches the running system was built with, as its model records
/// them.
pub fn use_running(caches: &BTreeMap<String, wrath_model::Cache>) {
    let caches = caches
        .iter()
        .map(|(name, cache)| (name, cache.url.as_str(), cache.keys.as_slice()));
    use_these(caches, None);
}

fn use_these<'a>(
    caches: impl Iterator<Item = (&'a String, &'a str, &'a [String])>,
    config: Option<&Path>,
) {
    if offline() {
        return;
    }
    let mut names = NAMES.lock().expect("the cache names are writable");
    let mut locations = Vec::new();
    let mut trusted = Vec::new();
    for (name, url, keys) in caches {
        let location = match (Location::parse(url), config) {
            (Location::Dir(dir), Some(config)) if dir.is_relative() => {
                Location::Dir(config.join(dir))
            }
            (location, _) => location,
        };
        if let Location::Dir(dir) = &location
            && !dir.join("traces").is_dir()
        {
            crate::style::warning(&format!(
                "cache {name}: {} holds no traces, so nothing comes from it",
                dir.display()
            ));
        }
        names.insert(location.shown(), name.clone());
        locations.push(location);
        trusted.extend(keys.iter().filter_map(|key| {
            TrustedKey::parse(key)
                .inspect_err(|e| crate::style::warning(e))
                .ok()
        }));
    }
    wrath_build::cache::use_caches(locations, trusted);
}

/// Says where `package` would come from: the store, a cache, or a build, and when it would be
/// built, why. Nothing is fetched or built.
pub(crate) fn where_from(package: &str, work: &Path) -> Result<(), String> {
    use wrath_build::graph::Found;
    let grapes = crate::places::grapes()?;
    let (key, found) = wrath_build::graph::package_check(&grapes, work, package)?;
    match key {
        Some(key) => println!("where it comes from, key {}:", &key[..12.min(key.len())]),
        None => println!("where it comes from:"),
    }
    let asked = wrath_build::cache::asked();
    // A cache that couldn't be reached may have it all the same.
    let nowhere = if asked.iter().any(|(_, down)| *down) {
        "no cache that answered has"
    } else {
        "no cache has"
    };
    match found {
        Found::Here => println!("  here already"),
        Found::Fetched(from) => {
            for (cache, (count, bytes)) in from {
                let size = wrath_build::progress::size(bytes);
                let paths = crate::counted(count, "path");
                println!("  fetched from {}: {paths} ({size})", name_of(&cache));
            }
        }
        Found::Built(chain) if chain.is_empty() => println!("  built here: {nowhere} it"),
        Found::Built(chain) => println!(
            "  built here: it's built with {}, which {nowhere}",
            chain.join(", which is built with ")
        ),
    }
    if asked.is_empty() {
        println!("  no cache is listed; a system's configuration lists them under `[caches.NAME]`");
    }
    for (cache, down) in asked {
        let reached = if down { "couldn't be reached" } else { "asked" };
        match name_of(&cache) {
            name if name == cache => println!("  {reached}: {cache}"),
            name => println!("  {reached}: {name} ({cache})"),
        }
    }
    Ok(())
}

/// Says how much the command fetched from caches since this was last called, if anything.
pub fn say_fetched() {
    let (count, bytes) = wrath_build::cache::fetched();
    if count > 0 {
        let size = wrath_build::progress::size(bytes);
        eprintln!("fetched {} ({size})", crate::counted(count, "path"));
    }
}

/// The `[caches]` table a system's configuration trusts `public` with, for a cache at `url`. Without
/// one, the line for it is there to fill in, and the configuration says it's missing until then.
fn paste_ready(name: &str, url: Option<&str>, public: &str) -> String {
    let url = match url {
        Some(url) => format!("url = {}", toml_string(url)),
        None => "# url = \"https://...\"   where machines fetch from".to_owned(),
    };
    format!("[caches.{name}]\n{url}\nkeys = [{}]\n", toml_string(public))
}

fn toml_string(text: &str) -> String {
    toml_edit::Value::from(text).to_string().trim().to_owned()
}

fn write_private(file: &Path, text: &str) -> Result<(), String> {
    let dir = file.parent().filter(|dir| !dir.as_os_str().is_empty());
    dir.map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| whole::create(file, text, 0o600))
        .map_err(|e| format!("{}: {e}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_prints_the_table_a_machine_trusts_it_with() {
        let key = SigningKeyFile::generate("home-1").unwrap();
        let block = paste_ready("home-1", Some("https://cache.lan/\"x\""), &key.public());
        let table: toml_edit::DocumentMut = block.parse().unwrap();
        let cache = &table["caches"]["home-1"];
        assert_eq!(cache["url"].as_str(), Some("https://cache.lan/\"x\""));
        assert_eq!(cache["keys"][0].as_str(), Some(key.public().as_str()));

        let without = paste_ready("home-1", None, &key.public());
        let table: toml_edit::DocumentMut = without.parse().unwrap();
        assert!(table["caches"]["home-1"].get("url").is_none());
        assert!(without.contains("# url = "), "{without}");
    }
}
