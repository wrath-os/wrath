//! A home of one's own: which configuration a command picks for someone who isn't root, and
//! the verbs on its generations.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Home {
    dir: tempfile::TempDir,
    root: tempfile::TempDir,
}

impl Home {
    /// A home whose `home.toml` is `text`, and a root of its own, so its store is too.
    fn new(text: &str) -> Self {
        let home = Home {
            dir: tempfile::tempdir().unwrap(),
            root: tempfile::tempdir().unwrap(),
        };
        home.write(text);
        home
    }

    fn write(&self, text: &str) {
        let config = self.dir.path().join(".config/wrath");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("home.toml"), text).unwrap();
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn wrath(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wrath"))
            .arg("--offline")
            .arg("--root")
            .arg(self.root.path())
            .args(args)
            .current_dir(self.path())
            .env("HOME", self.path())
            .env("USER", "tester")
            .env("WRATH_GRAPES", grapes())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> (String, String) {
        let output = self.wrath(args);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?}: {stderr}");
        (String::from_utf8(output.stdout).unwrap(), stderr)
    }
}

fn grapes() -> PathBuf {
    std::env::var_os("WRATH_GRAPES").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../grapes"),
        PathBuf::from,
    )
}

const GREETING: &str = "[files.\"~/.config/greeting\"]\ntext = \"hi\\n\"\n";

#[test]
fn someone_other_than_root_acts_on_their_home_and_says_so() {
    if rustix::process::getuid().is_root() {
        return;
    }
    let home = Home::new(GREETING);
    let (out, err) = home.ok(&["plan"]);
    assert!(err.starts_with("home "), "{err}");
    assert!(out.contains("+ ~/.config/greeting (tier: live)"), "{out}");
    let (_, err) = home.ok(&["--home", "plan"]);
    assert!(err.starts_with("home "), "{err}");
    let output = home.wrath(&["--system", "plan"]);
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(!err.starts_with("home "), "{err}");
}

#[test]
fn without_a_home_home_says_how_to_start_one() {
    let home = Home::new(GREETING);
    std::fs::remove_file(home.path().join(".config/wrath/home.toml")).unwrap();
    let output = home.wrath(&["--home", "plan"]);
    assert!(!output.status.success());
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(
        err.contains("`~/.config/wrath/home.toml` starts one"),
        "{err}"
    );
}

#[test]
fn a_home_applies_rolls_back_and_keeps_its_history() {
    let home = Home::new(GREETING);
    let greeting = home.path().join(".config/greeting");
    let (out, _) = home.ok(&["--home", "status"]);
    assert!(out.contains("no home generation yet"), "{out}");

    let (out, _) = home.ok(&["--home", "apply", "-y"]);
    assert!(out.contains("home generation 1 is current"), "{out}");
    assert_eq!(std::fs::read_to_string(&greeting).unwrap(), "hi\n");
    let (out, _) = home.ok(&["--home", "apply", "-y"]);
    assert!(out.contains("nothing to change"), "{out}");

    home.write("[files.\"~/.config/other\"]\ntext = \"x\"\n");
    let (out, _) = home.ok(&["--home", "apply", "-y"]);
    assert!(out.contains("- ~/.config/greeting (tier: live)"), "{out}");
    assert!(!greeting.exists());

    let (out, _) = home.ok(&["--home", "history"]);
    assert!(out.contains("     1  packages: none; 1 files"), "{out}");
    assert!(out.contains("*    2  "), "{out}");

    let (out, _) = home.ok(&["--home", "rollback"]);
    assert!(out.contains("home generation 1 is current"), "{out}");
    assert_eq!(std::fs::read_to_string(&greeting).unwrap(), "hi\n");
    assert!(!home.path().join(".config/other").exists());
    let (out, _) = home.ok(&["--home", "status"]);
    assert!(out.contains("home generation 1 is current"), "{out}");

    let output = home.wrath(&["--home", "rollback"]);
    assert!(!output.status.success());
    let output = home.wrath(&["--home", "try", "-y"]);
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("a home switches with `wrath apply`"), "{err}");
}

#[test]
fn a_private_files_text_is_in_the_home_and_not_in_the_model_anyone_can_read() {
    let home = Home::new("[files.\"~/.netrc\"]\ntext = \"password s3cret\\n\"\nmode = 0o600\n");
    home.ok(&["--home", "apply", "-y"]);
    let netrc = std::fs::read_to_string(home.path().join(".netrc")).unwrap();
    assert_eq!(netrc, "password s3cret\n");
    let model = home
        .path()
        .join(".local/state/wrath/home/current/model.json");
    let model = std::fs::read_to_string(model).unwrap();
    assert!(!model.contains("s3cret"), "{model}");
    let (out, _) = home.ok(&["--home", "apply", "-y"]);
    assert!(out.contains("nothing to change"), "{out}");
}

#[test]
fn a_home_given_with_c_is_a_home_too() {
    let home = Home::new(GREETING);
    let config = home.path().join(".config/wrath");
    let (_, err) = home.ok(&["-C", config.to_str().unwrap(), "check"]);
    assert!(err.starts_with("home "), "{err}");
}

#[test]
fn add_and_remove_change_the_homes_own_packages() {
    let home = Home::new("packages = [\"jq\"]\n");
    let (out, _) = home.ok(&["--home", "add", "gnu-hello"]);
    assert!(
        out.contains("added gnu-hello to packages in home.toml"),
        "{out}"
    );
    let text = std::fs::read_to_string(home.path().join(".config/wrath/home.toml")).unwrap();
    assert!(text.contains("\"jq\", \"gnu-hello\""), "{text}");
    let (out, _) = home.ok(&["--home", "remove", "jq"]);
    assert!(out.contains("removed jq from home.toml"), "{out}");
    let output = home.wrath(&["--home", "add", "--user", "bo", "jq"]);
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(
        err.contains("`--user` names someone in the system's configuration"),
        "{err}"
    );
}

#[test]
fn a_homes_secrets_decrypt_with_its_own_key_into_the_runtime_directory() {
    let home = Home::new("");
    let (key, _) = home.ok(&["--home", "secret", "recipients"]);
    let key = key.trim();
    assert!(key.starts_with("age1"), "{key}");
    let recipient: age::x25519::Recipient = key.parse().unwrap();
    let secrets = home.path().join(".config/wrath/secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::write(
        secrets.join("token.age"),
        age::encrypt(&recipient, b"tok-123").unwrap(),
    )
    .unwrap();
    home.write(&format!(
        "secret_recipients = [\"{key}\"]\n\n[secrets.token]\n\n\
         [files.\"~/.netrc\"]\ntext = \"password ${{secret.token}}\\n\"\n"
    ));
    let (out, _) = home.ok(&["--home", "plan"]);
    assert!(out.contains("secrets\n  + token (tier: live)"), "{out}");
    assert!(out.contains("+ ~/.netrc (tier: live)"), "{out}");

    // The repository's store, which has `age`, since the module adds it for `secret edit`.
    let runtime = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_wrath"))
        .arg("--offline")
        .args(["--home", "apply", "-y"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USER", "tester")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("WRATH_GRAPES", grapes())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let netrc = home.path().join(".netrc");
    assert_eq!(
        std::fs::read_to_string(&netrc).unwrap(),
        "password tok-123\n"
    );
    assert!(
        std::fs::read_link(&netrc)
            .unwrap()
            .starts_with(runtime.path())
    );
    let unit = home
        .path()
        .join(".config/systemd/user/wrath-secrets.service");
    assert!(
        std::fs::read_to_string(unit)
            .unwrap()
            .contains(" home-secrets\n")
    );
}
