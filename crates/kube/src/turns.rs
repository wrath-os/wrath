//! Whose turn it is to upgrade, as the cluster keeps it in the `wrath-upgrade` ConfigMap: a
//! `turn.NODE` for each node that has one, `asked` when someone last asked every node to upgrade,
//! and a `hold.NODE`, or `hold` for every node, while someone keeps nodes from taking a turn.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cluster::Api;
use crate::system::retry;

/// A node that had its turn this long didn't get through, though it can't say so.
pub const TOO_LONG: i64 = 5400;

/// A node's turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// When it began, as people read it.
    pub since: String,
    /// When it began or last went on, in seconds since 1970.
    pub at: i64,
    /// Whether no other node goes meanwhile, as for a control plane.
    #[serde(default)]
    pub alone: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// Whether the node was cordoned for it, so it's uncordoned after.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cordoned: bool,
    /// The system it comes back with. Without one, the upgrade never went on.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
}

impl Turn {
    /// Whether it failed, or has had its turn too long to get through.
    pub fn failed_by(&self, now: i64) -> bool {
        self.failed || self.at < now - TOO_LONG
    }
}

/// Someone keeping nodes from taking a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub by: String,
    pub since: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

pub const UPGRADE: &str = "wrath-upgrade";

pub struct Turns {
    map: Value,
}

impl Turns {
    pub fn read(api: &Api) -> Result<Self, String> {
        let map = api.json(&["-n", "kube-system", "get", "configmap", UPGRADE])?;
        Ok(Self { map })
    }

    #[cfg(test)]
    pub fn from(map: Value) -> Self {
        Self { map }
    }

    fn field<T: for<'a> Deserialize<'a>>(&self, key: &str) -> Option<T> {
        serde_json::from_str(self.map["data"][key].as_str()?).ok()
    }

    fn data(&mut self) -> &mut serde_json::Map<String, Value> {
        if !self.map["data"].is_object() {
            self.map["data"] = Value::Object(serde_json::Map::new());
        }
        self.map["data"].as_object_mut().expect("data is an object")
    }

    fn put(&mut self, key: String, value: &impl Serialize) {
        let text = serde_json::to_string(value).expect("it serializes");
        self.data().insert(key, Value::String(text));
    }

    /// The turn `node` has, if any.
    pub fn of(&self, node: &str) -> Option<Turn> {
        self.field(&format!("turn.{node}"))
    }

    /// Every node that has a turn, by name.
    pub fn all(&self) -> Vec<(String, Turn)> {
        let data = self.map["data"].as_object().into_iter().flatten();
        data.filter_map(|(key, value)| {
            let node = key.strip_prefix("turn.")?;
            Some((node.to_owned(), serde_json::from_str(value.as_str()?).ok()?))
        })
        .collect()
    }

    pub fn set(&mut self, node: &str, turn: &Turn) {
        self.put(format!("turn.{node}"), turn);
    }

    pub fn remove(&mut self, node: &str) {
        self.data().remove(&format!("turn.{node}"));
    }

    pub fn ask(&mut self, when: &str) {
        self.data()
            .insert("asked".into(), Value::String(when.into()));
    }

    /// Who holds `node` back, by itself or with every node.
    pub fn hold_on(&self, node: &str) -> Option<Hold> {
        self.field(&format!("hold.{node}"))
            .or_else(|| self.field("hold"))
    }

    /// Every hold, by the node it's on, or none for every node.
    pub fn holds(&self) -> Vec<(Option<String>, Hold)> {
        let data = self.map["data"].as_object().into_iter().flatten();
        data.filter_map(|(key, value)| {
            let node = match key.as_str() {
                "hold" => None,
                other => Some(other.strip_prefix("hold.")?.to_owned()),
            };
            Some((node, serde_json::from_str(value.as_str()?).ok()?))
        })
        .collect()
    }

    /// Holds `node` back, or every node.
    pub fn hold(&mut self, node: Option<&str>, hold: &Hold) {
        self.put(hold_key(node), hold);
    }

    /// Lets `node` take a turn again, or every node. Says whether it was held.
    pub fn release(&mut self, node: Option<&str>) -> bool {
        self.data().remove(&hold_key(node)).is_some()
    }

    /// Writes the turns back, unless someone changed them since they were read.
    pub fn write(&self, api: &Api) -> Result<(), String> {
        api.replace(&self.map)
    }
}

fn hold_key(node: Option<&str>) -> String {
    node.map_or("hold".into(), |node| format!("hold.{node}"))
}

/// What changing a node's turn came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Changed {
    Done,
    /// It has no turn to change, such as when `kube upgrade --resume` took it.
    NoTurn,
}

/// Changes the turn `node` has with `change`, or with `None` gives it up. Others change theirs
/// meanwhile, so each of five tries reads them again.
pub fn change(
    api: &Api,
    node: &str,
    change: impl Fn(Turn) -> Option<Turn>,
) -> Result<Changed, String> {
    retry(5, || {
        let mut turns = Turns::read(api)?;
        let Some(turn) = turns.of(node) else {
            return Ok(Changed::NoTurn);
        };
        match change(turn) {
            Some(turn) => turns.set(node, &turn),
            None => turns.remove(node),
        }
        turns.write(api).map(|()| Changed::Done)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn turns_and_holds_are_read_and_written_by_node() {
        let mut turns = Turns::from(json!({ "data": {
            "turn.w1": "{\"since\":\"today\",\"at\":100,\"alone\":false}",
            "turn.bad": "not json",
            "asked": "2026-12-15 09:00:00",
        }}));
        assert_eq!(turns.of("w1").map(|t| t.at), Some(100));
        assert_eq!(turns.of("bad"), None);
        assert_eq!(turns.all().len(), 1);
        let hold = Hold {
            by: "alice".into(),
            since: "now".into(),
            why: "a launch".into(),
        };
        turns.hold(Some("w2"), &hold);
        assert_eq!(turns.hold_on("w2"), Some(hold.clone()));
        assert_eq!(turns.hold_on("w1"), None);
        turns.hold(None, &hold);
        assert_eq!(turns.hold_on("w1"), Some(hold));
        assert_eq!(turns.holds().len(), 2);
        assert!(turns.release(None) && !turns.release(None));
        assert!(turns.hold_on("w1").is_none());
        turns.remove("w1");
        assert!(turns.all().is_empty());
    }

    #[test]
    fn a_turn_had_too_long_failed() {
        let turn = Turn {
            at: 1000,
            ..Turn::default()
        };
        assert!(!turn.failed_by(1000 + TOO_LONG));
        assert!(turn.failed_by(1001 + TOO_LONG));
        assert!(
            Turn {
                failed: true,
                ..turn
            }
            .failed_by(1000)
        );
    }
}
