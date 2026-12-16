//! A binary cache (decision 0038): what was built, under the key it was built by, in a directory
//! or behind HTTP, so a build fetches a package instead of building it.
//!
//! A cache holds a trace per build, signed, under `traces/<key>/<rules>/<signer>`, and each store
//! path once, as `paths/<path>.tar.zst`. Each path is signed on its own too, under
//! `infos/<path>/<signer>`, so a machine that knows only its name can fetch it. A trace says
//! what the build's fix-up record is and, for each path it made, the digest of its archive and
//! the paths it refers to. A fetched archive must match the digest a trusted signer gave, so the
//! cache itself needs no trust.
//!
//! Under `wraths/<source>/<signer>`, a signer says which build is wrath from a source, so a
//! machine on an older wrath can fetch the one its lock pins without reading recipes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::http::Object;
use crate::store::{Lab, StorePath, hex, with_path};
use crate::whole;

/// One build: the fix-up record its key and rules led to, and the paths it made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Trace {
    key: String,
    rules: String,
    record: String,
    paths: BTreeMap<String, Archived>,
}

/// A store path as a cache keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Archived {
    /// The SHA-256 of `paths/<path>.tar.zst`.
    archive: String,
    /// The store paths it refers to, other than itself.
    refs: Vec<String>,
    /// The size of the archive in bytes.
    size: u64,
    /// What its dependents' keys read of it.
    listing: Listing,
}

/// A trace as a cache holds it: the trace's JSON as it was signed, and the signature over those
/// very bytes, so what's checked is what was sent, whatever fields a later wrath adds.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Signed {
    trace: String,
    signature: String,
}

/// What a signature covers before the trace, so nothing else signed with the key can pass for a
/// trace.
const SIGNED_AS: &[u8] = b"wrath-trace-v1\0";

/// The most a trace may be, in bytes.
const TRACE_LIMIT: u64 = 16_000_000;

/// What a key signs and a trusted key verifies: the bytes the signature covers, and it in hex.
trait SignedRecord {
    fn bytes(&self) -> Vec<u8>;
    fn signature(&self) -> &str;
}

impl SignedRecord for Signed {
    fn bytes(&self) -> Vec<u8> {
        [SIGNED_AS, self.trace.as_bytes()].concat()
    }

    fn signature(&self) -> &str {
        &self.signature
    }
}

impl Trace {
    /// Whether `other` made the same paths in the same archives, whatever else it says of them,
    /// such as what they refer to.
    fn same_build(&self, other: &Trace) -> bool {
        self.record == other.record
            && self.paths.len() == other.paths.len()
            && (self.paths.iter().zip(&other.paths)).all(|((path, this), (theirs, that))| {
                path == theirs && this.archive == that.archive
            })
    }
}

impl Signed {
    fn trace(&self) -> Result<Trace, String> {
        serde_json::from_str(&self.trace).map_err(|e| format!("a trace wrath can't read: {e}"))
    }
}

/// Which build of wrath, by its trace's key and rules, a cache's builder made from wrath's source
/// with the hash `source`. A machine on an older wrath fetches it to run the wrath its lock pins
/// without reading recipes, which may call what only that newer wrath has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WrathBuild {
    source: String,
    key: String,
    rules: String,
}

/// A [`WrathBuild`] as a cache holds it under `wraths/<source>/<signer>`: its JSON as signed, and
/// the signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignedWrath {
    build: String,
    signature: String,
}

/// What a signature covers before a [`WrathBuild`], so it can't pass for a trace or the reverse.
const WRATH_SIGNED_AS: &[u8] = b"wrath-build-v1\0";

impl SignedRecord for SignedWrath {
    fn bytes(&self) -> Vec<u8> {
        [WRATH_SIGNED_AS, self.build.as_bytes()].concat()
    }

    fn signature(&self) -> &str {
        &self.signature
    }
}

fn wrath_name(source: &str, signer: &str) -> String {
    format!("wraths/{source}/{signer}")
}

/// One store path as its trace says it, signed on its own under `infos/<path>/<signer>`, so a
/// machine that knows only the path's name fetches it: one cleaned away, or seen only as what
/// another path refers to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PathInfo {
    path: String,
    archived: Archived,
}

/// A [`PathInfo`] as a cache holds it: its JSON as signed, and the signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignedPath {
    info: String,
    signature: String,
}

/// What a signature covers before a [`PathInfo`], so it can't pass for a trace or the reverse.
const PATH_SIGNED_AS: &[u8] = b"wrath-path-v1\0";

impl SignedRecord for SignedPath {
    fn bytes(&self) -> Vec<u8> {
        [PATH_SIGNED_AS, self.info.as_bytes()].concat()
    }

    fn signature(&self) -> &str {
        &self.signature
    }
}

fn info_name(path: &str, signer: &str) -> String {
    format!("infos/{path}/{signer}")
}

/// A key that signs traces, as `name:hex` of its secret.
pub struct SigningKeyFile {
    name: String,
    key: SigningKey,
}

/// A key a trace's signature is checked with, as `name:hex`.
#[derive(Debug, Clone)]
pub struct TrustedKey {
    name: String,
    key: VerifyingKey,
}

fn named_bytes<const N: usize>(text: &str, what: &str) -> Result<(String, [u8; N]), String> {
    let invalid = || format!("{what} `{text}` isn't `name:hex` of {N} bytes");
    let (name, hex_text) = text.trim().split_once(':').ok_or_else(invalid)?;
    let valid_name = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    match from_hex(hex_text) {
        Some(bytes) if valid_name => Ok((name.to_owned(), bytes)),
        _ => Err(invalid()),
    }
}

/// The `N` bytes `text` spells in hex, if it spells exactly that many.
fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(bytes)
}

impl SigningKeyFile {
    /// A new key called `name`, from the system's randomness.
    pub fn generate(name: &str) -> Result<Self, String> {
        let mut secret = [0; 32];
        fs::File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut secret))
            .map_err(|e| format!("/dev/urandom: {e}"))?;
        Self::parse(&format!("{name}:{}", hex(&secret)))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let (name, secret) = named_bytes::<32>(text, "a signing key")?;
        Ok(Self {
            name,
            key: SigningKey::from_bytes(&secret),
        })
    }

    pub fn read(file: &Path) -> Result<Self, String> {
        Self::parse(&fs::read_to_string(file).map_err(with_path(file))?)
            .map_err(|e| format!("{}: {e}", file.display()))
    }

    /// What the cache files what this key signs under, such as `home-1`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The key as its file holds it.
    pub fn secret(&self) -> String {
        format!("{}:{}\n", self.name, hex(&self.key.to_bytes()))
    }

    /// The key a machine trusts to accept what this one signs.
    pub fn public(&self) -> String {
        format!(
            "{}:{}",
            self.name,
            hex(&self.key.verifying_key().to_bytes())
        )
    }

    fn sign(&self, trace: &Trace) -> Signed {
        let mut signed = Signed {
            trace: serde_json::to_string(trace).expect("a trace serializes"),
            signature: String::new(),
        };
        signed.signature = hex(&self.key.sign(&signed.bytes()).to_bytes());
        signed
    }

    fn sign_path(&self, info: &PathInfo) -> SignedPath {
        let mut signed = SignedPath {
            info: serde_json::to_string(info).expect("a path's info serializes"),
            signature: String::new(),
        };
        signed.signature = hex(&self.key.sign(&signed.bytes()).to_bytes());
        signed
    }

    fn sign_wrath(&self, build: &WrathBuild) -> SignedWrath {
        let mut signed = SignedWrath {
            build: serde_json::to_string(build).expect("a wrath build serializes"),
            signature: String::new(),
        };
        signed.signature = hex(&self.key.sign(&signed.bytes()).to_bytes());
        signed
    }
}

impl TrustedKey {
    pub fn parse(text: &str) -> Result<Self, String> {
        let (name, public) = named_bytes::<32>(text, "a cache key")?;
        let key = VerifyingKey::from_bytes(&public)
            .map_err(|_| format!("a cache key `{text}` isn't a valid public key"))?;
        Ok(Self { name, key })
    }

    fn verifies(&self, signed: &impl SignedRecord) -> bool {
        from_hex::<64>(signed.signature())
            .map(|bytes| Signature::from_bytes(&bytes))
            .is_some_and(|signature| self.key.verify_strict(&signed.bytes(), &signature).is_ok())
    }
}

/// Where a cache is: a directory, or an HTTP URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Dir(PathBuf),
    Http(String),
}

impl Location {
    pub fn parse(url: &str) -> Self {
        if url.starts_with("http://") || url.starts_with("https://") {
            Self::Http(url.trim_end_matches('/').to_owned())
        } else {
            Self::Dir(PathBuf::from(url.strip_prefix("file://").unwrap_or(url)))
        }
    }

    /// Fetches `name`, at most `limit` bytes, into `file`, or says the cache doesn't have it. With
    /// `shown`, the status line counts the bytes as they arrive.
    fn download(&self, name: &str, file: &Path, limit: u64, shown: bool) -> Result<Object, String> {
        match self {
            Self::Dir(dir) => {
                let from = dir.join(name);
                match fs::metadata(&from) {
                    Ok(meta) if meta.len() > limit => Err(format!(
                        "{} is larger than the {limit} bytes expected",
                        from.display()
                    )),
                    Ok(_) => whole::draft::copy(&from, file)
                        .map(|copied| {
                            if shown {
                                crate::progress::received(copied);
                            }
                            Object::Got
                        })
                        .map_err(with_path(&from)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Object::Missing),
                    Err(e) => Err(format!("{}: {e}", from.display())),
                }
            }
            Self::Http(base) => crate::http::object(&format!("{base}/{name}"), file, limit, shown),
        }
    }

    fn read(&self, name: &str, scratch: &Path) -> Result<Option<Vec<u8>>, String> {
        if self.download(name, scratch, TRACE_LIMIT, false)? == Object::Missing {
            return Ok(None);
        }
        let bytes = fs::read(scratch).map_err(with_path(scratch))?;
        let _ = fs::remove_file(scratch);
        Ok(Some(bytes))
    }

    pub fn shown(&self) -> String {
        match self {
            Self::Dir(dir) => dir.display().to_string(),
            Self::Http(url) => url.clone(),
        }
    }

    fn dir(&self) -> Result<&Path, String> {
        match self {
            Self::Dir(dir) => Ok(dir),
            Self::Http(url) => Err(format!("{url}: only a directory can be pushed to so far")),
        }
    }
}

/// Writes `bytes` to `file` whole or not at all.
fn write_whole(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = file.parent().expect("a cache file is in a directory");
    fs::create_dir_all(dir).map_err(with_path(dir))?;
    whole::write(file, bytes).map_err(with_path(file))
}

fn sha256_of(file: &Path) -> Result<String, String> {
    let mut reader = fs::File::open(file).map_err(with_path(file))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut reader, &mut hasher).map_err(with_path(file))?;
    Ok(hex(&hasher.finalize()))
}

fn trace_name(key: &str, rules: &str, signer: &str) -> String {
    format!("traces/{key}/{rules}/{signer}")
}

fn archive_name(path: &str) -> String {
    format!("paths/{path}.tar.zst")
}

/// The caches builds fetch from and the keys they trust, gathered from the command line and the
/// configurations the command reads.
static CACHES: Mutex<(Vec<Location>, Vec<TrustedKey>)> = Mutex::new((Vec::new(), Vec::new()));

/// The caches in use and the keys trusted, as text that differs when either does.
pub(crate) fn in_use() -> String {
    let using = CACHES.lock().expect("the caches in use are readable");
    let keys: Vec<(&str, &[u8])> = using
        .1
        .iter()
        .map(|key| (key.name.as_str(), key.key.as_bytes().as_slice()))
        .collect();
    format!("{:?} {keys:?}", using.0)
}

/// Makes builds fetch from `caches`, as well as those already in use, what a key in `trusted`
/// or one trusted already signed, before building it.
pub fn use_caches(caches: Vec<Location>, trusted: Vec<TrustedKey>) {
    let mut using = CACHES.lock().expect("the caches in use are readable");
    for cache in caches {
        if !using.0.contains(&cache) {
            using.0.push(cache);
        }
    }
    for key in trusted {
        if !using.1.iter().any(|known| known.key == key.key) {
            using.1.push(key);
        }
    }
}

/// How many builds this command has asked the caches about, for the line that says so.
static ASKED: AtomicUsize = AtomicUsize::new(0);

