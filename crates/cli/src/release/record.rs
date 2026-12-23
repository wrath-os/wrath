//! A release as it's kept on the releases branch: `SERIAL.toml`, signed beside it.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use toml_edit::{DocumentMut, Item};

/// The only format of release wrath reads so far.
const FORMAT: i64 = 1;

/// A release: a commit of a repository, and the system each machine it covers runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub serial: u64,
    /// When it was made, in seconds since 1970, UTC.
    pub issued: i64,
    pub repository: String,
    pub commit: String,
    /// The hash of the repository's tree at `commit`, as wrath gives an unpacked tree.
    pub tree: String,
    /// Whether machines take it without waiting for each other, or for the one before to be good.
    pub urgent: bool,
    /// By machine name.
    pub systems: BTreeMap<String, Pinned>,
}

/// What a release pins for one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pinned {
    /// The configuration's directory in the repository, empty for its top.
    pub configuration: String,
    pub system: String,
}

impl Release {
    pub(crate) fn parse(text: &str) -> Result<Release, String> {
        let doc: DocumentMut = text.parse().map_err(|e| format!("isn't TOML: {e}"))?;
        let int = |key: &str| doc.get(key).and_then(Item::as_integer);
        let string = |key: &str| {
            doc.get(key)
                .and_then(Item::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("has no `{key}`"))
        };
        match int("format") {
            Some(FORMAT) => {}
            Some(other) => return Err(format!("is format {other}, which this wrath can't read")),
            None => return Err("has no `format`".into()),
        }
        let serial = int("serial")
            .and_then(|n| u64::try_from(n).ok())
            .ok_or("has no `serial`")?;
        let issued = doc
            .get("issued")
            .and_then(Item::as_datetime)
            .ok_or("has no `issued` time".to_owned())
            .and_then(seconds)?;
        let mut systems = BTreeMap::new();
        if let Some(table) = doc.get("systems").and_then(Item::as_table) {
            for (name, item) in table {
                let field = |key: &str| {
                    item.get(key)
                        .and_then(Item::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| format!("has no `{key}` for `{name}`"))
                };
                let pinned = Pinned {
                    configuration: field("configuration")?,
                    system: field("system")?,
                };
                let inside = Path::new(&pinned.configuration)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)));
                if !inside {
                    return Err(format!(
                        "has a configuration for `{name}` outside its repository"
                    ));
                }
                systems.insert(name.to_owned(), pinned);
            }
        }
        let tree = string("tree")?;
        let hex = tree.strip_prefix("sha256-").unwrap_or_default();
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "has `{tree}` for a tree, which isn't a tree's hash"
            ));
        }
        Ok(Release {
            serial,
            issued,
            repository: string("repository")?,
            commit: string("commit")?,
            tree,
            urgent: doc.get("urgent").and_then(Item::as_bool).unwrap_or(false),
            systems,
        })
    }
}

impl Release {
    /// The record as it's written and signed.
    pub(crate) fn render(&self) -> String {
        let quoted = |text: &str| toml_edit::Value::from(text).to_string().trim().to_owned();
        let issued = u64::try_from(self.issued).unwrap_or_default();
        let issued = crate::switching::utc(issued).replace(' ', "T") + "Z";
        let mut text = format!(
            "format = {FORMAT}\nserial = {}\nissued = {issued}\nrepository = {}\ncommit = {}\n\
             tree = {}\n",
            self.serial,
            quoted(&self.repository),
            quoted(&self.commit),
            quoted(&self.tree),
        );
        if self.urgent {
            text += "urgent = true\n";
        }
        for (name, pinned) in &self.systems {
            let key = toml_edit::Key::new(name.as_str())
                .display_repr()
                .into_owned();
            text += &format!(
                "\n[systems.{key}]\nconfiguration = {}\nsystem = {}\n",
                quoted(&pinned.configuration),
                quoted(&pinned.system),
            );
        }
        text
    }
}

