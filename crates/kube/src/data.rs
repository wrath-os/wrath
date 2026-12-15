//! The cluster's state, as etcd holds it on control planes: saving it in snapshots, beginning a
//! cluster with it or without, and comparing what's here with what the others hold.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use wrath_whole::replace;

use crate::admission::ETCD_JOINED;
use crate::cluster::{Api, Etcd};
use crate::exit::Exit;
use crate::leaving::others_in;
use crate::paths::Layout;
use crate::record::Membership;
use crate::system::{output, remove, retry, systemctl, unix_now};

/// Beside etcd's data while it differs from most control planes', so it goes when the data does.
pub const DIFFERS: &str = "/var/lib/etcd/member/differs";

/// Saves the cluster's state under `name` or the time, and returns where. Secrets in it are
/// encrypted with a key that's in the cluster's keys. With `keep`, as the timer runs it, only that
/// many of the timer's own stay.
pub fn snapshot(
    layout: &Layout,
    name: Option<String>,
    keep: Option<usize>,
) -> Result<String, Exit> {
    Membership::read_control_plane(&layout.record())?;
    if keep.is_some() && !Path::new(ETCD_JOINED).exists() {
        return Ok("in no cluster yet, so there's nothing to save".into());
    }
    let scheduled = if keep.is_some() { "scheduled-" } else { "" };
    let now = time::OffsetDateTime::now_utc();
    let name = name.unwrap_or_else(|| {
        format!(
            "{scheduled}{:04}-{:02}-{:02}T{:02}{:02}{:02}Z",
            now.year(),
            u8::from(now.month()),
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        )
    });
    if name.starts_with(['.', '-']) || name.contains('/') || name.is_empty() {
        return Err(format!("`{name}` isn't a name for a file").into());
    }
    let dir = snapshots(layout);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join(format!("{name}.db"));
    Etcd::here()
        .within(600)
        .etcdctl(&["snapshot", "save", &file.to_string_lossy()])?;
    if let Some(keep) = keep {
        // Their names sort by when they were made.
        let mut old: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with("scheduled-") && name.ends_with("Z.db")
            })
            .collect();
        old.sort();
        for path in &old[..old.len().saturating_sub(keep)] {
            remove(path)?;
        }
    }
    Ok(file.to_string_lossy().into_owned())
}

fn snapshots(layout: &Layout) -> PathBuf {
    layout.state().join("snapshots")
}

/// Makes a new cluster that starts on this machine. Only for a cluster that doesn't exist yet: the
/// other control planes join it by themselves. With `from`, it starts with what a snapshot has,
/// for a cluster that's lost.
pub fn bootstrap(layout: &Layout, from: Option<&str>) -> Result<String, Exit> {
    let fail = |why: String| Exit::error(1, why);
    let snapshot = from.map(|name| {
        snapshots(layout).join(format!("{}.db", name.strip_suffix(".db").unwrap_or(name)))
    });
    if let Some(snapshot) = &snapshot
        && std::fs::metadata(snapshot).map_or(true, |meta| meta.len() == 0)
    {
        return Err(fail(format!("there's no snapshot {}", snapshot.display())));
    }
    let record = Membership::read_control_plane(&layout.record())?;
    if Path::new(ETCD_JOINED).exists() {
        return Err(fail("this control plane is in a cluster already".into()));
    }
    // One answers for itself even when too few are up for the cluster to.
    let others = others_in(&record);
    if !others.is_empty() && Etcd::at(&others).members(true).is_ok() {
        return Err(fail(
            "another control plane has the cluster, and this one joins it by itself once most of \
             its control planes are up"
                .into(),
        ));
    }
    match &snapshot {
        None => {
            let asked = layout.state().join("bootstrap");
            replace(&asked, "", 0o600).map_err(|e| format!("{}: {e}", asked.display()))?;
        }
        Some(snapshot) => restore(layout, &record, snapshot).map_err(fail)?,
    }
    systemctl("start", &["--no-block", "etcd.service"])?;
    println!("starting the cluster on {}", record.name);
    let api = Api::admin();
    retry(150, || {
        let ready = api.kubectl(&["get", "--raw", "/readyz"]);
        if ready.is_err() {
            std::thread::sleep(Duration::from_secs(1));
        }
        ready
    })
    .map_err(|_| {
        fail(
            "the API isn't up after five minutes; `journalctl -u etcd -u kube-apiserver` says why"
                .into(),
        )
    })?;
    Ok("the API answers; the other nodes join by themselves".into())
}

