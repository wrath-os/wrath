//! The agent's block front: what the machine runs, as a page for the starmole console. starmole
//! opens a stream for each viewer and says which machine is looking, as for the starmole front.
//! Then requests come as HTTP, and each page is what that machine may see through the agent's
//! own `[agent] allow`. Its buttons send the agent's own requests to `/do`, which answers them as
//! any other front does, with the agent's lines as the response.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::kinds::short;

use super::{Agent, Caller, LINE_MAX, Out, operation, read_config, read_line_capped};

/// Where the console asks whether a service is a block.
const MANIFEST: &str = "/.well-known/starmole/block";

/// The most request headers read, so a caller can't keep the agent reading.
const MAX_HEADERS: usize = 64;

/// The longest body read: a request for `/do` is short.
const MAX_BODY: u64 = 4096;

/// The most kinds of status shown on the card, since the console takes only so many.
const MAX_KINDS: usize = 8;

/// What the page has buttons for and what it reads as it comes, and all `/do` takes.
const CONTROLS: &[&str] = &["follow", "rollback", "reboot", "logs"];

/// The header the page sends with what it asks for. Another site's page can't send it without the
/// browser asking first, which gets a refusal, so it can't press the buttons for a viewer.
const OURS: &str = "x-wrath";

/// Serves pages on `input` and `output` until the caller closes the stream. The machine is at
/// `root`, `/` but in tests.
pub fn serve(
    root: &Path,
    mut input: impl BufRead,
    mut output: impl Write + Send + 'static,
) -> Result<(), String> {
    let mut line = String::new();
    read_line_capped(&mut input, &mut line, LINE_MAX)
        .map_err(|e| format!("reading who calls: {e}"))?;
    let caller = Caller::from_identity(line.trim_end())?;
    let (rules, building) = read_config(root)?;
    let agent = Agent {
        root: root.to_owned(),
        caller,
        rules,
        building,
    };
    while let Some(request) = request(&mut input)? {
        let (status, kind, body) = match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/do") => match asked(&request) {
                // Its lines come until it ends, and the stream with it.
                Ok(asked) => return agent.act(&asked, output),
                Err((status, why)) => (status, "text/plain", why.into()),
            },
            ("GET", path) => agent.page(path),
            _ => (
                "405 Method Not Allowed",
                "text/plain",
                "only `/do` takes anything but `GET`".into(),
            ),
        };
        respond(&mut output, status, kind, &body).map_err(|e| format!("answering: {e}"))?;
    }
    Ok(())
}

/// An HTTP request, as much of it as the page needs.
#[derive(Default)]
struct Request {
    method: String,
    path: String,
    /// Whether it has the header only the page sends.
    ours: bool,
    body: Vec<u8>,
}

/// What a request to `/do` asks the agent for, or the status and reason that refuse it.
fn asked(request: &Request) -> Result<Value, (&'static str, &'static str)> {
    if !request.ours {
        return Err(("403 Forbidden", "this only comes from the page itself"));
    }
    serde_json::from_slice::<Value>(&request.body)
        .ok()
        .filter(|asked| CONTROLS.iter().any(|verb| asked["verb"] == *verb))
        .ok_or(("400 Bad Request", "the page doesn't do that"))
}

