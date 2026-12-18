//! Conditions on a report, as a hardware profile says which machines it fits: a field is a
//! value, `within` a list or `at_least` an amount, and a list such as `gpus` fits when `count` of
//! its items fit what's said about them, one or more unless `count` says otherwise.
//!
//! Only fields that say what the hardware is can be matched. A disk's health or a link's state
//! change on their own, and a machine shouldn't stop fitting its profile when they do.

use std::fmt;

use serde_json::Value;

/// What a field holds, and so how a condition on it is written and checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Such as a vendor: required as it is, or `within` a list.
    Name,
    /// Such as a count of cores: as it is, or `at_least` an amount.
    Number,
    /// A size, written in bytes or as `"80G"`: as it is, or `at_least` one.
    Bytes,
    Bool,
    /// A list of names, such as a CPU's flags: one of them is the name required.
    Names,
    /// A list of items: `count` of them fit the conditions on their fields.
    Items(&'static [(&'static str, Kind)]),
    /// A table of fields.
    Record(&'static [(&'static str, Kind)]),
}

use Kind::{Bool, Bytes, Items, Name, Names, Number, Record};

/// The fields a condition can be about, from the top of the report.
pub const FIELDS: &[(&str, Kind)] = &[
    ("arch", Name),
    (
        "system",
        Record(&[
            ("vendor", Name),
            ("model", Name),
            ("family", Name),
            ("sku", Name),
            ("chassis", Name),
            ("board", Record(&[("vendor", Name), ("model", Name)])),
        ]),
    ),
    ("firmware", Record(&[("vendor", Name), ("uefi", Bool)])),
    (
        "cpus",
        Items(&[
            ("vendor", Name),
            ("model", Name),
            ("cores", Number),
            ("threads", Number),
            ("flags", Names),
        ]),
    ),
    (
        "memory",
        Record(&[("visible_bytes", Bytes), ("installed_bytes", Bytes)]),
    ),
    (
        "gpus",
        Items(&[
            ("vendor", Name),
            ("name", Name),
            ("driver", Name),
            ("memory_bytes", Bytes),
        ]),
    ),
    (
        "accelerators",
        Items(&[("vendor", Name), ("name", Name), ("driver", Name)]),
    ),
    (
        "disks",
        Items(&[
            ("kind", Name),
            ("media", Name),
            ("model", Name),
            ("size_bytes", Bytes),
        ]),
    ),
    (
        "interfaces",
        Items(&[
            ("kind", Name),
            ("driver", Name),
            ("pci", Name),
            ("path", Name),
            ("speed_mbps", Number),
        ]),
    ),
    (
        "security",
        Record(&[
            ("tpm", Record(&[("version", Name)])),
            ("iommu", Record(&[("enabled", Bool)])),
        ]),
    ),
];

/// The kind of the field at `path` under `fields`, such as `["system", "vendor"]`.
pub fn kind_of(fields: &[(&str, Kind)], path: &[&str]) -> Option<Kind> {
    let (first, rest) = path.split_first()?;
    let (_, kind) = fields.iter().find(|(name, _)| name == first)?;
    match (rest, kind) {
        ([], kind) => Some(*kind),
        (rest, Record(inner)) => kind_of(inner, rest),
        _ => None,
    }
}

/// What's required of one field.
#[derive(Debug, Clone, PartialEq)]
pub enum Test {
    IsName(String),
    IsNumber(u64),
    IsBool(bool),
    Within(Vec<String>),
    AtLeast(u64),
    /// Of a list's items, how many fit the conditions on their fields: `count`, or at least one.
    Items {
        each: Vec<Condition<()>>,
        count: Option<Box<Test>>,
    },
}

/// A condition on the field at `path`, with `at`, where it's written, carried to what doesn't
/// fit it.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition<T> {
    pub path: Vec<String>,
    pub kind: Kind,
    pub test: Test,
    pub at: T,
}

/// A condition a report doesn't meet: the field, what was wanted and what the report has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Miss<'a, T> {
    pub at: &'a T,
    pub field: String,
    pub wanted: String,
    pub has: String,
}

/// The conditions `report` doesn't meet.
pub fn misses<'a, T>(report: &Value, conditions: &'a [Condition<T>]) -> Vec<Miss<'a, T>> {
    conditions
        .iter()
        .filter_map(|condition| {
            let value = field(report, &condition.path);
            (!meets(value, condition.kind, &condition.test)).then(|| Miss {
                at: &condition.at,
                field: condition.path.join("."),
                wanted: describe(condition.kind, &condition.test),
                has: has(value, condition.kind, &condition.test),
            })
        })
        .collect()
}

