//! `wrath install --answers FILE`: a configuration of the machine's own, written from a few
//! answers and a template of grapes', which install then installs like any other.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use serde::Deserialize;
use serde_json::Value;
use toml_edit::{DocumentMut, Item, Table, value};

/// What the user and the machine are to be, as an answers file says.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answers {
    #[serde(default = "Answers::hostname")]
    pub hostname: String,
    /// The disk to install on, as `/dev/nvme0n1`.
    pub disk: String,
    #[serde(default = "Answers::timezone")]
    pub timezone: String,
    #[serde(default = "Answers::locale")]
    pub locale: String,
    /// The desktop's keyboard layout, as `se` or `us,se`.
    pub keyboard: Option<String>,
    #[serde(default)]
    pub desktop: Desktop,
    #[serde(default)]
    pub encryption: Encryption,
    #[serde(default)]
    pub filesystem: Filesystem,
    pub user: User,
    /// Caches to fetch from in place of the template's, as `[caches]` in a configuration.
    #[serde(default)]
    pub caches: BTreeMap<String, Cache>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    pub url: String,
    pub keys: Vec<String>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Desktop {
    #[default]
    Niri,
    None,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    /// Unlocked by the TPM, with the passphrase to recover with.
    #[default]
    Tpm,
    Passphrase,
    None,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Filesystem {
    #[default]
    Btrfs,
    Zfs,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    pub full_name: Option<String>,
    /// The password's hash, as `mkpasswd` or `openssl passwd -6` prints it.
    pub password: String,
    #[serde(default)]
    pub ssh_keys: Vec<String>,
}

impl Answers {
    fn hostname() -> String {
        "wrath".to_owned()
    }

    fn timezone() -> String {
        "UTC".to_owned()
    }

    fn locale() -> String {
        "en_US.UTF-8".to_owned()
    }
}

/// Reads the answers in `file`, with errors that point at the line.
pub fn read(file: &Path) -> Result<Answers, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", file.display()))
}

/// Whether `name` can name a user or a machine: lowercase letters, digits, `-` and `_`,
/// starting with a letter or `_`.
fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c))
}

fn parse(text: &str) -> Result<Answers, String> {
    let answers: Answers = toml::from_str(text).map_err(|e| e.to_string())?;
    if !is_name(&answers.user.name) || answers.user.name.len() > 32 {
        return Err(format!(
            "`{}` can't be a user's name: lowercase letters, digits, `-` and `_`, starting with a \
             letter",
            answers.user.name
        ));
    }
    if !is_name(&answers.hostname) {
        return Err(format!(
            "`{}` can't be a machine's name: lowercase letters, digits and `-`",
            answers.hostname
        ));
    }
    if !answers.user.password.starts_with('$') || answers.user.password.contains(':') {
        return Err(
            "`user.password` is the password's hash, as `openssl passwd -6` prints it, never the \
             password"
                .to_owned(),
        );
    }
    Ok(answers)
}

