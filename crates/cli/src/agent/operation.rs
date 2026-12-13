//! Operations: switches the agent starts as transient systemd units, outside its own unit and
//! anything a switch restarts, so one that restarts starmole or the agent still finishes. Each
//! has a record in [`DIR`] that outlives the call, which a caller that lost its connection reads
//! again by the operation's id.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Where the records are, one `ID.json` each.
pub const DIR: &str = "/wrath/operations";

/// Whether `id` can name an operation: letters, digits and dashes, at most 64.
pub fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A new id, from the time and this process, which a caller sends with its request so it can ask
/// for the operation again.
pub fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("{nanos:x}-{:x}", std::process::id())
}

/// The transient unit operation `id` runs as.
pub fn unit(id: &str) -> String {
    format!("wrath-op-{id}.service")
}

fn path(root: &Path, id: &str) -> PathBuf {
    root.join(DIR.trim_start_matches('/'))
        .join(format!("{id}.json"))
}

/// The record of a running operation, before its unit starts.
pub fn started(id: &str, verb: &str, caller: &str, details: &Value) -> Value {
    let mut record = json!({
        "format": crate::generations::JSON_FORMAT,
        "id": id,
        "verb": verb,
        "caller": caller,
        "started": crate::switching::now_utc(),
        "state": "running",
    });
    for key in ["how", "system", "generation", "name"] {
        if !details[key].is_null() {
            record[key] = details[key].clone();
        }
    }
    record
}

/// The record of operation `id`, when there is one.
pub fn read(root: &Path, id: &str) -> Option<Value> {
    let text = fs::read_to_string(path(root, id)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Whether `record` is of an operation still running.
pub fn running(record: &Value) -> bool {
    record["state"] == "running"
}

/// Whether systemd has the unit of operation `id`. A machine that went down leaves a record that
/// says the operation is running, whose unit went with that boot.
pub fn has_unit(root: &Path, id: &str) -> bool {
    root.join("run/systemd/transient").join(unit(id)).exists()
}

/// The records of the operations running now.
pub fn under_way(root: &Path) -> Vec<Value> {
    let entries = fs::read_dir(root.join(DIR.trim_start_matches('/')));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file = entry.path();
            let id = file.file_stem()?.to_str()?;
            let record = read(root, id)?;
            (running(&record) && has_unit(root, id)).then_some(record)
        })
        .collect()
}

/// Writes `record` in one step, so a reader never sees half of it.
pub fn write(root: &Path, record: &Value) -> Result<(), String> {
    let id = record["id"].as_str().unwrap_or_default();
    let path = path(root, id);
    let dir = path.parent().expect("a record is in a directory");
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let written = tempfile::NamedTempFile::new_in(dir)
        .and_then(|mut file| {
            use std::io::Write;
            writeln!(file, "{record}")?;
            Ok(file)
        })
        .map_err(|e| format!("writing the record of operation {id}: {e}"))?;
    written
        .persist(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

/// Removes the record of operation `id`, which never started.
pub fn forget(root: &Path, id: &str) {
    let _ = fs::remove_file(path(root, id));
}

/// Ends operation `id`'s record as systemd says its unit ended, which it tells `ExecStopPost`
/// in `$SERVICE_RESULT` and `$EXIT_STATUS`.
pub fn end(
    root: &Path,
    id: &str,
    result: Option<&str>,
    status: Option<&str>,
) -> Result<(), String> {
    if !is_id(id) {
        return Err(format!("`{id}` isn't an operation's id"));
    }
    let mut record = read(root, id).ok_or_else(|| format!("there's no operation {id}"))?;
    let succeeded = result == Some("success");
    let exit = match status.and_then(|status| status.parse::<i32>().ok()) {
        Some(code) => code,
        None if succeeded => 0,
        // Killed by a signal, or never started.
        None => 1,
    };
    record["state"] = json!(if succeeded { "succeeded" } else { "failed" });
    record["exit"] = json!(exit);
    record["ended"] = json!(crate::switching::now_utc());
    write(root, &record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_short_and_safe_in_a_unit_name_and_a_file_name() {
        assert!(is_id(&new_id()));
        assert!(is_id("01JF-retry"));
        for wrong in ["", "../x", "a b", "a.json", &"a".repeat(65)] {
            assert!(!is_id(wrong), "{wrong}");
        }
        assert_eq!(unit("01JF"), "wrath-op-01JF.service");
    }

    #[test]
    fn what_is_under_way_leaves_out_what_a_machine_going_down_cut_off() {
        let root = tempfile::tempdir().unwrap();
        assert!(under_way(root.path()).is_empty());
        let units = root.path().join("run/systemd/transient");
        fs::create_dir_all(&units).unwrap();
        for id in ["now", "cut-off"] {
            write(root.path(), &started(id, "follow", "laptop", &json!({}))).unwrap();
        }
        fs::write(units.join(unit("now")), "").unwrap();
        let ids: Vec<Value> = under_way(root.path())
            .iter()
            .map(|r| r["id"].clone())
            .collect();
        assert_eq!(ids, ["now"]);
    }

    #[test]
    fn a_record_says_how_its_unit_ended() {
        let root = tempfile::tempdir().unwrap();
        let details = json!({ "how": "now", "system": "abc-system", "seconds": 60 });
        let record = started("op1", "apply", "node:51f8", &details);
        assert_eq!(record["format"], 1);
        assert_eq!(record["system"], "abc-system");
        assert!(record["seconds"].is_null());
        write(root.path(), &record).unwrap();
        assert!(running(&read(root.path(), "op1").unwrap()));

        end(root.path(), "op1", Some("success"), Some("0")).unwrap();
        let ended = read(root.path(), "op1").unwrap();
        assert_eq!(
            (&ended["state"], &ended["exit"]),
            (&json!("succeeded"), &json!(0))
        );
        assert!(ended["ended"].is_string());

        write(root.path(), &record).unwrap();
        end(root.path(), "op1", Some("exit-code"), Some("3")).unwrap();
        let ended = read(root.path(), "op1").unwrap();
        assert_eq!(
            (&ended["state"], &ended["exit"]),
            (&json!("failed"), &json!(3))
        );

        write(root.path(), &record).unwrap();
        end(root.path(), "op1", Some("signal"), Some("TERM")).unwrap();
        assert_eq!(read(root.path(), "op1").unwrap()["exit"], 1);

        assert!(end(root.path(), "nothing", Some("success"), None).is_err());
        assert!(end(root.path(), "../x", Some("success"), None).is_err());
    }
}