/// Gives etcd here what `snapshot` has, as the only member of a new cluster.
fn restore(layout: &Layout, record: &Membership, snapshot: &Path) -> Result<(), String> {
    let restored = layout.state().join("restored");
    remove(&restored)?;
    let (name, peer) = (&record.name, format!("https://{}:2380", record.address));
    let since = unix_now();
    // The nodes remember what they saw last, which has to be older than what they see now.
    output(
        "etcdutl",
        &[
            "snapshot",
            "restore",
            &snapshot.to_string_lossy(),
            &format!("--data-dir={}", restored.display()),
            &format!("--name={name}"),
            &format!("--initial-cluster={name}={peer}"),
            &format!("--initial-cluster-token={name}-{since}"),
            &format!("--initial-advertise-peer-urls={peer}"),
            "--bump-revision=1000000000",
            "--mark-compacted",
        ],
    )
    .map_err(|why| format!("etcd can't restore it: {why}"))?;
    let etcd = std::fs::metadata("/var/lib/etcd").map_err(|e| format!("/var/lib/etcd: {e}"))?;
    owned_by(&restored, etcd.uid(), etcd.gid())?;
    let member = Path::new("/var/lib/etcd/member");
    remove(member)?;
    wrath_whole::tree(&restored.join("member"), member)
        .map_err(|e| format!("{}: {e}", member.display()))?;
    remove(&restored)
}