/// The configuration's files for `answers`, by path: `system.toml` from grapes' template, and a
/// hardware profile of what `report` says the machine has.
pub fn configuration(
    answers: &Answers,
    grapes: &Path,
    report: &Value,
) -> Result<BTreeMap<String, String>, String> {
    let kind = match answers.desktop {
        Desktop::Niri => "desktop",
        Desktop::None => "server",
    };
    let file = grapes.join(format!("templates/{kind}.toml"));
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let hardware = &answers.hostname;
    let system = table(&mut doc, "system")?;
    system["hostname"] = value(&answers.hostname);
    system["timezone"] = value(&answers.timezone);
    system["locale"] = value(&answers.locale);
    let user = &answers.user;
    let users = table(&mut doc, "users")?;
    let mut ours = match users.remove("USER") {
        Some(Item::Table(table)) => table,
        _ => Table::new(),
    };
    if let Some(full_name) = &user.full_name {
        ours["description"] = value(full_name);
    }
    if !user.ssh_keys.is_empty() {
        ours["authorized_keys"] =
            value(user.ssh_keys.iter().cloned().collect::<toml_edit::Array>());
    }
    users.insert(&user.name, Item::Table(ours));
    if !answers.caches.is_empty() {
        let mut caches = Table::new();
        caches.set_implicit(true);
        for (name, cache) in &answers.caches {
            let mut table = Table::new();
            table["url"] = value(&cache.url);
            table["keys"] = value(cache.keys.iter().cloned().collect::<toml_edit::Array>());
            caches.insert(name, Item::Table(table));
        }
        doc.insert("caches", Item::Table(caches));
    }
    let mut text = doc.to_string();
    // First among the tables, after what's set at the top.
    let machine = format!(
        "# What the machine is, as install found it.\n[machine]\nhardware = {}\n\n",
        value(hardware)
    );
    let first = text.find("\n[").map_or(text.len(), |at| at + 1);
    text.insert_str(first, &machine);
    if let (Some(layout), Desktop::Niri) = (&answers.keyboard, &answers.desktop) {
        let input = format!("users.{}.programs.niri.settings.input", user.name);
        text.push_str(&format!(
            "\n[{input}]\nkeyboard.xkb = {{ layout = {} }}\n",
            value(layout)
        ));
    }
    if answers.desktop == Desktop::None && !user.ssh_keys.is_empty() {
        text.push_str("\n[services.ssh]\nenable = true\n");
    }
    text.push_str(&disks(answers));
    let profile = crate::hardware::profile(report, grapes)?;
    Ok(BTreeMap::from([
        ("system.toml".to_owned(), text),
        (format!("hardware/{hardware}.toml"), profile),
    ]))
}

fn table<'d>(doc: &'d mut DocumentMut, key: &str) -> Result<&'d mut Table, String> {
    doc.entry(key)
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or_else(|| format!("the template's `{key}` isn't a table"))
}

/// The disk's layout: the boot partition, and the rest for the system, encrypted unless the
/// answers say not to.
fn disks(answers: &Answers) -> String {
    let encrypt = answers.encryption != Encryption::None;
    let mut text = format!(
        "\n# The whole disk: the boot partition, and the rest for the system.\n[disks.main]\n\
         partitions.esp = {{ size = \"1G\", format = \"vfat\", mount = \"/boot\" }}\n\
         partitions.system = {{ size = \"rest\", encrypt = {encrypt} }}\n"
    );
    text.push_str(match answers.filesystem {
        Filesystem::Btrfs => {
            "\n[filesystems.root]\non = [\"main.system\"]\n\
             subvolumes.\"@root\" = { mount = \"/\" }\n\
             subvolumes.\"@wrath\" = { mount = \"/wrath\" }\n\
             subvolumes.\"@home\" = { mount = \"/home\" }\n"
        }
        Filesystem::Zfs => {
            "\n[filesystems.rpool]\nformat = \"zfs\"\non = [\"main.system\"]\n\
             subvolumes.root = { mount = \"/\" }\nsubvolumes.home = { mount = \"/home\" }\n\n\
             [zfs]\npools = [\"rpool\"]\n"
        }
    });
    if answers.encryption == Encryption::Tpm {
        text.push_str(
            "\n# The TPM unlocks the disk; the passphrase is for when it can't.\n[unlock]\n\
             tpm2 = true\n",
        );
    }
    text
}

/// Writes `files` into `dir`, and a lock pinning `sources`, the wrath and grapes the installer
/// was built with, so the machine builds with what the installer carries.
pub fn write(
    dir: &Path,
    files: &BTreeMap<String, String>,
    sources: Option<BTreeMap<String, wrath_model::Source>>,
) -> Result<(), String> {
    for (path, text) in files {
        let file = dir.join(path);
        let parent = file.parent().expect("a file is in a directory");
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        wrath_build::whole::write(&file, text).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    let pinned: BTreeMap<_, _> = sources
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| ["wrath", "grapes"].contains(&name.as_str()))
        .collect();
    if !pinned.is_empty() {
        let lock = wrath_model::Lock {
            sources: pinned,
            ..Default::default()
        };
        let file = dir.join("wrath.lock");
        wrath_build::whole::write(&file, lock.to_toml())
            .map_err(|e| format!("{}: {e}", file.display()))?;
    }
    Ok(())
}

