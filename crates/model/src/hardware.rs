//! The hardware profile a system is built for, carried in its model so a machine checks it fits
//! whether it builds the system itself or takes one built elsewhere.

use std::collections::BTreeMap;

use wrath_eval::Value;
use wrath_inventory::matching::{Condition, FIELDS, Kind, Test, kind_of};

/// The profile's name and what a machine has to be for it, each condition with where it's
/// written, such as `hardware/framework-desktop.toml:3:1`.
#[derive(Debug, Clone, PartialEq)]
pub struct Hardware {
    pub name: String,
    pub matches: Vec<Condition<String>>,
}

impl Hardware {
    pub(crate) fn from_evaluation(evaluation: &wrath_eval::Evaluation) -> Option<Self> {
        let hardware = evaluation.hardware()?;
        let sources = evaluation.sources();
        let matches = hardware.matches.iter().map(|condition| Condition {
            path: condition.path.clone(),
            kind: condition.kind,
            test: condition.test.clone(),
            at: sources.location(condition.at).to_string(),
        });
        Some(Self {
            name: hardware.name.clone(),
            matches: matches.collect(),
        })
    }

    pub(crate) fn to_value(&self) -> Value {
        let matches = self.matches.iter().map(|condition| {
            let mut fields = condition_fields(condition);
            fields.insert("at".into(), Value::Str(condition.at.clone()));
            Value::Table(fields)
        });
        Value::Table(BTreeMap::from([
            ("name".into(), Value::Str(self.name.clone())),
            ("matches".into(), Value::List(matches.collect())),
        ]))
    }

    pub(crate) fn from_value(value: &Value) -> Result<Self, String> {
        let bad = || "the model's `hardware` isn't a profile".to_owned();
        let Value::Table(fields) = value else {
            return Err(bad());
        };
        let Some(Value::Str(name)) = fields.get("name") else {
            return Err(bad());
        };
        let Some(Value::List(matches)) = fields.get("matches") else {
            return Err(bad());
        };
        let matches = matches.iter().map(|condition| {
            let Value::Table(fields) = condition else {
                return None;
            };
            let Some(Value::Str(at)) = fields.get("at") else {
                return None;
            };
            read_condition(FIELDS, fields, at.clone())
        });
        Ok(Self {
            name: name.clone(),
            matches: matches.collect::<Option<_>>().ok_or_else(bad)?,
        })
    }
}

fn condition_fields<T>(condition: &Condition<T>) -> BTreeMap<String, Value> {
    let mut fields = test_value(&condition.test);
    fields.insert("field".into(), Value::Str(condition.path.join(".")));
    fields
}

fn test_value(test: &Test) -> BTreeMap<String, Value> {
    let number = |n: u64| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
    let (key, value) = match test {
        Test::IsName(name) => ("is", Value::Str(name.clone())),
        Test::IsNumber(n) => ("is", number(*n)),
        Test::IsBool(wanted) => ("is", Value::Bool(*wanted)),
        Test::Within(names) => (
            "within",
            Value::List(names.iter().cloned().map(Value::Str).collect()),
        ),
        Test::AtLeast(n) => ("at_least", number(*n)),
        Test::Items { each, count } => {
            let mut fields = BTreeMap::new();
            let each = each
                .iter()
                .map(|condition| Value::Table(condition_fields(condition)));
            fields.insert("each".into(), Value::List(each.collect()));
            if let Some(count) = count {
                fields.insert("count".into(), Value::Table(test_value(count)));
            }
            return fields;
        }
    };
    BTreeMap::from([(key.to_owned(), value)])
}

/// The condition `fields` says, on a field of those in `known`.
fn read_condition<T>(
    known: &[(&str, Kind)],
    fields: &BTreeMap<String, Value>,
    at: T,
) -> Option<Condition<T>> {
    let Some(Value::Str(field)) = fields.get("field") else {
        return None;
    };
    let path: Vec<&str> = field.split('.').collect();
    let kind = kind_of(known, &path)?;
    Some(Condition {
        path: path.into_iter().map(str::to_owned).collect(),
        kind,
        test: read_test(kind, fields)?,
        at,
    })
}

fn read_test(kind: Kind, fields: &BTreeMap<String, Value>) -> Option<Test> {
    let number = |value: &Value| match value {
        Value::Int(n) => u64::try_from(*n).ok(),
        _ => None,
    };
    if let Kind::Items(inner) = kind {
        let Some(Value::List(each)) = fields.get("each") else {
            return None;
        };
        let each = each.iter().map(|condition| match condition {
            Value::Table(fields) => read_condition(inner, fields, ()),
            _ => None,
        });
        let count = match fields.get("count") {
            Some(Value::Table(count)) => Some(Box::new(read_test(Kind::Number, count)?)),
            Some(_) => return None,
            None => None,
        };
        return Some(Test::Items {
            each: each.collect::<Option<_>>()?,
            count,
        });
    }
    match (
        fields.get("is"),
        fields.get("within"),
        fields.get("at_least"),
    ) {
        (Some(Value::Str(name)), None, None) => Some(Test::IsName(name.clone())),
        (Some(Value::Bool(wanted)), None, None) => Some(Test::IsBool(*wanted)),
        (Some(n), None, None) => number(n).map(Test::IsNumber),
        (None, Some(Value::List(names)), None) => names
            .iter()
            .map(|name| match name {
                Value::Str(name) => Some(name.clone()),
                _ => None,
            })
            .collect::<Option<_>>()
            .map(Test::Within),
        (None, None, Some(n)) => number(n).map(Test::AtLeast),
        _ => None,
    }
}
