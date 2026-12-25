//! Who has to hear of it: a machine or cluster that's silent or not well for a while is told of
//! once, and once more when it's over. What there is to tell goes into a file for each of the two
//! events, which `notify` sends on.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::changes::{Known, lasted};

/// The most machines a text names, and the longest thing it repeats of each.
const NAMED: usize = 10;
const LONGEST: usize = 200;

/// That a machine or cluster is silent or not well, and whether anyone was told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trouble {
    /// Since when, in seconds since 1970, whatever the reason was meanwhile.
    pub since: i64,
    /// What it was told as, `silent` or `unwell`.
    pub told: Option<String>,
}

impl Trouble {
    /// The trouble there `was` already, or one that starts at `at`. One from later than that is
    /// from before the clock was set back.
    pub fn going_on(was: Option<Self>, at: i64) -> Self {
        let was = was.unwrap_or(Self {
            since: at,
            told: None,
        });
        Self {
            since: was.since.min(at),
            ..was
        }
    }
}

/// What is told of.
pub struct Rules {
    /// How long something has to be wrong, in seconds.
    pub after: i64,
    /// A machine needs one of these tags in starmole, when there are any.
    pub tags: Vec<String>,
}

impl Rules {
    /// Whether anyone wants to hear of `known`. A machine that never answered may well be a phone,
    /// which starmole knows too.
    fn cover(&self, known: &Known) -> bool {
        known.cluster
            || known.seen.is_some()
                && (self.tags.is_empty() || self.tags.iter().any(|tag| known.tags.contains(tag)))
    }
}

/// What there is to tell now, as the events have it.
#[derive(Default)]
pub struct News {
    pub unwell: Option<Value>,
    pub well: Option<Value>,
}

/// Notes in `known` what's wrong at `at` and what is told of it, and returns that.
pub fn news(known: &mut [Known], at: i64, rules: &Rules) -> News {
    let mut new = Vec::new();
    let mut over = Vec::new();
    for (place, known) in known.iter_mut().enumerate() {
        // The clock may have been set back since.
        known.since = known.since.min(at);
        match known.how.as_str() {
            // It isn't well again, but nobody wants to hear of it any more.
            "silent" | "unwell" if !rules.cover(known) => known.trouble = None,
            "silent" | "unwell" => {
                let trouble = Trouble::going_on(known.trouble.take(), at);
                let trouble = known.trouble.insert(trouble);
                let due = match trouble.told.as_deref() {
                    None => at - trouble.since >= rules.after,
                    // Gone is worse than what was told.
                    Some("unwell") => known.how == "silent" && at - known.since >= rules.after,
                    Some(_) => false,
                };
                if due {
                    trouble.told = Some(known.how.clone());
                    new.push(place);
                }
            }
            // One that doesn't say how it is may still be in the same trouble.
            "unknown" => {}
            _ => {
                if known.trouble.take().is_some_and(|was| was.told.is_some()) {
                    over.push(place);
                }
            }
        }
    }
    let at_places = |places: &[usize]| places.iter().map(|at| &known[*at]).collect::<Vec<_>>();
    let still = told_of(known, &new);
    let (new, over) = (at_places(&new), at_places(&over));
    News {
        unwell: (!new.is_empty()).then(|| {
            let said = |known: &Known| {
                let since = known.trouble.as_ref().map_or(at, |trouble| trouble.since);
                format!("{}, for {}", wrong(known), lasted(at - since))
            };
            let text = listed(&new, said) + &still_wrong(&still) + alone(known);
            event(&text, at, &new, &still, &over)
        }),
        well: (!over.is_empty()).then(|| {
            let text = listed(&over, |known| format!("{} is well again", whose(known)));
            event(&(text + &still_wrong(&still)), at, &new, &still, &over)
        }),
    }
}

/// What to tell when the machines can't be asked at all.
pub fn unasked(why: &str, known: &[Known], at: i64) -> Value {
    only_still(&format!("the machines can't be asked: {why}"), known, at)
}

/// What to tell once they can again.
pub fn asked_again(known: &[Known], at: i64) -> Value {
    only_still("the machines can be asked again", known, at)
}

fn only_still(text: &str, known: &[Known], at: i64) -> Value {
    let still = told_of(known, &[]);
    let text = text.to_owned() + &still_wrong(&still);
    event(&text, at, &[], &still, &[])
}

/// An event told at `at`. The time also makes each differ from the one before, as a file that's
/// written with what it has already doesn't change, and nobody would notice.
fn event(text: &str, at: i64, new: &[&Known], still: &[&Known], over: &[&Known]) -> Value {
    let new = new.iter().map(|known| as_data(known, true));
    let still = still.iter().map(|known| as_data(known, false));
    let well: Vec<&str> = over.iter().map(|known| known.name.as_str()).collect();
    json!({
        "text": harmless(text),
        "told": at,
        "unwell": new.chain(still).collect::<Vec<_>>(),
        "well": well,
    })
}