/// The primary group of the user the answers make, `users`.
const USERS_GID: u32 = 100;

/// What's left once the system `model` describes is on the disks at `target`: the user's
/// password, the configuration a repository of its own that the user owns, and `~/system`
/// leading to it.
pub fn settle(answers: &Answers, model: &wrath_model::Model, target: &Path) -> Result<(), String> {
    let user = &answers.user;
    let uid = uid_of(model, &user.name)
        .ok_or_else(|| format!("the installed system has no user `{}`", user.name))?;
    // The first boot makes /etc/shadow from the system's, keeping passwords already there.
    let shadow = target.join("etc/shadow");
    let text = std::fs::read_to_string(&shadow).unwrap_or_default();
    let changed = with_password(&text, &user.name, &user.password)
        .unwrap_or_else(|| format!("{text}{}:{}:1::::::\n", user.name, user.password));
    wrath_build::whole::replace(&shadow, changed, 0o600)
        .map_err(|e| format!("{}: {e}", shadow.display()))?;
    let config = target.join("etc/wrath");
    let full_name = user.full_name.as_deref().unwrap_or(&user.name);
    let email = format!("{}@{}", user.name, answers.hostname);
    let author = format!("{full_name} <{email}>");
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        command.arg("-C").arg(&config).args(args);
        command.env("GIT_AUTHOR_DATE", "@1 +0000");
        wrath_build::process::run(&mut command, "making the configuration a repository")
    };
    git(&["init", "--quiet", "--initial-branch", "main"])?;
    git(&["add", "--all"])?;
    git(&[
        "-c",
        &format!("user.name={full_name}"),
        "-c",
        &format!("user.email={email}"),
        "commit",
        "--quiet",
        "--author",
        &author,
        "--message",
        "The machine as it was installed",
    ])?;
    let home = target.join("home").join(&user.name);
    std::fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    let link = home.join("system");
    std::os::unix::fs::symlink("/etc/wrath", &link)
        .map_err(|e| format!("{}: {e}", link.display()))?;
    let owner = format!("{uid}:{USERS_GID}");
    for path in [&config, &home] {
        wrath_build::process::run(
            Command::new("chown").args(["-R", "-h", &owner]).arg(path),
            "giving the configuration to its user",
        )?;
    }
    Ok(())
}

/// `shadow` with `user`'s password hash set to `hash`, or `None` when it has no such user.
fn with_password(shadow: &str, user: &str, hash: &str) -> Option<String> {
    let mut found = false;
    let lines: Vec<String> = shadow
        .lines()
        .map(|line| {
            let mut fields: Vec<&str> = line.split(':').collect();
            if fields.first() == Some(&user) && fields.len() > 1 {
                found = true;
                fields[1] = hash;
            }
            fields.join(":")
        })
        .collect();
    found.then(|| lines.join("\n") + "\n")
}

/// The uid `model` gives `user`, as its lock keeps it.
fn uid_of(model: &wrath_model::Model, user: &str) -> Option<u32> {
    use wrath_eval::Value;
    let Some(Value::Table(ids)) = model.base.get("ids") else {
        return None;
    };
    let Some(Value::Table(users)) = ids.get("users") else {
        return None;
    };
    match users.get(user) {
        Some(Value::Int(uid)) => u32::try_from(*uid).ok(),
        _ => None,
    }
}