fn field<'a>(value: &'a Value, path: &[String]) -> &'a Value {
    path.iter().fold(value, |value, key| &value[key.as_str()])
}

fn meets(value: &Value, kind: Kind, test: &Test) -> bool {
    match (test, kind) {
        (Test::IsName(name), Names) => value
            .as_array()
            .is_some_and(|names| names.iter().any(|n| n == name.as_str())),
        (Test::IsName(name), _) => value.as_str() == Some(name),
        (Test::IsNumber(number), _) => value.as_u64() == Some(*number),
        (Test::IsBool(wanted), _) => value.as_bool() == Some(*wanted),
        (Test::Within(names), _) => value.as_str().is_some_and(|v| names.iter().any(|n| n == v)),
        (Test::AtLeast(least), _) => value.as_u64().is_some_and(|v| v >= *least),
        (Test::Items { each, count }, _) => {
            let fitting = fitting(value, each) as u64;
            match count.as_deref() {
                Some(count) => meets(&Value::from(fitting), Number, count),
                None => fitting >= 1,
            }
        }
    }
}

/// How many of the items in `list` meet every condition in `each`.
fn fitting(list: &Value, each: &[Condition<()>]) -> usize {
    let items = list.as_array().map(Vec::as_slice).unwrap_or_default();
    items
        .iter()
        .filter(|item| {
            each.iter()
                .all(|c| meets(field(item, &c.path), c.kind, &c.test))
        })
        .count()
}

/// What's wanted, in words, such as `nvidia` or `at least 80G`.
pub fn describe(kind: Kind, test: &Test) -> String {
    let amount = |n: u64| match kind {
        Bytes => size(n),
        _ => n.to_string(),
    };
    match test {
        Test::IsName(name) if kind == Names => format!("to have {name}"),
        Test::IsName(name) => name.clone(),
        Test::IsNumber(number) => amount(*number),
        Test::IsBool(wanted) => wanted.to_string(),
        Test::Within(names) => format!("one of {}", names.join(", ")),
        Test::AtLeast(least) => format!("at least {}", amount(*least)),
        Test::Items { each, count } => {
            let how_many = match count.as_deref() {
                None => "at least one".to_owned(),
                Some(count) => describe(Number, count),
            };
            let what: Vec<String> = each
                .iter()
                .map(|c| format!("{} {}", c.path.join("."), describe(c.kind, &c.test)))
                .collect();
            if what.is_empty() {
                how_many
            } else {
                format!("{how_many} with {}", what.join(", "))
            }
        }
    }
}

/// What the report has where a condition looked, in words.
fn has(value: &Value, kind: Kind, test: &Test) -> String {
    match (test, value) {
        (Test::Items { each, .. }, Value::Array(items)) => {
            format!("{} of {}", fitting(value, each), items.len())
        }
        (_, Value::Null) => "nothing".to_owned(),
        (_, Value::String(text)) => text.clone(),
        (_, Value::Array(names)) => {
            let names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
            names.join(", ")
        }
        (_, Value::Number(number)) if kind == Bytes => {
            number.as_u64().map_or_else(|| number.to_string(), rough)
        }
        (_, other) => other.to_string(),
    }
}

/// A size as conditions write it: `80G`, or bytes when it isn't a whole number of a unit.
pub fn size(bytes: u64) -> String {
    for (unit, shift) in [("T", 40), ("G", 30), ("M", 20), ("K", 10)] {
        if bytes >= 1 << shift && bytes.is_multiple_of(1 << shift) {
            return format!("{}{unit}", bytes >> shift);
        }
    }
    bytes.to_string()
}

/// A size as a person reads it: `125G`, or `62.4G` when it isn't whole.
fn rough(bytes: u64) -> String {
    for (unit, shift) in [("T", 40), ("G", 30), ("M", 20), ("K", 10)] {
        if bytes >= 1 << shift {
            let amount = format!("{:.1}", bytes as f64 / (1u64 << shift) as f64);
            return format!("{}{unit}", amount.trim_end_matches(".0"));
        }
    }
    bytes.to_string()
}