/// `text` with nothing in it that a chat takes as more than text. Machines have a say in it, and
/// one could write `@all` or Slack's `<!channel>`. An `@` keeps its look, with a space of no width
/// after it, since names of units have one too.
fn harmless(text: &str) -> String {
    text.replace('@', "@\u{200b}")
        .replace('<', "‹")
        .replace('>', "›")
}

/// Those someone was told of and that are still wrong, without the ones at the places `new`.
fn told_of<'a>(known: &'a [Known], new: &[usize]) -> Vec<&'a Known> {
    let told = |known: &Known| known.trouble.as_ref().is_some_and(|t| t.told.is_some());
    let old = known.iter().enumerate().filter(|(at, _)| !new.contains(at));
    old.map(|(_, known)| known).filter(|k| told(k)).collect()
}

fn still_wrong(still: &[&Known]) -> String {
    if still.is_empty() {
        return String::new();
    }
    format!(". Still wrong: {}", listed(still, whose))
}

/// That it may be this machine that's cut off, when nobody else answers.
fn alone(known: &[Known]) -> &'static str {
    let machines = known
        .iter()
        .filter(|known| !known.cluster && known.seen.is_some());
    let (silent, answer): (Vec<_>, Vec<_>) = machines.partition(|known| known.how == "silent");
    if silent.len() > 1 && answer.len() < 2 {
        ". No other machine answers, so it may be this one's network"
    } else {
        ""
    }
}

fn as_data(known: &Known, new: bool) -> Value {
    json!({
        "name": known.name,
        "cluster": known.cluster,
        "how": known.how,
        "message": known.message,
        "runs": known.runs,
        "since": known.trouble.as_ref().map(|trouble| trouble.since),
        "new": new,
    })
}

fn whose(known: &Known) -> String {
    if known.cluster {
        format!("cluster {}", known.name)
    } else {
        known.name.clone()
    }
}

fn wrong(known: &Known) -> String {
    if known.how == "silent" {
        return format!("{} is silent", whose(known));
    }
    let why: String = known.message.chars().take(LONGEST).collect();
    format!("{} isn't well: {why}", whose(known))
}

