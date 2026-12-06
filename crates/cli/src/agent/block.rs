//! The agent's block front: what the machine runs, as a page for the starmole console. starmole
//! opens a stream for each viewer and says which machine is looking, as for the starmole front.
//! Then requests come as HTTP, and each page is what that machine may see through the agent's
//! own `[agent] allow`. It only reads.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;

use serde_json::{Value, json};

use super::{Agent, Caller, read_config};

/// Where the console asks whether a service is a block.
const MANIFEST: &str = "/.well-known/starmole/block";

/// The most request headers read, so a caller can't keep the agent reading.
const MAX_HEADERS: usize = 64;

/// Serves pages on `input` and `output` until the caller closes the stream. The machine is at
/// `root`, `/` but in tests.
pub fn serve(root: &Path, mut input: impl BufRead, mut output: impl Write) -> Result<(), String> {
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|e| format!("reading who calls: {e}"))?;
    let caller = Caller::from_identity(line.trim_end())?;
    let (rules, building) = read_config(root)?;
    let agent = Agent {
        root: root.to_owned(),
        caller,
        rules,
        building,
    };
    while let Some((method, path)) = request(&mut input)? {
        let (status, kind, body) = agent.page(&method, &path);
        respond(&mut output, status, kind, &body).map_err(|e| format!("answering: {e}"))?;
    }
    Ok(())
}

/// The next request's method and path, its headers read and any body skipped, or `None` when
/// the stream ended.
fn request(input: &mut impl BufRead) -> Result<Option<(String, String)>, String> {
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => return Ok(None),
            Ok(_) if line.trim().is_empty() => continue,
            Ok(_) => break,
            Err(e) => return Err(format!("reading a request: {e}")),
        }
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(format!("not an HTTP request: {}", line.trim_end()));
    };
    let path = target.split(['?', '#']).next().unwrap_or("/").to_owned();
    let method = method.to_owned();
    let mut length = 0;
    for _ in 0..MAX_HEADERS {
        line.clear();
        input
            .read_line(&mut line)
            .map_err(|e| format!("reading headers: {e}"))?;
        let header = line.trim_end();
        if header.is_empty() {
            io::copy(&mut Read::take(&mut *input, length), &mut io::sink())
                .map_err(|e| format!("reading a body: {e}"))?;
            return Ok(Some((method, path)));
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().map_err(|_| "a bad Content-Length")?;
        }
    }
    Err(format!("more than {MAX_HEADERS} headers"))
}

fn respond(output: &mut impl Write, status: &str, kind: &str, body: &str) -> io::Result<()> {
    write!(
        output,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\n\r\n{body}",
        body.len()
    )?;
    output.flush()
}

const HTML: &str = "text/html; charset=utf-8";

impl Agent {
    /// The status line, content type and body for a request.
    fn page(&self, method: &str, path: &str) -> (&'static str, &'static str, String) {
        if method != "GET" {
            return (
                "405 Method Not Allowed",
                "text/plain",
                "this block only reads".into(),
            );
        }
        match path {
            MANIFEST => ("200 OK", "application/json", self.manifest().to_string()),
            "/" => ("200 OK", HTML, framed(&self.overview())),
            "/now" => ("200 OK", HTML, self.now()),
            "/plan" => ("200 OK", HTML, self.plan()),
            _ => ("404 Not Found", "text/plain", "not found".into()),
        }
    }

    /// What `wrath ARGS --json` prints, when the caller may use `verb`.
    fn read_json(&self, verb: &str, args: &[&str]) -> Result<Value, String> {
        self.may(verb)?;
        self.wrath_json(args)
    }

    /// Whether the caller may use `verb`, said in the journal either way.
    fn may(&self, verb: &str) -> Result<(), String> {
        if !self.allows(verb) {
            self.log(verb, "refused");
            return Err(self.refusal(verb));
        }
        self.log(verb, "");
        Ok(())
    }

    /// What catching up with the configuration would change, as a piece of the page, for a
    /// caller allowed [`PLAN`].
    fn plan(&self) -> String {
        match self.may(PLAN).and_then(|()| self.catching_up()) {
            Ok(plan) => plan_html(&plan),
            Err(error) => format!("<p>{}</p>", escape(&error)),
        }
    }

