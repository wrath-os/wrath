//! The page: how the machines and clusters are, what runs where and what happened, for a browser
//! and as a block in the starmole console. systemd starts one of these for each connection, which
//! answers one request and ends. It only shows what's kept here, and starmole lets in only the
//! viewers, so it asks nobody who they are.

use std::io::{BufRead, Write};
use std::net::IpAddr;
use std::path::Path;

use serde_json::{Value, json};

use crate::changes::{Change, Known, lasted};
use crate::history::History;
use crate::{Now, stale};

/// Where the console asks whether a service is a block.
const MANIFEST: &str = "/.well-known/starmole/block";

/// The most of a request that's read.
const LONGEST_REQUEST: u64 = 64 << 10;

/// The most clusters on the card, and the longest text there: the console takes only so much.
const CARD_CLUSTERS: usize = 10;
const CARD_TEXT: usize = 180;

/// How many changes the front page has, and a machine's own.
const LATELY: u32 = 20;
const OF_ONE: u32 = 200;

/// The most machines a release names.
const NAMED: usize = 30;

/// What a machine or cluster can be and how that reads, the worst first.
const HOWS: [(&str, &str); 5] = [
    ("unwell", "not well"),
    ("silent", "silent"),
    ("unknown", "doesn't say"),
    ("waits", "waiting"),
    ("well", "well"),
];

const HTML: &str = "text/html; charset=utf-8";
const TEXT: &str = "text/plain; charset=utf-8";

/// What a request is answered with.
struct Answer {
    status: &'static str,
    kind: &'static str,
    body: String,
}

fn ok(kind: &'static str, body: impl Into<String>) -> Answer {
    Answer {
        status: "200 OK",
        kind,
        body: body.into(),
    }
}

fn no(status: &'static str, why: &str) -> Answer {
    Answer {
        status,
        kind: TEXT,
        body: format!("{why}\n"),
    }
}

/// Answers the request on `input`, by what `history` and `now` hold at `at`.
pub fn serve(
    input: impl BufRead,
    mut output: impl Write,
    history: &Path,
    now: &Path,
    at: i64,
) -> Result<(), String> {
    let Some(target) = target(input)? else {
        return Ok(());
    };
    let answer = match target {
        Ok(target) => answer(&target, history, now, at)?,
        Err(refused) => refused,
    };
    // What machines say of themselves is on the page, so nothing in the text of it may run.
    write!(
        output,
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'self'; base-uri 'none'; form-action 'none'\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{}",
        answer.status,
        answer.kind,
        answer.body.len(),
        answer.body
    )
    .and_then(|()| output.flush())
    .map_err(|e| format!("answering: {e}"))
}

/// What the request on `input` asks to see, `None` when there's no request.
fn target(input: impl BufRead) -> Result<Option<Result<String, Answer>>, String> {
    let mut input = input.take(LONGEST_REQUEST);
    let mut line = Vec::new();
    let mut read = |line: &mut Vec<u8>| {
        line.clear();
        let read = input.read_until(b'\n', line);
        read.map_err(|e| format!("reading a request: {e}"))
    };
    if read(&mut line)? == 0 {
        return Ok(None);
    }
    let asked = String::from_utf8_lossy(&line).into_owned();
    let mut from_here = true;
    while read(&mut line)? > 0 && !line.trim_ascii().is_empty() {
        let header = String::from_utf8_lossy(&line);
        if let Some((name, host)) = header.split_once(':')
            && name.eq_ignore_ascii_case("host")
        {
            from_here = is_here(host.trim());
        }
    }
    if !from_here {
        let why = "this page is only at localhost, as `starmole open` serves it";
        return Ok(Some(Err(no("403 Forbidden", why))));
    }
    let mut words = asked.split_whitespace();
    Ok(Some(match (words.next(), words.next()) {
        (Some("GET"), Some(target)) => Ok(target.to_owned()),
        (Some(_), Some(_)) => Err(no(
            "405 Method Not Allowed",
            "there's only something to see",
        )),
        _ => Err(no("400 Bad Request", "that isn't HTTP")),
    }))
}

