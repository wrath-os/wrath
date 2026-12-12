//! `wrath secret`: editing secrets and encrypting them to the configuration's recipients with
//! `age`. Decrypted contents only ever exist in memory and in the file the editor opens, which is
//! in a private temporary directory, preferably on the user's runtime tmpfs.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use wrath_eval::{ConfigFs, DirFs, Generator, Value};
use wrath_model::Model;

use crate::fetch::Sourced;
use crate::system;

#[derive(Debug, clap::Subcommand)]
pub enum SecretCommand {
    /// Open a secret in $EDITOR and encrypt it again, or create it
    Edit {
        /// The secret, as declared under `[secrets.<name>]`
        name: String,
        /// Replace it with this file, such as `~/.ssh/id_ed25519`, or `-` for stdin, instead of
        /// opening it
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
        #[command(flatten)]
        options: Options,
    },
    /// Make the secrets nobody has to pick, such as a cluster's keys, that aren't made yet, as the
    /// modules that use them say how
    Generate,
    /// Encrypt every secret, and every machine's keys, again to the current recipients, such as
    /// after adding a machine
    Rekey {
        #[command(flatten)]
        options: Options,
    },
    /// Print this home's key on this machine, to add to its `secret_recipients`
    Recipients,
    /// Make the keys a machine doesn't have yet, kept encrypted in `secrets/machines/NAME`: its SSH
    /// host key, made before installing it so its secrets decrypt from its first boot, and its
    /// Secure Boot keys
    Machine {
        /// The machine, as `wrath install --name` or its hostname calls it
        name: String,
        /// A file with the passphrase install asks for, instead of asking for it here
        #[arg(long, value_name = "FILE")]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Debug, clap::Args)]
pub struct Options {
    /// A private key that decrypts the secrets [default: ~/.ssh/id_ed25519]
    #[arg(long)]
    identity: Vec<PathBuf>,
}

pub fn run(command: SecretCommand, config: &Path, modules: &Path) -> Result<ExitCode, String> {
    match command {
        SecretCommand::Edit {
            name,
            from,
            options,
        } => {
            let secrets = Secrets::load(config, modules)?;
            secrets.edit(
                &name,
                from.as_deref(),
                &identities(config, options.identity)?,
            )
        }
        SecretCommand::Generate => Secrets::load(config, modules)?.generate(config),
        SecretCommand::Rekey { options } => {
            let secrets = Secrets::load(config, modules)?;
            secrets.rekey(config, &identities(config, options.identity)?)
        }
        SecretCommand::Recipients if crate::is_home(config) => crate::home::recipients(),
        SecretCommand::Recipients => Err(
            "`secret recipients` prints a home's key; a system's machines decrypt with their \
             host keys, which `wrath secret machine` makes"
                .to_owned(),
        ),
        SecretCommand::Machine {
            name,
            passphrase_file,
        } => {
            let secrets = Secrets::load(config, modules)?;
            secrets.make_machine_keys(config, &name, passphrase_file.as_deref())
        }
    }
}

/// The identities given, or the user's SSH key when there are none. A home's own key decrypts
/// its secrets too, once it has one.
fn identities(config: &Path, given: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
    if !given.is_empty() {
        return Ok(given);
    }
    let home = std::env::var_os("HOME").ok_or("no --identity given and HOME is not set")?;
    let own = Path::new(&home).join(".ssh/id_ed25519");
    if !crate::is_home(config) {
        return Ok(vec![own]);
    }
    Ok(crate::home::key_file()
        .into_iter()
        .chain(Some(own).filter(|key| key.is_file()))
        .collect())
}

/// The configuration's secrets and who they are encrypted to.
struct Secrets {
    /// The option that says who: the system's, or a home's `secret_recipients`.
    option: &'static str,
    recipients: Vec<String>,
    declared: BTreeMap<String, Declared>,
    /// How those nobody has to pick are made.
    generators: Vec<Generator>,
    /// Where what makes them finds its packages.
    model: Model,
}

/// A secret the configuration declares.
struct Declared {
    /// Its encrypted file.
    file: PathBuf,
    /// Who it's encrypted to.
    recipients: Vec<String>,
}

impl Secrets {
    fn load(dir: &Path, modules: &Path) -> Result<Self, String> {
        let config = Editing(Sourced::dir(dir));
        let evaluation = system::evaluate(&config, modules, crate::role(dir))?;
        let home = crate::is_home(dir);
        let option = if home {
            "secret_recipients"
        } else {
            "system.secret_recipients"
        };
        let path = match std::env::var("USER") {
            Ok(user) if home => format!("users.{user}.{option}"),
            _ => option.to_owned(),
        };
        let recipients: Vec<String> = match evaluation.get(&path) {
            Some(Value::List(items)) => items
                .iter()
                .filter_map(|item| match item {
                    Value::Str(recipient) => Some(recipient.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let outputs = || evaluation.modules().iter().map(|rendered| &rendered.output);
        let declared = outputs()
            .flat_map(|output| &output.secrets)
            .map(|(name, secret)| {
                let own = secret.recipients.as_ref();
                let declared = Declared {
                    file: dir.join(&secret.file),
                    recipients: own.unwrap_or(&recipients).clone(),
                };
                (name.clone(), declared)
            })
            .collect();
        let generators = outputs().flat_map(|output| output.generators.clone());
        Ok(Self {
            option,
            declared,
            generators: generators.collect(),
            model: Model::from_evaluation(&evaluation),
            recipients,
        })
    }

    fn edit(
        &self,
        name: &str,
        from: Option<&Path>,
        identities: &[PathBuf],
    ) -> Result<ExitCode, String> {
        let secret = self.declared.get(name).ok_or_else(|| {
            let declared: Vec<&str> = self.declared.keys().map(String::as_str).collect();
            let mut message = format!("there is no secret `{name}`");
            if !declared.is_empty() {
                message.push_str(&format!("; the secrets are {}", declared.join(", ")));
            }
            format!("{message}\nhelp: declare it under `[secrets.{name}]` first")
        })?;
        self.check_recipients(&secret.recipients)?;
        // Replacing it needs no key that decrypts it.
        if let Some(from) = from {
            let given = if from == Path::new("-") {
                let mut given = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut given)
                    .map_err(|e| format!("cannot read stdin: {e}"))?;
                given
            } else {
                std::fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?
            };
            secret.encrypt(name, &replacement(name, given)?)?;
            return Ok(ExitCode::SUCCESS);
        }
        let current = if secret.file.exists() {
            Some(decrypt(&secret.file, identities)?)
        } else {
            None
        };
        let edited = edit_in_editor(name, current.as_deref().unwrap_or_default())?;
        if current.as_deref() == Some(edited.as_slice()) {
            println!("{name} is unchanged");
            return Ok(ExitCode::SUCCESS);
        }
        secret.encrypt(name, &edited)?;
        Ok(ExitCode::SUCCESS)
    }

    /// Makes what nobody has to pick and isn't there yet. What a module makes together is made
    /// together or not at all, so nothing that exists is replaced and no half is left over.
    fn generate(&self, config: &Path) -> Result<ExitCode, String> {
        let model = crate::with_lock(config, self.model.clone())
            .ok_or("what makes secrets comes from the sources the lock pins")?;
        let mut made = false;
        for generator in &self.generators {
            let names = generator.secrets.iter();
            let (there, missing): (Vec<&String>, Vec<&String>) =
                names.partition(|name| self.declared.get(*name).is_some_and(|s| s.file.exists()));
            // One that isn't declared is another role's, which says whether it's there.
            let first = missing.iter().find(|n| self.declared.contains_key(**n));
            if let Some(there) = there.first() {
                let Some(first) = first else {
                    continue;
                };
                return Err(format!(
                    "`{first}` is made together with `{there}`, which exists already\nhelp: get \
                     `{first}` back from where the configuration is kept, or remove the file of \
                     `{there}` to make both anew"
                ));
            }
            let mut secrets = Vec::new();
            for name in &missing {
                let Some(secret) = self.declared.get(*name) else {
                    let together: Vec<String> = missing.iter().map(|n| format!("`{n}`")).collect();
                    return Err(format!(
                        "{} are made together, and this configuration doesn't declare `{name}`\n\
                         help: make them as a role that does, with `--role`",
                        together.join(" and ")
                    ));
                };
                secrets.push((*name, secret));
            }
            for (_, secret) in &secrets {
                self.check_recipients(&secret.recipients)?;
            }
            let dir = private_dir()?;
            crate::run::generator(generator, &model, dir.path())?;
            let read = |name: &str| match std::fs::read(dir.path().join(name)) {
                Ok(text) if !text.is_empty() => Ok(text),
                _ => Err(format!(
                    "what makes `{name}` ended well and didn't write it"
                )),
            };
            let contents = secrets.iter().map(|(name, _)| read(name));
            let contents = contents.collect::<Result<Vec<_>, _>>()?;
            for (n, ((name, secret), text)) in secrets.iter().zip(&contents).enumerate() {
                if let Err(e) = secret.encrypt(name, text) {
                    for (_, written) in &secrets[..n] {
                        let _ = std::fs::remove_file(&written.file);
                    }
                    return Err(e);
                }
            }
            made = true;
        }
        if !made {
            println!("nothing to make: every secret a module knows how to make is there");
        }
        Ok(ExitCode::SUCCESS)
    }

    /// Encrypts every secret, and every machine's keys, again to the recipients.
    fn rekey(&self, config: &Path, identities: &[PathBuf]) -> Result<ExitCode, String> {
        let (there, missing): (Vec<_>, Vec<_>) =
            self.declared.iter().partition(|(_, s)| s.file.exists());
        // All of them first, so a list that's empty doesn't leave half on the old keys.
        for (_, secret) in &there {
            self.check_recipients(&secret.recipients)?;
        }
        if config.join(wrath_eval::MACHINE_KEYS).exists() {
            self.check_recipients(&self.recipients)?;
        }
        for (name, secret) in missing {
            println!("skipped {name}: {} does not exist", secret.file.display());
        }
        for (name, secret) in there {
            secret.encrypt(name, &decrypt(&secret.file, identities)?)?;
        }
        self.rekey_machines(config, identities)?;
        Ok(ExitCode::SUCCESS)
    }

    /// Makes the keys machine `name` doesn't have yet under `secrets/machines/NAME` in the
    /// configuration at `config`: its SSH host key and the key its initrd's SSH server presents,
    /// and its Secure Boot keys. A machine with every key already gets nothing new.
    fn make_machine_keys(
        &self,
        config: &Path,
        name: &str,
        passphrase_file: Option<&Path>,
    ) -> Result<ExitCode, String> {
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(format!("`{name}` isn't a machine's name"));
        }
        let dir = crate::machine_keys::dir(config, name);
        let host = crate::machine_keys::HOST_KEY;
        let has_host_key = crate::machine_keys::to_recipients(&dir, host).exists()
            || crate::machine_keys::to_passphrase(&dir, host).exists();
        let has_secure_boot = dir.join(crate::secure_boot::MACHINE_ARCHIVE).exists();
        if has_host_key && has_secure_boot {
            return Err(format!(
                "{name} has its keys already, in {}; remove them first to make new ones",
                dir.display()
            ));
        }
        self.check_recipients(&self.recipients)?;
        let made = private_dir()?;
        if !has_host_key {
            self.make_host_keys(&dir, name, passphrase_file, made.path())?;
        }
        if !has_secure_boot {
            self.make_secure_boot_keys(&dir, name, made.path())?;
        }
        Ok(ExitCode::SUCCESS)
    }

    /// Makes machine `name`'s SSH host key and the key its initrd's SSH server presents, in
    /// `made`, and keeps them in `dir`, encrypted to the recipients and to a passphrase, with their
    /// public halves beside them.
    fn make_host_keys(
        &self,
        dir: &Path,
        name: &str,
        passphrase_file: Option<&Path>,
        made: &Path,
    ) -> Result<(), String> {
        let host = crate::machine_keys::HOST_KEY;
        let passphrase = match passphrase_file {
            Some(file) => crate::machine_keys::read_passphrase(file)?,
            None => crate::machine_keys::new_passphrase(&format!("{name}'s keys at install"))?,
        };
        let mut publics = Vec::new();
        for (key, _) in crate::machine_keys::KEYS {
            let private = made.join(key);
            let comment = if key == host {
                format!("root@{name}")
            } else {
                format!("initrd@{name}")
            };
            let generated = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", &comment, "-f"])
                .arg(&private)
                .output()
                .map_err(|e| format!("cannot run ssh-keygen: {e}"))?;
            if !generated.status.success() {
                return Err(format!(
                    "ssh-keygen: {}",
                    String::from_utf8_lossy(&generated.stderr).trim()
                ));
            }
            let secret =
                std::fs::read(&private).map_err(|e| format!("{}: {e}", private.display()))?;
            let public = std::fs::read_to_string(private.with_extension("pub"))
                .map_err(|e| format!("{key}.pub: {e}"))?;
            let encrypted = crate::machine_keys::to_recipients(dir, key);
            self.encrypt(&format!("{name}'s {key}"), &secret, &encrypted)?;
            let locked = crate::machine_keys::to_passphrase(dir, key);
            let partial = locked.with_extension("partial");
            std::fs::write(&partial, crate::machine_keys::lock(&secret, &passphrase)?)
                .and_then(|()| std::fs::rename(&partial, &locked))
                .map_err(|e| format!("{}: {e}", locked.display()))?;
            let pub_file = dir.join(format!("{key}.pub"));
            std::fs::write(&pub_file, &public)
                .map_err(|e| format!("{}: {e}", pub_file.display()))?;
            // The public key without its comment, as recipients are written.
            publics.push(
                public
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        println!(
            "encrypted them to the passphrase too, for installing where none of their keys is"
        );
        println!("{name}'s host key is {}", publics[0]);
        println!(
            "its initrd presents {}, when its disks unlock over SSH",
            publics[1]
        );
        println!(
            "add the host key to `system.secret_recipients`, in place of any key {name} had \
             before, and `wrath secret rekey` encrypts its secrets to it"
        );
        Ok(())
    }

    /// Makes machine `name`'s Secure Boot keys in `made` and keeps them in `dir`: what the machine
    /// signs with encrypted to the recipients, and the PK and KEK to every recipient but the
    /// machine, so only its admins can change what its firmware trusts.
    fn make_secure_boot_keys(&self, dir: &Path, name: &str, made: &Path) -> Result<(), String> {
        let (recipients, admins) = self.secure_boot_recipients(dir, name)?;
        let made = made.join("secure-boot");
        std::fs::create_dir(&made).map_err(|e| format!("{}: {e}", made.display()))?;
        let keys = crate::secure_boot::make(name, &made)?;
        let machine = dir.join(crate::secure_boot::MACHINE_ARCHIVE);
        encrypt_to(
            &recipients,
            &format!("{name}'s Secure Boot keys"),
            &keys.machine,
            &machine,
        )?;
        let owner = dir.join(crate::secure_boot::OWNER_ARCHIVE);
        encrypt_to(
            &admins,
            &format!("{name}'s firmware owner keys"),
            &keys.owner,
            &owner,
        )?;
        println!(
            "{name} enrolls its Secure Boot keys when its firmware is in setup mode, once \
             `boot.secure_boot` is on"
        );
        Ok(())
    }

    /// Who machine `name`'s Secure Boot archives, in `dir`, are encrypted to: what it signs with,
    /// to the recipients and its host key, which decrypts it when it switches even before it's
    /// among the recipients, as a host key made just now isn't; and its PK and KEK to every
    /// recipient but the machine. An error when the machine is the only recipient, as nobody would
    /// keep the keys that change what its firmware trusts.
    fn secure_boot_recipients(
        &self,
        dir: &Path,
        name: &str,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let host_public = without_comment(
            &std::fs::read_to_string(dir.join(format!("{}.pub", crate::machine_keys::HOST_KEY)))
                .unwrap_or_default(),
        );
        let admins: Vec<String> = self
            .recipients
            .iter()
            .filter(|recipient| without_comment(recipient) != host_public)
            .cloned()
            .collect();
        if admins.is_empty() {
            return Err(format!(
                "only {name} itself is among `system.secret_recipients`, so nobody would keep the \
                 keys that change what its firmware trusts\nhelp: add your own key to them"
            ));
        }
        let mut recipients = self.recipients.clone();
        // Every recipient is an admin when the host key isn't among them.
        if !host_public.is_empty() && admins.len() == self.recipients.len() {
            recipients.push(host_public);
        }
        Ok((recipients, admins))
    }

    /// Encrypts every machine's keys under `config` again: its host keys to the recipients, and its
    /// Secure Boot archives as [`Self::secure_boot_recipients`] says.
    fn rekey_machines(&self, config: &Path, identities: &[PathBuf]) -> Result<(), String> {
        let machines = config.join(wrath_eval::MACHINE_KEYS);
        let Ok(entries) = std::fs::read_dir(&machines) else {
            return Ok(());
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let name = dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            for (key, _) in crate::machine_keys::KEYS {
                let file = crate::machine_keys::to_recipients(&dir, key);
                if file.exists() {
                    self.encrypt(
                        &format!("{name}'s {key}"),
                        &decrypt(&file, identities)?,
                        &file,
                    )?;
                }
            }
            let machine = dir.join(crate::secure_boot::MACHINE_ARCHIVE);
            let owner = dir.join(crate::secure_boot::OWNER_ARCHIVE);
            if !machine.exists() && !owner.exists() {
                continue;
            }
            let (recipients, admins) = self.secure_boot_recipients(&dir, &name)?;
            for (file, to, what) in [
                (machine, &recipients, "Secure Boot keys"),
                (owner, &admins, "firmware owner keys"),
            ] {
                if file.exists() {
                    let plaintext = decrypt(&file, identities)?;
                    encrypt_to(to, &format!("{name}'s {what}"), &plaintext, &file)?;
                }
            }
        }
        Ok(())
    }

    fn check_recipients(&self, recipients: &[String]) -> Result<(), String> {
        if recipients.is_empty() {
            let whose = if self.option == "secret_recipients" {
                "this home's key, which `wrath secret recipients` prints,"
            } else {
                "the machine's public host key"
            };
            return Err(format!(
                "there is no one to encrypt to\nhelp: set `{}` to {whose} and yours",
                self.option
            ));
        }
        Ok(())
    }

    /// Encrypts `plaintext` to the recipients and replaces `file` with the result in one step.
    fn encrypt(&self, name: &str, plaintext: &[u8], file: &Path) -> Result<(), String> {
        encrypt_to(&self.recipients, name, plaintext, file)
    }
}

impl Declared {
    fn encrypt(&self, name: &str, plaintext: &[u8]) -> Result<(), String> {
        encrypt_to(&self.recipients, name, plaintext, &self.file)
    }
}

/// Encrypts `plaintext` to `recipients` and replaces `file` with the result in one step.
fn encrypt_to(
    recipients: &[String],
    name: &str,
    plaintext: &[u8],
    file: &Path,
) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let partial = file.with_extension("age.partial");
    if let Some(native) = native_recipients(recipients) {
        let encrypted = encrypt_natively(&native, plaintext)?;
        std::fs::write(&partial, encrypted).map_err(|e| format!("{}: {e}", partial.display()))?;
    } else {
        let mut command = Command::new("age");
        command.arg("--encrypt").arg("--output").arg(&partial);
        for recipient in recipients {
            command.arg("--recipient").arg(recipient);
        }
        age(&mut command, plaintext)?;
    }
    std::fs::rename(&partial, file).map_err(|e| format!("{}: {e}", file.display()))?;
    let count = recipients.len();
    let noun = if count == 1 {
        "recipient"
    } else {
        "recipients"
    };
    println!("encrypted {name} to {count} {noun}");
    Ok(())
}

/// A public key as recipients are compared: its type and key, without the comment.
fn without_comment(key: &str) -> String {
    key.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

fn decrypt(file: &Path, identities: &[PathBuf]) -> Result<Vec<u8>, String> {
    if let Some(native) = native_identities(identities) {
        let bytes = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        return decrypt_natively(&native, &bytes)
            .map_err(|e| format!("cannot decrypt {}: {e}", file.display()));
    }
    let mut command = Command::new("age");
    command.arg("--decrypt");
    for identity in identities {
        command.arg("--identity").arg(identity);
    }
    command.arg(file);
    age(&mut command, &[]).map_err(|e| format!("cannot decrypt {}: {e}", file.display()))
}

/// The recipients as age's own keys, when every one is: those need no `age` program. SSH keys
/// go through the program, which asks for a key's passphrase.
fn native_recipients(recipients: &[String]) -> Option<Vec<age::x25519::Recipient>> {
    recipients.iter().map(|r| r.parse().ok()).collect()
}

fn encrypt_natively(
    recipients: &[age::x25519::Recipient],
    plain: &[u8],
) -> Result<Vec<u8>, String> {
    let failed = |e: &dyn std::fmt::Display| format!("cannot encrypt: {e}");
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|r| r as &dyn age::Recipient))
            .map_err(|e| failed(&e))?;
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).map_err(|e| failed(&e))?;
    writer.write_all(plain).map_err(|e| failed(&e))?;
    writer.finish().map_err(|e| failed(&e))?;
    Ok(out)
}

/// The identities in `files` when each holds only age's own keys, as a home's key file does.
fn native_identities(files: &[PathBuf]) -> Option<Vec<age::x25519::Identity>> {
    let mut identities = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(file).ok()?;
        let keys = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'));
        for key in keys {
            identities.push(key.parse().ok()?);
        }
    }
    (!identities.is_empty()).then_some(identities)
}

fn decrypt_natively(identities: &[age::x25519::Identity], bytes: &[u8]) -> Result<Vec<u8>, String> {
    let decryptor = age::Decryptor::new(bytes).map_err(|e| e.to_string())?;
    let mut reader = decryptor
        .decrypt(identities.iter().map(|i| i as &dyn age::Identity))
        .map_err(|e| e.to_string())?;
    let mut plain = Vec::new();
    reader.read_to_end(&mut plain).map_err(|e| e.to_string())?;
    Ok(plain)
}

/// Runs `age` with `input` on stdin and returns its output.
fn age(command: &mut Command, input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run age: {e}"))?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input)
        .map_err(|e| format!("cannot write to age: {e}"))?;
    let output = child
        .wait_with_output()
        .map_err(|e| format!("age failed: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// What `--from` gave as the new contents of `name`. An empty one is refused: an empty file or a
/// pipe with nothing in it would otherwise empty the secret.
fn replacement(name: &str, given: Vec<u8>) -> Result<Vec<u8>, String> {
    if given.is_empty() {
        Err(format!("nothing to put in {name}, so it is unchanged"))
    } else {
        Ok(given)
    }
}

/// Opens `contents` in $VISUAL or $EDITOR and returns what was saved.
fn edit_in_editor(name: &str, contents: &[u8]) -> Result<Vec<u8>, String> {
    let dir = private_dir()?;
    let path = dir.path().join(name);
    std::fs::write(&path, contents).map_err(|e| format!("{}: {e}", path.display()))?;
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_owned());
    // The editor may have arguments, as in `code --wait`, so the shell splits it.
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path)
        .status()
        .map_err(|e| format!("cannot run the editor: {e}"))?;
    if !status.success() {
        return Err(format!("the editor failed ({status}); {name} is unchanged"));
    }
    std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))
}

/// A directory only this user can read, preferably on the user's runtime tmpfs, for decrypted
/// contents.
fn private_dir() -> Result<tempfile::TempDir, String> {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(runtime) => tempfile::tempdir_in(runtime),
        None => tempfile::tempdir(),
    }
    .map_err(|e| format!("cannot create a private directory: {e}"))
}