/// Answers asked for on the terminal one at a time, with what the machine suggests as each
/// default, from the disks in `blocks`, and the disks' passphrase unless `passphrase_given`.
/// The answers are written to `file` too, to change what isn't asked and install again with
/// `--answers`; the passphrase isn't.
pub fn ask(
    blocks: &[crate::install::Block],
    file: &Path,
    passphrase_given: bool,
) -> Result<(Answers, Option<String>), String> {
    let disks: Vec<&crate::install::Block> = blocks.iter().filter(|b| !b.mounted).collect();
    let Some(largest) = (0..disks.len()).max_by_key(|&n| disks[n].size) else {
        return Err("there's no disk to install on that isn't in use".to_owned());
    };
    println!("No configuration was given, so a few questions make one. Enter takes what's in [].");
    println!("\nDisks, of which the one chosen is erased:");
    for (n, disk) in disks.iter().enumerate() {
        let size = wrath_inventory::matching::size(disk.size);
        println!(
            "  {}) {}  {size}  {}",
            n + 1,
            disk.path.display(),
            disk.transport
        );
    }
    let disk = loop {
        let chosen = line("Install on disk", &(largest + 1).to_string())?;
        match chosen.parse::<usize>() {
            Ok(n) if (1..=disks.len()).contains(&n) => break disks[n - 1].path.clone(),
            _ => println!("  a number from 1 to {}", disks.len()),
        }
    };
    let filesystem = loop {
        match line("Filesystem, btrfs or zfs", "btrfs")?.as_str() {
            name @ ("btrfs" | "zfs") => break name.to_owned(),
            _ => println!("  `btrfs` or `zfs`"),
        }
    };
    let desktop = loop {
        match line("A desktop or a server", "desktop")?.as_str() {
            "desktop" => break "niri",
            "server" => break "none",
            _ => println!("  `desktop` or `server`"),
        }
    };
    let hostname = asked_name("The machine's name", "wrath")?;
    let timezone = line("Time zone, such as Europe/Stockholm", "UTC")?;
    let keyboard = match desktop {
        "niri" => Some(line("Keyboard layout, such as se or us", "us")?),
        _ => None,
    };
    let user = asked_name("Your user name", "")?;
    let full_name = line("Your full name", "")?;
    let password = loop {
        let password = crate::host::read_password("Your password: ")?;
        if !password.is_empty() && password == crate::host::read_password("Again: ")? {
            break hashed(&password)?;
        }
        println!("  the passwords were empty or didn't match");
    };
    let passphrase = if passphrase_given {
        None
    } else {
        println!("The disk is encrypted, and the TPM unlocks it. A passphrase unlocks it too,");
        println!("for when the TPM can't, such as after a firmware update.");
        Some(crate::machine_keys::new_passphrase("the disk")?)
    };
    let key = line(
        "An SSH public key to log in with from elsewhere, if you have one",
        "",
    )?;
    let quoted = |text: &str| toml_edit::Value::from(text).to_string();
    let mut text = format!(
        "hostname = {}\ndisk = {}\ntimezone = {}\ndesktop = {}\n",
        quoted(&hostname),
        quoted(&disk.display().to_string()),
        quoted(&timezone),
        quoted(desktop)
    );
    if let Some(keyboard) = keyboard {
        text.push_str(&format!("keyboard = {}\n", quoted(&keyboard)));
    }
    text.push_str(
        "# The disk is encrypted, the TPM unlocking it, as `tpm`; or `passphrase`, `none`.\n",
    );
    text.push_str(&format!(
        "encryption = \"tpm\"\n# `btrfs`, or `zfs`.\nfilesystem = {}\n",
        quoted(&filesystem)
    ));
    text.push_str(&format!("\n[user]\nname = {}\n", quoted(&user)));
    if !full_name.is_empty() {
        text.push_str(&format!("full_name = {}\n", quoted(&full_name)));
    }
    text.push_str(&format!("password = {}\n", quoted(&password)));
    if !key.is_empty() {
        text.push_str(&format!("ssh_keys = [{}]\n", quoted(&key)));
    }
    let answers = parse(&text)?;
    wrath_build::whole::write(file, &text).map_err(|e| format!("{}: {e}", file.display()))?;
    println!(
        "\nThe answers are in {0}; to change what wasn't asked, edit it and run\n\
         `wrath install --answers {0}`.\n",
        file.display()
    );
    Ok((answers, passphrase))
}