/// Whether a browser asking `host` for the page has it from the console or from `starmole open` on
/// its own machine. A site can point a name of its own at that machine, to have the browser read
/// the page to it.
fn is_here(host: &str) -> bool {
    let port = |port: &str| port.bytes().all(|b| b.is_ascii_digit());
    let name = match host.rsplit_once(':') {
        Some((name, after)) if port(after) => name,
        _ => host,
    };
    let address = name.trim_start_matches('[').trim_end_matches(']');
    // The console asks for the card as `block`, and has each block at a name of its own.
    ["block", "localhost"].contains(&name)
        || name.ends_with(".localhost")
        || address
            .parse()
            .is_ok_and(|address: IpAddr| address.is_loopback())
}

fn answer(target: &str, history: &Path, now: &Path, at: i64) -> Result<Answer, String> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match path {
        "/page.css" => return Ok(ok("text/css", include_str!("page.css"))),
        "/page.js" => return Ok(ok("text/javascript", include_str!("page.js"))),
        _ => {}
    }
    let now = Now::read(now)?;
    if path == MANIFEST {
        return Ok(ok(
            "application/json",
            manifest(now.as_ref(), at).to_string(),
        ));
    }
    let asked = Query::parse(query);
    let (title, body) = if path == "/" {
        ("Fleet", front(now.as_ref(), &asked, history, at))
    } else {
        let found = now.as_ref().and_then(|now| Some((named(path, now)?, now)));
        let Some((known, now)) = found else {
            return Ok(no("404 Not Found", "there's nothing here by that name"));
        };
        (known.name.as_str(), of_one(known, now, history, at))
    };
    // The page asks for itself again, without the frame around it.
    if asked.part {
        return Ok(ok(HTML, body));
    }
    Ok(ok(
        HTML,
        format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <title>{}</title><link rel=\"stylesheet\" href=\"/page.css\"></head>\
             <body><main>{body}</main><script src=\"/page.js\"></script></body></html>",
            escape(title)
        ),
    ))
}

/// The machine or cluster whose page is at `path`.
fn named<'a>(path: &str, now: &'a Now) -> Option<&'a Known> {
    let (cluster, name) = match path.strip_prefix("/cluster/") {
        Some(name) => (true, name),
        None => (false, path.strip_prefix("/machine/")?),
    };
    let name = decoded(name);
    let mut known = now.known.iter();
    known.find(|known| known.cluster == cluster && known.name == name)
}

/// What of the machines is asked for.
#[derive(Default)]
struct Query {
    how: Option<String>,
    tag: Option<String>,
    part: bool,
}

impl Query {
    fn parse(query: &str) -> Self {
        let mut parsed = Self::default();
        for pair in query.split('&') {
            match pair.split_once('=').unwrap_or((pair, "")) {
                ("how", how) => parsed.how = Some(decoded(how)),
                ("tag", tag) => parsed.tag = Some(decoded(tag)),
                ("part", _) => parsed.part = true,
                _ => {}
            }
        }
        parsed
    }

    fn shows(&self, known: &Known) -> bool {
        self.how.as_ref().is_none_or(|how| known.how == *how)
            && self.tag.as_ref().is_none_or(|tag| known.tags.contains(tag))
    }
}

/// A link to the front page that shows only machines that are `how` and have `tag`.
fn link(how: Option<&str>, tag: Option<&str>) -> String {
    let asked = [("how", how), ("tag", tag)];
    let asked = asked.iter().filter_map(|(key, value)| {
        let value = encoded((*value)?);
        Some(format!("{key}={value}"))
    });
    match asked.collect::<Vec<_>>().join("&").as_str() {
        "" => "/".into(),
        asked => format!("/?{asked}"),
    }
}