/// Fetches the build at `out` under fix-up `rules` from the caches in use, writing its fix-up
/// record at `fixed` once every path it made is in the store. Says whether it did. A cache that
/// can't be read, or holds something that doesn't match its trace, is warned about and skipped.
pub(crate) fn fetch(lab: &Lab, out: &StorePath, rules: &str, fixed: &Path) -> Result<bool, String> {
    let (caches, trusted) = CACHES
        .lock()
        .expect("the caches in use are readable")
        .clone();
    if caches.is_empty() {
        return Ok(false);
    }
    if trusted.is_empty() {
        static SAID: OnceLock<()> = OnceLock::new();
        SAID.get_or_init(|| {
            crate::progress::clear();
            eprintln!(
                "warning: no cache key is trusted, so nothing is fetched from {}; a system's \
                 configuration trusts one with `keys` under `[caches.NAME]`",
                caches
                    .iter()
                    .map(Location::shown)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        });
        return Ok(false);
    }
    let asking = format!("{}/{rules}", out.hash());
    if MISSED
        .lock()
        .expect("the builds missed are readable")
        .contains(&asking)
    {
        return Ok(false);
    }
    // A plan may ask about hundreds of builds before it has anything to say.
    let asked = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
    let name = out.name().unwrap_or(out.hash());
    crate::progress::show(&match crate::progress::plan_shown() {
        Some(far) => format!("  planning  {far}  asking caches about {name}"),
        None => format!("  asking caches  {name}  ({asked} so far)"),
    });
    for cache in caches.iter().filter(|cache| !is_down(cache)) {
        match fetch_from(lab, cache, &trusted, out.hash(), rules, fixed) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(message) => {
                crate::progress::clear();
                eprintln!("warning: cache {}: {message}", cache.shown());
            }
        }
    }
    MISSED
        .lock()
        .expect("the builds missed are readable")
        .insert(asking);
    Ok(false)
}

/// The builds, as key and fix-up rules, no cache had this command, which aren't asked about again.
static MISSED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// How many builds [`prefetch`] asks the caches about at once.
const ASKING_AT_ONCE: usize = 16;

/// Asks the caches about every build in `wanted` at once, a few at a time, and fetches the traces
/// of those they hold, so working each out after finds what's here and asks nothing.
pub(crate) fn prefetch(lab: &Lab, wanted: &[crate::chain::Wanted]) -> Result<(), String> {
    at_once(wanted, |(out, rules, fixed)| {
        fetch(lab, out, rules, fixed).map(drop)
    })
}

/// Runs `ask` on every one of `items`, [`ASKING_AT_ONCE`] at a time, and says the first error.
fn at_once<T: Sync>(
    items: &[T],
    ask: impl Fn(&T) -> Result<(), String> + Sync,
) -> Result<(), String> {
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..ASKING_AT_ONCE.min(items.len()) {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(e) = ask(item) {
                        failed
                            .lock()
                            .expect("a failure is writable")
                            .get_or_insert(e);
                    }
                }
            });
        }
    });
    failed
        .into_inner()
        .expect("a failure is readable")
        .map_or(Ok(()), Err)
}

fn fetch_from(
    lab: &Lab,
    cache: &Location,
    trusted: &[TrustedKey],
    key: &str,
    rules: &str,
    fixed: &Path,
) -> Result<bool, String> {
    let Some((signer, signed, trace)) = read_trace(lab, cache, trusted, key, rules)? else {
        return Ok(false);
    };
    let kept = Kept {
        cache: cache.shown(),
        signer,
        signed,
        fixed: fixed.to_path_buf(),
    };
    keep(lab, &kept, &trace)?;
    Ok(true)
}

/// The trace `cache` holds for the build under `key` and `rules`, with the name of the trusted key
/// that signed it, when it holds one wrath can use. A cache that can't be reached is marked down
/// and holds none.
fn read_trace(
    lab: &Lab,
    cache: &Location,
    trusted: &[TrustedKey],
    key: &str,
    rules: &str,
) -> Result<Option<(String, Signed, Trace)>, String> {
    let partial = partial_file(lab, key)?;
    for name in signer_names(trusted) {
        let bytes = match cache.read(&trace_name(key, rules, name), &partial) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(e) => {
                mark_down(cache, &e);
                return Ok(None);
            }
        };
        let signed: Signed = match serde_json::from_slice(&bytes) {
            Ok(signed) => signed,
            Err(e) => {
                warn_once(cache, &format!("it holds traces wrath can't read ({e})"));
                continue;
            }
        };
        if !signed_by(trusted, name, &signed) {
            warn_once(
                cache,
                &format!("it holds traces signed by a key named {name} that isn't trusted"),
            );
            continue;
        }
        let trace = match signed.trace() {
            Ok(trace) => trace,
            Err(e) => {
                warn_once(cache, &e);
                continue;
            }
        };
        let refused = if !names_store_paths(&trace) {
            Some("it holds a trace naming something that isn't a store path".to_owned())
        } else if trace.key != key || trace.rules != rules {
            Some(format!(
                "a trace filed under {key} is signed for another key"
            ))
        } else {
            None
        };
        if let Some(why) = refused {
            warn_once(cache, &why);
            continue;
        }
        return Ok(Some((name.to_owned(), signed, trace)));
    }
    Ok(None)
}

/// Where what is read from a cache for `stem` goes as it comes.
fn partial_file(lab: &Lab, stem: &str) -> Result<PathBuf, String> {
    let scratch = lab.work.join("fetching");
    fs::create_dir_all(&scratch).map_err(with_path(&scratch))?;
    Ok(scratch.join(format!("{stem}.{}", std::process::id())))
}

/// The names a cache files signed records under: their signers'. Keys can share one, as an old
/// and a new.
fn signer_names(trusted: &[TrustedKey]) -> BTreeSet<&str> {
    trusted.iter().map(|key| key.name.as_str()).collect()
}

/// Puts into the store the build of wrath from the source whose hash is `source` that a trusted
/// key says a cache in use holds, with everything it runs with, and returns where it is; `None`
/// when no cache says so. Nothing is evaluated, so a wrath older than the one fetched can run it.
pub fn fetch_wrath(lab: &Lab, source: &str) -> Result<Option<StorePath>, String> {
    let (caches, trusted) = CACHES
        .lock()
        .expect("the caches in use are readable")
        .clone();
    fetch_wrath_from(lab, &caches, &trusted, source)
}

fn fetch_wrath_from(
    lab: &Lab,
    caches: &[Location],
    trusted: &[TrustedKey],
    source: &str,
) -> Result<Option<StorePath>, String> {
    if source.is_empty() || source.contains('/') {
        return Ok(None);
    }
    let partial = partial_file(lab, "wrath")?;
    let names = signer_names(trusted);
    for cache in caches.iter().filter(|cache| !is_down(cache)) {
        for name in &names {
            let bytes = match cache.read(&wrath_name(source, name), &partial) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(e) => {
                    mark_down(cache, &e);
                    break;
                }
            };
            let build = serde_json::from_slice::<SignedWrath>(&bytes)
                .ok()
                .filter(|signed| signed_by(trusted, name, signed))
                .and_then(|signed| serde_json::from_str::<WrathBuild>(&signed.build).ok())
                .filter(|build| build.source == source);
            let Some(build) = build else {
                warn_once(
                    cache,
                    &format!("it says which build is wrath {source} without a trusted signature"),
                );
                continue;
            };
            let fixed = lab
                .work
                .join("fixed")
                .join(format!("{}-{}", build.key, build.rules));
            let traced = fixed.exists()
                || fetch_from(lab, cache, trusted, &build.key, &build.rules, &fixed)?;
            if !traced {
                continue;
            }
            let record = fs::read_to_string(&fixed).map_err(with_path(&fixed))?;
            let out = record
                .split(' ')
                .find_map(|part| part.strip_prefix("out="))
                .unwrap_or(&build.key);
            let out = StorePath::from_hash(out);
            crate::chain::closure_with(lab, &out, |path| {
                materialize_from(lab, path, caches, trusted)
            })?;
            if lab.on_host(&out).is_dir() {
                return Ok(Some(out));
            }
        }
    }
    Ok(None)
}

/// A trace a trusted key signed, kept in the work directory while what it names isn't all in the
/// store: where it came from, who signed it, the trace as it came, and the fix-up record it led to.
#[derive(Serialize, Deserialize)]
struct Kept {
    cache: String,
    signer: String,
    signed: Signed,
    fixed: PathBuf,
}

impl Kept {
    /// The name it's kept under, its key and rules.
    fn id(trace: &Trace) -> String {
        format!("{}-{}", trace.key, trace.rules)
    }

    fn file(lab: &Lab, id: &str) -> PathBuf {
        lab.work.join("traces").join(id)
    }

    fn read(lab: &Lab, id: &str) -> Option<Self> {
        serde_json::from_slice(&fs::read(Self::file(lab, id)).ok()?).ok()
    }
}

/// Keeps the verified `kept` and what it says: each path it names is fetched later, when
/// something runs or builds with it, and its dependents' keys need only its listing and
/// references meanwhile.
fn keep(lab: &Lab, kept: &Kept, trace: &Trace) -> Result<(), String> {
    let id = Kept::id(trace);
    write_whole(
        &Kept::file(lab, &id),
        &serde_json::to_vec(kept).expect("a trace serializes"),
    )?;
    for (path, archived) in &trace.paths {
        let store_path = StorePath::from_hash(path);
        if lab.on_host(&store_path).exists() {
            continue;
        }
        write_whole(&fetchable_record(lab, path), id.as_bytes())?;
        let refs: String = archived.refs.iter().map(|r| format!("{r}\n")).collect();
        write_whole(
            &crate::chain::references_record(lab, &store_path),
            refs.as_bytes(),
        )?;
    }
    write_whole(&kept.fixed, trace.record.as_bytes())
}

/// Undoes what keeping the trace `id` recorded, for the paths it names that aren't in the store,
/// so their package counts as neither built nor fetched and is built the next time.
fn forget(lab: &Lab, id: &str, kept: &Kept) {
    if let Ok(trace) = kept.signed.trace() {
        for path in trace.paths.keys() {
            let store_path = StorePath::from_hash(path);
            if !lab.on_host(&store_path).exists() {
                let _ = fs::remove_file(fetchable_record(lab, path));
                let _ = fs::remove_file(crate::chain::references_record(lab, &store_path));
            }
        }
    }
    let _ = fs::remove_file(&kept.fixed);
    let _ = fs::remove_file(Kept::file(lab, id));
}

/// Where a path traced and not in the store yet says which kept trace names it.
fn fetchable_record(lab: &Lab, path: &str) -> PathBuf {
    lab.work.join("fetchable").join(path)
}

/// The kept trace that names `path`, and what it says of it, when `path` is traced and not in the
/// store yet.
fn fetchable(lab: &Lab, path: &StorePath) -> Option<(String, Kept, Archived)> {
    if lab.on_host(path).exists() {
        return None;
    }
    let id = fs::read_to_string(fetchable_record(lab, path.hash())).ok()?;
    let kept = Kept::read(lab, &id)?;
    let archived = kept.signed.trace().ok()?.paths.remove(path.hash())?;
    Some((id, kept, archived))
}

/// Takes `path` out of the store and keeps a trace of it, as after working out a key with a cache
/// that has it. No cache in use gives it back.
#[cfg(test)]
pub(crate) fn trace_only(lab: &Lab, path: &StorePath) {
    let here = lab.on_host(path);
    let archived = Archived {
        archive: String::new(),
        refs: Vec::new(),
        size: 1,
        listing: Listing::of(&here).unwrap(),
    };
    let trace = Trace {
        key: "key".to_owned(),
        rules: "built".to_owned(),
        record: String::new(),
        paths: BTreeMap::from([(path.hash().to_owned(), archived)]),
    };
    let signer = SigningKeyFile::generate("home").unwrap();
    let kept = Kept {
        cache: "nowhere".to_owned(),
        signer: signer.name.clone(),
        signed: signer.sign(&trace),
        fixed: lab.work.join("fixed/key-built"),
    };
    fs::remove_dir_all(here).unwrap();
    keep(lab, &kept, &trace).unwrap();
}

/// The cache that traced `path` and the size of its archive, when it's traced and not in the
/// store yet.
pub fn traced(lab: &Lab, path: &StorePath) -> Option<(String, u64)> {
    fetchable(lab, path).map(|(_, kept, archived)| (kept.cache, archived.size))
}