/// What `said` says of the first of `known`, and how many more there are.
fn listed(known: &[&Known], said: impl Fn(&Known) -> String) -> String {
    let first = known.iter().take(NAMED).map(|known| said(known));
    let mut listed = first.collect::<Vec<_>>().join("; ");
    if known.len() > NAMED {
        listed += &format!("; and {} more", known.len() - NAMED);
    }
    listed
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: Rules = Rules {
        after: 600,
        tags: Vec::new(),
    };

    fn known(name: &str, how: &str, since: i64) -> Known {
        Known {
            name: name.into(),
            how: how.into(),
            message: "a.service failed".into(),
            since,
            seen: Some(0),
            ..Known::default()
        }
    }

    /// The texts of what's told when `known` is found at `at`.
    fn told(known: &mut [Known], at: i64) -> [Option<String>; 2] {
        let news = news(known, at, &RULES);
        [news.unwell, news.well].map(|event| Some(event?["text"].as_str()?.to_owned()))
    }

    fn says(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    #[test]
    fn one_switched_off_is_told_of_once_and_once_when_its_back() {
        let mut all = [
            known("n1", "silent", 0),
            known("n2", "well", 0),
            known("n3", "well", 0),
        ];
        assert_eq!(told(&mut all, 0), [None, None]);
        assert_eq!(told(&mut all, 599), [None, None]);
        assert_eq!(
            told(&mut all, 600),
            [says("n1 is silent, for 10 min"), None]
        );
        assert_eq!(told(&mut all, 5000), [None, None]);
        all[0].how = "well".into();
        assert_eq!(told(&mut all, 5030), [None, says("n1 is well again")]);
        assert_eq!(told(&mut all, 5060), [None, None]);
    }

    #[test]
    fn one_that_is_back_in_time_is_never_told_of() {
        let mut one = [known("n1", "silent", 0)];
        told(&mut one, 0);
        one[0].how = "waits".into();
        assert_eq!(told(&mut one, 300), [None, None]);
        one[0].how = "silent".into();
        assert_eq!(told(&mut one, 700), [None, None]);
    }

    #[test]
    fn a_reason_that_changes_doesnt_start_the_time_over_and_going_silent_is_told_too() {
        let mut all = [
            known("n1", "unwell", 0),
            known("n2", "well", 0),
            known("n3", "well", 0),
        ];
        told(&mut all, 0);
        all[0].since = 590;
        all[0].message = "b.service failed".into();
        let text = "n1 isn't well: b.service failed, for 10 min";
        assert_eq!(told(&mut all, 600), [says(text), None]);
        // It doesn't say for a moment, which ends nothing.
        all[0].how = "unknown".into();
        assert_eq!(told(&mut all, 700), [None, None]);
        (all[0].how, all[0].since) = ("silent".into(), 1000);
        assert_eq!(told(&mut all, 1599), [None, None]);
        assert_eq!(
            told(&mut all, 1600),
            [says("n1 is silent, for 26 min"), None]
        );
        (all[0].how, all[0].since) = ("unwell".into(), 2000);
        assert_eq!(told(&mut all, 9000), [None, None]);
    }

    #[test]
    fn many_at_once_are_one_message_with_what_is_still_wrong() {
        let mut all = vec![
            known("a", "unwell", 0),
            known("b", "well", 0),
            known("c", "well", 0),
        ];
        told(&mut all, 0);
        told(&mut all, 600);
        all.extend((0..12).map(|n| known(&format!("n{n}"), "silent", 1000)));
        told(&mut all, 1000);
        let news = news(&mut all, 1600, &RULES);
        let event = news.unwell.unwrap();
        let text = event["text"].as_str().unwrap();
        assert!(
            text.starts_with("n0 is silent, for 10 min; n1 is silent"),
            "{text}"
        );
        assert!(text.ends_with("; and 2 more. Still wrong: a"), "{text}");
        let new = event["unwell"].as_array().unwrap().iter();
        assert_eq!(new.filter(|one| one["new"] == true).count(), 12);
    }

    #[test]
    fn one_nobody_wants_to_hear_of_any_more_isnt_called_well() {
        let mut one = [known("n1", "silent", 0)];
        told(&mut one, 0);
        assert!(told(&mut one, 600)[0].is_some());
        let rules = Rules {
            after: 600,
            tags: vec!["server".into()],
        };
        let news = news(&mut one, 630, &rules);
        assert_eq!((news.unwell, news.well), (None, None));
        assert_eq!(one[0].trouble, None);
    }

    #[test]
    fn a_clock_set_back_only_starts_the_time_over() {
        let mut one = [known("n1", "silent", 90_000)];
        told(&mut one, 90_000);
        assert_eq!(told(&mut one, 1000), [None, None]);
        assert!(told(&mut one, 1600)[0].is_some());
    }

    #[test]
    fn not_being_able_to_ask_is_told_with_what_is_still_wrong_and_anew_each_time() {
        let mut one = [known("n1", "silent", 0)];
        told(&mut one, 0);
        told(&mut one, 600);
        let event = unasked("no starmole", &one, 700);
        assert_eq!(
            event["text"],
            "the machines can't be asked: no starmole. Still wrong: n1"
        );
        assert_eq!(event["unwell"][0]["name"], "n1");
        assert_ne!(event, unasked("no starmole", &one, 9000));
    }

    #[test]
    fn what_a_machine_says_reaches_nobody_by_name_in_a_chat() {
        let mut one = [known("n1", "unwell", 0)];
        one[0].message = "@all <!channel> getty@tty1.service failed".into();
        told(&mut one, 0);
        let event = news(&mut one, 600, &RULES).unwell.unwrap();
        assert_eq!(
            event["text"],
            "n1 isn't well: @\u{200b}all ‹!channel› getty@\u{200b}tty1.service failed, for 10 min"
        );
        assert_eq!(event["unwell"][0]["message"], one[0].message);
    }

    #[test]
    fn when_nobody_answers_it_may_be_this_one() {
        let mut all = [
            known("a", "silent", 0),
            known("b", "silent", 0),
            known("me", "well", 0),
        ];
        told(&mut all, 0);
        let [text, _] = told(&mut all, 600);
        assert!(text.unwrap().ends_with("so it may be this one's network"));
    }

    #[test]
    fn one_that_never_answered_or_has_another_tag_isnt_told_of() {
        let mut phone = known("phone", "silent", 0);
        phone.seen = None;
        let mut server = known("server", "silent", 0);
        server.tags = vec!["server".into()];
        let mut lab = known("lab", "unwell", 0);
        lab.cluster = true;
        let mut all = [phone, known("laptop", "silent", 0), server, lab];
        let rules = Rules {
            after: 0,
            tags: vec!["server".into()],
        };
        let event = news(&mut all, 0, &rules).unwell.unwrap();
        let names = event["unwell"].as_array().unwrap().iter();
        assert_eq!(
            names.map(|one| &one["name"]).collect::<Vec<_>>(),
            ["server", "lab"]
        );
    }
}