    fn manifest(&self) -> Value {
        let (state, message) = match self.read_json("status", &["status"]) {
            Ok(status) => health(&status),
            Err(refused) => ("Unknown", refused),
        };
        json!({
            "title": "wrath",
            "status": [{ "type": "Healthy", "status": state, "message": message }],
            "ui": "/",
        })
    }

    /// The page: what runs now, which the page asks for again every so often, then what
    /// catching up would change, loaded after it for a caller allowed [`PLAN`].
    fn overview(&self) -> String {
        let catching_up = if self.allows(PLAN) {
            "<h2>Catching up</h2><div id=\"plan\"><p class=\"dim\">Working out what catching up \
             with the configuration would change...</p></div>"
        } else {
            ""
        };
        let may = self.allowed_verbs();
        format!(
            "<h1>wrath</h1><div id=\"now\">{}</div>{catching_up}\
             <p class=\"dim\">Through the agent, {} may: {}</p>{LIVE_SCRIPT}",
            self.now(),
            escape(&self.caller.describe()),
            escape(&may.join(", ")),
        )
    }

    /// What runs and the recent generations, as a piece of the page.
    fn now(&self) -> String {
        let status = match self.read_json("status", &["status"]) {
            Ok(status) => status,
            Err(refused) => return format!("<p>{}</p>", escape(&refused)),
        };
        let history = self.read_json("status", &["history"]).unwrap_or_default();
        let generations = history.as_array().map(Vec::as_slice).unwrap_or_default();
        let running = status["generation"]
            .as_u64()
            .and_then(|n| generations.iter().find(|g| g["number"].as_u64() == Some(n)));

        let mut rows = Vec::new();
        let mut row = |label: &str, value: String| {
            if !value.is_empty() {
                rows.push(format!(
                    "<tr><th>{label}</th><td>{}</td></tr>",
                    escape(&value)
                ));
            }
        };
        row("Built from", source(&status["from"]));
        if status["boots_next"] != status["generation"] {
            row("Boots next", generation(&status["boots_next"]));
        }
        row("Last upgrade", upgrade(&status["upgrade"], running));
        row("Being tried", fields(&status["trying_boot"]));
        row("Boot failed", fields(&status["boot_failed"]));

        let recent: String = generations
            .iter()
            .rev()
            .take(RECENT)
            .map(|g| {
                let current = if g["current"] == true {
                    " (current)"
                } else {
                    ""
                };
                format!(
                    "<tr><td>{}{current}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    g["number"],
                    escape(&day(g["created"].as_str().unwrap_or_default())),
                    escape(&short_rev(&g["from"])),
                    escape(g["changes"].as_str().unwrap_or_default()),
                )
            })
            .collect();
        let recent = if recent.is_empty() {
            String::new()
        } else {
            format!(
                "<h2>Generations</h2><table><tr><th>#</th><th>Made</th><th>From</th>\
                 <th>What changed</th></tr>{recent}</table>"
            )
        };
        format!(
            "<p>{}</p><table>{}</table>{recent}",
            escape(&health(&status).1),
            rows.join(""),
        )
    }
}

/// The verb for the page's Catching up section. `status` doesn't cover it: working out a plan
/// has the machine fetch and evaluate its configuration.
const PLAN: &str = "plan";

/// The most changes the page lists.
const PLAN_CHANGES: usize = 40;

/// Loads the plan, then asks again for what runs every 15 seconds and for the plan every
/// minute, which mostly comes from its cache. A piece the page doesn't have isn't asked for,
/// and a failed ask leaves the piece as it was.
const LIVE_SCRIPT: &str = "<script>
async function into(id) {
  const piece = document.getElementById(id);
  if (!piece) return;
  const response = await fetch(id, { cache: 'no-store' }).catch(() => null);
  if (response?.ok) piece.innerHTML = await response.text();
}
into('plan');
setInterval(() => into('now'), 15000);
setInterval(() => into('plan'), 60000);
</script>";