/// `how` as people read it, and its place among the others.
fn read_as(how: &str) -> (usize, &'static str) {
    let place = |how| HOWS.iter().position(|(known, _)| *known == how);
    // One this version doesn't know is one that doesn't say.
    let place = place(how).or_else(|| place("unknown")).unwrap_or(0);
    (place, HOWS[place].1)
}

/// How many of `known` are each of [`HOWS`], without those none are.
fn counted(known: &[&Known]) -> Vec<(&'static str, &'static str, usize)> {
    let count = |place| {
        let is = known.iter().filter(|known| read_as(&known.how).0 == place);
        is.count()
    };
    HOWS.iter()
        .enumerate()
        .map(|(place, (how, reads))| (*how, *reads, count(place)))
        .filter(|(_, _, count)| *count > 0)
        .collect()
}

/// `known` as machines and clusters, each with the worst first.
fn sorted(known: &[Known]) -> (Vec<&Known>, Vec<&Known>) {
    let mut all: Vec<&Known> = known.iter().collect();
    all.sort_by(|a, b| {
        let place = |known: &Known| read_as(&known.how).0;
        (place(a), &a.name).cmp(&(place(b), &b.name))
    });
    all.into_iter().partition(|known| !known.cluster)
}

/// The card in the console.
fn manifest(now: Option<&Now>, at: i64) -> Value {
    let short = |text: &str| text.chars().take(CARD_TEXT).collect::<String>();
    let chip = |kind: &str, status: &str, message: &str| {
        let (kind, message) = (short(kind), short(message));
        json!({ "type": kind, "status": status, "message": message })
    };
    let state = |well| if well { "True" } else { "False" };
    let mut chips = Vec::new();
    let mut numbers = Vec::new();
    match now {
        None => chips.push(chip("Healthy", "Unknown", "nobody has been asked yet")),
        Some(now) => {
            let (machines, clusters) = sorted(&now.known);
            let counted = counted(&machines);
            let bad = |how: &str| ["unwell", "silent"].contains(&how);
            chips.push(match stale(now, at) {
                Some(why) => chip("Healthy", "Unknown", &why),
                None => chip(
                    "Healthy",
                    state(!counted.iter().any(|(how, ..)| bad(how))),
                    &summary(&machines),
                ),
            });
            for cluster in clusters.iter().take(CARD_CLUSTERS) {
                let status = match cluster.how.as_str() {
                    "silent" => "Unknown",
                    how => state(how == "well"),
                };
                chips.push(chip(&cluster.name, status, &cluster.message));
            }
            for (how, reads, count) in counted {
                let link = link(Some(how), None);
                numbers.push(json!({ "label": reads, "value": count, "link": link }));
            }
        }
    }
    json!({ "title": "Fleet", "status": chips, "numbers": numbers, "ui": "/" })
}

/// `7 machines: 1 not well, 1 waiting, 5 well`.
fn summary(machines: &[&Known]) -> String {
    let counts = counted(machines);
    let counts = counts
        .iter()
        .map(|(_, reads, count)| format!("{count} {reads}"));
    match (machines.len(), counts.collect::<Vec<_>>().join(", ")) {
        (0, _) => "no machines yet".into(),
        (1, counts) => format!("1 machine: {counts}"),
        (n, counts) => format!("{n} machines: {counts}"),
    }
}

/// The page of all of them.
fn front(now: Option<&Now>, asked: &Query, history: &Path, at: i64) -> String {
    let Some(now) = now else {
        return "<h1>Fleet</h1><p>Nobody has asked the machines since this one started. It's done \
                every so often, so they're here soon.</p>"
            .into();
    };
    let (machines, clusters) = sorted(&now.known);
    let mut page = format!(
        "<h1>Fleet</h1>{}<p>{}</p>",
        warning(now, at),
        escape(&summary(&machines))
    );
    page += &filters(&machines, asked);
    let shown: Vec<&Known> = machines
        .iter()
        .copied()
        .filter(|known| asked.shows(known))
        .collect();
    page += &table(&shown, at);
    if !clusters.is_empty() {
        page += "<h2>Clusters</h2><table>";
        for cluster in clusters {
            page += &format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"dim tight\">{}</td></tr>",
                name(cluster),
                pill(&cluster.how),
                escape(&cluster.message),
                lasted(at - cluster.since),
            );
        }
        page += "</table>";
    }
    page += &releases(&machines);
    page + "<h2>Lately</h2>" + &happened(history, None, LATELY)
}

