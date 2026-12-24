//! What the services of modules say of themselves: each keeps `status.json` in a directory of its
//! own under [`DIR`], whose name is the status's kind, such as `kubernetes`. It's an object with
//! `healthy`, a `message` for people, how many seconds apart it's written as `every`, and whatever
//! else is of use to who reads it. wrath passes it on and knows none of the kinds.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Value, json};

const DIR: &str = "run/wrath/status";

/// The longest status read.
const MAX: u64 = 256 << 10;

/// How deep a status goes at most. Answers hold it some levels down, and JSON has a limit.
const MAX_DEPTH: usize = 16;

/// The longest message the console takes.
const MAX_MESSAGE: usize = 200;

/// `text` as one line that can't change the terminal it's shown in, and that the console takes.
pub fn short(text: &str) -> String {
    let mut line = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut short: String = line.by_ref().take(MAX_MESSAGE - 1).collect();
    if line.next().is_some() {
        short.push('…');
    }
    short
}

fn within(value: &Value, depth: usize) -> bool {
    let deeper = |value| depth > 0 && within(value, depth - 1);
    match value {
        Value::Array(items) => items.iter().all(deeper),
        Value::Object(fields) => fields.values().all(deeper),
        _ => true,
    }
}

/// Each kind of status on the machine at `root` that can be read, by its name. One that's late,
/// as when what writes it has stopped, has `healthy` null and says since when.
pub fn said(root: &Path) -> BTreeMap<String, Value> {
    let entries = fs::read_dir(root.join(DIR)).into_iter().flatten().flatten();
    let mut said: BTreeMap<String, Value> = entries
        .filter_map(|entry| {
            let kind = entry.file_name().into_string().ok()?;
            Some((kind, read(&entry.path().join("status.json"))?))
        })
        .collect();
    // wrath's own, which outlasts a boot.
    if let Some(release) = read(&root.join(crate::release::soak::ANSWERS)) {
        said.insert("release".to_owned(), release);
    }
    said
}

/// The status in `file`, never through a link: its service may have no other rights here, and
/// whoever reads it is often root.
fn read(file: &Path) -> Option<Value> {
    let no_link = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(no_link.bits().cast_signed());
    let open = options.open(file).ok()?;
    let written = open.metadata().ok()?.modified().ok()?;
    let mut status: Value = serde_json::from_reader(open.take(MAX)).ok()?;
    if !within(&status, MAX_DEPTH) {
        return None;
    }
    let fields = status.as_object_mut()?;
    let message = fields.get("message").and_then(Value::as_str);
    let message = short(message.unwrap_or_default());
    fields.insert("message".into(), json!(message));
    let age = SystemTime::now()
        .duration_since(written)
        .unwrap_or_default();
    let every = fields.get("every").and_then(Value::as_u64);
    if every.is_some_and(|every| age.as_secs() > every.saturating_mul(3)) {
        let ago = crate::generations::duration(age.as_secs());
        fields.insert("healthy".into(), Value::Null);
        fields.insert("late".into(), json!(true));
        fields.insert("message".into(), json!(format!("nothing heard for {ago}")));
    }
    Some(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_status_is_read_by_its_kind_and_one_thats_late_doesnt_count_as_healthy() {
        let root = tempfile::tempdir().unwrap();
        assert!(said(root.path()).is_empty());
        let write = |kind: &str, status: &str| {
            let dir = root.path().join(DIR).join(kind);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("status.json"), status).unwrap();
            dir.join("status.json")
        };
        let good = r#"{"healthy": true, "message": "3 of 3 vote", "every": 60}"#;
        write("kubernetes", good);
        write("half", "{\"healthy\":");
        write("text", "\"fine\"");
        write(
            "deep",
            &format!("{{\"a\":{}{}}}", "[".repeat(100), "]".repeat(100)),
        );
        write("loud", r#"{"message": "ok\u001b[2J\nfine"}"#);
        let late = fs::File::options()
            .write(true)
            .open(write("late", good))
            .unwrap();
        late.set_modified(SystemTime::now() - Duration::from_secs(600))
            .unwrap();
        let hidden = root.path().join("hidden");
        fs::write(&hidden, r#"{"secret": 1}"#).unwrap();
        let linked = root.path().join(DIR).join("linked");
        fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&hidden, linked.join("status.json")).unwrap();

        let said = said(root.path());
        assert_eq!(
            said.keys().collect::<Vec<_>>(),
            ["kubernetes", "late", "loud"]
        );
        assert_eq!(said["loud"]["message"], "ok [2J fine");
        assert_eq!(short(&"å".repeat(300)).chars().count(), MAX_MESSAGE);
        assert_eq!(said["kubernetes"]["message"], "3 of 3 vote");
        assert_eq!(said["late"]["healthy"], Value::Null);
        assert_eq!(said["late"]["late"], true);
        assert_eq!(said["late"]["message"], "nothing heard for 10 minutes");
    }
}