/// Whether every path `trace` names, and every one they refer to, is a store path's name: a hash
/// in hex and a name, nothing that could reach outside the store or the work directory.
fn names_store_paths(trace: &Trace) -> bool {
    let shaped = |name: &str| {
        let (hash, rest) = name.split_at(name.len().min(40));
        let named = match rest.strip_prefix('-') {
            Some(rest) => !rest.is_empty() && !rest.contains('/'),
            None => rest.is_empty(),
        };
        hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && named
    };
    trace
        .paths
        .iter()
        .all(|(path, archived)| shaped(path) && archived.refs.iter().all(|r| shaped(r)))
}

fn signed_by(trusted: &[TrustedKey], name: &str, signed: &impl SignedRecord) -> bool {
    trusted
        .iter()
        .filter(|key| key.name == name)
        .any(|key| key.verifies(signed))
}

/// Says what's wrong with `cache` once a command, however many traces it shows it in.
fn warn_once(cache: &Location, what: &str) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    if WARNED
        .lock()
        .expect("the warnings are writable")
        .insert(cache.shown())
    {
        crate::progress::clear();
        eprintln!("warning: cache {}: {what}", cache.shown());
    }
}

/// The caches in use, each with whether it couldn't be reached this command.
pub fn asked() -> Vec<(String, bool)> {
    let caches = CACHES.lock().expect("the caches in use are readable");
    caches
        .0
        .iter()
        .map(|cache| (cache.shown(), is_down(cache)))
        .collect()
}

/// The caches that couldn't be reached this command, which aren't asked again.
static DOWN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn is_down(cache: &Location) -> bool {
    !reachable(&cache.shown())
}

/// Whether the cache shown as `shown` hasn't failed to answer this command.
pub fn reachable(shown: &str) -> bool {
    !DOWN
        .lock()
        .expect("the caches down are readable")
        .contains(shown)
}

/// Leaves `cache` out for the rest of the command, saying so the first time.
fn mark_down(cache: &Location, why: &str) {
    let shown = cache.shown();
    if DOWN
        .lock()
        .expect("the caches down are readable")
        .insert(shown.clone())
    {
        crate::progress::clear();
        eprintln!(
            "warning: cache {shown} can't be reached ({why}); \
             what it has is built instead this time"
        );
    }
}

/// What's known of `path` when it isn't in the store: its listing kept beside the store, or what
/// a cache's trace lists of it.
fn listing(lab: &Lab, path: &StorePath) -> Option<Listing> {
    if lab.on_host(path).exists() {
        return None;
    }
    let kept = fs::read_to_string(kept_listing(lab, path));
    if let Some(listing) = kept.ok().and_then(|text| serde_json::from_str(&text).ok()) {
        return Some(listing);
    }
    fetchable(lab, path).map(|(_, _, archived)| archived.listing)
}

/// Where the listing of `path` is kept beside the store, so a package's key can be worked out
/// from what it's built with when that isn't in the store, as on a machine installed from an image
/// that carries none of its tools.
pub(crate) fn kept_listing(lab: &Lab, path: &StorePath) -> PathBuf {
    lab.work.join(crate::records::LISTINGS).join(path.hash())
}

/// Keeps the listing of `path` beside the store, from the store or a cache's trace, and says
/// whether there is one.
pub(crate) fn keep_listing(lab: &Lab, path: &StorePath) -> Result<bool, String> {
    let file = kept_listing(lab, path);
    if file.is_file() {
        return Ok(true);
    }
    let dir = lab.on_host(path);
    let listing = if dir.exists() {
        Listing::of(&dir)?
    } else {
        match listing(lab, path) {
            Some(listing) => listing,
            None => return Ok(false),
        }
    };
    let text = serde_json::to_string(&listing).map_err(|e| e.to_string())?;
    let parent = file.parent().expect("a kept listing is in a directory");
    fs::create_dir_all(parent).map_err(with_path(parent))?;
    whole::write(&file, &text).map_err(with_path(&file))?;
    Ok(true)
}

/// Whether what `path` holds is known without it: a listing kept beside the store, or a cache's
/// trace.
pub(crate) fn known(lab: &Lab, path: &StorePath) -> bool {
    lab.on_host(path).exists() || kept_listing(lab, path).is_file() || traced(lab, path).is_some()
}

/// Whether a cache traced `path`, not in the store, as holding nothing, as a main output a split
/// emptied does: nothing refers to it, so running a system doesn't fetch it, though a build with
/// it among its dependencies does. Its listing has no directories; a store path keeps what it
/// holds in directories.
pub(crate) fn holds_nothing(lab: &Lab, path: &StorePath) -> bool {
    listing(lab, path).is_some_and(|listing| listing.dirs.is_empty())
}

/// Whether `path` isn't in the store and is known to hold files.
pub(crate) fn lacks_files(lab: &Lab, path: &StorePath) -> bool {
    listing(lab, path).is_some_and(|listing| !listing.dirs.is_empty())
}

/// Whether `path` isn't in the store and is known to hold something in `share` besides the
/// directories `unmerged` names. A listing has no files, so ones directly in `share` count only
/// when it has no directories.
pub(crate) fn lacks_shared(lab: &Lab, path: &StorePath, unmerged: &[&str]) -> bool {
    listing(lab, path).is_some_and(|listing| {
        let inside: Vec<&str> = listing
            .dirs
            .iter()
            .filter_map(|dir| dir.strip_prefix("share/"))
            .filter(|dir| !dir.contains('/'))
            .collect();
        listing.dirs.contains("share")
            && (inside.is_empty() || inside.iter().any(|dir| !unmerged.contains(dir)))
    })
}

/// Whether `path` has a directory at `relative`, from the store or a cache's listing of it. One
/// under a linked directory, which a listing doesn't follow, brings the path into the store.
pub(crate) fn has_dir(lab: &Lab, path: &StorePath, relative: &str) -> Result<bool, String> {
    if let Some(listing) = listing(lab, path) {
        let under_link = relative
            .match_indices('/')
            .any(|(at, _)| listing.linked.contains(&relative[..at]));
        if !under_link {
            return Ok(listing.dirs.contains(relative));
        }
        materialize(lab, path)?;
    }
    Ok(lab.on_host(path).join(relative).is_dir())
}

/// Whether `path` has a file `name` directly in `lib`, from the store or a cache's listing of it.
pub(crate) fn has_lib_file(lab: &Lab, path: &StorePath, name: &str) -> bool {
    match listing(lab, path) {
        Some(listing) => listing.lib.contains(name),
        None => lab.on_host(path).join("lib").join(name).exists(),
    }
}

/// The `.pc` files of `path`, as each one's path under it and its text, in order of path, from
/// the store or a cache's listing of it.
pub(crate) fn pc_files(lab: &Lab, path: &StorePath) -> Result<BTreeMap<String, String>, String> {
    if let Some(listing) = listing(lab, path) {
        return Ok(listing.pc);
    }
    pc_of(&lab.on_host(path))
}

/// How many paths, and how many bytes of archives, this command has fetched since it last said.
static FETCHED: Mutex<(usize, u64)> = Mutex::new((0, 0));

/// Puts `path` into the store, when it's traced and not there yet: from the cache that traced it,
/// or any other in use, as long as a key trusted now signed its trace. A path no cache can give
/// takes its trace with it: the package is built the next time, and this command fails saying so.
/// On a terminal one line says what's being fetched; `--verbose` gives a line per path.
pub fn materialize(lab: &Lab, path: &StorePath) -> Result<(), String> {
    let (caches, trusted) = CACHES
        .lock()
        .expect("the caches in use are readable")
        .clone();
    materialize_from(lab, path, &caches, &trusted)
}

/// [`materialize`] from `caches`, trusting `trusted`.
fn materialize_from(
    lab: &Lab,
    path: &StorePath,
    caches: &[Location],
    trusted: &[TrustedKey],
) -> Result<(), String> {
    if lab.on_host(path).exists() {
        return Ok(());
    }
    let name = path.name().unwrap_or(path.hash());
    let Some((id, kept, archived)) = fetchable(lab, path) else {
        // Nothing here says which build made it, so the caches are asked for it by its name.
        return fetch_by_name(lab, path, caches, trusted)
            .map_err(|why| format!("{name} couldn't be fetched: {why}"));
    };
    fetching(name);
    if let Err(why) = fetch_path(lab, path, &kept, &archived, caches, trusted) {
        forget(lab, &id, &kept);
        // The build that made it may be signed by a key no longer trusted, or by a cache no longer
        // used, while one in use signed the path on its own.
        if fetch_by_name(lab, path, caches, trusted).is_ok() && lab.on_host(path).exists() {
            return Ok(());
        }
        return Err(format!(
            "{name} couldn't be fetched: {why}; what needs it is built the next time instead"
        ));
    }
    count_fetched(archived.size);
    // Its record stays: it counts for nothing while the path is here, and fetches it again once
    // `clean` takes the path away and something needs it.
    Ok(())
}

/// Says `name` is being fetched, as the progress shown says things.
fn fetching(name: &str) {
    let (count, _) = *FETCHED.lock().expect("what was fetched is readable");
    match crate::progress::picked() {
        crate::progress::Mode::Live => crate::progress::fetching(name, count),
        crate::progress::Mode::Verbose => eprintln!("  fetch  {name}"),
        crate::progress::Mode::Lines => {}
    }
}

/// Counts a path of `size` bytes as fetched. Added to as it is now, since others may have fetched
/// meanwhile.
fn count_fetched(size: u64) {
    let mut fetched = FETCHED.lock().expect("what was fetched is writable");
    *fetched = (fetched.0 + 1, fetched.1 + size);
    crate::progress::fetched_one();
}

/// The paths no cache had when asked by name, where they were missing, which this command doesn't
/// ask about again.
static NAMES_MISSED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Puts `path` into the store from the first cache in use that holds it signed on its own by a
/// trusted key. Nothing is fetched when none does: what needs it fails to find it, or is built.
fn fetch_by_name(
    lab: &Lab,
    path: &StorePath,
    caches: &[Location],
    trusted: &[TrustedKey],
) -> Result<(), String> {
    let missed = || NAMES_MISSED.lock().expect("the paths missed are readable");
    let here = lab.on_host(path);
    if !crate::store::is_entry(path.hash()) || missed().contains(&here) {
        return Ok(());
    }
    let partial = partial_file(lab, path.hash())?;
    let names = signer_names(trusted);
    let mut failed = Vec::new();
    for cache in caches.iter().filter(|cache| !is_down(cache)) {
        for name in &names {
            let bytes = match cache.read(&info_name(path.hash(), name), &partial) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(e) => {
                    mark_down(cache, &e);
                    break;
                }
            };
            let info = serde_json::from_slice::<SignedPath>(&bytes)
                .ok()
                .filter(|signed| signed_by(trusted, name, signed))
                .and_then(|signed| serde_json::from_str::<PathInfo>(&signed.info).ok())
                .filter(|info| {
                    info.path == path.hash()
                        && info.archived.refs.iter().all(|r| crate::store::is_entry(r))
                });
            let Some(info) = info else {
                warn_once(
                    cache,
                    &format!("it holds a path's info without a trusted signature, from {name}"),
                );
                continue;
            };
            fetching(path.name().unwrap_or(path.hash()));
            match unpack(lab, cache, path.hash(), &info.archived, &partial) {
                Ok(()) => {
                    let refs: String = info
                        .archived
                        .refs
                        .iter()
                        .map(|r| format!("{r}\n"))
                        .collect();
                    let record = crate::chain::references_record(lab, path);
                    if let Some(parent) = record.parent() {
                        fs::create_dir_all(parent).map_err(with_path(parent))?;
                    }
                    whole::write(&record, &refs).map_err(with_path(&record))?;
                    count_fetched(info.archived.size);
                    return Ok(());
                }
                Err(Refusal::Different(why) | Refusal::Failed(why)) => {
                    failed.push(format!("{}: {why}", cache.shown()));
                }
            }
        }
    }
    if !failed.is_empty() {
        return Err(failed.join("; "));
    }
    missed().insert(here);
    Ok(())
}

/// How many paths are fetched at once: enough to keep a link busy while each waits on its
/// request, few enough that a cache serving many machines isn't flooded.
const FETCHING_AT_ONCE: usize = 8;

/// Puts every one of `paths` a cache traced and the store lacks into it, as [`materialize`] does
/// one, a few at a time, since each mostly waits on its request.
pub fn materialize_all<'a>(
    lab: &Lab,
    paths: impl IntoIterator<Item = &'a StorePath>,
) -> Result<(), String> {
    let (caches, trusted) = CACHES
        .lock()
        .expect("the caches in use are readable")
        .clone();
    materialize_all_from(lab, paths, &caches, &trusted)
}