/// The next request, or `None` when the stream ended.
fn request(input: &mut impl BufRead) -> Result<Option<Request>, String> {
    let mut line = String::new();
    loop {
        line.clear();
        match read_line_capped(input, &mut line, LINE_MAX) {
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
    let mut request = Request {
        method: method.to_owned(),
        path: target.split(['?', '#']).next().unwrap_or("/").to_owned(),
        ..Request::default()
    };
    let mut length = 0;
    for _ in 0..MAX_HEADERS {
        line.clear();
        read_line_capped(input, &mut line, LINE_MAX)
            .map_err(|e| format!("reading headers: {e}"))?;
        let header = line.trim_end();
        if header.is_empty() {
            if length > MAX_BODY {
                return Err(format!("a body longer than {MAX_BODY} bytes"));
            }
            input
                .take(length)
                .read_to_end(&mut request.body)
                .map_err(|e| format!("reading a body: {e}"))?;
            return Ok(Some(request));
        }
        let (name, value) = header.split_once(':').unwrap_or((header, ""));
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().map_err(|_| "a bad Content-Length")?;
        }
        request.ours |= name.eq_ignore_ascii_case(OURS);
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
    /// Answers what a button asked for, as any front would, with the agent's lines as the body.
    /// They're closed by the end of the stream, since nobody knows yet how many there are.
    fn act(&self, asked: &Value, mut output: impl Write + Send + 'static) -> Result<(), String> {
        output
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                  Cache-Control: no-store\r\nConnection: close\r\n\r\n",
            )
            .map_err(|e| format!("answering: {e}"))?;
        let mut out = Out::new(output);
        let (exit, error) = self.answer(asked, &mut io::empty(), &mut out);
        out.done(exit, error);
        Ok(())
    }

    /// The status line, content type and body for a path.
    fn page(&self, path: &str) -> (&'static str, &'static str, String) {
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
        let status = self.read_json("status", &["status"]);
        let (state, message) = match &status {
            Ok(status) => health(status),
            Err(refused) => ("Unknown", refused.clone()),
        };
        let mut chips = vec![json!({ "type": "Healthy", "status": state, "message": message })];
        // Whether it keeps up with the configuration it follows, as its last upgrade went.
        let upgrade = status
            .map(|mut status| status["upgrade"].take())
            .unwrap_or_default();
        if let Some(kind) = upgrade["kind"].as_str() {
            let state = if kind == "done" { "True" } else { "False" };
            let message = short(upgrade["message"].as_str().unwrap_or_default());
            chips.push(json!({ "type": "Current", "status": state, "message": message }));
        }
        if let Some(failed) = self.failed_units() {
            let (state, message) = if failed.is_empty() {
                ("True", "none failed".into())
            } else {
                ("False", short(&format!("failed: {}", failed.join(", "))))
            };
            chips.push(json!({ "type": "Services", "status": state, "message": message }));
        }
        for (kind, said) in self.kinds().into_iter().take(MAX_KINDS) {
            let state = match said["healthy"].as_bool() {
                Some(true) => "True",
                Some(false) => "False",
                None => "Unknown",
            };
            chips.push(json!({ "type": kind, "status": state, "message": said["message"] }));
        }
        json!({ "title": "wrath", "status": chips, "ui": "/" })
    }

    /// The units that failed, for a caller allowed `units`, when systemd says.
    fn failed_units(&self) -> Option<Vec<String>> {
        if !self.allows("units") {
            return None;
        }
        let listed = self.unit_list(&["--failed"]).ok()?;
        let units = listed.as_array()?.iter();
        Some(
            units
                .filter_map(|unit| unit["unit"].as_str().map(str::to_owned))
                .collect(),
        )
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
        format!(
            "<h1>wrath</h1><div id=\"now\">{}</div>{catching_up}\
             <p>{} {}</p><pre id=\"log\" hidden></pre>{}\
             <p class=\"dim\">Through the agent, {} may: {}</p>",
            self.now(),
            self.button("Catch up now", &json!({ "verb": "follow" })),
            self.button("Reboot", &json!({ "verb": "reboot" })),
            self.log_form(),
            escape(&self.caller.describe()),
            escape(&self.allowed_verbs().join(", ")),
        )
    }

    /// Where a caller allowed `logs` picks a unit and a boot to read the journal of. One allowed
    /// `units` too gets the machine's services to pick from.
    fn log_form(&self) -> String {
        if !self.allows("logs") {
            return String::new();
        }
        let listed = if self.allows("units") {
            self.unit_list(&["--all", "--type=service"])
                .unwrap_or_default()
        } else {
            Value::Null
        };
        let units: String = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|unit| unit["unit"].as_str())
            .map(|unit| format!("<option value=\"{}\">", escape(unit)))
            .collect();
        format!(
            "<h2>Logs</h2><form id=\"logs\">\
             <input name=\"unit\" list=\"units\" placeholder=\"every unit\" aria-label=\"Unit\" \
             autocapitalize=\"off\" autocomplete=\"off\" spellcheck=\"false\">\
             <datalist id=\"units\">{units}</datalist> \
             <select name=\"boot\" aria-label=\"Boot\"><option value=\"0\">this boot</option>\
             <option value=\"-1\">the boot before</option></select> <button>Show</button></form>\
             <pre id=\"journal\" hidden></pre>"
        )
    }

    /// A button that asks the agent for `request`, for a caller who may.
    fn button(&self, label: &str, request: &Value) -> String {
        if !self.allows(request["verb"].as_str().unwrap_or_default()) {
            return String::new();
        }
        let request = escape(&request.to_string());
        format!("<button data-ask=\"{request}\">{label}</button>")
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
        for op in operation::under_way(&self.root) {
            let text = |key: &str| op[key].as_str().unwrap_or_default().to_owned();
            let since = day(&text("started"));
            row(
                "Under way",
                format!("{}, by {}, since {since}", text("verb"), text("caller")),
            );
        }
        row("Last upgrade", upgrade(&status["upgrade"], running));
        row("Failed", self.failed_units().unwrap_or_default().join(", "));
        for (kind, said) in self.kinds() {
            row(
                &escape(&kind),
                said["message"].as_str().unwrap_or_default().to_owned(),
            );
        }
        row("Being tried", fields(&status["trying_boot"]));
        row("Boot failed", fields(&status["boot_failed"]));

        let recent: String = generations
            .iter()
            .rev()
            .take(RECENT)
            .map(|g| {
                let (current, switch) = if g["current"] == true {
                    (" (current)", String::new())
                } else {
                    let request = json!({ "verb": "rollback", "generation": g["number"] });
                    ("", self.button("Switch to it", &request))
                };
                format!(
                    "<tr><td>{}{current}</td><td>{}</td><td>{}</td><td>{}</td>\
                     <td>{switch}</td></tr>",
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
    format!(
        "<p>{}{tier}.</p><table>{rows}</table>{more}",
        crate::counted(changes.len(), "change")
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

/// What keeps the page current, sends what its buttons ask for, and keeps to the console's frame
/// contract.
const SCRIPT: &str = include_str!("block.js");

/// `body` as the page.
fn framed(body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style>\
         body{{margin:0;padding:20px;font:15px/1.5 system-ui,sans-serif;background:#FFFBF1;\
         color:#0F3D44}}body.dark{{background:#0F3D44;color:#F6EBD2}}\
         table{{border-collapse:collapse}}th,td{{text-align:left;padding:4px 16px 4px 0;\
         vertical-align:top}}th{{font-weight:600}}.dim{{opacity:.65}}\
         button,input,select{{font:inherit;color:inherit;background:none;border:1px solid;\
         border-radius:4px;padding:1px 10px}}option{{color:#0F3D44}}button{{cursor:pointer}}\
         button:disabled{{opacity:.5;cursor:default}}\
         pre{{max-height:24em;overflow:auto;white-space:pre-wrap}}</style></head><body>\
         <main>{body}</main><script>{SCRIPT}</script></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::reads::PLAN_CACHE;
    use crate::agent::tests::{allow, machine};
    use std::io::Seek;

    /// What `serve` says to `input`, and how it ended.
    fn served(root: &Path, input: &str) -> (Result<(), String>, String) {
        let mut output = tempfile::tempfile().unwrap();
        let ended = serve(root, input.as_bytes(), output.try_clone().unwrap());
        let mut said = String::new();
        output.rewind().unwrap();
        output.read_to_string(&mut said).unwrap();
        (ended, said)
    }

    fn ask(root: &Path, identity: &str, requests: &str) -> String {
        let (ended, said) = served(root, &format!("{identity}\n{requests}"));
        ended.unwrap();
        said
    }

    /// Presses a button, as the page does.
    fn press(root: &Path, request: &Value) -> String {
        let body = request.to_string();
        let length = body.len();
        let post =
            format!("POST /do HTTP/1.1\r\nX-Wrath: 1\r\nContent-Length: {length}\r\n\r\n{body}");
        ask(root, MAC, &post)
    }

    fn allowing(rules: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        allow(root.path(), serde_json::from_str(rules).unwrap());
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
    fn the_console_says_which_services_failed_to_a_viewer_who_may_see_units() {
        let root = machine();
        let chips = |verbs: Value| {
            allow(root.path(), json!([{ "from": "name:mac", "verbs": verbs }]));
            ask(
                root.path(),
                MAC,
                &format!("GET {MANIFEST} HTTP/1.1\r\n\r\n"),
            )
        };
        let said = chips(json!(["status", "units"]));
        assert!(
            said.contains("\"message\":\"failed: broken.service\""),
            "{said}"
        );
        let said = chips(json!(["status"]));
        assert!(!said.contains("broken.service"), "{said}");
    }

    #[test]
    fn what_a_modules_service_says_is_shown_to_a_viewer_who_may_read_that_kind() {
        let root = machine();
        for (kind, healthy) in [("kubernetes", "true"), ("disks", "false")] {
            let dir = root.path().join("run/wrath/status").join(kind);
            std::fs::create_dir_all(&dir).unwrap();
            let status = format!("{{\"healthy\": {healthy}, \"message\": \"{kind} <here>\"}}");
            std::fs::write(dir.join("status.json"), status).unwrap();
        }
        let verbs = json!(["status", "get:kubernetes"]);
        allow(root.path(), json!([{ "from": "name:mac", "verbs": verbs }]));
        let said = ask(
            root.path(),
            MAC,
            &format!("GET {MANIFEST} HTTP/1.1\r\n\r\n"),
        );
        assert!(said.contains("\"type\":\"kubernetes\""), "{said}");
        assert!(!said.contains("disks"), "{said}");
    }

    #[test]
    fn a_button_does_what_its_viewer_may_and_shows_what_the_agent_says() {
        let root = machine();
        allow(
            root.path(),
            json!([{ "from": "name:mac", "verbs": ["status", "follow"] }]),
        );
        let page = ask(root.path(), MAC, "GET / HTTP/1.1\r\n\r\n");
        assert!(page.contains("Catch up now</button>"), "{page}");
        assert!(!page.contains("Reboot</button>"), "{page}");

        let request = json!({ "verb": "follow", "id": "op1" });
        let said = press(root.path(), &request);
        assert!(said.contains("apply --automatic\"}"), "{said}");
        assert!(said.contains("\"verb\":\"follow\""), "{said}");
        assert!(said.ends_with("{\"exit\":3}\n"), "{said}");
        // Asked again, as after a lost stream, it follows the one there is.
        press(root.path(), &request);
        let runs = std::fs::read_to_string(root.path().join("systemd-run.log")).unwrap();
        assert_eq!(runs.matches("--unit=").count(), 1, "{runs}");

        let said = press(root.path(), &json!({ "verb": "rollback", "generation": 1 }));
        assert!(said.contains("may not `rollback` here"), "{said}");
        assert!(said.ends_with("\"exit\":1}\n"), "{said}");
    }

    #[test]
    fn a_viewer_who_may_reads_a_units_logs() {
        let root = machine();
        let page = |verbs: Value| {
            allow(root.path(), json!([{ "from": "name:mac", "verbs": verbs }]));
            ask(root.path(), MAC, "GET / HTTP/1.1\r\n\r\n")
        };
        let request = json!({ "verb": "logs", "unit": "broken.service", "boot": -1 });
        assert!(!page(json!(["status"])).contains("<form"));
        let said = press(root.path(), &request);
        assert!(said.contains("may not `logs` here"), "{said}");

        let said = page(json!(["status", "logs"]));
        assert!(said.contains("<form id=\"logs\">"), "{said}");
        assert!(!said.contains("broken.service"), "{said}");
        let said = page(json!(["status", "logs", "units"]));
        assert!(said.contains("<option value=\"broken.service\">"), "{said}");
        // What the pretend `journalctl` has for the last thing it's asked.
        std::fs::write(root.path().join("journal---lines=200"), "it broke\n").unwrap();
        let said = press(root.path(), &request);
        assert!(said.contains("{\"out\":\"it broke\"}"), "{said}");
        assert!(said.ends_with("{\"exit\":0}\n"), "{said}");
    }

    #[test]
    fn only_the_page_asks_and_only_for_what_it_has_buttons_for() {
        let root = machine();
        allow(root.path(), json!([{ "from": "name:mac", "verbs": ["*"] }]));
        let said = press(
            root.path(),
            &json!({ "verb": "apply", "system": "x", "how": "now" }),
        );
        assert!(said.starts_with("HTTP/1.1 400 "), "{said}");
        let another = "POST /do HTTP/1.1\r\nContent-Length: 17\r\n\r\n{\"verb\":\"reboot\"}";
        let said = ask(root.path(), MAC, another);
        assert!(said.starts_with("HTTP/1.1 403 "), "{said}");
        assert!(!root.path().join("systemd-run.log").exists());

        let long = "POST /do HTTP/1.1\r\nContent-Length: 5000\r\n\r\n";
        let (ended, _) = served(root.path(), &format!("{MAC}\n{long}"));
        assert_eq!(ended.unwrap_err(), "a body longer than 4096 bytes");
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
        let (ended, said) = served(root.path(), "GET / HTTP/1.1\r\n\r\n");
        assert!(ended.is_err());
        assert!(said.is_empty());
    }
}
