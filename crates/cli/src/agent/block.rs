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
            _ => ("404 Not Found", "text/plain", "not found".into()),
        }
    }

    /// What `status --json` says, when the caller may ask for it.
    fn status(&self) -> Result<Value, String> {
        if !self.allows("status") {
            self.log("status", "refused");
            return Err(self.refusal("status"));
        }
        self.log("status", "");
        let output = self
            .wrath()
            .args(["status", "--json"])
            .output()
            .map_err(|e| format!("running wrath status: {e}"))?;
        serde_json::from_slice(&output.stdout).map_err(|e| format!("wrath status said: {e}"))
    }

    fn manifest(&self) -> Value {
        let (state, message) = match self.status() {
            Ok(status) => health(&status),
            Err(refused) => ("Unknown", refused),
        };
        json!({
            "title": "wrath",
            "status": [{ "type": "Healthy", "status": state, "message": message }],
            "ui": "/",
        })
    }

    fn overview(&self) -> String {
        let status = match self.status() {
            Ok(status) => status,
            Err(refused) => return format!("<h1>wrath</h1><p>{}</p>", escape(&refused)),
        };
        let (_, summary) = health(&status);
        let mut rows = Vec::new();
        let mut row = |label: &str, value: String| {
            if !value.is_empty() {
                rows.push(format!(
                    "<tr><th>{label}</th><td>{}</td></tr>",
                    escape(&value)
                ));
            }
        };
        row("Running", generation(&status["generation"]));
        row("Boots next", generation(&status["boots_next"]));
        row("Built from", fields(&status["from"]));
        row("Last upgrade", fields(&status["upgrade"]));
        row("Being tried", fields(&status["trying_boot"]));
        row("Boot failed", fields(&status["boot_failed"]));
        format!(
            "<h1>wrath</h1><p>{}</p><table>{}</table>\
             <p class=\"dim\">Through the agent, {} may: {}</p>",
            escape(&summary),
            rows.join(""),
            escape(&self.caller.describe()),
            escape(&self.allowed_verbs().join(", ")),
        )
    }
}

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
