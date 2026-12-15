//! The machine around the node: its name, the programs commands call, and systemd.

use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

/// This machine's name, as Kubernetes knows its node.
pub fn hostname() -> Result<String, String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map_err(|e| format!("this machine's name: {e}"))?;
    Ok(name.trim().to_lowercase())
}

/// The text of the file at `path`, or why it can't be read.
pub fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// What `program` prints, or why it failed, by the last line it wrote to its errors.
pub fn output(program: &str, args: &[&str]) -> Result<String, String> {
    run(Command::new(program).args(args), None)
}

/// What `program` prints when given `input`, or why it failed.
pub fn output_with(program: &str, args: &[&str], input: &[u8]) -> Result<String, String> {
    run(Command::new(program).args(args), Some(input))
}

/// What `command` prints, given `input` if there's any, or why it failed: the last line it wrote
/// to its errors.
pub fn run(command: &mut Command, input: Option<&[u8]>) -> Result<String, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(input)
            .map_err(|e| format!("{program}: {e}"))?;
    }
    let ran = child
        .wait_with_output()
        .map_err(|e| format!("{program}: {e}"))?;
    if ran.status.success() {
        return Ok(String::from_utf8_lossy(&ran.stdout).into_owned());
    }
    let errors = String::from_utf8_lossy(&ran.stderr);
    let why = errors.lines().rfind(|line| !line.trim().is_empty());
    Err(why.unwrap_or("it failed").to_owned())
}

/// Starts `unit` again if it runs, without waiting for it.
pub fn restart(unit: &str) -> Result<(), String> {
    output("systemctl", &["--no-block", "try-restart", unit]).map(drop)
}

/// `systemctl VERB UNITS`, waiting for it.
pub fn systemctl(verb: &str, units: &[&str]) -> Result<(), String> {
    let args: Vec<&str> = [verb].into_iter().chain(units.iter().copied()).collect();
    output("systemctl", &args).map(drop)
}

/// Whether `unit` is active now.
pub fn active(unit: &str) -> bool {
    output("systemctl", &["-q", "is-active", unit]).is_ok()
}

/// Whether `unit` failed.
pub fn failed(unit: &str) -> bool {
    output("systemctl", &["-q", "is-failed", unit]).is_ok()
}

/// Now, as the cluster writes times down, to the second.
pub fn now_text() -> String {
    let now = time::OffsetDateTime::now_utc();
    let now = now.replace_nanosecond(0).unwrap_or(now);
    now.format(&time::format_description::well_known::Rfc3339)
        .expect("a time formats")
}

/// Runs `attempt` until it works, a second apart, `tries` times at most.
pub fn retry<T, E>(tries: u32, mut attempt: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let mut left = tries;
    loop {
        match attempt() {
            Ok(done) => return Ok(done),
            Err(why) if left <= 1 => return Err(why),
            Err(_) => left -= 1,
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Removes `path`, a file or a directory with all in it, if it's there.
pub fn remove(path: &Path) -> Result<(), String> {
    let gone = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    gone.map_err(|e| format!("{}: {e}", path.display()))
}

/// The first address this machine has in one of `networks`, trying for `seconds`.
pub fn address_in(networks: &[String], seconds: u32) -> Result<String, String> {
    for tried in 1..=seconds {
        for network in networks {
            let args = [
                "-json", "-4", "address", "show", "to", network, "scope", "global",
            ];
            let links: serde_json::Value =
                serde_json::from_str(&output("ip", &args)?).unwrap_or_default();
            let first = links
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|link| link["addr_info"].as_array().into_iter().flatten())
                .find_map(|address| address["local"].as_str());
            if let Some(address) = first {
                return Ok(address.to_owned());
            }
        }
        if tried < seconds {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    Err(format!(
        "no address here is in `node_networks`: {}",
        networks.join(", ")
    ))
}

/// Who runs this, as the agent says, or root.
pub fn caller() -> String {
    std::env::var("WRATH_CALLER")
        .ok()
        .filter(|who| !who.is_empty())
        .unwrap_or("root".into())
}

/// Now in UTC, as `YYYY-MM-DD HH:MM`, and the seconds and the time zone after it if `seconds`.
pub fn readable(seconds: bool) -> String {
    let now = time::OffsetDateTime::now_utc();
    let day = format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    );
    match seconds {
        true => format!(
            "{day} {:02}:{:02}:{:02}",
            now.hour(),
            now.minute(),
            now.second()
        ),
        false => format!("{day} {:02}:{:02} UTC", now.hour(), now.minute()),
    }
}

/// Seconds since 1970.
pub fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The minor version in what says `1.NN` after anything but digits, such as `Kubernetes v1.37.4`.
pub fn minor(version: &str) -> Option<u32> {
    let rest = version
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .strip_prefix("1.")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}
