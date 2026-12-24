//! What changed between two times the machines were asked. Only what someone would want to look
//! back at counts: a message that counts down is the same message.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tell::Trouble;

/// How many times in a row a machine has to be silent before it counts, as one that restarts
/// starmole or is slow once isn't gone.
const MISSES: u32 = 2;

/// How many times in a row starmole has to leave a machine out before it counts as gone: one that
/// just started doesn't know them all yet.
const LEFT_OUT: u32 = 20;

/// How long a cluster nobody speaks for is remembered, in seconds.
const FORGOTTEN: i64 = 90 * 86400;

/// The longest text kept of what a machine says.
const LONGEST: usize = 1000;

/// How a machine or a cluster was found.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Known {
    pub name: String,
    pub cluster: bool,
    pub role: Option<String>,
    /// `well`, `waits`, `unwell`, `silent` or `unknown`, as `wrath machines` says.
    pub how: String,
    /// What there is to say of that.
    pub message: String,
    /// The release or generation a machine runs, or last ran as far as anyone heard.
    pub runs: Option<String>,
    /// The boot that was in.
    pub boot: Option<String>,
    /// Since when it's been like this, in seconds since 1970.
    pub since: i64,
    /// When it last answered.
    pub seen: Option<i64>,
    /// How many times in a row it hasn't since.
    #[serde(default)]
    pub misses: u32,
    /// A machine's tags in starmole.
    #[serde(default)]
    pub tags: Vec<String>,
    /// The machines in a cluster.
    #[serde(default)]
    pub nodes: Vec<String>,
    /// What's wrong with it, while something is.
    #[serde(default)]
    pub trouble: Option<Trouble>,
}

impl Known {
    fn key(&self) -> (bool, String) {
        (self.cluster, self.name.clone())
    }

    fn silent(&self) -> bool {
        self.how == "silent"
    }

    pub fn role(&self) -> &str {
        self.role.as_deref().unwrap_or_default()
    }

    pub fn runs(&self) -> &str {
        self.runs.as_deref().unwrap_or_default()
    }

    /// What there is to say besides how it is and for how long.
    pub fn why(&self) -> &str {
        match self.how.as_str() {
            "well" => "",
            // Its message counts the time too, unless starmole reaches it.
            "silent" if self.message.starts_with("silent") => "",
            _ => &self.message,
        }
    }

    /// How it is, as people read it, without for how long.
    fn said(&self) -> String {
        match self.how.as_str() {
            "well" => "well".to_owned(),
            "unwell" => format!("not well: {}", self.message),
            "silent" if self.why().is_empty() => "silent".to_owned(),
            "unknown" => format!("doesn't say: {}", self.message),
            _ => self.message.clone(),
        }
    }
}

/// Something that happened to a machine or a cluster.
#[derive(Debug, PartialEq, Serialize)]
pub struct Change {
    /// In seconds since 1970, and as people read it, in this machine's time zone.
    pub at: i64,
    pub when: String,
    pub name: String,
    pub cluster: bool,
    /// `new`, `gone`, `silent`, `back`, `started`, `runs`, or what it became: `well`, `waits`,
    /// `unwell` or `unknown`.
    pub what: String,
    pub message: String,
}

impl Change {
    /// Whose change it is, as people read it: a cluster may be called what a machine is.
    pub fn whose(&self) -> String {
        if self.cluster {
            format!("cluster {}", self.name)
        } else {
            self.name.clone()
        }
    }

    pub fn said(&self) -> String {
        let what = match self.what.as_str() {
            "new" => "seen for the first time",
            "gone" => "no longer one of the machines",
            "silent" => "went silent",
            "back" => "answers again",
            "started" => "started again",
            "runs" => "runs",
            "waits" => "waits",
            "unwell" => "not well",
            "unknown" => "doesn't say how it is",
            _ => "well",
        };
        match self.message.as_str() {
            "" => what.to_owned(),
            message if self.what == "runs" => format!("{what} {message}"),
            message => format!("{what}: {message}"),
        }
    }
}

/// What `wrath machines --json` said of each machine and cluster.
pub struct Asked(Vec<Known>);