/// The page of a machine or a cluster.
fn of_one(known: &Known, now: &Now, history: &Path, at: i64) -> String {
    let mut rows = vec![("Since", format!("{} ago", lasted(at - known.since)))];
    let mut row = |label, value: String| {
        if !value.is_empty() {
            rows.push((label, value));
        }
    };
    if let Some(seen) = known.seen.filter(|_| known.how == "silent") {
        row("Last answered", format!("{} ago", lasted(at - seen)));
    }
    let runs = if known.how == "silent" { "Ran" } else { "Runs" };
    row(runs, escape(known.runs()));
    row("Role", escape(known.role()));
    row("Tags", tags(known));
    let mut table: String = rows
        .iter()
        .map(|(label, value)| format!("<tr><th>{label}</th><td>{value}</td></tr>"))
        .collect();
    if !known.nodes.is_empty() {
        let (machines, _) = sorted(&now.known);
        let known = machines.iter().filter(|m| known.nodes.contains(&m.name));
        let nodes = known.map(|m| format!("{} {}", name(m), pill(&m.how)));
        let nodes = nodes.collect::<Vec<_>>().join("<br>");
        table += &format!("<tr><th>Machines</th><td>{nodes}</td></tr>");
    }
    format!(
        "<p><a href=\"/\">Fleet</a></p><h1>{}{}</h1>{}<p>{} {}</p><table>{table}</table>\
         <h2>What happened</h2>{}",
        if known.cluster { "cluster " } else { "" },
        escape(&known.name),
        warning(now, at),
        pill(&known.how),
        escape(known.why()),
        happened(history, Some(known), OF_ONE)
    )
}

/// That what's shown is old, when it is.
fn warning(now: &Now, at: i64) -> String {
    stale(now, at).map_or_else(String::new, |why| {
        format!("<p class=\"warning\" role=\"alert\">{}</p>", escape(&why))
    })
}

/// The links that show only some of the machines.
fn filters(machines: &[&Known], asked: &Query) -> String {
    let (how, tag) = (asked.how.as_deref(), asked.tag.as_deref());
    let one = |label: &str, to: String, on: bool| {
        let on = if on { " aria-current=\"true\"" } else { "" };
        format!("<a href=\"{}\"{on}>{}</a>", escape(&to), escape(label))
    };
    let mut links = vec![one("all", link(None, tag), how.is_none())];
    for (is, reads, count) in counted(machines) {
        let to = link(Some(is), tag);
        links.push(one(&format!("{reads} {count}"), to, how == Some(is)));
    }
    let mut filters = format!("<nav aria-label=\"How they are\">{}</nav>", links.join(""));
    let mut tags: Vec<&String> = machines.iter().flat_map(|known| &known.tags).collect();
    tags.sort();
    tags.dedup();
    if !tags.is_empty() {
        let mut links = vec![one("any tag", link(how, None), tag.is_none())];
        links.extend(tags.iter().map(|is| {
            let on = tag == Some(is.as_str());
            one(is, link(how, Some(is)), on)
        }));
        filters += &format!("<nav aria-label=\"Tags\">{}</nav>", links.join(""));
    }
    filters
}

