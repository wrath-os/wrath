//! One change to a machine at a time (0067): whatever changes what the machine runs holds
//! `/run/wrath/apply.lock` from before it plans until it's done, and another one stops at once,
//! saying who has it.

use std::fs;
use std::io::Write;
use std::path::Path;

use wrath_build::whole;

/// The lock, under `/run`, so a reboot drops it with everything that held it.
const LOCK: &str = "run/wrath/apply.lock";

/// Held until it's dropped, which the process ending does too.
pub(crate) struct Held(#[allow(dead_code)] fs::File);

/// Takes the lock on the machine at `root` for this command, or says who has it.
pub(crate) fn take(root: &Path) -> Result<Held, String> {
    let path = root.join(LOCK);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut file = whole::draft::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if file.try_lock().is_err() {
        return Err(busy(&fs::read_to_string(&path).unwrap_or_default()));
    }
    let _ = file
        .set_len(0)
        .and_then(|()| writeln!(file, "{}", holder()));
    Ok(Held(file))
}

/// Who's changing the machine at `root` now, when anyone is.
pub(crate) fn holder_now(root: &Path) -> Option<String> {
    let path = root.join(LOCK);
    let file = fs::File::open(&path).ok()?;
    if file.try_lock_shared().is_ok() {
        return None;
    }
    let held_by = fs::read_to_string(&path).unwrap_or_default();
    Some(named(&held_by))
}

/// What a command that finds the lock taken says.
fn busy(held_by: &str) -> String {
    format!(
        "{} is changing this machine\nhelp: stop it, or wait for it to finish, then run this \
         again",
        named(held_by)
    )
}

fn named(held_by: &str) -> String {
    match held_by.trim() {
        "" => "another wrath".to_owned(),
        held_by => held_by.to_owned(),
    }
}

/// This command, as the lock names who holds it: `john: wrath apply --watch (pid 4182)`.
fn holder() -> String {
    let who = std::env::var(crate::switching::CALLER)
        .or_else(|_| std::env::var("SUDO_USER"))
        .unwrap_or_else(|_| "root".into());
    let args: Vec<String> = std::env::args().skip(1).collect();
    format!(
        "{who}: wrath {} (pid {})",
        args.join(" "),
        std::process::id()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_change_stops_at_once_naming_the_first() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(holder_now(root.path()), None);
        let held = take(root.path()).unwrap();
        let named = holder_now(root.path()).unwrap();
        assert!(
            named.ends_with(&format!("(pid {})", std::process::id())),
            "{named}"
        );
        let refused = take(root.path()).err().unwrap();
        assert!(refused.starts_with(&named), "{refused}");
        assert!(
            refused.contains("is changing this machine\nhelp: stop it"),
            "{refused}"
        );
        drop(held);
        // A child another test forks meanwhile holds the lock until it execs.
        let free = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            take(root.path()).is_ok()
        });
        assert!(free);
    }

    #[test]
    fn a_holder_that_said_nothing_is_another_wrath() {
        assert!(busy("\n").starts_with("another wrath is changing"));
    }
}