/// [`materialize_all`] from `caches`, trusting `trusted`. The first error is the one returned,
/// once the fetches already under way are done.
fn materialize_all_from<'a>(
    lab: &Lab,
    paths: impl IntoIterator<Item = &'a StorePath>,
    caches: &[Location],
    trusted: &[TrustedKey],
) -> Result<(), String> {
    // The biggest first, so the last to finish isn't a big one started late.
    let mut pending: Vec<(u64, &StorePath)> = paths
        .into_iter()
        .filter_map(|path| traced(lab, path).map(|(_, size)| (size, path)))
        .collect();
    pending.sort_by_key(|&(size, _)| std::cmp::Reverse(size));
    let pending: Vec<&StorePath> = pending.into_iter().map(|(_, path)| path).collect();
    if pending.len() > 1 && crate::progress::mode() == crate::progress::Mode::Verbose {
        let at_once = FETCHING_AT_ONCE.min(pending.len());
        eprintln!("  fetch  {} paths, {at_once} at a time", pending.len());
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..FETCHING_AT_ONCE.min(pending.len()) {
            scope.spawn(|| {
                while failed.lock().is_ok_and(|failed| failed.is_none()) {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(path) = pending.get(at) else {
                        break;
                    };
                    if let Err(e) = materialize_from(lab, path, caches, trusted)
                        && let Ok(mut failed) = failed.lock()
                    {
                        failed.get_or_insert(e);
                    }
                }
            });
        }
    });
    match failed.into_inner() {
        Ok(Some(e)) => Err(e),
        _ => Ok(()),
    }
}

/// Fetches `path`, which `kept` traced as `archived`, from the caches in use.
fn fetch_path(
    lab: &Lab,
    path: &StorePath,
    kept: &Kept,
    archived: &Archived,
    caches: &[Location],
    trusted: &[TrustedKey],
) -> Result<(), String> {
    if !signed_by(trusted, &kept.signer, &kept.signed) {
        return Err(format!(
            "no key trusted now signed its trace, which {} did",
            kept.signer
        ));
    }
    // The cache that traced it first; another may have packed the same path into other bytes.
    let mut order: Vec<&Location> = caches.iter().filter(|cache| !is_down(cache)).collect();
    order.sort_by_key(|cache| cache.shown() != kept.cache);
    if order.is_empty() {
        return Err("no cache is in use to fetch it from".to_owned());
    }
    let partial = partial_file(lab, path.hash())?;
    let mut failed = Vec::new();
    for cache in order {
        let why = match unpack(lab, cache, path.hash(), archived, &partial) {
            Ok(()) => return Ok(()),
            Err(Refusal::Different(why)) => {
                match unpack_as_traced_now(lab, path, kept, cache, trusted, &partial) {
                    Ok(true) => return Ok(()),
                    Ok(false) => why,
                    Err(e) => format!("{why}; {e}"),
                }
            }
            Err(Refusal::Failed(why)) => why,
        };
        failed.push(format!("{}: {why}", cache.shown()));
    }
    Err(failed.join("; "))
}

/// Puts `path` into the store from the archive that `cache`'s current trace of the build `kept`
/// traced names, when that differs from the archive `kept` names (as when the cache packed it
/// again), and keeps that trace in place of `kept`. False when the cache names no other archive.
fn unpack_as_traced_now(
    lab: &Lab,
    path: &StorePath,
    kept: &Kept,
    cache: &Location,
    trusted: &[TrustedKey],
    partial: &Path,
) -> Result<bool, String> {
    let old = kept.signed.trace()?;
    let Some(then) = old.paths.get(path.hash()) else {
        return Ok(false);
    };
    // A trace kept from before the fix-up rules changed names the same path as the build under
    // the current rules, which is all a cache may still hold.
    let current = &crate::fixup::rules()[..16];
    let rules: BTreeSet<&str> = [old.rules.as_str(), current].into();
    for rules in rules {
        let Some((signer, signed, trace)) = read_trace(lab, cache, trusted, &old.key, rules)?
        else {
            continue;
        };
        let Some(now) = trace.paths.get(path.hash()) else {
            continue;
        };
        if now.archive == then.archive {
            continue;
        }
        unpack(lab, cache, path.hash(), now, partial).map_err(Refusal::into_message)?;
        let kept = Kept {
            cache: cache.shown(),
            signer,
            signed,
            fixed: kept.fixed.with_file_name(format!("{}-{rules}", old.key)),
        };
        keep(lab, &kept, &trace)?;
        return Ok(true);
    }
    Ok(false)
}

/// Why [`unpack`] put nothing into the store.
enum Refusal {
    /// The archive the cache gave isn't the one the trace names.
    Different(String),
    Failed(String),
}

impl Refusal {
    fn into_message(self) -> String {
        match self {
            Self::Different(why) | Self::Failed(why) => why,
        }
    }
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// How many paths, and how many bytes, were fetched since this was last asked, clearing the line
/// that said what was being fetched.
pub fn fetched() -> (usize, u64) {
    crate::progress::fetched();
    std::mem::take(&mut *FETCHED.lock().expect("what was fetched is writable"))
}

/// What a store path holds that its dependents' keys read, so a key can be worked out from a
/// trace without the path itself: its directories, the files directly in `lib`, and its `.pc`
/// files. Links count as what they point to, as reading through them would find.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listing {
    dirs: BTreeSet<String>,
    /// The directories that are links, which the listing doesn't follow.
    linked: BTreeSet<String>,
    lib: BTreeSet<String>,
    /// Each `.pc` file's text, by its path, under `lib/pkgconfig` or `share/pkgconfig`.
    pc: BTreeMap<String, String>,
}

impl Listing {
    /// The listing of the store path at `dir`.
    pub(crate) fn of(dir: &Path) -> Result<Self, String> {
        let mut listing = Self::default();
        let mut pending = vec![String::new()];
        while let Some(relative) = pending.pop() {
            for (name, full) in entries(&dir.join(&relative))? {
                if !full.is_dir() {
                    continue;
                }
                let path = if relative.is_empty() {
                    name
                } else {
                    format!("{relative}/{name}")
                };
                if full.is_symlink() {
                    listing.linked.insert(path.clone());
                } else {
                    pending.push(path.clone());
                }
                listing.dirs.insert(path);
            }
        }
        for (name, full) in entries(&dir.join("lib"))? {
            if full.exists() && !full.is_dir() {
                listing.lib.insert(name);
            }
        }
        listing.pc = pc_of(dir)?;
        Ok(listing)
    }
}

/// The `.pc` files of the store path at `dir`, by path under it.
fn pc_of(dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut found = BTreeMap::new();
    for pc_dir in crate::requires::PC_DIRS {
        for (name, full) in entries(&dir.join(pc_dir))? {
            if name.ends_with(".pc") && full.is_file() {
                let text = fs::read_to_string(&full).map_err(with_path(&full))?;
                found.insert(format!("{pc_dir}/{name}"), text);
            }
        }
    }
    Ok(found)
}

/// The entries of `dir` by name, through a link if it is one, or none when it isn't a directory.
fn entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let Ok(read) = fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    read.map(|entry| {
        let entry = entry.map_err(with_path(dir))?;
        Ok((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ))
    })
    .collect()
}

/// Puts the store path `path` from `cache` into the store, unless it's there, checking its
/// archive is the one `archived` describes. Nothing of a failed attempt stays in the store, and
/// another command that put it there first is as good.
fn unpack(
    lab: &Lab,
    cache: &Location,
    path: &str,
    archived: &Archived,
    partial: &Path,
) -> Result<(), Refusal> {
    let target = lab.on_host(&StorePath::from_hash(path));
    if target.exists() {
        return Ok(());
    }
    if cache.download(&archive_name(path), partial, archived.size, true)? == Object::Missing {
        return Err(format!("it doesn't have {path}").into());
    }
    let actual = sha256_of(partial)?;
    if actual != archived.archive {
        let _ = fs::remove_file(partial);
        return Err(Refusal::Different(format!(
            "{path} is {actual}, and its trace says {}",
            archived.archive
        )));
    }
    // Unpacked beside where it goes, so moving it there is one rename within the store.
    let unpacked = target.with_extension(format!("fetching{}", std::process::id()));
    fs::create_dir_all(&unpacked).map_err(with_path(&unpacked))?;
    let unpack_from = |archive: fs::File| -> std::io::Result<()> {
        let mut entries = tar::Archive::new(zstd::Decoder::new(archive)?);
        entries.set_preserve_permissions(true);
        entries.set_preserve_mtime(true);
        entries.set_unpack_xattrs(false);
        entries.unpack(&unpacked)
    };
    let unpacked_now = fs::File::open(partial).and_then(unpack_from);
    let _ = fs::remove_file(partial);
    // A trusted signer still gives no setuid program: privileges come from a system's wrappers.
    let moved = unpacked_now
        .map_err(|e| format!("unpacking {path}: {e}"))
        .and_then(|()| crate::settle::settle_modes(&unpacked))
        .and_then(|()| whole::tree(&unpacked, &target).map_err(with_path(&target)));
    match moved {
        Ok(()) => Ok(()),
        Err(e) => {
            remove_unpacked(&unpacked);
            if target.exists() {
                Ok(())
            } else {
                Err(e.into())
            }
        }
    }
}

/// Removes a directory unpacking left, read-only directories and all.
fn remove_unpacked(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(here) = pending.pop() {
        let _ = fs::set_permissions(&here, fs::Permissions::from_mode(0o700));
        for (_, full) in entries(&here).unwrap_or_default() {
            if full.is_dir() && !full.is_symlink() {
                pending.push(full);
            }
        }
    }
    let _ = fs::remove_dir_all(dir);
}

/// What a push did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pushed {
    pub traces: usize,
    pub archives: usize,
    /// Seed tarballs, which a machine with none fetches to build from.
    pub seeds: usize,
    /// Traces the cache had already, from this signer, saying something else.
    pub disagreeing: Vec<String>,
    /// Builds left out because they carry a configuration, as a system does, which a cache would
    /// hand to anyone.
    pub private: Vec<String>,
    /// Builds left out because their recipes say a cache mustn't hand them on.
    pub withheld: Vec<String>,
}

/// Whether the build under `key`, its hash and then the package's name and version, is of one
/// of the packages `withheld` names.
fn is_withheld(key: &str, withheld: &BTreeSet<String>) -> bool {
    let name = key.split_once('-').map_or("", |(_, name)| name);
    withheld.iter().any(|id| {
        name.strip_prefix(id.as_str()).is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix('-')
                    .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
        })
    })
}

/// Whether the store path at `path` carries the configuration it was made from.
fn carries_configuration(path: &Path) -> bool {
    path.join(crate::graph::CONFIGURATION).is_dir()
}

/// Pushes to the directory `cache` every build `lab` keeps under the current fix-up rules whose
/// paths are all in the store, signed by `signer`. Paths go up before the trace naming them.
/// With `only`, just the builds under those keys, and only the pinned seed.
pub fn push(
    lab: &Lab,
    cache: &Location,
    signer: &SigningKeyFile,
    only: Option<&BTreeSet<String>>,
) -> Result<Pushed, String> {
    push_withholding(lab, cache, signer, only, &BTreeSet::new())
}

