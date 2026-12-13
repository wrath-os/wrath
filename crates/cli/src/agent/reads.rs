//! What the agent reads for diagnosing a machine: what catching up would change, the kernel log,
//! units, and a bundle of all of it with the journal of the last few boots.

use std::collections::BTreeMap;
use std::fs;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use wrath_build::whole;

use super::{Agent, Out, unit_name};

/// Where the last plan is kept, and for how long it's used.
pub(super) const PLAN_CACHE: &str = "/run/wrath/console-plan.json";
const PLAN_FOR: Duration = Duration::from_secs(10 * 60);

/// The boots a bundle has the journal of, the running one first.
const BUNDLE_BOOTS: [i64; 3] = [0, -1, -2];
/// The most journal lines a bundle has of each boot.
const BUNDLE_LINES: u32 = 2000;

impl Agent {
    /// What `wrath ARGS --json` prints with the running system's wrath.
    pub(super) fn wrath_json(&self, args: &[&str]) -> Result<Value, String> {
        let shown = format!("wrath {}", args.join(" "));
        let output = self
            .wrath()
            .args(args)
            .arg("--json")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("running {shown}: {e}"))?;
        serde_json::from_slice(&output.stdout).map_err(|e| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            match stderr.trim().lines().last() {
                Some(said) => format!("{shown}: {said}"),
                None => format!("{shown} said: {e}"),
            }
        })
    }

    /// What catching up with the configuration would change, as `plan --json` says. Working it
    /// out fetches and evaluates the configuration, so an answer is kept for a while, as long as
    /// the machine still runs what it was planned against.
    pub(super) fn catching_up(&self) -> Result<Value, String> {
        let cached = self.path(PLAN_CACHE);
        let fresh = fs::metadata(&cached)
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < PLAN_FOR));
        let kept = fresh
            .then(|| fs::read(&cached).ok())
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let status = self.wrath_json(&["status"])?;
        if let Some(kept) = kept.filter(|kept| kept["against"] == status["running"]) {
            return Ok(kept);
        }
        let plan = self.wrath_json(&["plan"])?;
        // Only a cache: failing to keep it makes the next answer slower.
        if let Some(dir) = cached.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = whole::write(&cached, plan.to_string());
        Ok(plan)
    }

    /// The kinds of status modules' services keep that the caller may read.
    pub(super) fn kinds(&self) -> BTreeMap<String, Value> {
        let mut kinds = crate::kinds::said(&self.root);
        kinds.retain(|kind, _| self.allows(&format!("get:{kind}")));
        kinds
    }

    /// The kernel log of a boot, the running one unless the request says `boot`, its last
    /// `lines`.
    pub(super) fn dmesg(&self, request: &Value) -> Command {
        let mut command = self.systemd("journalctl");
        command.args(["--no-pager", "--output=short-iso", "--dmesg"]);
        command.arg(format!("--boot={}", request["boot"].as_i64().unwrap_or(0)));
        command.arg(format!(
            "--lines={}",
            request["lines"].as_u64().unwrap_or(500)
        ));
        command
    }

    /// Every unit as data, as `systemctl list-units --output=json` lists them, or with `unit`,
    /// that unit's status and its last lines. A unit that failed is an answer, so it ends with 0.
    pub(super) fn units(&self, request: &Value, out: &Out) -> Result<i32, String> {
        let Some(unit) = request["unit"].as_str() else {
            out.data(self.unit_list(&["--all"])?);
            return Ok(0);
        };
        let mut command = self.systemd("systemctl");
        command
            .args(["status", "--no-pager", "--full"])
            .arg(format!(
                "--lines={}",
                request["lines"].as_u64().unwrap_or(50)
            ))
            .arg("--")
            .arg(unit_name(unit)?);
        Ok(match out.run(&mut command) {
            127 => 127,
            _ => 0,
        })
    }

    /// The units `systemctl list-units` lists with `args`, as data.
    pub(super) fn unit_list(&self, args: &[&str]) -> Result<Value, String> {
        let mut command = self.systemd("systemctl");
        command
            .args(["list-units", "--no-pager", "--output=json"])
            .args(args);
        serde_json::from_str(&self.printed(&mut command)?)
            .map_err(|e| format!("systemctl list-units said: {e}"))
    }

    /// What `command` prints on stdout.
    fn printed(&self, command: &mut Command) -> Result<String, String> {
        let program = command.get_program().to_string_lossy().into_owned();
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Everything the reads say, in one: facts, status, what catching up would change, the
    /// generations, the units that failed, and the journal and kernel log of the last few boots.
    /// Each part that can't be read says why instead.
    pub(super) fn bundle(&self) -> Value {
        let or_why = |read: Result<Value, String>| read.unwrap_or_else(|e| json!({ "error": e }));
        let journal = |boot: i64, kernel: bool| {
            let mut command = self.systemd("journalctl");
            command
                .args(["--no-pager", "--output=short-iso"])
                .arg(format!("--boot={boot}"))
                .arg(format!("--lines={BUNDLE_LINES}"));
            if kernel {
                command.arg("--dmesg");
            }
            self.printed(&mut command).unwrap_or_else(|e| e)
        };
        let boots: Vec<Value> = BUNDLE_BOOTS
            .iter()
            .map(|&boot| {
                json!({ "boot": boot, "journal": journal(boot, false), "kernel": journal(boot, true) })
            })
            .collect();
        json!({
            "format": crate::generations::JSON_FORMAT,
            "facts": self.facts(),
            "status": or_why(self.wrath_json(&["status"])),
            "plan": or_why(self.catching_up()),
            "history": or_why(self.wrath_json(&["history"])),
            "kinds": self.kinds(),
            "failed": or_why(self.unit_list(&["--failed"])),
            "boots": boots,
        })
    }
}