/// `passphrase` in a file only its owner can read, for install to take as a passphrase file.
pub fn kept(passphrase: &str) -> Result<tempfile::NamedTempFile, String> {
    use std::io::Write;
    let cannot = |e: std::io::Error| format!("cannot keep the passphrase: {e}");
    let mut file = tempfile::NamedTempFile::new().map_err(cannot)?;
    file.write_all(passphrase.as_bytes()).map_err(cannot)?;
    Ok(file)
}

/// A line typed on the terminal, or `default` for an empty one.
fn line(question: &str, default: &str) -> Result<String, String> {
    use std::io::Write;
    match default {
        "" => print!("{question}: "),
        _ => print!("{question} [{default}]: "),
    }
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let read = std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("cannot read the answer: {e}"))?;
    if read == 0 {
        return Err("no more answers: the terminal closed".to_owned());
    }
    let answer = answer.trim();
    Ok(if answer.is_empty() { default } else { answer }.to_owned())
}

/// A name for a user or a machine, asked until it is one.
fn asked_name(question: &str, default: &str) -> Result<String, String> {
    loop {
        let name = line(question, default)?;
        if is_name(&name) {
            return Ok(name);
        }
        println!("  lowercase letters, digits, `-` and `_`, starting with a letter");
    }
}

/// `password`'s hash, as `/etc/shadow` keeps it.
fn hashed(password: &str) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("openssl")
        .args(["passwd", "-6", "-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run openssl to hash the password: {e}"))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(format!("{password}\n").as_bytes())
        .map_err(|e| format!("cannot hash the password: {e}"))?;
    drop(stdin);
    let out = child
        .wait_with_output()
        .map_err(|e| format!("cannot hash the password: {e}"))?;
    let hash = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !out.status.success() || !hash.starts_with('$') {
        return Err("openssl couldn't hash the password".to_owned());
    }
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ANSWERS: &str =
        "disk = \"/dev/vda\"\n\n[user]\nname = \"ann\"\npassword = \"$6$salt$hash\"\n";

    #[test]
    fn answers_left_out_have_defaults() {
        let answers = parse(ANSWERS).unwrap();

        assert_eq!(answers.hostname, "wrath");
        assert_eq!(answers.timezone, "UTC");
        assert_eq!(answers.desktop, Desktop::Niri);
        assert_eq!(answers.encryption, Encryption::Tpm);
        assert_eq!(answers.filesystem, Filesystem::Btrfs);
    }

    #[test]
    fn wrong_answers_are_refused_with_where_they_are() {
        let unknown = parse(&format!("colour = \"red\"\n{ANSWERS}")).unwrap_err();
        assert!(
            unknown.contains("line 1") && unknown.contains("colour"),
            "{unknown}"
        );
        let typed = ANSWERS.replace("$6$salt$hash", "hunter2");
        assert!(parse(&typed).unwrap_err().contains("never the password"));
        let named = ANSWERS.replace("ann", "Ann Smith");
        assert!(
            parse(&named)
                .unwrap_err()
                .contains("can't be a user's name")
        );
        let encrypted = format!("encryption = \"rot13\"\n{ANSWERS}");
        assert!(parse(&encrypted).unwrap_err().contains("rot13"));
    }

    fn grapes() -> tempfile::TempDir {
        let grapes = tempfile::tempdir().unwrap();
        let file = |path: &str, text: &str| {
            let file = grapes.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        file(
            "templates/desktop.toml",
            "packages = [\"ghostty\"]\n\n[system]\nhostname = \"HOSTNAME\"\n\n[desktop]\n\
             session = \"niri\"\n\n[users.USER]\nextra_groups = [\"wheel\"]\n",
        );
        file(
            "templates/server.toml",
            "[system]\nhostname = \"HOSTNAME\"\n\n[users.USER]\n",
        );
        file(
            "hardware/amd-cpu.toml",
            "[matches]\ncpus = { vendor = \"amd\" }\n",
        );
        grapes
    }

    #[test]
    fn a_desktop_is_the_template_with_the_answers_in_it() {
        let answers = parse(&format!(
            "hostname = \"box\"\nkeyboard = \"se\"\ntimezone = \"Europe/Stockholm\"\n{ANSWERS}\
             full_name = \"Ann\"\n"
        ))
        .unwrap();
        let report = json!({ "cpus": [{ "vendor": "amd" }] });
        let files = configuration(&answers, grapes().path(), &report).unwrap();

        let system = &files["system.toml"];
        let machine =
            "# What the machine is, as install found it.\n[machine]\nhardware = \"box\"\n";
        assert!(
            system.contains(&format!("]\n\n{machine}\n[system]")),
            "{system}"
        );
        assert!(system.contains("hostname = \"box\"\ntimezone = \"Europe/Stockholm\""));
        assert!(system.contains("[users.ann]\nextra_groups = [\"wheel\"]\ndescription = \"Ann\""));
        assert!(
            system.contains("[users.ann.programs.niri.settings.input]\nkeyboard.xkb = { layout")
        );
        assert!(
            !system.contains("USER") && !system.contains("password"),
            "{system}"
        );
        assert!(system.contains("encrypt = true") && system.contains("tpm2 = true"));
        assert!(files["hardware/box.toml"].contains("hardware/amd-cpu.toml"));
    }

    #[test]
    fn a_server_on_zfs_without_encryption_has_ssh_for_its_user() {
        let answers = parse(&format!(
            "desktop = \"none\"\nfilesystem = \"zfs\"\nencryption = \"none\"\n{ANSWERS}\
             ssh_keys = [\"ssh-ed25519 AAAA ann\"]\n"
        ))
        .unwrap();
        let files = configuration(&answers, grapes().path(), &json!({})).unwrap();

        let system = &files["system.toml"];
        assert!(
            system.contains("authorized_keys = [\"ssh-ed25519 AAAA ann\"]"),
            "{system}"
        );
        assert!(system.contains("[services.ssh]\nenable = true"));
        assert!(system.contains("format = \"zfs\"") && system.contains("encrypt = false"));
        assert!(!system.contains("tpm2") && !system.contains("niri"));
    }

    #[test]
    fn caches_in_the_answers_replace_the_templates() {
        let answers = parse(&format!(
            "{ANSWERS}\n[caches.own]\nurl = \"http://cache\"\nkeys = [\"own:00\"]\n"
        ))
        .unwrap();
        let grapes = grapes();
        let template = grapes.path().join("templates/desktop.toml");
        let text = std::fs::read_to_string(&template).unwrap();
        std::fs::write(
            &template,
            format!("{text}\n[caches.wrath]\nurl = \"https://x\"\nkeys = []\n"),
        )
        .unwrap();
        let files = configuration(&answers, grapes.path(), &json!({})).unwrap();

        let system = &files["system.toml"];
        assert!(system.contains("[caches.own]\nurl = \"http://cache\"\nkeys = [\"own:00\"]"));
        assert!(!system.contains("caches.wrath"), "{system}");
    }

    #[test]
    fn the_password_goes_into_the_installed_shadow_and_nowhere_else() {
        let shadow = "root:*:1::::::\nann:!:1::::::\n";

        assert_eq!(
            with_password(shadow, "ann", "$6$x$y").unwrap(),
            "root:*:1::::::\nann:$6$x$y:1::::::\n"
        );
        assert_eq!(with_password(shadow, "bob", "$6$x$y"), None);
    }
}