/// [`push`], leaving out the builds of the packages `withheld` names.
pub fn push_withholding(
    lab: &Lab,
    cache: &Location,
    signer: &SigningKeyFile,
    only: Option<&BTreeSet<String>>,
    withheld: &BTreeSet<String>,
) -> Result<Pushed, String> {
    let dir = cache.dir()?;
    let current = &crate::fixup::rules()[..16];
    let records = lab.work.join("fixed");
    let mut pushed = Pushed::default();
    let mut entries: Vec<_> = fs::read_dir(&records)
        .map_err(with_path(&records))?
        .collect::<Result<_, _>>()
        .map_err(with_path(&records))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        // The rules come last, after the key's path, whose name has dashes of its own.
        let Some((key, rules)) = name.rsplit_once('-') else {
            continue;
        };
        let wanted = only.is_none_or(|keys| keys.contains(key));
        if !wanted || (rules != current && rules != "built") {
            continue;
        }
        if is_withheld(key, withheld) {
            pushed.withheld.push(key.to_owned());
            continue;
        }
        let record = fs::read_to_string(entry.path()).map_err(with_path(&entry.path()))?;
        let paths: Vec<&str> = if rules == "built" {
            vec![key]
        } else {
            record
                .split(' ')
                .filter_map(|part| part.split_once('=').map(|(_, path)| path))
                .collect()
        };
        let in_store = |path: &&str| lab.on_host(&StorePath::from_hash(path)).is_dir();
        if paths.is_empty() || !paths.iter().all(in_store) {
            continue;
        }
        if paths
            .iter()
            .any(|path| carries_configuration(&lab.on_host(&StorePath::from_hash(path))))
        {
            pushed.private.push(key.to_owned());
            continue;
        }
        let mut archived = BTreeMap::new();
        for path in paths {
            let archive = dir.join(archive_name(path));
            if !archive.exists() {
                pack(lab, path, &archive)?;
                pushed.archives += 1;
            }
            let refs = crate::chain::references_of(lab, &StorePath::from_hash(path))?
                .iter()
                .map(|r| r.hash().to_owned())
                .collect();
            let this = Archived {
                archive: sha256_of(&archive)?,
                size: fs::metadata(&archive).map_err(with_path(&archive))?.len(),
                refs,
                listing: Listing::of(&lab.on_host(&StorePath::from_hash(path)))?,
            };
            // One for another archive stays as it was; one for this archive that says something
            // else of it, such as what an older wrath read it to refer to, is replaced.
            let info = dir.join(info_name(path, &signer.name));
            let theirs = fs::read(&info)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SignedPath>(&bytes).ok())
                .and_then(|signed| serde_json::from_str::<PathInfo>(&signed.info).ok());
            if theirs.is_none_or(|theirs| {
                theirs.archived != this && theirs.archived.archive == this.archive
            }) {
                let signed = signer.sign_path(&PathInfo {
                    path: path.to_owned(),
                    archived: this.clone(),
                });
                write_whole(
                    &info,
                    &serde_json::to_vec(&signed).expect("a path's info serializes"),
                )?;
            }
            archived.insert(path.to_owned(), this);
        }
        let trace = Trace {
            key: key.to_owned(),
            rules: rules.to_owned(),
            record,
            paths: archived,
        };
        let file = dir.join(trace_name(key, rules, &signer.name));
        // One this wrath can't read, from an older format, is replaced, as is one of the same
        // build that says something else of it; one of a build that came out differently stays
        // as it was.
        let theirs = fs::read(&file).ok().and_then(|bytes| {
            let signed: Signed = serde_json::from_slice(&bytes).ok()?;
            signed.trace().ok()
        });
        match theirs {
            Some(theirs) if theirs == trace => continue,
            Some(theirs) if !theirs.same_build(&trace) => {
                pushed.disagreeing.push(key.to_owned());
                continue;
            }
            Some(_) | None => {}
        }
        let signed = serde_json::to_vec(&signer.sign(&trace)).expect("a trace serializes");
        write_whole(&file, &signed)?;
        pushed.traces += 1;
    }
    let pinned = if only.is_some() {
        Some(crate::seed::pin(lab)?.0)
    } else {
        None
    };
    pushed.seeds = push_seeds(lab, dir, pinned.as_deref())?;
    Ok(pushed)
}

/// Says in the directory `cache`, signed by `signer`, that the build under `key` and `rules` is
/// wrath from the source whose hash is `source`, once the cache has that build's trace from
/// `signer`. Whether it said so now.
pub fn push_wrath(
    cache: &Location,
    signer: &SigningKeyFile,
    source: &str,
    key: &str,
    rules: &str,
) -> Result<bool, String> {
    let dir = cache.dir()?;
    if !dir.join(trace_name(key, rules, &signer.name)).is_file() {
        return Ok(false);
    }
    let build = WrathBuild {
        source: source.to_owned(),
        key: key.to_owned(),
        rules: rules.to_owned(),
    };
    let signed = serde_json::to_vec(&signer.sign_wrath(&build)).expect("a wrath build serializes");
    let file = dir.join(wrath_name(source, &signer.name));
    if fs::read(&file).is_ok_and(|there| there == signed) {
        return Ok(false);
    }
    write_whole(&file, &signed)?;
    Ok(true)
}

/// The files in the cache directory `dir`, relative to it, that a clean removes. A build stays when
/// its key is in `keys` or it was pushed within `within`, as does every build one that stays
/// refers to, so what it needs can still be fetched; then each archive a build that stays has,
/// the seed `seed`, each other seed pushed within `within`, and which build is wrath, while that
/// build stays.
pub fn unused_in(
    dir: &Path,
    keys: &BTreeSet<String>,
    seed: Option<&str>,
    within: std::time::Duration,
) -> Result<Vec<PathBuf>, String> {
    let now = std::time::SystemTime::now();
    let recent = |relative: &Path| {
        fs::metadata(dir.join(relative))
            .and_then(|meta| meta.modified())
            .is_ok_and(|time| now.duration_since(time).map_or(true, |age| age < within))
    };
    // The files `depth` directories down from `under`, relative to `dir`.
    let files = |under: &str, depth: usize| -> Vec<PathBuf> {
        let mut level = vec![dir.join(under)];
        for _ in 0..depth {
            level = level
                .iter()
                .filter_map(|parent| fs::read_dir(parent).ok())
                .flatten()
                .filter_map(|entry| Some(entry.ok()?.path()))
                .collect();
        }
        level
            .into_iter()
            .filter(|file| file.is_file())
            .filter_map(|file| Some(file.strip_prefix(dir).ok()?.to_path_buf()))
            .collect()
    };
    let read = |relative: &Path| -> Option<Trace> {
        let bytes = fs::read(dir.join(relative)).ok()?;
        serde_json::from_slice::<Signed>(&bytes).ok()?.trace().ok()
    };

    // Each build's trace, by its key and rules, signed by one key or another.
    let traces: Vec<(PathBuf, Option<Trace>)> = files("traces", 3)
        .into_iter()
        .map(|relative| {
            let trace = read(&relative);
            (relative, trace)
        })
        .collect();
    let mut having: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (n, (_, trace)) in traces.iter().enumerate() {
        for path in trace.iter().flat_map(|trace| trace.paths.keys()) {
            having.entry(path).or_default().push(n);
        }
    }
    let mut wanted: Vec<usize> = (0..traces.len())
        .filter(|&n| {
            let key = traces[n].0.iter().nth(1).and_then(|key| key.to_str());
            key.is_some_and(|key| keys.contains(key)) || recent(&traces[n].0)
        })
        .collect();
    let mut kept = BTreeSet::new();
    while let Some(n) = wanted.pop() {
        if !kept.insert(n) {
            continue;
        }
        let refs = traces[n].1.iter().flat_map(|trace| trace.paths.values());
        for path in refs.flat_map(|archived| &archived.refs) {
            wanted.extend(having.get(path.as_str()).into_iter().flatten());
        }
    }
    let archives: BTreeSet<PathBuf> = kept
        .iter()
        .flat_map(|&n| traces[n].1.iter().flat_map(|trace| trace.paths.keys()))
        .map(|path| PathBuf::from(archive_name(path)))
        .collect();
    let built: BTreeSet<(&str, &str)> = kept
        .iter()
        .filter_map(|&n| traces[n].1.as_ref())
        .map(|trace| (trace.key.as_str(), trace.rules.as_str()))
        .collect();
    let wrath_kept = |relative: &Path| {
        let Ok(bytes) = fs::read(dir.join(relative)) else {
            return false;
        };
        serde_json::from_slice::<SignedWrath>(&bytes)
            .ok()
            .and_then(|signed| serde_json::from_str::<WrathBuild>(&signed.build).ok())
            .is_some_and(|build| built.contains(&(build.key.as_str(), build.rules.as_str())))
    };

    let mut unused: Vec<PathBuf> = traces
        .iter()
        .enumerate()
        .filter(|(n, _)| !kept.contains(n))
        .map(|(_, (relative, _))| relative.clone())
        .collect();
    let pinned = seed.map(|seed| PathBuf::from(seed_name(seed)));
    let unkept = files("paths", 1)
        .into_iter()
        .filter(|relative| !archives.contains(relative))
        .chain(
            files("seed", 1)
                .into_iter()
                .filter(|relative| pinned.as_ref() != Some(relative)),
        )
        .chain(
            files("wraths", 2)
                .into_iter()
                .filter(|relative| !wrath_kept(relative)),
        )
        .chain(files("infos", 2).into_iter().filter(|relative| {
            let path = relative.iter().nth(1).and_then(|path| path.to_str());
            !path.is_some_and(|path| archives.contains(Path::new(&archive_name(path))))
        }));
    unused.extend(unkept.filter(|relative| !recent(relative)));
    unused.sort();
    Ok(unused)
}

/// Removes `files`, relative to the cache directory `dir`, and the directories that leaves empty.
pub fn remove_from(dir: &Path, files: &[PathBuf]) -> Result<(), String> {
    for relative in files {
        let file = dir.join(relative);
        fs::remove_file(&file).map_err(with_path(&file))?;
        // Directories go while they're empty, up to the cache's own ones, which stay.
        let mut parent = file.parent();
        while let Some(empty) = parent.filter(|p| p.parent() != Some(dir) && *p != dir) {
            if fs::remove_dir(empty).is_err() {
                break;
            }
            parent = empty.parent();
        }
    }
    Ok(())
}

/// Where a cache keeps the seed tarball whose SHA-256 is `sha256`. The name is the hash, so what's
/// fetched is checked against it and the cache needs no trust.
fn seed_name(sha256: &str) -> String {
    format!("seed/{sha256}.tar.xz")
}

/// The most a seed tarball may be.
const SEED_LIMIT: u64 = 1 << 30;

/// Copies the seed tarballs `lab` has into the cache at `dir`, each only when it's what its name
/// says, so a machine without the seed can fetch it there and build; with `only`, just that one.
/// How many went up.
fn push_seeds(lab: &Lab, dir: &Path, only: Option<&str>) -> Result<usize, String> {
    let seeds = lab.work.join("seed");
    let Ok(entries) = fs::read_dir(&seeds) else {
        return Ok(0);
    };
    let mut pushed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(sha256) = name.strip_suffix(".tar.xz") else {
            continue;
        };
        let target = dir.join(seed_name(sha256));
        let hashed = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit());
        let wanted = only.is_none_or(|pinned| pinned == sha256);
        if !hashed || !wanted || target.exists() || sha256_of(&entry.path())? != sha256 {
            continue;
        }
        let parent = target.parent().expect("a seed is in a directory");
        fs::create_dir_all(parent).map_err(with_path(parent))?;
        whole::copy(&entry.path(), &target).map_err(with_path(&target))?;
        pushed += 1;
    }
    Ok(pushed)
}

/// Fetches the seed tarball whose SHA-256 is `sha256` into `file`, from `url` or else the first
/// cache in use that has it. Whether one had it.
pub fn fetch_seed(url: Option<&str>, sha256: &str, file: &Path) -> Result<bool, String> {
    fetch_seed_or(&caches_in_use(), url, sha256, file)
}

fn fetch_seed_or(
    caches: &[Location],
    url: Option<&str>,
    sha256: &str,
    file: &Path,
) -> Result<bool, String> {
    let Some(url) = url else {
        return fetch_seed_from(caches, sha256, file);
    };
    let found = match download_seed(url, file) {
        // An address can answer with something else, such as a page that says the file moved.
        Ok(true) if sha256_of(file)? != sha256 => {
            Err(format!("downloading the seed: {url} has another file"))
        }
        found => found,
    };
    if found == Ok(true) || fetch_seed_from(caches, sha256, file) == Ok(true) {
        return Ok(true);
    }
    // The seed should be at its address, so an error is about that and not the caches.
    found
}

/// Downloads the seed's tarball from `url` into `file`, or says there's nothing there.
fn download_seed(url: &str, file: &Path) -> Result<bool, String> {
    let found = match url.strip_prefix("file://") {
        Some(path) => Location::Dir(PathBuf::from("/")).download(path, file, SEED_LIMIT, true),
        None => crate::http::object(url, file, SEED_LIMIT, true),
    };
    found
        .map(|object| object == Object::Got)
        .map_err(|e| format!("downloading the seed: {e}"))
}

fn caches_in_use() -> Vec<Location> {
    let using = CACHES.lock().expect("the caches in use are readable");
    using.0.clone()
}

fn fetch_seed_from(caches: &[Location], sha256: &str, file: &Path) -> Result<bool, String> {
    let mut failed = Vec::new();
    for cache in caches.iter().filter(|cache| !is_down(cache)) {
        match cache.download(&seed_name(sha256), file, SEED_LIMIT, true) {
            Ok(Object::Got) if sha256_of(file)? == sha256 => return Ok(true),
            Ok(Object::Got) => failed.push(format!("{} has another file", cache.shown())),
            Ok(Object::Missing) => {}
            Err(e) => failed.push(format!("{}: {e}", cache.shown())),
        }
    }
    if failed.is_empty() {
        Ok(false)
    } else {
        Err(format!("fetching the seed: {}", failed.join("; ")))
    }
}