/// A plan as the page shows it: whether there's anything to catch up with, when it takes effect,
/// and each change.
fn plan_html(plan: &Value) -> String {
    let changes = plan["changes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if changes.is_empty() {
        return "<p>Up to date: nothing would change.</p>".into();
    }
    let tier = plan["tier"]
        .as_str()
        .map(|tier| format!(", taking full effect {}", tier_words(tier)))
        .unwrap_or_default();
    let rows: String = changes
        .iter()
        .take(PLAN_CHANGES)
        .map(|change| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape(change["section"].as_str().unwrap_or_default()),
                escape(change["kind"].as_str().unwrap_or_default()),
                escape(change["name"].as_str().unwrap_or_default()),
                escape(&super::strings(&change["details"]).join("; ")),
            )
        })
        .collect();
    let more = match changes.len().saturating_sub(PLAN_CHANGES) {
        0 => String::new(),
        rest => format!("<p class=\"dim\">and {rest} more</p>"),
    };
    let noun = if changes.len() == 1 {
        "change"
    } else {
        "changes"
    };
    format!(
        "<p>{} {noun}{tier}.</p><table>{rows}</table>{more}",
        changes.len()
    )
}

fn tier_words(tier: &str) -> &str {
    match tier {
        "live" => "right away",
        "next-login" => "at the next login",
        "soft-reboot" => "after a soft reboot",
        "reboot" => "after a reboot",
        other => other,
    }
}

/// How many generations the page lists.
const RECENT: usize = 8;

/// The length of a commit shown.
const REV: usize = 12;

/// Whether the machine is as it should be, and a sentence saying so.
fn health(status: &Value) -> (&'static str, String) {
    if !status["boot_failed"].is_null() {
        return ("False", "the last boot of a new generation failed".into());
    }
    match status["generation"].as_u64() {
        Some(number) if status["trying"] == true => ("True", format!("trying generation {number}")),
        Some(number) => ("True", format!("running generation {number}")),
        None => ("Unknown", "no wrath generation runs here".into()),
    }
}

fn generation(value: &Value) -> String {
    value
        .as_u64()
        .map_or_else(String::new, |number| format!("generation {number}"))
}

/// Where a generation was built from: `URL @ REV, DAY`, or the directory.
fn source(from: &Value) -> String {
    match (from["url"].as_str(), from["dir"].as_str()) {
        (Some(url), _) => {
            let mut text = url.to_owned();
            let rev = short_rev(from);
            if !rev.is_empty() {
                text += &format!(" @ {rev}");
            }
            if let Some(date) = from["date"].as_str() {
                text += &format!(", {date}");
            }
            text
        }
        (None, Some(dir)) => dir.to_owned(),
        (None, None) => String::new(),
    }
}

fn short_rev(from: &Value) -> String {
    let rev = from["rev"].as_str().unwrap_or_default();
    rev.get(..REV).unwrap_or(rev).to_owned()
}

/// `2026-12-05 23:01:23` as `2026-12-05 23:01`.
fn day(at: &str) -> String {
    at.get(..16).unwrap_or(at).to_owned()
}

/// How the last automatic upgrade went, and whether the running generation was applied by hand
/// since.
fn upgrade(outcome: &Value, running: Option<&Value>) -> String {
    let Some(at) = outcome["at"].as_str() else {
        return String::new();
    };
    let mut text = format!(
        "{}, {}: {}",
        day(at),
        outcome["kind"].as_str().unwrap_or_default(),
        outcome["message"].as_str().unwrap_or_default()
    );
    // Both are UTC as `YYYY-MM-DD HH:MM:SS`, so they compare as text.
    if running
        .and_then(|g| g["created"].as_str())
        .is_some_and(|made| made > at)
    {
        text += "; what runs was applied by hand since";
    }
    text
}