fn table(machines: &[&Known], at: i64) -> String {
    if machines.is_empty() {
        return "<p class=\"dim\">None are.</p>".into();
    }
    let roles = machines.iter().any(|known| known.role.is_some());
    let tagged = machines.iter().any(|known| !known.tags.is_empty());
    let mut table = "<table><thead><tr><th>Machine</th>".to_owned();
    if roles {
        table += "<th>Role</th>";
    }
    if tagged {
        table += "<th>Tags</th>";
    }
    table += "<th>Runs</th><th>How it is</th><th>For</th></tr></thead><tbody>";
    for known in machines {
        let tight = |text: &str| format!("<span class=\"tight\">{text}</span>");
        let mut cells = vec![name(known)];
        if roles {
            cells.push(escape(known.role()));
        }
        if tagged {
            cells.push(tags(known));
        }
        cells.push(tight(&escape(known.runs())));
        cells.push(format!("{} {}", pill(&known.how), escape(known.why())));
        cells.push(tight(&lasted(at - known.since)));
        table += &format!("<tr><td>{}</td></tr>", cells.join("</td><td>"));
    }
    table + "</tbody></table>"
}

/// What runs on which machines, the newest release first.
fn releases(machines: &[&Known]) -> String {
    let mut runs: Vec<&str> = machines.iter().map(|known| known.runs()).collect();
    runs.retain(|runs| !runs.is_empty());
    // `release 12` before `release 9`, and what came with no release after both.
    runs.sort_by_key(|runs| {
        let (what, number) = runs.split_once(' ').unwrap_or((runs, ""));
        let number: u64 = number.parse().unwrap_or(0);
        std::cmp::Reverse((what == "release", number, *runs))
    });
    runs.dedup();
    if runs.is_empty() {
        return String::new();
    }
    let mut table = "<h2>What runs</h2><table>".to_owned();
    for runs in runs {
        let on: Vec<&&Known> = machines.iter().filter(|m| m.runs() == runs).collect();
        let named = on.iter().take(NAMED).map(|known| {
            if known.how == "well" {
                name(known)
            } else {
                format!("{} ({})", name(known), read_as(&known.how).1)
            }
        });
        let mut named = named.collect::<Vec<_>>().join(", ");
        if on.len() > NAMED {
            named += &format!(" and {} more", on.len() - NAMED);
        }
        table += &format!(
            "<tr><td class=\"tight\">{}</td><td class=\"dim tight\">{} of {}</td>\
             <td>{named}</td></tr>",
            escape(runs),
            on.len(),
            machines.len()
        );
    }
    table + "</table>"
}

/// The `last` things that happened, to `whose` when one is given, the newest first.
fn happened(history: &Path, whose: Option<&Known>, last: u32) -> String {
    let changes = History::read(history)
        .and_then(|history| history.changes(whose.map(|whose| whose.name.as_str()), last));
    let changes = match changes {
        Ok(changes) => changes,
        Err(why) => return format!("<p>{}</p>", escape(&why)),
    };
    // A cluster may be called what a machine is.
    let theirs = |change: &&Change| whose.is_none_or(|whose| whose.cluster == change.cluster);
    let row = |change: &Change| {
        let whose = match whose {
            Some(_) => String::new(),
            None => format!("<td>{}</td>", linked(change.cluster, &change.name)),
        };
        format!(
            "<tr><td class=\"dim\"><time>{}</time></td>{whose}<td>{}</td></tr>",
            escape(&change.when),
            escape(&change.said())
        )
    };
    let rows: String = changes.iter().rev().filter(theirs).map(row).collect();
    if rows.is_empty() {
        return "<p class=\"dim\">Nothing yet.</p>".into();
    }
    format!("<table>{rows}</table>")
}

fn name(known: &Known) -> String {
    linked(known.cluster, &known.name)
}

fn linked(cluster: bool, name: &str) -> String {
    let (at, said) = if cluster {
        ("cluster", format!("cluster {name}"))
    } else {
        ("machine", name.to_owned())
    };
    format!("<a href=\"/{at}/{}\">{}</a>", encoded(name), escape(&said))
}

fn tags(known: &Known) -> String {
    let tag = |tag: &String| format!("<a href=\"{}\">{}</a>", link(None, Some(tag)), escape(tag));
    known.tags.iter().map(tag).collect::<Vec<_>>().join(", ")
}

