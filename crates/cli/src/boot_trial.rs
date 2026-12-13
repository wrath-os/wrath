//! A generation tried at the next boot. `wrath try --boot` makes it a generation with a boot
//! entry, without making it current, and asks the boot loader to start it once. `wrath keep`
//! makes it current once it runs; otherwise the boot after starts the current one again.

use std::fs;
use std::path::Path;

use wrath_build::whole;

use crate::switching::Generation;

/// Where the machine keeps the number of the generation tried at a boot.
const MARKER: &str = "wrath/system/trying-boot";

/// The boot loader's entry for its next boot only, while it's still to be used.
const ONESHOT: &str =
    "sys/firmware/efi/efivars/LoaderEntryOneShot-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

#[derive(Debug, PartialEq, Eq)]
pub enum Trial {
    /// It boots at the next boot.
    Waiting(u32),
    /// It runs, and `wrath keep` makes it current.
    Running(u32),
    /// The boot it had is over and it isn't what runs: it didn't come up, or another entry was
    /// chosen in the boot menu.
    Over(u32),
}

impl Trial {
    pub fn to_json(&self) -> serde_json::Value {
        let (generation, state) = match self {
            Self::Waiting(n) => (n, "waiting"),
            Self::Running(n) => (n, "running"),
            Self::Over(n) => (n, "over"),
        };
        serde_json::json!({"generation": generation, "state": state})
    }
}

impl std::fmt::Display for Trial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Waiting(n) => write!(
                f,
                "generation {n} boots once at the next boot, as a try; `wrath keep` makes it \
                 current once it runs"
            ),
            Self::Running(n) => write!(
                f,
                "generation {n} runs as a try; `wrath keep` makes it current, or the next boot \
                 starts the current generation again"
            ),
            Self::Over(n) => write!(
                f,
                "generation {n} was tried at a boot and isn't what runs: it didn't come up, or \
                 another was chosen; `wrath try --boot` tries it again"
            ),
        }
    }
}

/// The generation tried at a boot on the machine at `root`, if there is one.
pub fn tried(root: &Path) -> Option<u32> {
    fs::read_to_string(root.join(MARKER))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Where the try of a generation at a boot is, with the machine's `generations`.
pub fn state(root: &Path, generations: &[Generation]) -> Option<Trial> {
    let number = tried(root)?;
    let runs = generations.iter().any(|g| g.number == number && g.running);
    Some(if runs {
        Trial::Running(number)
    } else if root.join(ONESHOT).exists() {
        Trial::Waiting(number)
    } else {
        Trial::Over(number)
    })
}

/// Keeps that generation `number` is tried at a boot.
pub fn set(root: &Path, number: u32) -> Result<(), String> {
    let marker = root.join(MARKER);
    whole::write(&marker, format!("{number}\n")).map_err(|e| format!("{}: {e}", marker.display()))
}

/// Forgets a try at a boot, and tells the boot loader so when it hasn't had that boot yet.
pub fn forget(root: &Path) {
    if tried(root).is_none() {
        return;
    }
    if root.join(ONESHOT).exists() {
        let _ = std::process::Command::new("bootctl")
            .args(["set-oneshot", ""])
            .status();
    }
    let _ = fs::remove_file(root.join(MARKER));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generation(number: u32, current: bool, running: bool) -> Generation {
        Generation {
            number,
            created: String::new(),
            current,
            in_use: running,
            running,
            model_hash: None,
            from: None,
        }
    }

    fn machine(oneshot: bool) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("wrath/system")).unwrap();
        if oneshot {
            let efivars = root.path().join(ONESHOT);
            fs::create_dir_all(efivars.parent().unwrap()).unwrap();
            fs::write(efivars, "").unwrap();
        }
        root
    }

    #[test]
    fn a_tried_generation_waits_for_its_boot_runs_in_it_or_is_over_once_another_runs() {
        let before = [generation(4, true, true), generation(5, false, false)];
        let after = [generation(4, true, false), generation(5, false, true)];
        let root = machine(true);
        assert_eq!(state(root.path(), &before), None);
        set(root.path(), 5).unwrap();
        assert_eq!(state(root.path(), &before), Some(Trial::Waiting(5)));
        let root = machine(false);
        set(root.path(), 5).unwrap();
        assert_eq!(state(root.path(), &after), Some(Trial::Running(5)));
        assert_eq!(state(root.path(), &before), Some(Trial::Over(5)));
        forget(root.path());
        assert_eq!(tried(root.path()), None);
    }
}
