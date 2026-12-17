//! Running the programs wrath uses, and saying why one failed.

use std::io;
use std::process::Command;

/// What `command` prints, or why it failed: `what`, then what it wrote to its errors, or its
/// exit status when it wrote nothing.
pub fn output(command: &mut Command, what: &str) -> Result<Vec<u8>, String> {
    let output = command.output().map_err(|e| {
        let program = command.get_program().to_string_lossy();
        match e.kind() {
            io::ErrorKind::NotFound => format!("{what}: it needs `{program}`, which isn't on PATH"),
            _ => format!("{what}: cannot run {program}: {e}"),
        }
    })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    match errors.trim() {
        "" => Err(format!("{what} ({})", output.status)),
        said => Err(format!("{what}: {said}")),
    }
}

/// Runs `command`, or says why it failed, as [`output`] does.
pub fn run(command: &mut Command, what: &str) -> Result<(), String> {
    output(command, what).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_says_what_the_program_wrote_or_how_it_ended() {
        let said = output(Command::new("sh").args(["-c", "echo no >&2; exit 3"]), "it");
        assert_eq!(said, Err("it: no".to_owned()));
        let silent = output(Command::new("sh").args(["-c", "exit 3"]), "it");
        assert_eq!(silent, Err("it (exit status: 3)".to_owned()));
        assert_eq!(
            output(Command::new("sh").args(["-c", "echo yes"]), "it"),
            Ok(b"yes\n".to_vec())
        );
    }

    #[test]
    fn a_program_that_isnt_there_is_named() {
        let error = run(&mut Command::new("wrath-not-a-program"), "making it").unwrap_err();
        assert_eq!(
            error,
            "making it: it needs `wrath-not-a-program`, which isn't on PATH"
        );
    }
}