/// A TOML time with its offset, as seconds since 1970.
fn seconds(at: &toml_edit::Datetime) -> Result<i64, String> {
    let (Some(date), Some(time), Some(offset)) = (at.date, at.time, at.offset) else {
        return Err("has an `issued` time without a date, time or offset".into());
    };
    let offset = match offset {
        toml_edit::Offset::Z => 0,
        toml_edit::Offset::Custom { minutes } => i64::from(minutes) * 60,
    };
    let days = days_from_civil(
        i64::from(date.year),
        i64::from(date.month),
        i64::from(date.day),
    );
    let clock = i64::from(time.hour) * 3600 + i64::from(time.minute) * 60;
    Ok(days * 86_400 + clock + i64::from(time.second) - offset)
}

/// Days since 1970 of a civil date, after Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The tree the release in [`text`] pins.
    pub(crate) const TREE: &str =
        "sha256-abababababababababababababababababababababababababababababababab";

    /// A release of serial `serial`, issued at `issued`, pinning a system for `cp1`.
    pub(crate) fn text(serial: u64, issued: &str) -> String {
        format!(
            r#"format = 1
serial = {serial}
issued = {issued}
repository = "github:acme/fleet"
commit = "3f9c"
tree = "{TREE}"

[systems.cp1]
configuration = "servers"
system = "/wrath/store/aaa-system"
"#
        )
    }

    #[test]
    fn reads_a_release() {
        let release = Release::parse(&text(1042, "2026-12-16T10:00:00Z")).unwrap();
        assert_eq!(release.serial, 1042);
        assert_eq!(release.issued, 1_797_415_200);
        assert_eq!(release.repository, "github:acme/fleet");
        assert_eq!(release.tree, TREE);
        assert_eq!(
            release.systems["cp1"],
            Pinned {
                configuration: "servers".into(),
                system: "/wrath/store/aaa-system".into()
            }
        );
    }

    #[test]
    fn reads_what_it_writes() {
        let release = Release::parse(&text(1042, "2026-12-16T10:00:00Z")).unwrap();
        let mut odd = release.clone();
        odd.urgent = true;
        odd.systems
            .insert("w.1".into(), release.systems["cp1"].clone());
        for release in [release, odd] {
            assert_eq!(Release::parse(&release.render()).unwrap(), release);
        }
        assert_eq!(
            Release::parse(&text(7, "2026-12-16T10:00:00Z"))
                .unwrap()
                .render(),
            text(7, "2026-12-16T10:00:00Z")
        );
    }

    #[test]
    fn an_offset_counts() {
        let utc = Release::parse(&text(1, "2026-12-16T10:00:00Z")).unwrap();
        let later = Release::parse(&text(1, "2026-12-16T12:00:00+02:00")).unwrap();
        assert_eq!(utc.issued, later.issued);
        let leap = Release::parse(&text(1, "2024-02-29T00:00:00Z")).unwrap();
        assert_eq!(leap.issued, 1_709_164_800);
    }

    #[test]
    fn refuses_what_it_cant_read() {
        let refused = |text: &str| Release::parse(text).unwrap_err();
        assert!(refused("x =").starts_with("isn't TOML"));
        assert_eq!(
            refused(&text(1, "2026-12-16T10:00:00Z").replace("format = 1", "format = 2")),
            "is format 2, which this wrath can't read"
        );
        assert_eq!(
            refused(&text(1, "2026-12-16T10:00:00")),
            "has an `issued` time without a date, time or offset"
        );
        assert_eq!(
            refused(&text(1, "2026-12-16T10:00:00Z").replace("commit = \"3f9c\"\n", "")),
            "has no `commit`"
        );
        assert_eq!(
            refused(&text(1, "2026-12-16T10:00:00Z").replace("system = ", "sys = ")),
            "has no `system` for `cp1`"
        );
        for outside in ["/etc", "../other", "servers/../.."] {
            let text = text(1, "2026-12-16T10:00:00Z").replace(
                "configuration = \"servers\"",
                &format!("configuration = {outside:?}"),
            );
            assert_eq!(
                refused(&text),
                "has a configuration for `cp1` outside its repository"
            );
        }
        let text = text(1, "2026-12-16T10:00:00Z");
        for bad in ["", "sha256-abc"] {
            assert!(refused(&text.replace(TREE, bad)).contains("which isn't a tree's hash"));
        }
    }
}