/// A size written as `80G`, `512M` or a number of bytes.
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, shift) = match text.char_indices().last()? {
        (at, 'K') => (&text[..at], 10),
        (at, 'M') => (&text[..at], 20),
        (at, 'G') => (&text[..at], 30),
        (at, 'T') => (&text[..at], 40),
        _ => (text, 0),
    };
    number.parse::<u64>().ok()?.checked_mul(1 << shift)
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Name => "a name, or `{ within = [...] }`",
            Number => "a number, or `{ at_least = N }`",
            Bytes => "a size such as \"80G\", or `{ at_least = \"80G\" }`",
            Bool => "true or false",
            Names => "a name the list has",
            Items(_) => "a table of conditions on its items, and `count`",
            Record(_) => "a table of conditions on its fields",
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn condition(path: &str, test: Test) -> Condition<&'static str> {
        let path: Vec<&str> = path.split('.').collect();
        Condition {
            path: path.iter().map(|p| (*p).to_owned()).collect(),
            kind: kind_of(FIELDS, &path).unwrap(),
            test,
            at: "here",
        }
    }

    fn item(path: &str, kind: Kind, test: Test) -> Condition<()> {
        Condition {
            path: vec![path.to_owned()],
            kind,
            test,
            at: (),
        }
    }

    #[test]
    fn a_report_meets_conditions_on_fields_and_says_what_it_has_where_it_doesnt() {
        let report = json!({
            "system": { "vendor": "Framework", "model": "Desktop" },
            "cpus": [{ "vendor": "amd", "cores": 16, "flags": ["avx2", "avx512f"] }],
            "memory": { "visible_bytes": 134217728000u64 },
            "gpus": [
                { "vendor": "nvidia", "memory_bytes": 85899345920u64 },
                { "vendor": "nvidia", "memory_bytes": 25769803776u64 },
            ],
            "disks": [{ "kind": "nvme" }, { "kind": "nvme" }, { "kind": "sata" }],
            "firmware": { "uefi": true },
        });
        let big_gpu = Test::Items {
            each: vec![
                item("vendor", Name, Test::IsName("nvidia".into())),
                item("memory_bytes", Bytes, Test::AtLeast(80 << 30)),
            ],
            count: None,
        };
        let three_nvme = Test::Items {
            each: vec![item("kind", Name, Test::IsName("nvme".into()))],
            count: Some(Box::new(Test::AtLeast(3))),
        };
        let conditions = [
            condition("system.vendor", Test::IsName("Framework".into())),
            condition(
                "system.model",
                Test::Within(vec!["Laptop 13".into(), "Desktop".into()]),
            ),
            condition("firmware.uefi", Test::IsBool(true)),
            condition("memory.visible_bytes", Test::AtLeast(64 << 30)),
            condition("gpus", big_gpu),
            condition(
                "cpus",
                Test::Items {
                    each: vec![item("flags", Names, Test::IsName("avx512f".into()))],
                    count: None,
                },
            ),
        ];
        assert_eq!(misses(&report, &conditions), []);

        let conditions = [
            condition("system.vendor", Test::IsName("Acme".into())),
            condition("disks", three_nvme),
            condition("system.sku", Test::IsName("x".into())),
            condition("memory.visible_bytes", Test::AtLeast(256 << 30)),
        ];
        let missed: Vec<(String, String, String)> = misses(&report, &conditions)
            .into_iter()
            .map(|miss| (miss.field, miss.wanted, miss.has))
            .collect();
        let line = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        assert_eq!(
            missed,
            [
                line("system.vendor", "Acme", "Framework"),
                line("disks", "at least 3 with kind nvme", "2 of 3"),
                line("system.sku", "x", "nothing"),
                line("memory.visible_bytes", "at least 256G", "125G"),
            ]
        );
    }

    #[test]
    fn sizes_are_written_with_a_unit_and_read_back() {
        assert_eq!(parse_size("80G"), Some(80 << 30));
        assert_eq!(parse_size("512M"), Some(512 << 20));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("lots"), None);
        assert_eq!(size(80 << 30), "80G");
        assert_eq!(size(1 << 40), "1T");
        assert_eq!(size(1000), "1000");
        assert_eq!(rough(67_000_000_000), "62.4G");
        assert_eq!(rough(64 << 30), "64G");
    }

    #[test]
    fn fields_are_found_by_their_path_and_only_those_that_say_what_the_hardware_is() {
        assert_eq!(kind_of(FIELDS, &["system", "board", "model"]), Some(Name));
        assert!(matches!(kind_of(FIELDS, &["gpus"]), Some(Items(_))));
        assert_eq!(kind_of(FIELDS, &["disks", "health"]), None);
        assert_eq!(kind_of(FIELDS, &["memory", "modules"]), None);
    }
}
