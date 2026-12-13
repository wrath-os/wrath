//! `wrath secret`: editing and re-encrypting secrets with age. Needs `age` on PATH.

#![allow(clippy::disallowed_methods, reason = "tests lose no power")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FIRST: &str = "age1752tz55mdpnqrasdfja6pzw76jhqf532f2dhr5jpkngrfhz5ec0sax8ykl";
const SECOND: &str = "age1r0rfv9ulw3tjfymc8r08wh22pcvdmnx4k292cnj84nf7lhn4zcsqgphcah";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/configs/secrets")
        .join(name)
        .canonicalize()
        .unwrap()
}

/// A configuration in a temporary directory that declares `api-token` and encrypts to
/// `recipients`, and an editor script that runs `edit` with the file as `$1`.
struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new(recipients: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let recipients: Vec<String> = recipients.iter().map(|r| format!("{r:?}")).collect();
        let system = format!(
            "[system]\nhostname = \"box\"\nsecret_recipients = [{}]\n\n[secrets.api-token]\n",
            recipients.join(", ")
        );
        fs::write(dir.path().join("system.toml"), system).unwrap();
        Self { dir }
    }

    fn config(&self) -> &Path {
        self.dir.path()
    }

    fn secret(&self) -> PathBuf {
        self.config().join("secrets/api-token.age")
    }

    /// Runs `wrath secret` with an editor that runs the shell code `edit`.
    fn run(&self, args: &[&str], edit: &str) -> Output {
        let editor = self.config().join("editor.sh");
        fs::write(&editor, format!("#!/bin/sh\nset -e\n{edit}\n")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_wrath"))
            .arg("secret")
            .args(args)
            .arg("--config")
            .arg(self.config())
            .arg("--identity")
            .arg(fixture("test-identity.txt"))
            .env("EDITOR", format!("sh {}", editor.display()))
            .env_remove("VISUAL")
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .output()
            .unwrap()
    }

    fn decrypt(&self, identity: &str) -> String {
        let output = Command::new("age")
            .args(["-d", "-i"])
            .arg(fixture(identity))
            .arg(self.secret())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

fn ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// What a failed command printed after the line naming its configuration.
fn err(output: &Output) -> String {
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    let (context, rest) = stderr.split_once('\n').unwrap();
    assert!(context.starts_with("config "), "{stderr}");
    rest.to_owned()
}

#[test]
fn editing_a_new_secret_encrypts_what_was_written_to_the_recipients() {
    let setup = Setup::new(&[FIRST, SECOND]);

    let out = ok(&setup.run(&["edit", "api-token"], r#"printf 'token-one\n' > "$1""#));

    assert_eq!(out, "encrypted api-token to 2 recipients\n");
    assert_eq!(setup.decrypt("test-identity.txt"), "token-one\n");
    assert_eq!(setup.decrypt("second-identity.txt"), "token-one\n");
}

#[test]
fn editing_an_existing_secret_starts_from_its_contents() {
    let setup = Setup::new(&[FIRST]);
    ok(&setup.run(&["edit", "api-token"], r#"printf 'one\n' > "$1""#));

    let out = ok(&setup.run(&["edit", "api-token"], r#"printf 'two\n' >> "$1""#));

    assert_eq!(out, "encrypted api-token to 1 recipient\n");
    assert_eq!(setup.decrypt("test-identity.txt"), "one\ntwo\n");
}

#[test]
fn an_edit_that_changes_nothing_leaves_the_file_alone() {
    let setup = Setup::new(&[FIRST]);
    ok(&setup.run(&["edit", "api-token"], r#"printf 'one\n' > "$1""#));
    let before = fs::read(setup.secret()).unwrap();

    let out = ok(&setup.run(&["edit", "api-token"], "true"));

    assert_eq!(out, "api-token is unchanged\n");
    assert_eq!(fs::read(setup.secret()).unwrap(), before);
}

#[test]
fn rekeying_encrypts_every_secret_to_the_current_recipients() {
    let first = Setup::new(&[FIRST]);
    ok(&first.run(&["edit", "api-token"], r#"printf 'one\n' > "$1""#));
    let both = Setup::new(&[FIRST, SECOND]);
    fs::create_dir_all(both.secret().parent().unwrap()).unwrap();
    fs::copy(first.secret(), both.secret()).unwrap();

    let out = ok(&both.run(&["rekey"], "false"));

    assert_eq!(out, "encrypted api-token to 2 recipients\n");
    assert_eq!(both.decrypt("second-identity.txt"), "one\n");
}

#[test]
fn a_secret_must_be_declared_and_have_recipients() {
    let setup = Setup::new(&[FIRST]);
    insta::assert_snapshot!(err(&setup.run(&["edit", "api-tokn"], "false")), @"
    error: there is no secret `api-tokn`; the secrets are api-token
    help: declare it under `[secrets.api-tokn]` first
    ");

    let none = Setup::new(&[]);
    insta::assert_snapshot!(err(&none.run(&["edit", "api-token"], "false")), @"
    error: there is no one to encrypt to
    help: set `system.secret_recipients` to the machine's public host key and yours
    ");
}

#[test]
fn a_failed_edit_keeps_the_secret() {
    let setup = Setup::new(&[FIRST]);
    ok(&setup.run(&["edit", "api-token"], r#"printf 'one\n' > "$1""#));

    let out = setup.run(&["edit", "api-token"], r#"printf 'two\n' > "$1"; exit 1"#);

    insta::assert_snapshot!(err(&out), @"error: the editor failed (exit status: 1); api-token is unchanged");
    assert_eq!(setup.decrypt("test-identity.txt"), "one\n");
}

#[test]
fn a_machines_keys_are_made_once_encrypted_to_the_recipients_and_its_passphrase() {
    let setup = Setup::new(&[FIRST]);
    let passphrase = setup.config().join("passphrase");
    fs::write(&passphrase, "horse battery\n").unwrap();

    let out = ok(&make_machine_keys(&setup, &passphrase));

    let dir = setup.config().join("secrets/machines/box");
    let public = fs::read_to_string(dir.join("ssh_host_ed25519_key.pub")).unwrap();
    let recipient: Vec<&str> = public.split_whitespace().take(2).collect();
    assert!(
        out.contains(&format!("box's host key is {}\n", recipient.join(" "))),
        "{out}"
    );
    assert!(dir.join("ssh_host_ed25519_key.passphrase.age").is_file());
    // The initrd's key, for unlocking over SSH, is made with it.
    let initrd = fs::read_to_string(dir.join("initrd_ed25519_key.pub")).unwrap();
    let presented: Vec<&str> = initrd.split_whitespace().take(2).collect();
    assert!(
        out.contains(&format!("its initrd presents {},", presented.join(" "))),
        "{out}"
    );
    assert!(dir.join("initrd_ed25519_key.age").is_file());
    assert!(dir.join("initrd_ed25519_key.passphrase.age").is_file());
    let decrypted = Command::new("age")
        .args(["-d", "-i"])
        .arg(fixture("test-identity.txt"))
        .arg(dir.join("ssh_host_ed25519_key.age"))
        .output()
        .unwrap();
    let key = String::from_utf8(decrypted.stdout).unwrap();
    assert!(
        key.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"),
        "{key}"
    );

    // Its Secure Boot keys are made with it: a new machine's host key isn't a recipient yet, so
    // every recipient keeps the owner keys.
    assert!(decrypts(
        "test-identity.txt",
        &dir.join("secure-boot-owner.age")
    ));
    assert!(decrypts("test-identity.txt", &dir.join("secure-boot.age")));

    let again = err(&make_machine_keys(&setup, &passphrase));
    assert!(again.contains("box has its keys already"), "{again}");
}

/// Runs `wrath secret machine box` in `setup`'s configuration.
fn make_machine_keys(setup: &Setup, passphrase: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wrath"))
        .args(["secret", "machine", "box", "--passphrase-file"])
        .arg(passphrase)
        .arg("--config")
        .arg(setup.config())
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap()
}

/// Whether the age identity in fixture `identity` decrypts `file`.
fn decrypts(identity: &str, file: &Path) -> bool {
    Command::new("age")
        .args(["-d", "-i"])
        .arg(fixture(identity))
        .arg(file)
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn a_machine_with_a_host_key_gets_only_its_secure_boot_keys_and_not_its_owner_keys() {
    let setup = Setup::new(&[FIRST, SECOND]);
    let dir = setup.config().join("secrets/machines/box");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("ssh_host_ed25519_key.age"), "made at install").unwrap();
    // The machine is the second recipient.
    fs::write(dir.join("ssh_host_ed25519_key.pub"), format!("{SECOND}\n")).unwrap();
    let passphrase = setup.config().join("passphrase");
    fs::write(&passphrase, "horse battery\n").unwrap();

    ok(&make_machine_keys(&setup, &passphrase));

    assert_eq!(
        fs::read_to_string(dir.join("ssh_host_ed25519_key.age")).unwrap(),
        "made at install"
    );
    assert!(!dir.join("initrd_ed25519_key.age").exists());
    let machine = dir.join("secure-boot.age");
    assert!(decrypts("second-identity.txt", &machine));
    let owner = dir.join("secure-boot-owner.age");
    assert!(decrypts("test-identity.txt", &owner));
    assert!(!decrypts("second-identity.txt", &owner));

    let again = err(&make_machine_keys(&setup, &passphrase));
    assert!(again.contains("box has its keys already"), "{again}");
}

#[test]
fn a_machine_whose_only_recipient_is_itself_gets_no_owner_keys() {
    let setup = Setup::new(&[SECOND]);
    let dir = setup.config().join("secrets/machines/box");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("ssh_host_ed25519_key.age"), "made at install").unwrap();
    fs::write(dir.join("ssh_host_ed25519_key.pub"), format!("{SECOND}\n")).unwrap();
    let passphrase = setup.config().join("passphrase");
    fs::write(&passphrase, "horse battery\n").unwrap();

    let out = err(&make_machine_keys(&setup, &passphrase));

    assert!(out.contains("only box itself is among"), "{out}");
    assert!(!dir.join("secure-boot.age").exists());
}

#[test]
fn rekeying_encrypts_every_machines_keys_to_the_current_recipients() {
    let setup = Setup::new(&[FIRST]);
    let passphrase = setup.config().join("passphrase");
    fs::write(&passphrase, "horse battery\n").unwrap();
    ok(&make_machine_keys(&setup, &passphrase));
    let dir = setup.config().join("secrets/machines/box");
    let owner = dir.join("secure-boot-owner.age");
    assert!(!decrypts("second-identity.txt", &owner));

    // A second admin joins.
    let system = setup.config().join("system.toml");
    let text = fs::read_to_string(&system).unwrap();
    fs::write(
        &system,
        text.replace(&format!("{FIRST:?}"), &format!("{FIRST:?}, {SECOND:?}")),
    )
    .unwrap();
    ok(&setup.run(&["rekey"], "true"));

    for file in [
        "secure-boot-owner.age",
        "secure-boot.age",
        "ssh_host_ed25519_key.age",
    ] {
        assert!(decrypts("second-identity.txt", &dir.join(file)), "{file}");
    }
    // The machine still decrypts what it signs with, and only that.
    let host = Command::new("age")
        .args(["-d", "-i"])
        .arg(fixture("test-identity.txt"))
        .arg(dir.join("ssh_host_ed25519_key.age"))
        .output()
        .unwrap();
    let identity = setup.config().join("host-key");
    fs::write(&identity, host.stdout).unwrap();
    let as_machine = |file: &str| {
        Command::new("age")
            .args(["-d", "-i"])
            .arg(&identity)
            .arg(dir.join(file))
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(as_machine("secure-boot.age"));
    assert!(!as_machine("secure-boot-owner.age"));
}