/// Whether a cache in use has the seed tarball whose SHA-256 is `sha256`, asked without fetching
/// it.
pub fn has_seed(sha256: &str) -> bool {
    let name = seed_name(sha256);
    caches_in_use()
        .iter()
        .filter(|cache| !is_down(cache))
        .any(|cache| match cache {
            Location::Dir(dir) => dir.join(&name).is_file(),
            Location::Http(base) => crate::http::exists(&format!("{base}/{name}")) == Ok(true),
        })
}

/// Archives the store path `path` at `archive`, as [`unpack`] reads it.
fn pack(lab: &Lab, path: &str, archive: &Path) -> Result<(), String> {
    let dir = archive.parent().expect("an archive is in a directory");
    fs::create_dir_all(dir).map_err(with_path(dir))?;
    let partial = archive.with_extension(format!("partial{}", std::process::id()));
    let output = Command::new("tar")
        .args(["--zstd", "--create", "--sort=name", "--numeric-owner"])
        // Whoever built it and whenever, it archives the same.
        .args(["--owner=0", "--group=0"])
        .arg(format!("--mtime=@{}", crate::store::STORE_TIME))
        .arg("--file")
        .arg(&partial)
        .arg("--directory")
        .arg(lab.on_host(&StorePath::from_hash(path)))
        .arg(".")
        .output()
        .map_err(|e| format!("tar: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "archiving {path}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    whole::file(&partial, archive).map_err(with_path(archive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seed_downloads_from_a_file_or_isnt_there() {
        let dir = tempfile::tempdir().unwrap();
        let (seed, file) = (dir.path().join("seed.tar.xz"), dir.path().join("download"));
        let url = format!("file://{}", seed.display());
        assert_eq!(download_seed(&url, &file), Ok(false));
        fs::write(&seed, "the seed").unwrap();
        assert_eq!(download_seed(&url, &file), Ok(true));
        assert_eq!(fs::read_to_string(&file).unwrap(), "the seed");
    }

    const KEY: &str = "abc123def4567890abc123def4567890abc12345-hello-1.0";
    const PATH: &str = "0123456789abcdef0123456789abcdef01234567-hello-1.0";

    /// A lab with one built package at `KEY`, moved to `path`, holding one file.
    fn lab_with(dir: &Path, path: &str) -> Lab {
        let lab = Lab::new(dir);
        let store = lab.work.join("store").join(path);
        fs::create_dir_all(store.join("bin")).unwrap();
        fs::write(store.join("bin/hello"), "#!/bin/sh\necho hello\n").unwrap();
        let fixed = lab.work.join("fixed");
        fs::create_dir_all(&fixed).unwrap();
        let rules = &crate::fixup::rules()[..16];
        fs::write(fixed.join(format!("{KEY}-{rules}")), format!("out={path}")).unwrap();
        lab
    }

    #[test]
    fn a_package_archives_the_same_whenever_it_was_built() {
        let dir = tempfile::tempdir().unwrap();
        let lab = Lab::new(dir.path());
        let archive = |time: i64| {
            let store = lab.work.join("store").join(PATH);
            fs::create_dir_all(store.join("bin")).unwrap();
            fs::write(store.join("bin/hello"), "#!/bin/sh\necho hello\n").unwrap();
            let when = filetime::FileTime::from_unix_time(time, 0);
            for path in [store.join("bin/hello"), store.join("bin"), store.clone()] {
                filetime::set_file_mtime(&path, when).unwrap();
            }
            let out = dir.path().join(format!("{time}.tar.zst"));
            pack(&lab, PATH, &out).unwrap();
            fs::read(out).unwrap()
        };
        assert_eq!(archive(1_700_000_000), archive(1_800_000_000));
    }

    #[test]
    fn a_key_reads_back_as_it_was_written_and_signs_what_its_public_key_verifies() {
        let key = SigningKeyFile::generate("home-1").unwrap();
        let again = SigningKeyFile::parse(&key.secret()).unwrap();
        assert_eq!(again.public(), key.public());
        let trusted = TrustedKey::parse(&key.public()).unwrap();
        let trace = Trace {
            key: KEY.into(),
            rules: "r".into(),
            record: format!("out={PATH}"),
            paths: Default::default(),
        };
        let mut signed = key.sign(&trace);
        assert!(trusted.verifies(&signed));
        assert_eq!(signed.trace().unwrap(), trace);
        // The signature covers the bytes as sent: a field added or one changed doesn't pass.
        let changed = signed
            .trace
            .replacen(&format!("out={PATH}"), "out=someone-elses", 1);
        let added = signed.trace.replacen('{', "{\"extra\":1,", 1);
        for trace in [changed, added] {
            signed.trace = trace;
            assert!(!trusted.verifies(&signed));
        }
        // Nor does the same trace signed without what marks it as one.
        let bare = Signed {
            signature: hex(&key
                .key
                .sign(serde_json::to_string(&trace).unwrap().as_bytes())
                .to_bytes()),
            trace: serde_json::to_string(&trace).unwrap(),
        };
        assert!(!trusted.verifies(&bare));
        let other = TrustedKey::parse(&SigningKeyFile::generate("x").unwrap().public()).unwrap();
        assert!(!other.verifies(&key.sign(&trace)));
    }

    #[test]
    fn a_trace_names_only_store_paths() {
        let trace = |path: &str, refs: &[&str]| Trace {
            key: KEY.into(),
            rules: "r".into(),
            record: String::new(),
            paths: BTreeMap::from([(
                path.to_owned(),
                Archived {
                    archive: String::new(),
                    refs: refs.iter().map(|r| (*r).to_owned()).collect(),
                    size: 0,
                    listing: Listing::default(),
                },
            )]),
        };
        assert!(names_store_paths(&trace(PATH, &[PATH, &PATH[..40]])));
        for bad in [
            "../../etc",
            "0123-x",
            "0123456789abcdef0123456789abcdef01234567-a/b",
        ] {
            assert!(!names_store_paths(&trace(bad, &[])), "{bad}");
            assert!(!names_store_paths(&trace(PATH, &[bad])), "{bad}");
        }
    }

    #[test]
    fn a_key_that_isnt_a_name_and_hex_is_refused() {
        for text in ["nohex", ":00", "a b:00", "k:zz", "k:0011"] {
            assert!(TrustedKey::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_push_leaves_out_what_its_recipe_says_a_cache_mustnt_hand_on() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        let withheld = BTreeSet::from(["hello".to_owned()]);
        let pushed = push_withholding(&built, &cache, &key, None, &withheld).unwrap();
        assert_eq!((pushed.traces, pushed.archives), (0, 0));
        assert_eq!(pushed.withheld, [KEY]);
        // Only that package: one whose name merely starts the same goes up.
        let others = BTreeSet::from(["hell".to_owned(), "hello-world".to_owned()]);
        let pushed = push_withholding(&built, &cache, &key, None, &others).unwrap();
        assert_eq!((pushed.traces, pushed.archives), (1, 1));
    }

    #[test]
    fn a_withheld_package_is_found_by_its_name_whatever_its_version() {
        let withheld = BTreeSet::from(["spotify".to_owned()]);
        let hash = "a".repeat(40);
        for (name, held) in [
            ("spotify-1.3.12.2781.g1dd5c2566d12", true),
            ("spotify-1.2.0", true),
            ("spotify", true),
            ("spotify-tui-0.25", false),
            ("spotifyd-0.4", false),
        ] {
            assert_eq!(
                is_withheld(&format!("{hash}-{name}"), &withheld),
                held,
                "{name}"
            );
        }
    }

    #[test]
    fn a_build_carrying_its_configuration_stays_out_of_a_push() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let config = built
            .work
            .join("store")
            .join(PATH)
            .join("config/system.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "[users.ada]\n").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o400)).unwrap();
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        let pushed = push(&built, &cache, &key, None).unwrap();
        assert_eq!((pushed.traces, pushed.archives), (0, 0));
        assert_eq!(pushed.private, [KEY]);
    }

    #[test]
    fn a_push_of_some_keys_leaves_the_other_builds_and_seeds_out() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        let seeds = built.work.join("seed");
        fs::create_dir_all(&seeds).unwrap();
        let mut hashes = Vec::new();
        for text in ["compilers", "older compilers"] {
            let tarball = seeds.join("seed.tar.xz");
            fs::write(&tarball, text).unwrap();
            let sha256 = sha256_of(&tarball).unwrap();
            fs::rename(&tarball, seeds.join(format!("{sha256}.tar.xz"))).unwrap();
            hashes.push(sha256);
        }
        fs::write(built.work.with_file_name("seed.pin"), &hashes[0]).unwrap();

        let others = BTreeSet::from(["0".repeat(40)]);
        let pushed = push(&built, &cache, &key, Some(&others)).unwrap();
        assert_eq!((pushed.traces, pushed.seeds), (0, 1));
        let wanted = BTreeSet::from([KEY.to_owned()]);
        let pushed = push(&built, &cache, &key, Some(&wanted)).unwrap();
        assert_eq!((pushed.traces, pushed.archives, pushed.seeds), (1, 1, 0));
    }

    #[test]
    fn a_clean_keeps_what_is_wanted_or_new_and_what_that_refers_to() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let signer = SigningKeyFile::generate("home").unwrap();
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 86_400);
        let put = |relative: &str, bytes: &[u8], old: bool| {
            let file = cache.join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, bytes).unwrap();
            if old {
                let file = fs::File::options().write(true).open(&file).unwrap();
                file.set_modified(long_ago).unwrap();
            }
        };
        let path = |n: u8| format!("{}{n:02}-p", &PATH[..38]);
        let key = |n: u8| format!("{}{n:02}-k", &KEY[..38]);
        let build = |n: u8, refs: &[u8], old: bool| {
            let trace = Trace {
                key: key(n),
                rules: "r".into(),
                record: format!("out={}", path(n)),
                paths: BTreeMap::from([(
                    path(n),
                    Archived {
                        archive: String::new(),
                        refs: refs.iter().map(|r| path(*r)).collect(),
                        size: 0,
                        listing: Listing::default(),
                    },
                )]),
            };
            let signed = serde_json::to_vec(&signer.sign(&trace)).unwrap();
            put(&trace_name(&key(n), "r", "home"), &signed, old);
            put(&archive_name(&path(n)), b"archive", old);
            put(&info_name(&path(n), "home"), b"info", old);
        };
        let wrath = |source: &str, n: u8| {
            let build = WrathBuild {
                source: source.into(),
                key: key(n),
                rules: "r".into(),
            };
            let signed = serde_json::to_vec(&signer.sign_wrath(&build)).unwrap();
            put(&wrath_name(source, "home"), &signed, true);
        };
        // 1 is wanted and refers to 2; 3 is neither; 4 was pushed lately.
        build(1, &[2], true);
        build(2, &[], true);
        build(3, &[], true);
        build(4, &[], false);
        put(&archive_name(&path(5)), b"no build has it", true);
        put(&seed_name("pinned"), b"seed", true);
        put(&seed_name("older"), b"seed", true);
        put(&seed_name("newer"), b"seed", false);
        wrath("kept", 1);
        wrath("gone", 3);

        let keys = BTreeSet::from([key(1)]);
        let within = std::time::Duration::from_secs(30 * 86_400);
        let unused = unused_in(cache, &keys, Some("pinned"), within).unwrap();
        let expected: Vec<PathBuf> = [
            info_name(&path(3), "home"),
            archive_name(&path(3)),
            archive_name(&path(5)),
            seed_name("older"),
            trace_name(&key(3), "r", "home"),
            wrath_name("gone", "home"),
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(unused, expected);

        remove_from(cache, &unused).unwrap();
        assert!(!cache.join("traces").join(key(3)).exists());
        assert!(!cache.join("wraths/gone").exists());
        assert!(!cache.join("infos").join(path(3)).join("home").exists());
        assert!(cache.join("traces").is_dir() && cache.join("paths").is_dir());
        assert!(
            unused_in(cache, &keys, Some("pinned"), within)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn many_builds_are_asked_about_at_once_each_once_and_a_failure_is_said() {
        let asked = Mutex::new(Vec::new());
        let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let builds: Vec<usize> = (0..40).collect();
        let ask = |build: &usize| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            running.fetch_sub(1, Ordering::SeqCst);
            asked.lock().unwrap().push(*build);
            match build {
                7 => Err("cache unreadable".to_owned()),
                _ => Ok(()),
            }
        };
        assert_eq!(at_once(&builds, ask), Err("cache unreadable".to_owned()));
        let mut asked = asked.into_inner().unwrap();
        asked.sort_unstable();
        assert_eq!(asked, builds);
        assert!((2..=ASKING_AT_ONCE).contains(&most.into_inner()));
        assert_eq!(at_once(&[] as &[usize], |_| Ok(())), Ok(()));
    }

    #[test]
    fn an_output_a_split_emptied_is_fetched_when_a_build_needs_it() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        fs::remove_dir_all(built.work.join("store").join(PATH).join("bin")).unwrap();
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &cache, &key, None).unwrap();

        let fresh = Lab::new(dir.path().join("fresh"));
        let rules = &crate::fixup::rules()[..16];
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());
        let path = StorePath::from_hash(PATH);
        assert!(holds_nothing(&fresh, &path));
        // A build mounts every output of what it's built with, an empty one too.
        materialize_from(&fresh, &path, std::slice::from_ref(&cache), &trusted).unwrap();
        assert!(fresh.on_host(&path).is_dir());
    }

    #[test]
    fn what_one_lab_pushes_another_fetches_by_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        let pushed = push(&built, &cache, &key, None).unwrap();
        assert_eq!((pushed.traces, pushed.archives), (1, 1));
        // Pushing again changes nothing.
        assert_eq!(push(&built, &cache, &key, None).unwrap(), Pushed::default());

        let fresh = Lab::new(dir.path().join("fresh"));
        let rules = &crate::fixup::rules()[..16];
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        let out = StorePath::from_hash(KEY);
        assert!(fetch_from(&fresh, &cache, &trusted, out.hash(), rules, &fixed).unwrap());
        assert_eq!(fs::read_to_string(&fixed).unwrap(), format!("out={PATH}"));
        // Its trace is enough for a key; the path itself comes when something needs it.
        let path = StorePath::from_hash(PATH);
        assert!(!fresh.on_host(&path).exists());
        assert!(has_dir(&fresh, &path, "bin").unwrap());
        assert!(!has_dir(&fresh, &path, "lib").unwrap());
        let archive = dir.path().join("cache").join(archive_name(PATH));
        let size = fs::metadata(archive).unwrap().len();
        assert_eq!(traced(&fresh, &path), Some((cache.shown(), size)));
        assert!(!holds_nothing(&fresh, &path));
        materialize_from(&fresh, &path, std::slice::from_ref(&cache), &trusted).unwrap();
        let file = fresh.work.join("store").join(PATH).join("bin/hello");
        assert_eq!(fs::read_to_string(file).unwrap(), "#!/bin/sh\necho hello\n");
        assert_eq!(traced(&fresh, &path), None);
        // Cleaned away, it's fetched again when something needs it.
        fs::remove_dir_all(fresh.on_host(&path)).unwrap();
        assert_eq!(traced(&fresh, &path), Some((cache.shown(), size)));
        materialize_from(&fresh, &path, std::slice::from_ref(&cache), &trusted).unwrap();
        assert!(fresh.on_host(&path).exists());
        // Its build was signed by a key no longer trusted, but a trusted one signed the path.
        let public = SigningKeyFile::generate("public").unwrap();
        push(&built, &cache, &public, None).unwrap();
        fs::remove_dir_all(fresh.on_host(&path)).unwrap();
        let trusted = vec![TrustedKey::parse(&public.public()).unwrap()];
        materialize_from(&fresh, &path, std::slice::from_ref(&cache), &trusted).unwrap();
        assert!(fresh.on_host(&path).exists());
    }

    #[test]
    fn a_push_replaces_what_says_something_else_of_the_same_build_and_keeps_a_different_one() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &cache, &key, None).unwrap();
        let rules = &crate::fixup::rules()[..16];
        let file = dir
            .path()
            .join("cache")
            .join(trace_name(KEY, rules, "home"));
        let info = dir.path().join("cache").join(info_name(PATH, "home"));
        let (pushed_trace, pushed_info) = (fs::read(&file).unwrap(), fs::read(&info).unwrap());
        let trace = || {
            let signed: Signed = serde_json::from_slice(&pushed_trace).unwrap();
            signed.trace().unwrap()
        };
        let rewrite = |change: &dyn Fn(&mut Trace)| {
            let mut trace = trace();
            change(&mut trace);
            fs::write(&file, serde_json::to_vec(&key.sign(&trace)).unwrap()).unwrap();
            let archived = trace.paths[PATH].clone();
            let signed = key.sign_path(&PathInfo {
                path: PATH.into(),
                archived,
            });
            fs::write(&info, serde_json::to_vec(&signed).unwrap()).unwrap();
        };
        // An older wrath read the path as referring to something it doesn't.
        let misread = format!("{}-not-a-ref", &PATH[..40]);
        rewrite(&|trace| {
            trace
                .paths
                .get_mut(PATH)
                .unwrap()
                .refs
                .push(misread.clone())
        });
        let pushed = push(&built, &cache, &key, None).unwrap();
        assert_eq!((pushed.traces, pushed.disagreeing.len()), (1, 0));
        assert_eq!(fs::read(&file).unwrap(), pushed_trace);
        assert_eq!(fs::read(&info).unwrap(), pushed_info);
        // A build that came out differently is said, and what the cache has stays.
        rewrite(&|trace| trace.record = "out=another".into());
        let different = fs::read(&file).unwrap();
        let pushed = push(&built, &cache, &key, None).unwrap();
        assert_eq!(
            (pushed.traces, pushed.disagreeing),
            (0, vec![KEY.to_owned()])
        );
        assert_eq!(fs::read(&file).unwrap(), different);
        // As is a path whose archive is another.
        rewrite(&|trace| trace.paths.get_mut(PATH).unwrap().archive = "0".repeat(64));
        let (different, other_info) = (fs::read(&file).unwrap(), fs::read(&info).unwrap());
        let pushed = push(&built, &cache, &key, None).unwrap();
        assert_eq!(pushed.disagreeing, vec![KEY.to_owned()]);
        assert_eq!(fs::read(&file).unwrap(), different);
        assert_eq!(fs::read(&info).unwrap(), other_info);
    }

    #[test]
    fn a_path_is_fetched_by_its_name_alone_when_a_trusted_key_signed_it() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &cache, &key, None).unwrap();
        let info = dir.path().join("cache").join(info_name(PATH, "home"));
        assert!(info.is_file());

        // A machine with no trace at all, as one that cleaned the path away and its records.
        let path = StorePath::from_hash(PATH);
        let fetch = |trusted: &[TrustedKey]| {
            let fresh = Lab::new(tempfile::tempdir_in(dir.path()).unwrap().keep());
            materialize_from(&fresh, &path, std::slice::from_ref(&cache), trusted).unwrap();
            fresh
        };
        let other = SigningKeyFile::generate("home").unwrap();
        let untrusted = fetch(&[TrustedKey::parse(&other.public()).unwrap()]);
        assert!(!untrusted.on_host(&path).exists());

        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        let fresh = fetch(&trusted);
        let file = fresh.on_host(&path).join("bin/hello");
        assert_eq!(fs::read_to_string(file).unwrap(), "#!/bin/sh\necho hello\n");
        assert!(crate::chain::references_record(&fresh, &path).is_file());

        // An info changed after it was signed counts for nothing.
        let text = fs::read_to_string(&info).unwrap();
        fs::write(&info, text.replace("\\\"size\\\":", "\\\"size\\\":1")).unwrap();
        assert!(!fetch(&trusted).on_host(&path).exists());
    }

    #[test]
    fn a_wrath_named_by_its_source_is_fetched_without_recipes_when_a_trusted_key_says_so() {
        const SOURCE: &str = "sha256-0123";
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        let rules = &crate::fixup::rules()[..16];
        // Not before the cache has the build's trace.
        assert!(!push_wrath(&cache, &key, SOURCE, KEY, rules).unwrap());
        push(&built, &cache, &key, None).unwrap();
        assert!(push_wrath(&cache, &key, SOURCE, KEY, rules).unwrap());
        assert!(!push_wrath(&cache, &key, SOURCE, KEY, rules).unwrap());

        let caches = std::slice::from_ref(&cache);
        let trust = |key: &SigningKeyFile| vec![TrustedKey::parse(&key.public()).unwrap()];
        let fresh = Lab::new(dir.path().join("fresh"));
        // Another key of the same name, another source, or none at all, gives nothing.
        let impostor = SigningKeyFile::generate("home").unwrap();
        assert_eq!(
            fetch_wrath_from(&fresh, caches, &trust(&impostor), SOURCE).unwrap(),
            None
        );
        assert_eq!(
            fetch_wrath_from(&fresh, caches, &trust(&key), "sha256-4567").unwrap(),
            None
        );
        let moved = dir.path().join("cache/wraths/sha256-4567/home");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::copy(dir.path().join("cache/wraths/sha256-0123/home"), &moved).unwrap();
        assert_eq!(
            fetch_wrath_from(&fresh, caches, &trust(&key), "sha256-4567").unwrap(),
            None
        );

        let found = fetch_wrath_from(&fresh, caches, &trust(&key), SOURCE).unwrap();
        assert_eq!(found, Some(StorePath::from_hash(PATH)));
        let program = fresh.work.join("store").join(PATH).join("bin/hello");
        assert_eq!(
            fs::read_to_string(program).unwrap(),
            "#!/bin/sh\necho hello\n"
        );
    }

    #[test]
    fn what_a_cache_traced_is_fetched_together_and_what_is_here_is_left() {
        const LIB: &str = "89abcdef0123456789abcdef0123456789abcdef-hello-1.0";
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let lib = built.work.join("store").join(LIB).join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("libhello.so"), "elf").unwrap();
        let rules = &crate::fixup::rules()[..16];
        let record = built.work.join("fixed").join(format!("{KEY}-{rules}"));
        fs::write(&record, format!("out={PATH} lib={LIB}")).unwrap();
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &cache, &key, None).unwrap();

        let fresh = Lab::new(dir.path().join("fresh"));
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());
        let paths = [StorePath::from_hash(PATH), StorePath::from_hash(LIB)];
        assert!(paths.iter().all(|path| !fresh.on_host(path).exists()));
        materialize_all_from(&fresh, &paths, std::slice::from_ref(&cache), &trusted).unwrap();
        assert!(paths.iter().all(|path| fresh.on_host(path).exists()));
        let library = fresh.work.join("store").join(LIB).join("lib/libhello.so");
        assert_eq!(fs::read_to_string(library).unwrap(), "elf");
        // Asked again, everything is here and nothing is fetched.
        materialize_all_from(&fresh, &paths, &[], &trusted).unwrap();
    }

    #[test]
    fn the_seed_goes_up_with_a_push_and_comes_back_by_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let seeds = built.work.join("seed");
        fs::create_dir_all(&seeds).unwrap();
        let tarball = seeds.join("good.tar.xz");
        fs::write(&tarball, "compilers").unwrap();
        let sha256 = sha256_of(&tarball).unwrap();
        fs::rename(&tarball, seeds.join(format!("{sha256}.tar.xz"))).unwrap();
        // One that isn't what its name says stays behind.
        let wrong = "0".repeat(64);
        fs::write(seeds.join(format!("{wrong}.tar.xz")), "something else").unwrap();
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        assert_eq!(push(&built, &cache, &key, None).unwrap().seeds, 1);
        assert_eq!(push(&built, &cache, &key, None).unwrap().seeds, 0);

        let file = dir.path().join("fetched");
        assert!(fetch_seed_from(std::slice::from_ref(&cache), &sha256, &file).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "compilers");
        assert!(!fetch_seed_from(std::slice::from_ref(&cache), &wrong, &file).unwrap());
        assert!(!fetch_seed_from(&[], &sha256, &file).unwrap());

        // When the address no longer has it or doesn't answer, a cache gives it.
        let caches = std::slice::from_ref(&cache);
        let gone = format!("file://{}", dir.path().join("gone").display());
        fs::remove_file(&file).unwrap();
        assert_eq!(fetch_seed_or(caches, Some(&gone), &sha256, &file), Ok(true));
        assert!(file.exists());
        let away = "http://127.0.0.1:1/seed.tar.xz";
        assert_eq!(fetch_seed_or(caches, Some(away), &sha256, &file), Ok(true));
        assert_eq!(fetch_seed_or(&[], Some(&gone), &sha256, &file), Ok(false));
        assert!(fetch_seed_or(&[], Some(away), &sha256, &file).is_err());

        // Nor is something else at the address taken for it.
        let moved = dir.path().join("moved");
        fs::write(&moved, "this file has moved").unwrap();
        let moved = format!("file://{}", moved.display());
        assert_eq!(
            fetch_seed_or(caches, Some(&moved), &sha256, &file),
            Ok(true)
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "compilers");
        assert!(fetch_seed_or(&[], Some(&moved), &sha256, &file).is_err());
    }

    #[test]
    fn a_listing_answers_what_a_key_reads_as_the_path_itself_would() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let lab = lab_with(&dir.path().join("built"), PATH);
        let store = lab.work.join("store").join(PATH);
        fs::create_dir_all(store.join("lib64/pkgconfig")).unwrap();
        fs::write(store.join("lib64/pkgconfig/hello.pc"), "Requires: zlib\n").unwrap();
        fs::write(store.join("lib64/ld-linux-x86-64.so.2"), "elf").unwrap();
        symlink("lib64", store.join("lib")).unwrap();
        fs::create_dir_all(store.join("share/pkgconfig")).unwrap();
        fs::write(store.join("share/pkgconfig/data.pc"), "Name: data\n").unwrap();
        symlink("missing", store.join("share/gone")).unwrap();

        let listing = Listing::of(&store).unwrap();
        assert_eq!(listing.linked, BTreeSet::from(["lib".to_owned()]));
        assert_eq!(
            listing.lib,
            BTreeSet::from(["ld-linux-x86-64.so.2".to_owned()])
        );
        assert_eq!(pc_of(&store).unwrap(), listing.pc);
        assert_eq!(
            listing.pc.keys().collect::<Vec<_>>(),
            ["lib/pkgconfig/hello.pc", "share/pkgconfig/data.pc"]
        );
        for dir in [
            "bin",
            "lib",
            "share",
            "lib64/pkgconfig",
            "share/gone",
            "nothing",
        ] {
            let found = store.join(dir).is_dir();
            assert_eq!(listing.dirs.contains(dir), found, "{dir}");
        }
        // What a split emptied lists no directories, which is how a cache says it holds nothing.
        let emptied = dir.path().join("emptied");
        fs::create_dir(&emptied).unwrap();
        assert!(Listing::of(&emptied).unwrap().dirs.is_empty());
    }

    #[test]
    fn a_trace_by_a_key_not_trusted_or_an_archive_not_matching_it_is_never_used() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &cache, &key, None).unwrap();
        let fresh = Lab::new(dir.path().join("fresh"));
        let rules = &crate::fixup::rules()[..16];
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        let trust = |keys: &[&SigningKeyFile]| -> Vec<TrustedKey> {
            keys.iter()
                .map(|key| TrustedKey::parse(&key.public()).unwrap())
                .collect()
        };

        // Another key of the same name doesn't verify it, and the cache is only passed over.
        let impostor = SigningKeyFile::generate("home").unwrap();
        assert!(!fetch_from(&fresh, &cache, &trust(&[&impostor]), KEY, rules, &fixed).unwrap());
        assert!(!fixed.exists());
        // Next to the key that signed it, as when a key is being replaced, it's found.
        let both = trust(&[&impostor, &key]);
        assert!(fetch_from(&fresh, &cache, &both, KEY, rules, &fixed).unwrap());
        // A key no longer trusted when the path is fetched takes the trace with it.
        let path = StorePath::from_hash(PATH);
        let error = materialize_from(&fresh, &path, std::slice::from_ref(&cache), &[]).unwrap_err();
        assert!(error.contains("no key trusted now"), "{error}");
        assert!(!fixed.exists() && traced(&fresh, &path).is_none());
        // A key of another name finds no trace of its own.
        let stranger = SigningKeyFile::generate("elsewhere").unwrap();
        assert!(!fetch_from(&fresh, &cache, &trust(&[&stranger]), KEY, rules, &fixed).unwrap());

        // An archive swapped for another is refused when it's fetched, nothing reaches the store,
        // and the package counts as neither built nor fetched, to be built the next time.
        let good = dir.path().join("good");
        fs::create_dir_all(good.join("paths")).unwrap();
        let archive = dir.path().join("cache").join(archive_name(PATH));
        fs::copy(&archive, good.join(archive_name(PATH))).unwrap();
        fs::write(&archive, b"something else").unwrap();
        let trusted = trust(&[&key]);
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());
        let error =
            materialize_from(&fresh, &path, std::slice::from_ref(&cache), &trusted).unwrap_err();
        assert!(error.contains("its trace says"), "{error}");
        assert!(error.contains("built the next time"), "{error}");
        assert!(!fresh.work.join("store").join(PATH).exists());
        assert!(!fixed.exists() && traced(&fresh, &path).is_none());
        // Another cache with the archive gives it, whichever traced it.
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());
        let caches = [cache.clone(), Location::Dir(good)];
        materialize_from(&fresh, &path, &caches, &trusted).unwrap();
        assert!(fresh.on_host(&path).join("bin/hello").exists());
    }

    #[test]
    fn a_path_its_cache_packed_again_is_fetched_as_the_cache_traces_it_now() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let cache = Location::Dir(dir.path().join("cache"));
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &cache, &key, None).unwrap();
        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        let fresh = Lab::new(dir.path().join("fresh"));
        let rules = &crate::fixup::rules()[..16];
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());

        // The cache packs the path again into other bytes and traces it anew, while the trace
        // kept here still names the old archive.
        let cached = dir.path().join("cache");
        fs::remove_file(cached.join(archive_name(PATH))).unwrap();
        fs::remove_file(cached.join(trace_name(KEY, rules, "home"))).unwrap();
        let hello = built.on_host(&StorePath::from_hash(PATH)).join("bin/hello");
        fs::write(&hello, "packed again").unwrap();
        push(&built, &cache, &key, None).unwrap();

        let path = StorePath::from_hash(PATH);
        materialize_from(&fresh, &path, std::slice::from_ref(&cache), &trusted).unwrap();
        let fetched = fs::read_to_string(fresh.on_host(&path).join("bin/hello")).unwrap();
        assert_eq!(fetched, "packed again");
        assert!(traced(&fresh, &path).is_none());

        // A trace kept from before the fix-up rules changed, naming an archive the cache no longer
        // has, finds the path traced under the current rules.
        let older = Lab::new(dir.path().join("older"));
        let current = fs::read(cached.join(trace_name(KEY, rules, "home"))).unwrap();
        let mut trace = serde_json::from_slice::<Signed>(&current)
            .unwrap()
            .trace()
            .unwrap();
        trace.rules = "0123456789abcdef".to_owned();
        trace.paths.get_mut(PATH).unwrap().archive = "an archive since packed again".to_owned();
        let old_name = trace_name(KEY, &trace.rules, "home");
        let signed = serde_json::to_vec(&key.sign(&trace)).unwrap();
        fs::create_dir_all(cached.join(&old_name).parent().unwrap()).unwrap();
        fs::write(cached.join(&old_name), signed).unwrap();
        let old_fixed = older
            .work
            .join("fixed")
            .join(format!("{KEY}-{}", trace.rules));
        assert!(fetch_from(&older, &cache, &trusted, KEY, &trace.rules, &old_fixed).unwrap());
        fs::remove_file(cached.join(&old_name)).unwrap();
        materialize_from(&older, &path, std::slice::from_ref(&cache), &trusted).unwrap();
        let fetched = fs::read_to_string(older.on_host(&path).join("bin/hello")).unwrap();
        assert_eq!(fetched, "packed again");
        assert!(
            older
                .work
                .join("fixed")
                .join(format!("{KEY}-{rules}"))
                .exists()
        );

        // A cache whose trace still disagrees with its archive is refused as before.
        let other = Lab::new(dir.path().join("other"));
        let fixed = other.work.join("fixed").join(format!("{KEY}-{rules}"));
        assert!(fetch_from(&other, &cache, &trusted, KEY, rules, &fixed).unwrap());
        fs::write(cached.join(archive_name(PATH)), b"something else").unwrap();
        let error =
            materialize_from(&other, &path, std::slice::from_ref(&cache), &trusted).unwrap_err();
        assert!(error.contains("its trace says"), "{error}");
        assert!(!other.on_host(&path).exists());
    }

    /// Serves the files in `dir` over HTTP, one request per connection, until the test ends;
    /// with `status`, answers every request with it instead.
    fn serve(dir: PathBuf, status: Option<u16>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let name = request.split(' ').nth(1).unwrap().trim_start_matches('/');
                let (code, body) = match (status, fs::read(dir.join(name))) {
                    (Some(code), _) => (code, Vec::new()),
                    (None, Ok(bytes)) => (200, bytes),
                    (None, Err(_)) => (404, Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {code} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        url
    }

    #[test]
    fn a_cache_over_http_gives_a_build_says_what_it_lacks_and_is_left_out_on_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let key = SigningKeyFile::generate("home").unwrap();
        push(&built, &Location::Dir(dir.path().join("cache")), &key, None).unwrap();
        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        let rules = &crate::fixup::rules()[..16];
        let fresh = Lab::new(dir.path().join("fresh"));
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        let cache = Location::parse(&serve(dir.path().join("cache"), None));

        let missing = "ffffffffffffffffffffffffffffffffffffffff-nothing-1.0";
        assert!(!fetch_from(&fresh, &cache, &trusted, missing, rules, &fixed).unwrap());
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());
        materialize_from(
            &fresh,
            &StorePath::from_hash(PATH),
            std::slice::from_ref(&cache),
            &trusted,
        )
        .unwrap();
        let file = fresh.work.join("store").join(PATH).join("bin/hello");
        assert_eq!(fs::read_to_string(file).unwrap(), "#!/bin/sh\necho hello\n");

        let broken = Location::parse(&serve(dir.path().join("cache"), Some(500)));
        // A cache that answers with an error is left out for the rest of the command.
        assert!(!fetch_from(&fresh, &broken, &trusted, missing, rules, &fixed).unwrap());
        assert!(is_down(&broken));
        assert!(!is_down(&cache));
    }

    #[test]
    fn a_fetched_path_keeps_its_modes_links_and_read_only_directories() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let built = lab_with(&dir.path().join("built"), PATH);
        let store = built.work.join("store").join(PATH);
        let mode = |path: &Path, mode| fs::set_permissions(path, PermissionsExt::from_mode(mode));
        fs::create_dir(store.join("lib")).unwrap();
        fs::write(store.join("lib/libhello.so.1"), "elf").unwrap();
        symlink("libhello.so.1", store.join("lib/libhello.so")).unwrap();
        symlink(
            "/wrath/store/elsewhere/lib/libc.so.6",
            store.join("lib/libc.so.6"),
        )
        .unwrap();
        fs::hard_link(store.join("bin/hello"), store.join("bin/hi")).unwrap();
        mode(&store.join("bin/hello"), 0o555).unwrap();
        mode(&store.join("lib/libhello.so.1"), 0o444).unwrap();
        mode(&store.join("lib"), 0o555).unwrap();
        let key = SigningKeyFile::generate("home").unwrap();
        let cache = Location::Dir(dir.path().join("cache"));
        push(&built, &cache, &key, None).unwrap();

        let fresh = Lab::new(dir.path().join("fresh"));
        let rules = &crate::fixup::rules()[..16];
        let fixed = fresh.work.join("fixed").join(format!("{KEY}-{rules}"));
        let trusted = vec![TrustedKey::parse(&key.public()).unwrap()];
        assert!(fetch_from(&fresh, &cache, &trusted, KEY, rules, &fixed).unwrap());
        materialize_from(
            &fresh,
            &StorePath::from_hash(PATH),
            std::slice::from_ref(&cache),
            &trusted,
        )
        .unwrap();
        let got = fresh.work.join("store").join(PATH);
        let mode_of = |path: &str| fs::symlink_metadata(got.join(path)).unwrap().mode() & 0o7777;
        assert_eq!(mode_of("bin/hello"), 0o555);
        assert_eq!(mode_of("lib/libhello.so.1"), 0o444);
        assert_eq!(mode_of("lib"), 0o555);
        let link = |path: &str| fs::read_link(got.join(path)).unwrap();
        assert_eq!(link("lib/libhello.so"), Path::new("libhello.so.1"));
        assert_eq!(
            link("lib/libc.so.6"),
            Path::new("/wrath/store/elsewhere/lib/libc.so.6")
        );
        let inode = |path: &str| fs::metadata(got.join(path)).unwrap().ino();
        assert_eq!(inode("bin/hi"), inode("bin/hello"));

        for lib in [store.join("lib"), got.join("lib")] {
            mode(&lib, 0o755).unwrap();
        }
    }
}