/// Gives `path` and all in it to `uid` and `gid`.
fn owned_by(path: &Path, uid: u32, gid: u32) -> Result<(), String> {
    std::os::unix::fs::lchown(path, Some(uid), Some(gid))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        for entry in std::fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", path.display()))?;
            owned_by(&entry.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// How what etcd holds here compares with the others.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Same,
    /// More than half of them agree on something else.
    Differs,
    /// All answered, and no half agrees.
    Split,
    Unknown,
}

/// Compares what etcd holds here with what it holds on the other control planes. When more than
/// half of them agree on something else, what's here is wrong, such as after a disk changed it,
/// and this etcd stops until it has their data. etcd's own checks would stop the whole cluster, or
/// keep those whose data is right from starting.
pub fn compare(layout: &Layout) -> Result<String, Exit> {
    let record = Membership::read_control_plane(&layout.record())?;
    let others = others_in(&record);
    if !Path::new(ETCD_JOINED).exists() || Path::new(DIFFERS).exists() || others.is_empty() {
        return Ok(String::new());
    }
    let here = format!("https://{}:2379", record.address);
    // A learner can't list them, and has nothing to compare yet.
    let Ok(members) = Etcd::here().members(false) else {
        return Ok(String::new());
    };
    // Those with a vote, as the rest go on with a majority of them once this one stops.
    let voters: Vec<&str> = members
        .iter()
        .filter(|member| !member.learner)
        .filter_map(|member| member.clients.first().map(String::as_str))
        .collect();
    if !voters.contains(&here.as_str()) {
        return Ok(String::new());
    }
    let etcd = Etcd::at(&voters.join(","));
    let mut was = Verdict::Unknown;
    for _ in 0..6 {
        let now = look(&etcd, &here, voters.len());
        if now == Verdict::Same {
            return Ok(String::new());
        }
        // Twice in a row, as it's a lot to conclude from one look.
        if now == Verdict::Differs && was == Verdict::Differs {
            replace(Path::new(DIFFERS), "", 0o600).map_err(|e| format!("{DIFFERS}: {e}"))?;
            systemctl("restart", &["--no-block", "etcd.service"])?;
            return Ok("etcd here has other data than most control planes, so it stops".into());
        }
        was = now;
        std::thread::sleep(Duration::from_secs(5));
    }
    if was == Verdict::Split {
        return Err(Exit::said(
            1,
            "control planes have different data, and no half agrees",
        ));
    }
    Ok("too few control planes answered to compare with".into())
}

/// One look at the voters' hashes, at the newest revision all of them have.
fn look(etcd: &Etcd, here: &str, voters: usize) -> Verdict {
    let status = etcd.json(&["endpoint", "status"]).unwrap_or_default();
    let revisions = status.as_array().into_iter().flatten();
    let Some(revision) = revisions
        .filter_map(|s| s["Status"]["header"]["revision"].as_i64())
        .min()
    else {
        return Verdict::Unknown;
    };
    let hashes = etcd
        .json(&["endpoint", "hashkv", &format!("--rev={revision}")])
        .unwrap_or_default();
    verdict(&hashes, here, voters)
}

/// Only those that compacted up to the same revision as this one can be compared with it.
fn verdict(hashes: &Value, here: &str, voters: usize) -> Verdict {
    let all = hashes.as_array().map_or(&[][..], Vec::as_slice);
    let Some(mine) = all
        .iter()
        .find(|h| h["Endpoint"] == here)
        .map(|h| &h["HashKV"])
    else {
        return Verdict::Unknown;
    };
    let comparable: Vec<u64> = all
        .iter()
        .map(|h| &h["HashKV"])
        .filter(|h| h["compact_revision"] == mine["compact_revision"])
        .filter_map(|h| h["hash"].as_u64())
        .collect();
    let most: Vec<u64> = comparable
        .iter()
        .copied()
        .filter(|hash| comparable.iter().filter(|other| *other == hash).count() * 2 > voters)
        .collect();
    match (most.first(), mine["hash"].as_u64()) {
        (Some(most), Some(mine)) if *most == mine => Verdict::Same,
        (Some(_), _) => Verdict::Differs,
        (None, _) if comparable.len() == voters => Verdict::Split,
        _ => Verdict::Unknown,
    }
}

/// How many snapshots the timer keeps, as its unit says in `KEEP`.
pub fn kept() -> Option<usize> {
    std::env::var("KEEP")
        .ok()
        .and_then(|keep| keep.parse().ok())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn hashes(entries: &[(&str, u64, u64)]) -> Value {
        Value::Array(
            entries
                .iter()
                .map(|(at, hash, compacted)| {
                    let kv = json!({ "hash": hash, "compact_revision": compacted });
                    json!({ "Endpoint": at, "HashKV": kv })
                })
                .collect(),
        )
    }

    #[test]
    fn what_most_voters_agree_on_decides() {
        let here = "https://a:2379";
        let same = hashes(&[
            (here, 1, 5),
            ("https://b:2379", 1, 5),
            ("https://c:2379", 2, 5),
        ]);
        assert_eq!(verdict(&same, here, 3), Verdict::Same);
        let differs = hashes(&[
            (here, 2, 5),
            ("https://b:2379", 1, 5),
            ("https://c:2379", 1, 5),
        ]);
        assert_eq!(verdict(&differs, here, 3), Verdict::Differs);
        let split = hashes(&[(here, 1, 5), ("https://b:2379", 2, 5)]);
        assert_eq!(verdict(&split, here, 2), Verdict::Split);
        let compacted = hashes(&[
            (here, 1, 5),
            ("https://b:2379", 2, 6),
            ("https://c:2379", 2, 6),
        ]);
        assert_eq!(verdict(&compacted, here, 3), Verdict::Unknown);
        assert_eq!(verdict(&hashes(&[]), here, 3), Verdict::Unknown);
    }
}