fn pill(how: &str) -> String {
    let (place, reads) = read_as(how);
    format!("<span class=\"how {}\">{reads}</span>", HOWS[place].0)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `text` as it goes in an address.
fn encoded(text: &str) -> String {
    let byte = |b: u8| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => char::from(b).to_string(),
        b => format!("%{b:02X}"),
    };
    text.bytes().map(byte).collect()
}

/// What [`encoded`] made `text` of.
fn decoded(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        rest = after;
        let digit = |at: usize| after.get(at).and_then(|b| char::from(*b).to_digit(16));
        match (first, digit(0), digit(1)) {
            (b'%', Some(high), Some(low)) => {
                bytes.push(u8::try_from(high * 16 + low).unwrap_or_default());
                rest = &after[2..];
            }
            _ => bytes.push(*first),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, how: &str, message: &str, runs: &str, tags: &[&str]) -> Known {
        Known {
            name: name.into(),
            how: how.into(),
            message: message.into(),
            runs: Some(runs.into()),
            tags: tags.iter().map(ToString::to_string).collect(),
            seen: Some(400),
            ..Known::default()
        }
    }

    fn change(name: &str, cluster: bool, what: &str) -> Change {
        Change {
            at: 100,
            when: String::new(),
            name: name.into(),
            cluster,
            what: what.into(),
            message: String::new(),
        }
    }

    /// The whole answer to `request`, from a watcher that knows a few machines.
    fn said(request: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let (db, now) = (dir.path().join("db"), dir.path().join("now"));
        let known = vec![
            machine("a1", "well", "", "release 9", &["gpu"]),
            machine(
                "b2",
                "unwell",
                "<script>x</script> failed",
                "release 10",
                &["gpu", "edge"],
            ),
            machine("c3", "silent", "silent, last seen 2m ago", "release 9", &[]),
            Known {
                name: "a1".into(),
                cluster: true,
                how: "well".into(),
                message: "1 of 1 control planes up, b2 leads".into(),
                nodes: vec!["b2".into()],
                ..Known::default()
            },
        ];
        let happened = [change("a1", false, "back"), change("a1", true, "unwell")];
        let mut history = History::open(&db).unwrap();
        history.keep(&known, &happened, false, 100).unwrap();
        let found = Now {
            at: 1000,
            known,
            ..Now::default()
        };
        found.write(&now).unwrap();
        let mut answer = Vec::new();
        serve(request.as_bytes(), &mut answer, &db, &now, 1000).unwrap();
        String::from_utf8(answer).unwrap()
    }

    fn page(path: &str) -> String {
        let said = said(&format!(
            "GET {path} HTTP/1.1\r\nHost: localhost:8000\r\n\r\n"
        ));
        assert!(said.starts_with("HTTP/1.1 200 OK\r\n"), "{said}");
        said
    }

    /// Where each of `parts` is in `page`, all of which are.
    fn in_order(page: &str, parts: &[&str]) {
        let places: Vec<usize> = parts
            .iter()
            .map(|part| {
                page.find(part)
                    .unwrap_or_else(|| panic!("no {part} in {page}"))
            })
            .collect();
        assert!(places.is_sorted(), "{places:?} in {page}");
    }

    #[test]
    fn the_worst_comes_first_and_the_newest_release() {
        let page = page("/");
        assert!(
            page.contains("3 machines: 1 not well, 1 silent, 1 well"),
            "{page}"
        );
        in_order(
            &page,
            &[
                "\"/machine/b2\">",
                "\"/machine/c3\">",
                "\"/machine/a1\">",
                "<h2>Clusters",
            ],
        );
        let runs = page.split("<h2>What runs</h2>").nth(1).unwrap();
        in_order(
            runs,
            &[
                "release 10",
                "b2</a> (not well)",
                "release 9",
                "c3</a> (silent)",
            ],
        );
    }

    #[test]
    fn what_a_machine_says_is_only_text() {
        for path in ["/", "/machine/b2"] {
            let page = page(path);
            assert!(page.contains("&lt;script&gt;x"), "{page}");
            assert!(!page.contains("<script>x"), "{page}");
        }
    }

    #[test]
    fn only_those_asked_for_are_in_the_table() {
        let machines = |path: &str| {
            let page = page(path);
            let table = page.split("<tbody>").nth(1).unwrap_or_default();
            let table = table.split("</tbody>").next().unwrap_or_default();
            ["a1", "b2", "c3"].map(|name| table.contains(&format!("/machine/{name}\"")))
        };
        assert_eq!(machines("/"), [true, true, true]);
        assert_eq!(machines("/?tag=gpu"), [true, true, false]);
        assert_eq!(machines("/?tag=gpu&how=well"), [true, false, false]);
        assert!(page("/?how=waits").contains("None are."));
    }

    #[test]
    fn a_machine_has_what_happened_to_it_and_not_to_a_cluster_of_that_name() {
        let machine = page("/machine/a1");
        assert!(machine.contains("answers again"), "{machine}");
        assert!(!machine.contains("not well"), "{machine}");
        let cluster = page("/cluster/a1");
        assert!(cluster.contains("<h1>cluster a1</h1>"), "{cluster}");
        assert!(!cluster.contains("answers again"), "{cluster}");
        assert!(cluster.contains("\"/machine/b2\""), "{cluster}");
        let silent = page("/machine/c3");
        assert!(
            silent.contains("<th>Last answered</th><td>10 min ago"),
            "{silent}"
        );
    }

    #[test]
    fn the_page_asks_for_itself_again_without_the_frame() {
        let part = page("/?how=silent&part");
        assert!(part.contains("\r\n\r\n<h1>Fleet</h1>"), "{part}");
        assert!(!part.contains("<html"), "{part}");
    }

    #[test]
    fn the_console_gets_a_card() {
        let said = page(MANIFEST);
        let card: Value = serde_json::from_str(said.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(card["ui"], "/");
        assert_eq!(card["status"][0]["status"], "False");
        assert_eq!(card["status"][1]["type"], "a1");
        assert_eq!(
            card["numbers"][0],
            json!({ "label": "not well", "value": 1, "link": "/?how=unwell" })
        );
        let unasked = manifest(None, 0);
        assert_eq!(unasked["status"][0]["status"], "Unknown");
        // One that stopped asking doesn't know that all is well.
        let old = Now::default();
        assert_eq!(manifest(Some(&old), 9999)["status"][0]["status"], "Unknown");
    }

    #[test]
    fn there_is_only_something_to_see() {
        let status = |request: &str| said(request).lines().next().unwrap_or_default().to_owned();
        assert_eq!(
            status("POST / HTTP/1.1\r\n\r\n"),
            "HTTP/1.1 405 Method Not Allowed"
        );
        assert_eq!(
            status("GET /machine/x HTTP/1.1\r\n\r\n"),
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(
            status("GET /etc/passwd HTTP/1.1\r\n\r\n"),
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(status("hello\r\n\r\n"), "HTTP/1.1 400 Bad Request");
        assert_eq!(status(""), "");
    }

    #[test]
    fn a_site_cant_read_the_page_through_a_name_of_its_own() {
        for host in [
            "block",
            "b0a1.localhost:7070",
            "127.0.0.1:8000",
            "[::1]:8000",
            "localhost",
        ] {
            assert!(is_here(host), "{host}");
        }
        for host in [
            "evil.example:8000",
            "localhost.evil.example",
            "10.0.0.1",
            "",
        ] {
            assert!(!is_here(host), "{host}");
        }
        let said = said("GET / HTTP/1.1\r\nhost: evil.example\r\n\r\n");
        assert!(said.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{said}");
        assert!(!said.contains("machines"), "{said}");
    }

    #[test]
    fn a_name_comes_back_from_an_address_as_it_was() {
        for name in ["n1.lab", "a b/c?&%2F", "å"] {
            assert_eq!(decoded(&encoded(name)), name);
        }
        assert_eq!(decoded("100%"), "100%");
    }
}