impl Asked {
    pub fn parse(answer: &[u8]) -> Result<Self, String> {
        let answer: Value = serde_json::from_slice(answer)
            .map_err(|e| format!("`wrath machines` printed no JSON: {e}"))?;
        let (Some(machines), Some(clusters)) =
            (answer["machines"].as_array(), answer["clusters"].as_array())
        else {
            return Err("`wrath machines` names no machines and clusters".into());
        };
        let text = |value: &Value| {
            let plain = |c: char| if c.is_control() { ' ' } else { c };
            let text = value.as_str()?;
            Some(text.chars().take(LONGEST).map(plain).collect::<String>())
        };
        let texts = |value: &Value| -> Vec<String> {
            let listed = value.as_array().into_iter().flatten();
            listed.filter_map(text).collect()
        };
        let machines = machines.iter().map(|machine| {
            let status = &machine["status"];
            let runs = match (status["release"].as_u64(), status["generation"].as_u64()) {
                (Some(release), _) => Some(format!("release {release}")),
                (None, generation) => generation.map(|number| format!("generation {number}")),
            };
            Known {
                name: text(&machine["name"]).unwrap_or_default(),
                role: text(&machine["role"]),
                how: text(&machine["how"]).unwrap_or_else(|| "unknown".into()),
                message: text(&machine["message"]).unwrap_or_default(),
                runs,
                boot: text(&status["boot"]),
                tags: texts(&machine["tags"]),
                ..Known::default()
            }
        });
        let clusters = clusters.iter().map(|cluster| {
            let well = cluster["well"] == true;
            Known {
                name: text(&cluster["name"]).unwrap_or_default(),
                cluster: true,
                how: if well { "well" } else { "unwell" }.into(),
                message: text(&cluster["message"]).unwrap_or_default(),
                nodes: texts(&cluster["nodes"]),
                ..Known::default()
            }
        });
        Ok(Self(machines.chain(clusters).collect()))
    }
}

/// The words of `text` without the times in it, such as `40 minutes`, so one that counts down is
/// the same as it goes. Other numbers stay, as in the names of machines and releases.
fn steady(text: &str) -> Vec<&str> {
    let mut steady: Vec<&str> = Vec::new();
    for word in text.split_whitespace() {
        let unit = word.trim_end_matches(|c: char| !c.is_alphanumeric());
        let unit = unit.strip_suffix('s').unwrap_or(unit);
        let counts = |word: &&str| word.chars().all(|c| c.is_ascii_digit());
        if ["second", "minute", "hour", "day"].contains(&unit) && steady.last().is_some_and(counts)
        {
            steady.pop();
        } else {
            steady.push(word);
        }
    }
    steady
}

/// How everything is at `at`, by what was `known` and what they said when `asked`, and what
/// changed.
pub fn compare(known: Vec<Known>, asked: Asked, at: i64) -> (Vec<Known>, Vec<Change>) {
    let mut before: BTreeMap<_, _> = known.into_iter().map(|k| (k.key(), k)).collect();
    let mut now = Vec::new();
    let mut changes = Vec::new();
    for found in asked.0 {
        let was = before.remove(&found.key());
        now.push(next(was, found, at, &mut changes));
    }
    for mut missing in before.into_values() {
        missing.misses += 1;
        // A cluster is only known through its nodes, so without any it may well be there.
        if missing.cluster {
            if missing.silent() && at - missing.since > FORGOTTEN {
                continue;
            }
            if !missing.silent() && missing.misses >= MISSES {
                missing.how = "silent".into();
                missing.message = "no node says how it is".into();
                missing.since = at;
                changes.push(change(&missing, "silent", &missing.message, at));
            }
            now.push(missing);
        } else if missing.misses < LEFT_OUT {
            now.push(missing);
        } else {
            changes.push(change(&missing, "gone", "", at));
        }
    }
    now.sort_by_key(Known::key);
    (now, changes)
}

fn change(known: &Known, what: &str, message: &str, at: i64) -> Change {
    Change {
        at,
        when: String::new(),
        name: known.name.clone(),
        cluster: known.cluster,
        what: what.to_owned(),
        message: message.to_owned(),
    }
}

/// How one that `was` known is now that it's `found`, with what happened to it in `changes`.
fn next(was: Option<Known>, mut found: Known, at: i64, changes: &mut Vec<Change>) -> Known {
    let mut note = |known: &Known, what: &str, message: &str| {
        changes.push(change(known, what, message, at));
    };
    found.since = at;
    let Some(was) = was else {
        if found.silent() {
            note(&found, "new", "silent");
            return found;
        }
        found.seen = Some(at);
        note(&found, "new", found.runs());
        if found.how == "unwell" {
            note(&found, "unwell", &found.message);
        }
        return found;
    };
    if found.silent() {
        let misses = was.misses + 1;
        if misses < MISSES {
            return Known { misses, ..was };
        }
        if was.silent() {
            let message = found.message;
            return Known {
                message,
                misses,
                ..was
            };
        }
        note(&was, "silent", was.runs());
        return Known {
            how: found.how,
            message: found.message,
            role: found.role,
            since: at,
            misses,
            ..was
        };
    }
    found.seen = Some(at);
    found.trouble.clone_from(&was.trouble);
    let restarted = matches!((&was.boot, &found.boot), (Some(was), Some(now)) if was != now);
    if was.silent() {
        let message = if restarted { "it started again" } else { "" };
        note(&found, "back", message);
    } else if restarted {
        note(&found, "started", "");
    }
    if let (Some(before), Some(now)) = (&was.runs, &found.runs)
        && before != now
    {
        note(&found, "runs", &format!("{now}, before that {before}"));
    }
    // One that doesn't tell isn't known to run anything else than before.
    found.runs = found.runs.or(was.runs);
    found.boot = found.boot.or(was.boot);
    let same = was.how == found.how
        && (!["unwell", "waits"].contains(&found.how.as_str())
            || steady(&was.message) == steady(&found.message));
    if same {
        found.since = was.since;
    } else if !(found.how == "well" && ["waits", "silent"].contains(&was.how.as_str())) {
        // That it's well goes without saying after waiting, and once it answers again.
        note(&found, &found.how, &found.message);
    }
    found
}

