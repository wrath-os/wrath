//! What happened to the machines, in SQLite, and how each was after the last of it, so a reboot of
//! the machine that asks them forgets nothing.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, params};

use crate::changes::{Change, Known};

/// How long what happened is kept, in seconds.
const KEPT: i64 = 90 * 86400;

/// How many changes are kept at most, so a machine that never settles can't fill the disk.
const MOST: i64 = 100_000;

/// The layout of the database, as `user_version` counts it.
const VERSION: i64 = 1;

const LAYOUT: &str = "
CREATE TABLE changes (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    name TEXT NOT NULL,
    cluster INTEGER NOT NULL,
    what TEXT NOT NULL,
    message TEXT NOT NULL
);
CREATE INDEX changes_at ON changes (at);
CREATE INDEX changes_name ON changes (name, id);
CREATE TABLE known (
    name TEXT NOT NULL,
    cluster INTEGER NOT NULL,
    found TEXT NOT NULL,
    PRIMARY KEY (cluster, name)
);
PRAGMA user_version = 1;
";

pub struct History(Connection);

impl History {
    /// The history in `file`, made when it isn't there.
    pub fn open(file: &Path) -> Result<Self, String> {
        let said = |e| format!("{}: {e}", file.display());
        let mut db = Connection::open(file).map_err(said)?;
        db.busy_timeout(Duration::from_secs(10)).map_err(said)?;
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(said)?;
        if version == 0 {
            let making = db.transaction().map_err(said)?;
            making.execute_batch(LAYOUT).map_err(said)?;
            making.commit().map_err(said)?;
        } else if version != VERSION {
            return Err(format!(
                "{}: a newer wrath-fleet made it, with layout {version}",
                file.display()
            ));
        }
        Ok(Self(db))
    }

    /// The history in `file`, only to read.
    pub fn read(file: &Path) -> Result<Self, String> {
        if !file.exists() {
            return Err("nothing is remembered here yet; `wrath-fleet.timer` starts it".into());
        }
        let said = |e| format!("{}: {e}", file.display());
        let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY);
        let db = db.map_err(said)?;
        db.busy_timeout(Duration::from_secs(10)).map_err(said)?;
        Ok(Self(db))
    }

    /// How everything was after the last thing that happened.
    pub fn known(&self) -> Result<Vec<Known>, String> {
        let read = || -> rusqlite::Result<Vec<String>> {
            let mut rows = self.0.prepare("SELECT found FROM known")?;
            rows.query_map([], |row| row.get(0))?.collect()
        };
        let rows = read().map_err(|e| format!("the history: {e}"))?;
        // One that can't be read is as good as new.
        Ok(rows
            .iter()
            .filter_map(|found| serde_json::from_str(found).ok())
            .collect())
    }

    /// The number of the last thing that happened.
    pub fn last(&self) -> Result<i64, String> {
        let last = "SELECT coalesce(max(id), 0) FROM changes";
        let last = self.0.query_row(last, [], |row| row.get(0));
        last.map_err(|e| format!("the history: {e}"))
    }

    /// Adds `changes`, with how everything is after them in `known`, and lets go of what's old.
    /// When nothing happened it writes nothing, unless who was told of what is `news`.
    pub fn keep(
        &mut self,
        known: &[Known],
        changes: &[Change],
        news: bool,
        at: i64,
    ) -> Result<(), String> {
        if changes.is_empty() && !news {
            return Ok(());
        }
        self.write(known, changes, at)
            .map_err(|e| format!("the history: {e}"))
    }

    fn write(&mut self, known: &[Known], changes: &[Change], at: i64) -> rusqlite::Result<()> {
        let writing = self.0.transaction()?;
        for change in changes {
            writing.execute(
                "INSERT INTO changes (at, name, cluster, what, message) VALUES (?, ?, ?, ?, ?)",
                params![
                    change.at,
                    change.name,
                    change.cluster,
                    change.what,
                    change.message
                ],
            )?;
        }
        writing.execute("DELETE FROM changes WHERE at < ?", [at - KEPT])?;
        let newest = "DELETE FROM changes WHERE id <= (SELECT max(id) FROM changes) - ?";
        writing.execute(newest, [MOST])?;
        writing.execute("DELETE FROM known", [])?;
        for known in known {
            let found = serde_json::to_string(known).expect("it's plain data");
            writing.execute(
                "INSERT OR REPLACE INTO known (name, cluster, found) VALUES (?, ?, ?)",
                params![known.name, known.cluster, found],
            )?;
        }
        writing.commit()
    }

    /// The `last` things that happened, to `name` when one is given, the newest last.
    pub fn changes(&self, name: Option<&str>, last: u32) -> Result<Vec<Change>, String> {
        let read = || -> rusqlite::Result<Vec<Change>> {
            let mut rows = self.0.prepare(
                "SELECT at, strftime('%Y-%m-%d %H:%M', at, 'unixepoch', 'localtime'), name, \
                 cluster, what, message FROM changes WHERE ?1 IS NULL OR name = ?1 \
                 ORDER BY id DESC LIMIT ?2",
            )?;
            rows.query_map(params![name, last], |row| {
                Ok(Change {
                    at: row.get(0)?,
                    when: row.get(1)?,
                    name: row.get(2)?,
                    cluster: row.get(3)?,
                    what: row.get(4)?,
                    message: row.get(5)?,
                })
            })?
            .collect()
        };
        let mut changes = read().map_err(|e| format!("the history: {e}"))?;
        changes.reverse();
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(name: &str, at: i64) -> Change {
        Change {
            at,
            when: String::new(),
            name: name.into(),
            cluster: false,
            what: "silent".into(),
            message: String::new(),
        }
    }

    #[test]
    fn what_happened_is_there_after_opening_it_again_until_its_old() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.db");
        assert!(History::read(&file).is_err());
        let known = [Known {
            name: "n1".into(),
            how: "silent".into(),
            ..Known::default()
        }];
        let mut history = History::open(&file).unwrap();
        assert!(history.known().unwrap().is_empty());
        let happened = [change("n1", 100), change("n2", 200)];
        history.keep(&known, &happened, false, 200).unwrap();
        drop(history);

        let mut history = History::open(&file).unwrap();
        assert_eq!(history.known().unwrap(), known);
        assert_eq!(history.last(), Ok(2));
        let names = |history: &History, name, last| -> Vec<String> {
            let changes = history.changes(name, last).unwrap();
            changes.into_iter().map(|change| change.name).collect()
        };
        let read = History::read(&file).unwrap();
        assert_eq!(names(&read, None, 50), ["n1", "n2"]);
        assert_eq!(names(&read, None, 1), ["n2"]);
        assert_eq!(names(&read, Some("n1"), 50), ["n1"]);

        let later = 150 + KEPT;
        history
            .keep(&known, &[change("n3", later)], false, later)
            .unwrap();
        assert_eq!(names(&history, None, 50), ["n2", "n3"]);
    }

    #[test]
    fn one_from_a_newer_version_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.db");
        let db = Connection::open(&file).unwrap();
        db.pragma_update(None, "user_version", 9).unwrap();
        drop(db);
        assert!(History::open(&file).is_err());
    }
}