/// A configuration whose secrets may not exist yet, as when creating one.
struct Editing(Sourced<DirFs>);

impl ConfigFs for Editing {
    fn read(&self, path: &str) -> io::Result<String> {
        self.0.read(path)
    }

    fn read_bytes(&self, path: &str) -> io::Result<Vec<u8>> {
        match self.0.read_bytes(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            read => read,
        }
    }

    fn toml_files(&self, dir: &str) -> io::Result<Vec<String>> {
        self.0.toml_files(dir)
    }

    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>> {
        self.0.subdirs(dir)
    }

    fn display(&self, path: &str) -> String {
        self.0.display(path)
    }

    fn source(&self, name: &str, url: &str) -> Result<Box<dyn ConfigFs>, String> {
        self.0.source(name, url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;

    #[test]
    fn nothing_on_stdin_leaves_a_secret_as_it_was() {
        let error = replacement("key", Vec::new()).unwrap_err();
        assert!(error.contains("key, so it is unchanged"), "{error}");
        assert_eq!(replacement("key", b"x".to_vec()).unwrap(), b"x");
    }

    #[test]
    fn age_keys_encrypt_and_decrypt_without_the_age_program() {
        let dir = tempfile::tempdir().unwrap();
        let identity = age::x25519::Identity::generate();
        let key = dir.path().join("key");
        std::fs::write(
            &key,
            format!("# a key\n{}\n", identity.to_string().expose_secret()),
        )
        .unwrap();
        let file = dir.path().join("token.age");
        encrypt_to(
            &[identity.to_public().to_string()],
            "token",
            b"tok-123",
            &file,
        )
        .unwrap();
        assert_eq!(decrypt(&file, &[key]).unwrap(), b"tok-123");
    }

    #[test]
    fn secrets_made_together_are_made_once_and_never_by_halves() {
        let dir = tempfile::tempdir().unwrap();
        let identity = age::x25519::Identity::generate();
        let key = dir.path().join("key");
        std::fs::write(&key, identity.to_string().expose_secret()).unwrap();
        let declared = |name: &str| {
            let declared = Declared {
                file: dir.path().join(format!("{name}.age")),
                recipients: vec![identity.to_public().to_string()],
            };
            (name.to_owned(), declared)
        };
        let mut secrets = Secrets {
            option: "system.secret_recipients",
            recipients: Vec::new(),
            declared: BTreeMap::from([declared("ca"), declared("token")]),
            generators: vec![Generator {
                secrets: ["ca".to_owned(), "token".to_owned()].into(),
                text: "#!/bin/sh\necho ca > ca\necho \"token of $(read -r x < ca; echo $x)\" > token\n"
                    .into(),
                uses: Default::default(),
                input: Value::Table(Default::default()),
            }],
            model: Model::default(),
        };
        let made =
            |name: &str| decrypt(&dir.path().join(name), std::slice::from_ref(&key)).unwrap();
        secrets.generate(dir.path()).unwrap();
        assert_eq!(made("token.age"), b"token of ca\n");

        let before = std::fs::read(dir.path().join("ca.age")).unwrap();
        secrets.generate(dir.path()).unwrap();
        assert_eq!(std::fs::read(dir.path().join("ca.age")).unwrap(), before);

        // A role with only one of them has nothing to make once that one is there.
        let ca = secrets.declared.remove("ca").unwrap();
        secrets.generate(dir.path()).unwrap();
        secrets.declared.insert("ca".into(), ca);

        std::fs::remove_file(dir.path().join("token.age")).unwrap();
        let half = secrets.generate(dir.path()).unwrap_err();
        assert!(half.contains("together with `ca`, which exists"), "{half}");

        std::fs::remove_file(dir.path().join("ca.age")).unwrap();
        secrets.declared.remove("ca");
        let other = secrets.generate(dir.path()).unwrap_err();
        assert!(
            other.contains("`ca` and `token` are made together"),
            "{other}"
        );
        assert!(other.contains("`--role`"), "{other}");

        secrets.declared.extend([declared("ca")]);
        let good = secrets.declared["token"].recipients.clone();
        secrets.declared.get_mut("token").unwrap().recipients = vec!["age1nobody".into()];
        secrets.generate(dir.path()).unwrap_err();
        assert!(
            !dir.path().join("ca.age").exists(),
            "the half that worked is gone"
        );
        secrets.declared.get_mut("token").unwrap().recipients = good;

        secrets.generators[0].text = "#!/bin/sh\necho ca > ca\n".into();
        let unwritten = secrets.generate(dir.path()).unwrap_err();
        assert!(unwritten.contains("didn't write it"), "{unwritten}");
        assert!(!dir.path().join("ca.age").exists());
    }

    #[test]
    fn ssh_keys_are_left_to_the_age_program() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("id_ed25519");
        std::fs::write(&key, "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n").unwrap();
        assert!(native_identities(&[key]).is_none());
        assert!(native_identities(&[]).is_none());
        let ssh =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIzm5RyD+1nfy1LquvkEog4SZtPgdhzjr49jSC8PAinp";
        assert!(native_recipients(&[ssh.to_owned()]).is_none());
    }
}