/// `known` as people read it, machines first, in columns.
pub fn table(known: &[Known], at: i64) -> String {
    let (clusters, machines): (Vec<&Known>, Vec<&Known>) =
        known.iter().partition(|known| known.cluster);
    let width = |of: fn(&Known) -> &str| {
        let widths = machines.iter().map(|known| of(known).chars().count());
        widths.max().unwrap_or(0)
    };
    let (name, role, runs) = (width(|k| &k.name), width(Known::role), width(Known::runs));
    let mut table = String::new();
    for known in &machines {
        let columns = [
            (known.name.as_str(), name),
            (known.role(), role),
            (known.runs(), runs),
        ];
        for (text, width) in columns {
            if width > 0 {
                table += &format!("{text:width$}  ");
            }
        }
        table += &format!("{}, for {}\n", known.said(), lasted(at - known.since));
    }
    if !machines.is_empty() && !clusters.is_empty() {
        table.push('\n');
    }
    for cluster in clusters {
        let how = match cluster.how.as_str() {
            "unwell" => "not well",
            how => how,
        };
        let (name, said, lasted) = (&cluster.name, &cluster.message, lasted(at - cluster.since));
        table += &format!("cluster {name}: {how} for {lasted}, {said}\n");
    }
    if table.is_empty() {
        table += "no machines yet\n";
    }
    table
}

