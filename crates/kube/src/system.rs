//! The machine around the node: its name, the programs commands call, and systemd.

use std::process::Command;

/// This machine's name, as Kubernetes knows its node.
pub fn hostname() -> Result<String, String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map_err(|e| format!("this machine's name: {e}"))?;
    Ok(name.trim().to_lowercase())
}

/// What `program` prints, or why it failed, by the last line it wrote to its errors.
pub fn output(program: &str, args: &[&str]) -> Result<String, String> {
    let ran = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if ran.status.success() {
        return Ok(String::from_utf8_lossy(&ran.stdout).into_owned());
    }
    let errors = String::from_utf8_lossy(&ran.stderr);
    let why = errors.lines().last().unwrap_or("it failed");
    Err(format!("{program}: {why}"))
}

/// Starts `unit` again if it runs, without waiting for it.
pub fn restart(unit: &str) -> Result<(), String> {
    output("systemctl", &["--no-block", "try-restart", unit]).map(drop)
}