/// An object's fields as `key value` pairs, for a table cell; empty for null.
fn fields(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Object(map) => map
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| match v {
                Value::String(s) => format!("{k} {s}"),
                other => format!("{k} {other}"),
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `body` as a page that keeps to the console's frame contract: it says it's ready, takes the
/// theme and reports its height.
fn framed(body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style>\
         body{{margin:0;padding:20px;font:15px/1.5 system-ui,sans-serif;background:#FFFBF1;\
         color:#0F3D44}}body.dark{{background:#0F3D44;color:#F6EBD2}}\
         table{{border-collapse:collapse}}th,td{{text-align:left;padding:4px 16px 4px 0;\
         vertical-align:top}}th{{font-weight:600}}.dim{{opacity:.65}}</style></head><body>\
         <main>{body}</main>{FRAME_SCRIPT}</body></html>"
    )
}

const FRAME_SCRIPT: &str = "<script>
const shell = window.parent;
let origin = null;
function send(msg) { if (origin) shell.postMessage({ starmole: 1, ...msg }, origin); }
function size() { send({ type: 'size', height: document.documentElement.scrollHeight }); }
addEventListener('message', (e) => {
  if (e.source !== shell || !e.data || e.data.starmole !== 1) return;
  if (e.data.type === 'init') {
    origin = e.origin;
    document.body.classList.toggle('dark', e.data.context.theme === 'dark');
    size();
  } else if (e.data.type === 'theme' && e.origin === origin) {
    document.body.classList.toggle('dark', e.data.theme === 'dark');
  }
});
new ResizeObserver(size).observe(document.body);
shell.postMessage({ starmole: 1, type: 'ready' }, '*');
</script>";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::reads::PLAN_CACHE;

    fn ask(root: &Path, identity: &str, requests: &str) -> String {
        let input = format!("{identity}\n{requests}");
        let mut output = Vec::new();
        serve(root, input.as_bytes(), &mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    fn allowing(rules: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("etc/wrath")).unwrap();
        std::fs::write(
            root.path().join(super::super::ALLOW_FILE),
            format!("{{\"allow\": {rules}}}"),
        )
        .unwrap();
        root
    }

    const MAC: &str = r#"{"node":"ab12","name":"mac","tags":["admin"]}"#;

    #[test]
    fn a_caller_without_status_is_told_what_would_allow_it() {
        let root = allowing("[]");
        let answer = ask(root.path(), MAC, "GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert!(answer.contains("may not `status` here"), "{answer}");
        assert!(answer.contains("name:mac"), "{answer}");
    }

    #[test]
    fn requests_on_one_stream_each_get_an_answer_and_writes_are_refused() {
        let root = allowing("[]");
        let requests = "GET /nope HTTP/1.1\r\n\r\n\
                        POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc\
                        GET /.well-known/starmole/block HTTP/1.1\r\n\r\n";
        let answer = ask(root.path(), MAC, requests);
        let statuses: Vec<&str> = answer
            .split("HTTP/1.1 ")
            .skip(1)
            .filter_map(|response| response.lines().next())
            .collect();
        assert_eq!(
            statuses,
            ["404 Not Found", "405 Method Not Allowed", "200 OK"]
        );
        assert!(answer.contains("\"title\":\"wrath\""), "{answer}");
        assert!(answer.contains("\"status\":\"Unknown\""), "{answer}");
    }

    #[test]
    fn health_says_what_runs_and_when_a_boot_failed() {
        let running = json!({ "generation": 7, "trying": false, "boot_failed": null });
        assert_eq!(health(&running), ("True", "running generation 7".into()));
        let trying = json!({ "generation": 8, "trying": true, "boot_failed": null });
        assert_eq!(health(&trying), ("True", "trying generation 8".into()));
        let failed = json!({ "generation": 7, "boot_failed": { "generation": 8 } });
        assert_eq!(health(&failed).0, "False");
        assert_eq!(health(&json!({})).0, "Unknown");
    }

    #[test]
    fn where_a_generation_came_from_reads_as_url_commit_and_day() {
        let from = json!({
            "url": "github:alice/machines//vega",
            "rev": "604264138232ca295f7a7a94e02ea59457d3f89f",
            "date": "2026-12-06",
        });
        assert_eq!(
            source(&from),
            "github:alice/machines//vega @ 604264138232, 2026-12-06"
        );
        assert_eq!(source(&json!({ "dir": "/etc/wrath" })), "/etc/wrath");
        assert_eq!(source(&Value::Null), "");
    }

    #[test]
    fn the_last_upgrade_says_when_what_runs_was_applied_by_hand_since() {
        let outcome = json!({
            "at": "2026-12-05 23:01:23",
            "kind": "done",
            "message": "up to date",
        });
        let later = json!({ "created": "2026-12-06 20:10:00" });
        let earlier = json!({ "created": "2026-12-05 23:00:00" });
        assert_eq!(
            upgrade(&outcome, Some(&later)),
            "2026-12-05 23:01, done: up to date; what runs was applied by hand since"
        );
        assert_eq!(
            upgrade(&outcome, Some(&earlier)),
            "2026-12-05 23:01, done: up to date"
        );
        assert_eq!(
            upgrade(&outcome, None),
            "2026-12-05 23:01, done: up to date"
        );
        assert_eq!(upgrade(&Value::Null, Some(&later)), "");
    }

    #[test]
    fn a_plan_says_whether_anything_would_change_and_when_it_takes_effect() {
        assert_eq!(
            plan_html(&json!({ "changes": [] })),
            "<p>Up to date: nothing would change.</p>"
        );
        let one = plan_html(&json!({
            "tier": "reboot",
            "changes": [{
                "section": "packages",
                "kind": "changed",
                "name": "linux",
                "details": ["6.18.1 -> 6.18.2"],
            }],
        }));
        assert!(
            one.starts_with("<p>1 change, taking full effect after a reboot.</p>"),
            "{one}"
        );
        assert!(
            one.contains("<td>linux</td><td>6.18.1 -&gt; 6.18.2</td>"),
            "{one}"
        );
        let change = json!({ "section": "files", "kind": "added", "name": "/etc/x" });
        let many = plan_html(&json!({ "changes": vec![change; PLAN_CHANGES + 3] }));
        assert!(many.starts_with("<p>43 changes.</p>"), "{many}");
        assert!(many.ends_with("<p class=\"dim\">and 3 more</p>"), "{many}");
    }

    #[test]
    fn what_runs_comes_as_a_piece_of_the_page_and_the_page_asks_for_it_again() {
        let root = allowing("[]");
        let page = ask(root.path(), MAC, "GET / HTTP/1.1\r\n\r\n");
        assert!(page.contains("<div id=\"now\">"), "{page}");
        assert!(page.contains("into('now')"), "{page}");
        let piece = ask(root.path(), MAC, "GET /now HTTP/1.1\r\n\r\n");
        assert!(piece.starts_with("HTTP/1.1 200 OK"), "{piece}");
        assert!(piece.contains("may not `status` here"), "{piece}");
        assert!(!piece.contains("<html>"), "{piece}");
    }

    #[test]
    fn status_alone_doesnt_have_the_machine_work_out_a_plan() {
        let root = allowing(r#"[{ "from": "tag:admin", "verbs": ["status"] }]"#);
        let answer = ask(root.path(), MAC, "GET /plan HTTP/1.1\r\n\r\n");
        assert!(answer.contains("may not `plan` here"), "{answer}");
        assert!(!root.path().join(&PLAN_CACHE[1..]).exists());
        let page = ask(root.path(), MAC, "GET / HTTP/1.1\r\n\r\n");
        assert!(!page.contains("Catching up"), "{page}");
        assert!(page.contains("may: status</p>"), "{page}");

        let root = allowing(r#"[{ "from": "tag:admin", "verbs": ["status", "plan"] }]"#);
        let page = ask(root.path(), MAC, "GET / HTTP/1.1\r\n\r\n");
        assert!(page.contains("<div id=\"plan\">"), "{page}");
        assert!(page.contains("may: status, plan</p>"), "{page}");
    }

    #[test]
    fn a_caller_without_an_identity_line_gets_nothing() {
        let root = allowing("[]");
        let mut output = Vec::new();
        assert!(
            serve(
                root.path(),
                "GET / HTTP/1.1\r\n\r\n".as_bytes(),
                &mut output
            )
            .is_err()
        );
        assert!(output.is_empty());
    }
}