pub fn lasted(seconds: i64) -> String {
    match seconds {
        ..60 => "less than a minute".into(),
        60..7200 => format!("{} min", seconds / 60),
        7200..172_800 => format!("{} hours", seconds / 3600),
        _ => format!("{} days", seconds / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn machine(how: &str, message: &str, release: Option<u64>, boot: &str) -> Value {
        let status = release.map(|release| json!({ "release": release, "boot": boot }));
        json!({ "name": "n1", "role": "node", "how": how, "message": message, "status": status })
    }

    fn cluster(well: bool, message: &str) -> Value {
        json!({ "name": "lab", "well": well, "message": message })
    }

    /// Asks once a minute, being told each of `answers` in turn, and says what happened each time.
    fn told(answers: &[(Vec<Value>, Vec<Value>)]) -> (Vec<Known>, Vec<Vec<String>>) {
        let mut known = Vec::new();
        let mut said = Vec::new();
        for (at, (machines, clusters)) in answers.iter().enumerate() {
            let answer = json!({ "machines": machines, "clusters": clusters }).to_string();
            let asked = Asked::parse(answer.as_bytes()).unwrap();
            let (now, changes) = compare(known, asked, 60 * i64::try_from(at).unwrap());
            known = now;
            let line = |change: &Change| format!("{}: {}", change.whose(), change.said());
            said.push(changes.iter().map(line).collect());
        }
        (known, said)
    }

    /// As [`told`], of one machine only.
    fn told_of(answers: &[Value]) -> (Vec<Known>, Vec<Vec<String>>) {
        let answers = answers.iter().map(|a| (vec![a.clone()], Vec::new()));
        told(&answers.collect::<Vec<_>>())
    }

    #[test]
    fn one_switched_off_and_on_again_leaves_two_changes() {
        let well = |boot| machine("well", "", Some(6), boot);
        let off = || machine("silent", "silent, last seen 2m ago", None, "");
        let (known, said) = told_of(&[well("a"), off(), off(), off(), well("b"), well("b")]);
        let none: Vec<String> = Vec::new();
        assert_eq!(said[0], ["n1: seen for the first time: release 6"]);
        assert_eq!(said[1], none);
        assert_eq!(said[2], ["n1: went silent: release 6"]);
        assert_eq!(said[3], none);
        assert_eq!(said[4], ["n1: answers again: it started again"]);
        assert_eq!(said[5], none);
        assert_eq!((known[0].since, known[0].seen), (240, Some(300)));
    }

    #[test]
    fn one_that_misses_a_turn_or_restarts_in_between_isnt_silent() {
        let well = |boot| machine("well", "", Some(6), boot);
        let off = machine("silent", "silent", None, "");
        let (_, said) = told_of(&[well("a"), off, well("a"), well("b")]);
        assert!(said[1].is_empty() && said[2].is_empty());
        assert_eq!(said[3], ["n1: started again"]);
    }

    #[test]
    fn a_release_that_waits_and_then_fails_shows_as_such() {
        let (known, said) = told_of(&[
            machine("well", "", Some(6), "a"),
            machine(
                "waits",
                "release 7 waits: t1 has 40 minutes left",
                Some(6),
                "a",
            ),
            machine(
                "waits",
                "release 7 waits: t1 has 39 minutes left",
                Some(6),
                "a",
            ),
            machine("unwell", "nginx.service failed", Some(7), "a"),
            machine("unwell", "nginx.service failed", Some(7), "a"),
            machine("unknown", "n1: you may not", None, "a"),
            machine("well", "", Some(8), "a"),
        ]);
        assert_eq!(
            said[1],
            ["n1: waits: release 7 waits: t1 has 40 minutes left"]
        );
        assert!(said[2].is_empty());
        assert_eq!(
            said[3],
            [
                "n1: runs release 7, before that release 6",
                "n1: not well: nginx.service failed"
            ]
        );
        assert!(said[4].is_empty());
        assert_eq!(said[5], ["n1: doesn't say how it is: n1: you may not"]);
        assert_eq!(
            said[6],
            ["n1: runs release 8, before that release 7", "n1: well"]
        );
        assert_eq!(known[0].runs.as_deref(), Some("release 8"));
    }

    #[test]
    fn a_machine_taken_out_is_gone_and_a_cluster_nobody_speaks_for_is_silent() {
        let n1 = || vec![machine("well", "", Some(6), "a")];
        let lab = |well, message: &str| vec![cluster(well, message)];
        let up = "3 of 3 control planes up, n1 leads";
        let nobody = || (Vec::new(), Vec::new());
        let mut answers = vec![
            (n1(), lab(true, up)),
            (n1(), lab(true, "3 of 3 control planes up, n2 leads")),
            (n1(), lab(false, "2 of 3 control planes up, n1 leads")),
        ];
        answers.extend((0..=LEFT_OUT).map(|_| nobody()));
        let (known, said) = told(&answers);
        assert!(said[1].is_empty());
        assert_eq!(
            said[2],
            ["cluster lab: not well: 2 of 3 control planes up, n1 leads"]
        );
        assert!(said[3].is_empty());
        assert_eq!(
            said[4],
            ["cluster lab: went silent: no node says how it is"]
        );
        // starmole may only not know it yet.
        assert!(said[5].is_empty());
        assert_eq!(said[22], ["n1: no longer one of the machines"]);
        assert_eq!(known.len(), 1);
    }

    #[test]
    fn a_time_in_a_message_doesnt_count_and_a_name_does() {
        assert_eq!(
            steady("t1 has 2 hours left"),
            steady("t1 has 59 minutes left")
        );
        assert_eq!(steady("heard for 1 minute"), steady("heard for 10 minutes"));
        assert_ne!(steady("t1 has 2 hours left"), steady("t2 has 2 hours left"));
        assert_ne!(steady("2 of 3 up"), steady("1 of 3 up"));
    }

    #[test]
    fn what_a_machine_says_is_cut_short_and_cant_act_on_a_terminal() {
        let mut said = machine("unwell", "x\u{9b}2J", Some(6), "");
        said["status"]["boot"] = json!("b".repeat(5000));
        let answer = json!({ "machines": [said], "clusters": [] }).to_string();
        let asked = Asked::parse(answer.as_bytes()).unwrap();
        assert_eq!(asked.0[0].message, "x 2J");
        assert_eq!(asked.0[0].boot.as_ref().map(String::len), Some(LONGEST));
    }

    #[test]
    fn an_answer_that_isnt_one_is_an_error() {
        assert!(Asked::parse(b"no machines yet").is_err());
        assert!(Asked::parse(b"{}").is_err());
    }

    #[test]
    fn the_table_says_since_when() {
        let (known, _) = told(&[(
            vec![machine("unwell", "a.service failed", Some(6), "a")],
            vec![cluster(true, "1 of 1 control planes up, n1 leads")],
        )]);
        assert_eq!(
            table(&known, 300),
            "n1  node  release 6  not well: a.service failed, for 5 min\n\n\
             cluster lab: well for 5 min, 1 of 1 control planes up, n1 leads\n"
        );
        assert_eq!(table(&[], 0), "no machines yet\n");
    }
}
