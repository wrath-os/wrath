//! Installing a machine: laying out its disks from the `storage` layout the `disks` module
//! renders, then putting the system on them.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use wrath_build::process;
use wrath_build::whole;
use wrath_eval::Value;
use wrath_model::Model;

use crate::recovery::Keep;
use crate::{generations, machine};

/// A partition of the layout, as the `disks` module renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub label: String,
    pub disk: String,
    pub device: i64,
    /// Such as `1G`, or `rest`.
    pub size: String,
    /// The filesystem on just this partition, or empty when a filesystem spans it.
    pub format: String,
    pub encrypt: bool,
    /// It holds base, the machine's own live system, which install and switches write.
    pub base: bool,
}

/// The partition of `model`'s disks that holds base, if one does.
pub fn base_partition(model: &Model) -> Option<Partition> {
    partitions(model.base.get("storage")?)
        .into_iter()
        .find(|partition| partition.base)
}

/// The partitions in `storage`, in the order they go on their disks.
pub fn partitions(storage: &Value) -> Vec<Partition> {
    list(storage, "partitions")
        .iter()
        .filter(|item| matches!(item, Value::Table(_)))
        .map(|item| Partition {
            label: text(item, "label"),
            disk: text(item, "disk"),
            device: match field(item, "device") {
                Value::Int(n) => *n,
                _ => 0,
            },
            size: text(item, "size"),
            format: text(item, "format"),
            encrypt: matches!(field(item, "encrypt"), Value::Bool(true)),
            base: matches!(field(item, "base"), Value::Bool(true)),
        })
        .collect()
}

/// systemd-repart's definition files for device `device` of disk `disk`, by file name: one per
/// partition, numbered so repart lays them out in order. Encrypted partitions repart formats take
/// their key from its `--key-file`.
pub fn repart_definitions(
    partitions: &[Partition],
    disk: &str,
    device: i64,
) -> Vec<(String, String)> {
    partitions
        .iter()
        .filter(|partition| partition.disk == disk && partition.device == device)
        .enumerate()
        .map(|(i, partition)| {
            let kind = match partition.format.as_str() {
                "vfat" => "esp",
                "swap" => "swap",
                _ => "linux-generic",
            };
            let mut text = format!("[Partition]\nType={kind}\nLabel={}\n", partition.label);
            if partition.size != "rest" {
                let bytes = bytes(&partition.size);
                text.push_str(&format!("SizeMinBytes={bytes}\nSizeMaxBytes={bytes}\n"));
            }
            // repart encrypts only what it formats; wrath encrypts the partitions a filesystem
            // spans itself, before creating the filesystem across them.
            if !partition.format.is_empty() {
                if partition.encrypt {
                    text.push_str("Encrypt=key-file\n");
                }
                text.push_str(&format!("Format={}\n", partition.format));
            }
            (format!("{:02}-{}.conf", i + 10, partition.label), text)
        })
        .collect()
}

/// A size as the `disks` module checked it, such as `512M`, in bytes.
fn bytes(size: &str) -> u64 {
    let (number, unit) = size.split_at(size.len().saturating_sub(1));
    let shift = match unit {
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => 0,
    };
    number.parse::<u64>().unwrap_or(0) << shift
}

/// How `wrath install` was asked to install.
pub struct Install<'a> {
    pub config: &'a Path,
    /// Each disk of the layout with its devices, in order.
    pub disks: BTreeMap<String, Vec<PathBuf>>,
    /// The machine's name, recorded on it.
    pub name: Option<&'a str>,
    pub role: Option<&'a str>,
    /// The hardware profile the machine is, recorded on it.
    pub hardware: Option<&'a str>,
    /// Where the disks' passphrase is, instead of asking for it.
    pub passphrase: Option<&'a Path>,
    /// An age identity that decrypts the machine's keys, which stays where install runs.
    pub identity: Option<&'a Path>,
    /// Where the passphrase the machine's keys are encrypted to is, instead of asking for it.
    pub key_passphrase: Option<&'a Path>,
    /// Where the new system is mounted while it's installed.
    pub target: &'a Path,
    /// Lay out disks that have partitions already, destroying them.
    pub wipe: bool,
    pub yes: bool,
    /// A system already built and in the store, installed instead of building one.
    pub prebuilt: Option<&'a Path>,
    /// Build a test generation, which the scenario harness can reach once it boots.
    pub test: bool,
    /// What the configuration was written from, whose password and repository are set once the
    /// system is on the disks.
    pub answers: Option<&'a crate::answers::Answers>,
    /// A starmole invite the new system joins its network with when it first starts.
    pub join: Option<&'a Path>,
    /// The machine's keys, decrypted already, each in a file named as the key: what
    /// `install --host` sent.
    pub keys: Option<&'a Path>,
    /// Nobody watches, so recovery keys are kept but never shown.
    pub unattended: bool,
}

/// The devices given with `--disk`, by the disk of the layout they're for. One given without a
/// name, `--disk /dev/vda`, is for the layout's only disk, which [`install`] works out.
pub fn disks(given: &[String]) -> BTreeMap<String, Vec<PathBuf>> {
    let mut disks: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for disk in given {
        let (name, device) = disk.split_once('=').unwrap_or(("", disk));
        disks
            .entry(name.to_owned())
            .or_default()
            .push(PathBuf::from(device));
    }
    disks
}

/// Lays out the disks the model's `storage` describes, mounts them at the target, and installs
/// the system on them.
pub fn install(model: Model, how: &Install) -> Result<ExitCode, String> {
    let storage = model
        .base
        .get("storage")
        .ok_or("the configuration describes no disks to install on; add them under `[disks]`")?;
    let on = |value: &Value, key| field(value, key) == &Value::Bool(true);
    let unlock = field(storage, "unlock");
    if on(unlock, "tpm2") {
        let secure_boot = model
            .base
            .get("boot")
            .is_some_and(|boot| on(boot, "secure_boot"));
        if let Some(warning) = crate::unlock::alone(secure_boot, on(unlock, "pin")) {
            crate::style::warning(warning);
        }
    }
    if how.wipe && crate::base::on_base() {
        return Err(
            "base runs from these disks, so install can't wipe them; the reset erased what \
             install lays out again"
                .into(),
        );
    }
    let partitions = partitions(storage);
    let disks = if how.disks.is_empty() {
        let base = base_partition(&model).filter(|_| crate::base::on_base());
        match_disks(storage, &list_blocks()?, how.wipe, base.as_ref())?
    } else {
        named(storage, &how.disks)?
    };
    check_disks(storage, &disks)?;
    let invite = how.join.map(|file| invite(file, &model)).transpose()?;
    let how = &Install { disks, ..*how };
    println!("installing onto:");
    for (disk, devices) in &how.disks {
        for (n, device) in devices.iter().enumerate() {
            let labels: Vec<&str> = partitions
                .iter()
                .filter(|p| &p.disk == disk && p.device == n as i64)
                .map(|p| p.label.as_str())
                .collect();
            println!("  {} as {disk}{n}: {}", device.display(), labels.join(", "));
        }
    }
    let what = if how.wipe {
        "erase these disks and install?"
    } else {
        "install?"
    };
    if !generations::confirmed(how.yes, what)? {
        println!("nothing changed");
        return Ok(ExitCode::SUCCESS);
    }
    let work = tempfile::tempdir().map_err(|e| format!("cannot create a work directory: {e}"))?;
    let key = work.path().join("key");
    // Disks with nothing encrypted on them need no passphrase, so none is asked for.
    let passphrase = match how.passphrase {
        _ if !partitions.iter().any(|partition| partition.encrypt) => String::new(),
        Some(file) => crate::machine_keys::read_passphrase(file)?,
        None => crate::machine_keys::new_passphrase("the disks")?,
    };
    // The machine's name, or its hostname, says which keys made ahead are its.
    let hostname = match model.options.get("system.hostname") {
        Some(Value::Str(hostname)) => Some(hostname.as_str()),
        _ => None,
    };
    let name = how.name.or(hostname);
    let keys = machine_keys(how, name)?;
    // Readable only by root, as systemd-repart and cryptsetup require of a key file.
    whole::draft::create_private(&key)
        .and_then(|mut file| file.write_all(passphrase.as_bytes()))
        .map_err(|e| format!("cannot keep the passphrase: {e}"))?;
    let system = match how.prebuilt {
        Some(system) => system.to_path_buf(),
        None => generations::build_generation(&model, how.test)?,
    };
    if crate::release::follow::chosen() {
        if !crate::release::follow::follows_releases(&model) {
            return Err(
                "the release's configuration lists no `updates.signed_by`, so the machine \
                 wouldn't follow releases once it's installed"
                    .to_owned(),
            );
        }
        crate::release::follow::check_system(&system, &model)?;
    }
    let result = lay_out(&partitions, storage, how, &key, work.path())
        // Before switching, which decrypts the secrets with them and seals the initrd's key.
        .and_then(|()| place_keys(how.target, &keys))
        .and_then(|()| crate::base::seal_identity(&model, &system, how.target))
        .and_then(|()| place_invite(how.target, invite.as_deref()))
        // After the host key, which the admins it's encrypted to are told apart from.
        .and_then(|()| recover(&model, &partitions, how, &key, name.unwrap_or_default()))
        .and_then(|()| initrd_ssh_key(how.target, &system))
        // Before switching too, which finds the machine's Secure Boot keys by its name.
        .and_then(|()| record_machine(how))
        .and_then(|()| crate::switching::install(&system, how.target))
        // So it never takes a release older than the one it was installed with.
        .and_then(|()| crate::release::follow::accepted_at(how.target))
        // A machine that follows `updates.from` never reads a copy, which would only go stale.
        .and_then(|()| match crate::config_from::follows(&model) {
            Some(_) => Ok(()),
            None => copy_configuration(how),
        })
        .and_then(|()| match how.answers {
            Some(answers) => crate::answers::settle(answers, &model, how.target),
            None => Ok(()),
        })
        .and_then(|()| match crate::state::State::of(&model) {
            Some(state) => state.move_into_keep(how.target),
            None => Ok(()),
        });
    let closed = close(&partitions, storage, how.target);
    result?;
    closed?;
    crate::base::installed()?;
    println!(
        "installed {} on the disks; it starts from them at the next boot",
        system.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// `given` with devices given without a name put under the layout's only disk.
fn named(
    storage: &Value,
    given: &BTreeMap<String, Vec<PathBuf>>,
) -> Result<BTreeMap<String, Vec<PathBuf>>, String> {
    let mut given = given.clone();
    let Some(unnamed) = given.remove("") else {
        return Ok(given);
    };
    let names: Vec<String> = match field(storage, "disks") {
        Value::Table(disks) => disks.keys().cloned().collect(),
        _ => Vec::new(),
    };
    match names.as_slice() {
        [only] => {
            given.entry(only.clone()).or_default().extend(unnamed);
            Ok(given)
        }
        _ => Err(format!(
            "the configuration has disks {}; name the one each device is for, as \
             `--disk NAME=/dev/...`",
            names.join(", ")
        )),
    }
}

/// A disk of the machine, as `lsblk` sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    /// How it's attached, such as `nvme` or `sata`, when lsblk knows.
    pub transport: String,
    /// It has a partition table or partitions already.
    pub partitioned: bool,
    /// Something on it is mounted, such as the live system install runs from.
    pub mounted: bool,
    /// Its partitions' labels.
    pub labels: Vec<String>,
}

/// The disks in `lsblk --json --bytes --output NAME,PATH,SIZE,TYPE,TRAN,PTTYPE,PARTLABEL,
/// MOUNTPOINTS`.
pub fn blocks(json: &str) -> Result<Vec<Block>, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("cannot read what lsblk says: {e}"))?;
    Ok(parsed["blockdevices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|device| device["type"] == "disk")
        .map(|device| Block {
            path: PathBuf::from(device["path"].as_str().unwrap_or_default()),
            name: device["name"].as_str().unwrap_or_default().to_owned(),
            size: device["size"].as_u64().unwrap_or(0),
            transport: device["tran"].as_str().unwrap_or_default().to_owned(),
            partitioned: !device["pttype"].is_null()
                || device["children"].as_array().is_some_and(|c| !c.is_empty()),
            mounted: mounted(device),
            labels: device["children"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part["partlabel"].as_str().map(str::to_owned))
                .collect(),
        })
        .collect())
}

fn mounted(device: &serde_json::Value) -> bool {
    let here = device["mountpoints"]
        .as_array()
        .is_some_and(|points| points.iter().any(|point| !point.is_null()));
    here || device["children"]
        .as_array()
        .is_some_and(|children| children.iter().any(mounted))
}

/// The machine's disks for each disk the layout describes: those it names by path, or those of
/// the kind and size it asks for. Disks with partitions count only with `wipe`, and mounted ones
/// never do. More disks fitting than a description wants is an error, rather than a guess.
/// On base, `base` is its partition, and the disk holding it fits the disk it names, though base
/// runs from it: install lays out the rest of it again.
pub fn match_disks(
    storage: &Value,
    blocks: &[Block],
    wipe: bool,
    base: Option<&Partition>,
) -> Result<BTreeMap<String, Vec<PathBuf>>, String> {
    let Value::Table(disks) = field(storage, "disks") else {
        return Err("the configuration describes no disks".into());
    };
    let mut chosen: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut taken: Vec<PathBuf> = Vec::new();
    for (name, disk) in disks {
        let paths = strings(field(disk, "paths"));
        if !paths.is_empty() {
            chosen.insert(name.clone(), paths.iter().map(PathBuf::from).collect());
            continue;
        }
        let count = match field(disk, "count") {
            Value::Int(n) => *n as usize,
            _ => 1,
        };
        let kind = text(disk, "kind");
        let at_least = text(disk, "at_least");
        let least = bytes(&at_least);
        let fits: Vec<&Block> = blocks
            .iter()
            .filter(|block| {
                let runs_base = base
                    .is_some_and(|base| base.disk == *name && block.labels.contains(&base.label));
                runs_base || !block.mounted && (wipe || !block.partitioned)
            })
            .filter(|block| block.size >= least && !taken.contains(&block.path))
            .filter(|block| match kind.as_str() {
                "nvme" => block.transport == "nvme" || block.name.starts_with("nvme"),
                "sata" => block.transport == "sata",
                "virtio" => block.name.starts_with("vd"),
                _ => true,
            })
            .collect();
        if fits.len() != count {
            let wanted = describe(count, &kind, &at_least);
            let listed: Vec<String> = fits
                .iter()
                .map(|block| format!("{} ({}G)", block.path.display(), block.size >> 30))
                .collect();
            let found = if listed.is_empty() {
                "none".to_owned()
            } else {
                listed.join(", ")
            };
            let hint = if fits.len() < count && !wipe {
                "; disks with partitions count with `--wipe`"
            } else {
                ""
            };
            return Err(format!(
                "the disk `{name}` is {wanted}, and this machine has {} that fit: {found}{hint}; \
                 name them with `--disk {name}=/dev/...`",
                fits.len()
            ));
        }
        let paths: Vec<PathBuf> = fits.iter().map(|block| block.path.clone()).collect();
        taken.extend(paths.iter().cloned());
        chosen.insert(name.clone(), paths);
    }
    Ok(chosen)
}

/// What a disk description asks for, such as `2 nvme disks of at least 500G`.
fn describe(count: usize, kind: &str, at_least: &str) -> String {
    let kind = if kind == "any" || kind.is_empty() {
        String::new()
    } else {
        format!("{kind} ")
    };
    let plural = if count == 1 { "" } else { "s" };
    let size = if at_least.is_empty() {
        String::new()
    } else {
        format!(" of at least {at_least}")
    };
    format!("{count} {kind}disk{plural}{size}")
}

/// The machine's disks, as `lsblk` lists them.
pub(crate) fn list_blocks() -> Result<Vec<Block>, String> {
    let output = Command::new("lsblk")
        .args([
            "--json",
            "--bytes",
            "--output",
            "NAME,PATH,SIZE,TYPE,TRAN,PTTYPE,PARTLABEL,MOUNTPOINTS",
        ])
        .output()
        .map_err(|e| format!("cannot run lsblk: {e}"))?;
    blocks(&String::from_utf8_lossy(&output.stdout))
}

/// Checks there are devices for every disk the layout has, as many as it wants.
fn check_disks(storage: &Value, given: &BTreeMap<String, Vec<PathBuf>>) -> Result<(), String> {
    let Value::Table(storage) = storage else {
        return Err("the disks layout isn't a table".into());
    };
    let Some(Value::Table(disks)) = storage.get("disks") else {
        return Err("the configuration describes no disks".into());
    };
    for (name, disk) in disks {
        let count = match field(disk, "count") {
            Value::Int(n) => *n as usize,
            _ => 1,
        };
        let devices = given.get(name).map_or(0, Vec::len);
        if devices != count {
            return Err(format!(
                "the disk `{name}` has {count} device(s), and {devices} were given; give them \
                 as `--disk {name}=/dev/...`"
            ));
        }
    }
    if let Some(unknown) = given.keys().find(|name| !disks.contains_key(*name)) {
        return Err(format!("the configuration has no disk `{unknown}`"));
    }
    Ok(())
}

/// Partitions each device with systemd-repart, opens what's encrypted, creates the filesystems
/// that span partitions, and mounts everything under the target, recording there the id of each
/// encrypted volume's key.
fn lay_out(
    partitions: &[Partition],
    storage: &Value,
    how: &Install,
    key: &Path,
    work: &Path,
) -> Result<(), String> {
    for (disk, devices) in &how.disks {
        for (n, device) in devices.iter().enumerate() {
            let definitions = work.join(format!("{disk}{n}"));
            std::fs::create_dir_all(&definitions).map_err(|e| e.to_string())?;
            for (name, text) in repart_definitions(partitions, disk, n as i64) {
                whole::draft::write(definitions.join(name), text).map_err(|e| e.to_string())?;
            }
            println!("partitioning {}", device.display());
            run(Command::new("systemd-repart")
                .arg("--dry-run=no")
                // On base, the ESP and base's partition stay, and the rest is laid out again.
                .arg(if crate::base::on_base() {
                    "--empty=allow"
                } else if how.wipe {
                    "--empty=force"
                } else {
                    "--empty=require"
                })
                .arg(format!("--definitions={}", definitions.display()))
                .arg(format!("--key-file={}", key.display()))
                .arg(device))?;
        }
    }
    run(Command::new("udevadm").arg("settle"))?;
    for partition in partitions
        .iter()
        .filter(|p| p.encrypt && p.format.is_empty())
    {
        println!("encrypting {}", partition.label);
        run(Command::new("cryptsetup")
            .args(["luksFormat", "--batch-mode", "--key-file"])
            .arg(key)
            .arg(format!("/dev/disk/by-partlabel/{}", partition.label)))?;
    }
    let mut volume_keys = BTreeMap::new();
    for partition in partitions.iter().filter(|p| p.encrypt) {
        let device = format!("/dev/disk/by-partlabel/{}", partition.label);
        run(Command::new("cryptsetup")
            .args(["open", "--key-file"])
            .arg(key)
            .arg(&device)
            .arg(&partition.label))?;
        let id = crate::volume_keys::id_of(&device, &partition.label, key, work)?;
        volume_keys.insert(partition.label.clone(), id);
    }
    let unlock = field(storage, "unlock");
    if matches!(field(unlock, "tpm2"), Value::Bool(true)) {
        let pcrs: Vec<String> = match field(unlock, "pcrs") {
            Value::List(items) => items.iter().map(ToString::to_string).collect(),
            _ => Vec::new(),
        };
        let pin = match field(unlock, "pin") {
            Value::Bool(true) => Some(crate::unlock::new_pin()?),
            _ => None,
        };
        for partition in partitions.iter().filter(|p| p.encrypt) {
            println!("letting the TPM unlock {}", partition.label);
            let mut enroll = Command::new("systemd-cryptenroll");
            if let Some(pin) = &pin {
                enroll.arg("--tpm2-with-pin=yes").env("NEWPIN", pin);
            }
            run(enroll
                .arg(format!("--unlock-key-file={}", key.display()))
                .arg("--tpm2-device=auto")
                .arg(format!("--tpm2-pcrs={}", pcrs.join("+")))
                .arg(format!("/dev/disk/by-partlabel/{}", partition.label)))?;
        }
    }
    if matches!(field(unlock, "fido2"), Value::Bool(true)) {
        for partition in partitions.iter().filter(|p| p.encrypt) {
            println!(
                "letting the security key unlock {}: touch it when it blinks",
                partition.label
            );
            run(Command::new("systemd-cryptenroll")
                .arg(format!("--unlock-key-file={}", key.display()))
                .arg("--fido2-device=auto")
                .arg(format!("/dev/disk/by-partlabel/{}", partition.label)))?;
        }
    }
    for spanning in list(storage, "spanning") {
        let members = strings(field(spanning, "members"));
        let name = text(spanning, "name");
        let raid = text(spanning, "raid");
        println!("making the {name} filesystem");
        if text(spanning, "format") == "zfs" {
            make_pool(
                &name,
                &raid,
                &members,
                &strings(field(spanning, "subvolumes")),
            )?;
            continue;
        }
        run(Command::new("mkfs.btrfs")
            .args([
                "--force",
                "--label",
                &name,
                "--data",
                &raid,
                "--metadata",
                &raid,
            ])
            .args(&members))?;
        // The kernel only mounts a filesystem across disks once it knows every member; udev would
        // tell it in time, but install doesn't wait for udev.
        run(Command::new("modprobe").arg("btrfs"))?;
        run(Command::new("btrfs")
            .args(["device", "scan"])
            .args(&members))?;
        let scratch = work.join(format!("fs-{name}"));
        std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
        run(Command::new("mount").arg(&members[0]).arg(&scratch))?;
        for subvolume in strings(field(spanning, "subvolumes")) {
            run(Command::new("btrfs")
                .args(["subvolume", "create"])
                .arg(scratch.join(&subvolume)))?;
        }
        run(Command::new("umount").arg(&scratch))?;
    }
    println!("mounting the new system at {}", how.target.display());
    let mut mounts = list(storage, "mounts").to_vec();
    // A mount point is made inside the filesystem mounted above it.
    mounts.sort_by_key(|mount| text(mount, "path").matches('/').count());
    for mount in mounts
        .iter()
        .filter(|mount| text(mount, "format") != "swap")
    {
        let at = how.target.join(text(mount, "path").trim_start_matches('/'));
        std::fs::create_dir_all(&at).map_err(|e| format!("{}: {e}", at.display()))?;
        let options = strings(field(mount, "options")).join(",");
        let mut command = Command::new("mount");
        command.args(["-t", &text(mount, "format")]);
        if !options.is_empty() {
            command.args(["-o", &options]);
        }
        run(command.arg(text(mount, "device")).arg(&at))?;
    }
    // Before switching, which pins each volume to its key in the images it signs.
    if volume_keys.is_empty() {
        return Ok(());
    }
    crate::volume_keys::record(how.target, &volume_keys)
}

/// The machine's keys, made before install and kept encrypted in `secrets/machines/<name>/`,
/// decrypted, with the file each goes to in the new system: with the identity install was given,
/// which isn't copied anywhere, or else with the passphrase they were also encrypted to, from
/// `--key-passphrase-file` or asked for. Done before anything is written to the disks, so a key
/// that can't be decrypted stops install while nothing has changed. Keys `install --host` sent
/// are decrypted already.
fn machine_keys(how: &Install, name: Option<&str>) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let sealed = crate::base::unseal()?;
    let mut keys = match how.keys {
        Some(given) => given_keys(given)?,
        None => {
            let skip: Vec<&str> = sealed.iter().map(|(file, _)| *file).collect();
            decrypt_keys(how.config, name, how.identity, how.key_passphrase, &skip)?
        }
    };
    // On base, the keys sealed to this machine's TPM stand in for those not given.
    for (file, secret) in sealed {
        if !keys.iter().any(|(given, _)| *given == file) {
            keys.push((file, secret));
        }
    }
    Ok(keys)
}

/// The keys made ahead for machine `name` in the configuration at `config`, decrypted with
/// `identity`, or else with the passphrase in the file `key_passphrase` or asked for. Those going
/// to the files in `skip`, which the machine has sealed to its TPM, are left alone.
pub fn decrypt_keys(
    config: &Path,
    name: Option<&str>,
    identity: Option<&Path>,
    key_passphrase: Option<&Path>,
    skip: &[&str],
) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let Some(name) = name else {
        return Ok(Vec::new());
    };
    let dir = crate::machine_keys::dir(config, name);
    let mut passphrase = key_passphrase
        .map(crate::machine_keys::read_passphrase)
        .transpose()?;
    let mut keys = Vec::new();
    for (key, file) in crate::machine_keys::KEYS {
        if skip.contains(&file) {
            continue;
        }
        let encrypted = crate::machine_keys::to_recipients(&dir, key);
        let locked = crate::machine_keys::to_passphrase(&dir, key);
        let decrypted = match identity {
            Some(identity) if encrypted.is_file() => decrypt(&encrypted, identity)?,
            _ if locked.is_file() => unlock(&locked, name, &mut passphrase)?,
            _ if encrypted.is_file() => {
                return Err(format!(
                    "{} is encrypted; give `--identity` with a key that decrypts it",
                    encrypted.display()
                ));
            }
            _ => continue,
        };
        keys.push((file, decrypted));
    }
    Ok(keys)
}

/// The decrypted keys in `dir`, each in a file named as the key, with the file each goes to.
fn given_keys(dir: &Path) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let mut keys = Vec::new();
    for (key, file) in crate::machine_keys::KEYS {
        let path = dir.join(key);
        match std::fs::read(&path) {
            Ok(secret) => keys.push((file, secret)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(keys)
}

/// `file` decrypted with the age identity at `identity`.
fn decrypt(file: &Path, identity: &Path) -> Result<Vec<u8>, String> {
    process::output(
        Command::new("age")
            .args(["--decrypt", "--identity"])
            .arg(identity)
            .arg(file),
        &format!("cannot decrypt {}", file.display()),
    )
}

/// `file` decrypted with `passphrase`, asking for it on the terminal, three times at most, when
/// there's none yet. The passphrase that works is kept for the machine's other keys.
fn unlock(file: &Path, name: &str, passphrase: &mut Option<String>) -> Result<Vec<u8>, String> {
    let ciphertext = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    if let Some(given) = passphrase {
        return crate::machine_keys::unlock(&ciphertext, given)?
            .ok_or_else(|| format!("the passphrase doesn't decrypt {}", file.display()));
    }
    for _ in 0..3 {
        let tried = crate::host::read_password(&format!("Passphrase for {name}'s keys: "))?;
        if let Some(plaintext) = crate::machine_keys::unlock(&ciphertext, &tried)? {
            *passphrase = Some(tried);
            return Ok(plaintext);
        }
        eprintln!("that passphrase doesn't decrypt them");
    }
    Err(format!(
        "no passphrase given decrypts {}; `--identity` with a key it's encrypted to does too",
        file.display()
    ))
}

/// Makes a recovery key for each encrypted partition and keeps them as `unlock.recovery` says.
fn recover(
    model: &Model,
    partitions: &[Partition],
    how: &Install,
    key: &Path,
    name: &str,
) -> Result<(), String> {
    let Some(storage) = model.base.get("storage") else {
        return Ok(());
    };
    let recovery = field(field(storage, "unlock"), "recovery");
    let keep = Keep::of(&text(recovery, "keep"), strings(field(recovery, "command")));
    let encrypted: Vec<&Partition> = partitions.iter().filter(|p| p.encrypt).collect();
    if keep == Keep::None || encrypted.is_empty() {
        return Ok(());
    }
    let mut keys = BTreeMap::new();
    for partition in encrypted {
        let device = format!("/dev/disk/by-partlabel/{}", partition.label);
        keys.insert(
            partition.label.clone(),
            crate::recovery::enroll(&device, key)?,
        );
    }
    let esp = list(storage, "mounts")
        .iter()
        .find(|mount| text(mount, "format") == "vfat")
        .map(|mount| how.target.join(text(mount, "path").trim_start_matches('/')));
    let recipients = model
        .base
        .get("secrets")
        .map(|secrets| strings(field(secrets, "recipients")))
        .unwrap_or_default();
    let machine = crate::recovery::Machine {
        name,
        root: how.target,
        esp: esp.as_deref(),
        recipients: &recipients,
        shown: !how.unattended,
    };
    crate::recovery::keep(&keys, &keep, &machine)
}

/// Writes the machine's decrypted `keys` into the new system at `target`, readable only by root,
/// with their public halves beside them.
fn place_keys(target: &Path, keys: &[(&str, Vec<u8>)]) -> Result<(), String> {
    for (file, secret) in keys {
        let key = target.join(file);
        let parent = key.parent().expect("keys are in a directory");
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        whole::replace(&key, secret, 0o600).map_err(|e| format!("{}: {e}", key.display()))?;
        let public = Command::new("ssh-keygen")
            .args(["-y", "-f"])
            .arg(&key)
            .output()
            .map_err(|e| format!("cannot run ssh-keygen: {e}"))?;
        if !public.status.success() {
            return Err(format!("{file} isn't an SSH key"));
        }
        let pub_file = key.with_extension("pub");
        whole::write(&pub_file, public.stdout)
            .map_err(|e| format!("{}: {e}", pub_file.display()))?;
        println!("placed the machine's {}", key.display());
    }
    Ok(())
}

/// Where the new system finds the starmole invite it joins with, which `starmole-join.service`
/// removes once it has.
const JOIN: &str = "etc/starmole/join";

/// The starmole invite in `file`, for a configuration that runs starmole: the file can be all
/// that `starmole invite` printed. Read before anything is written to the disks, so a wrong file
/// stops install while nothing has changed.
pub fn invite(file: &Path, model: &Model) -> Result<String, String> {
    if !model.units.contains_key("starmole-join.service") {
        return Err(
            "the configuration doesn't run starmole, so nothing would join with the \
                    invite; set `services.starmole.enable`"
                .to_owned(),
        );
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut invites = text
        .split_whitespace()
        .filter(|word| word.starts_with("starmole1:"));
    match (invites.next(), invites.next()) {
        (Some(invite), None) => Ok(invite.to_owned()),
        (None, _) => Err(format!(
            "{} has no starmole invite; make one with `starmole invite --name NAME --replace`",
            file.display()
        )),
        (Some(_), Some(_)) => Err(format!(
            "{} has more than one starmole invite; keep the one for this machine",
            file.display()
        )),
    }
}

/// Writes `invite` where the new system at `target` joins with it when it first starts, readable
/// only by root, like the node key beside it.
fn place_invite(target: &Path, invite: Option<&str>) -> Result<(), String> {
    let Some(invite) = invite else {
        return Ok(());
    };
    let file = target.join(JOIN);
    let dir = file.parent().expect("the invite is in a directory");
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    whole::replace(&file, format!("{invite}\n").as_bytes(), 0o600)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    println!("placed a starmole invite; the machine joins with it when it first starts");
    Ok(())
}

/// Makes the key the initrd's SSH server presents, for a machine whose disks unlock over SSH and
/// that had none made ahead, and prints its public half to check the first login against.
fn initrd_ssh_key(target: &Path, system: &Path) -> Result<(), String> {
    let key = target.join(wrath_build::graph::INITRD_SSH_KEY.trim_start_matches('/'));
    let wanted = std::fs::read_to_string(system.join("initrd-credentials")).unwrap_or_default();
    if !wanted.contains(wrath_build::graph::INITRD_SSH_KEY) || key.exists() {
        return Ok(());
    }
    let parent = key.parent().expect("keys are in a directory");
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let failed = |e: std::io::Error| format!("{}: {e}", key.display());
    let work = tempfile::tempdir_in(parent).map_err(failed)?;
    let draft = work.path().join("key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "initrd", "-f"])
        .arg(&draft)
        .status()
        .map_err(|e| format!("cannot run ssh-keygen: {e}"))?;
    if !made.success() {
        return Err(format!("ssh-keygen could not make {}", key.display()));
    }
    let public = std::fs::read_to_string(draft.with_extension("pub")).unwrap_or_default();
    // The key last, as one that's there is kept.
    whole::file(&draft.with_extension("pub"), &key.with_extension("pub"))
        .and_then(|()| whole::file(&draft, &key))
        .map_err(failed)?;
    println!("made the initrd's SSH key: {}", public.trim());
    Ok(())
}

/// Records the machine's role, name, hardware and disks on it, with what its entry in
/// `machines.toml` gives it, such as its address, so its first boot already has them.
fn record_machine(how: &Install) -> Result<(), String> {
    let installed = machine::Given {
        role: how.role.map(str::to_owned),
        name: how.name.map(str::to_owned),
        hardware: how.hardware.map(str::to_owned),
        values: BTreeMap::new(),
        disks: how
            .disks
            .iter()
            .map(|(disk, devices)| (disk.clone(), devices.iter().map(|d| stable(d)).collect()))
            .collect(),
    };
    let listed = how.name.and_then(|name| machine::listed(how.config, name));
    let given = match machine::role(&installed, listed.as_ref()) {
        Some(role) => machine::merge(installed, listed, &role)?,
        None => installed,
    };
    let file = how
        .target
        .join(machine::MACHINE_FILE.trim_start_matches('/'));
    machine::record(&file, &given)
}

/// Copies the configuration to where the machine applies it from.
fn copy_configuration(how: &Install) -> Result<(), String> {
    let etc = how.target.join("etc");
    std::fs::create_dir_all(&etc).map_err(|e| format!("{}: {e}", etc.display()))?;
    run(Command::new("cp")
        .arg("-rT")
        .arg(how.config)
        .arg(etc.join("wrath")))
}

/// A disk's name in `/dev/disk/by-id`, which stays the same across boots and other disks coming
/// and going, or its path when it has none there, as a virtual disk without a serial number.
fn stable(device: &Path) -> String {
    let resolved = device
        .canonicalize()
        .unwrap_or_else(|_| device.to_path_buf());
    let Ok(entries) = std::fs::read_dir("/dev/disk/by-id") else {
        return device.display().to_string();
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.canonicalize().is_ok_and(|target| target == resolved))
        .collect();
    // Names from the disk's model and serial read better than its WWN.
    names.sort_by_key(|path| path.to_string_lossy().contains("/wwn-"));
    names
        .first()
        .map_or(device, PathBuf::as_path)
        .display()
        .to_string()
}

/// Makes the ZFS pool `name` on `members`, mirrored for `raid1`, and its datasets. Nothing in it
/// mounts by itself: its datasets mount from fstab, as the configuration lists them.
fn make_pool(
    name: &str,
    raid: &str,
    members: &[String],
    datasets: &[String],
) -> Result<(), String> {
    run(Command::new("modprobe").arg("zfs"))?;
    let mut create = Command::new("zpool");
    create.args(["create", "-f", "-o", "ashift=12", "-o", "cachefile=none"]);
    for property in [
        "mountpoint=legacy",
        "compression=zstd",
        "acltype=posix",
        "xattr=sa",
    ] {
        create.args(["-O", property]);
    }
    create.arg(name);
    if raid == "raid1" {
        create.arg("mirror");
    }
    run(create.args(members))?;
    for dataset in datasets {
        run(Command::new("zfs")
            .args(["create", "-p"])
            .arg(format!("{name}/{dataset}")))?;
    }
    Ok(())
}

/// Unmounts the target and closes what was opened, after an install or a failed one. Pools are
/// exported, so the machine imports them as its own.
fn close(partitions: &[Partition], storage: &Value, target: &Path) -> Result<(), String> {
    let unmounted = run(Command::new("umount").arg("--recursive").arg(target));
    for spanning in list(storage, "spanning") {
        if text(spanning, "format") == "zfs" {
            let _ = run(Command::new("zpool")
                .arg("export")
                .arg(text(spanning, "name")));
        }
    }
    for partition in partitions.iter().filter(|p| p.encrypt) {
        let _ = run(Command::new("cryptsetup")
            .arg("close")
            .arg(&partition.label));
    }
    unmounted
}

/// The longest a disk tool may take. One waiting for something that never comes, such as a device
/// udev never announces, fails the install instead of hanging it.
const TOOL_TIMEOUT: Duration = Duration::from_secs(300);

fn run(command: &mut Command) -> Result<(), String> {
    run_within(command, TOOL_TIMEOUT)
}

fn list<'v>(value: &'v Value, key: &str) -> &'v [Value] {
    match field(value, key) {
        Value::List(items) => items,
        _ => &[],
    }
}

fn field<'v>(value: &'v Value, key: &str) -> &'v Value {
    static NOTHING: Value = Value::Bool(false);
    match value {
        Value::Table(fields) => fields.get(key).unwrap_or(&NOTHING),
        _ => &NOTHING,
    }
}

fn text(value: &Value, key: &str) -> String {
    match field(value, key) {
        Value::Str(text) => text.clone(),
        _ => String::new(),
    }
}

fn strings(value: &Value) -> Vec<String> {
    match value {
        Value::List(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::Str(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Runs `command` to completion within `timeout`, stopping it after that, so a program waiting for
/// something that never comes fails instead of hanging. What it prints goes to a file rather than
/// a pipe, so a process it leaves running can't hold things up either.
fn run_within(command: &mut Command, timeout: Duration) -> Result<(), String> {
    let shown = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let program = command.get_program().to_string_lossy().into_owned();
    let cannot_run = |e: std::io::Error| format!("cannot run {program}: {e}");
    let mut errors = tempfile::tempfile().map_err(cannot_run)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors.try_clone().map_err(cannot_run)?)
        .spawn()
        .map_err(cannot_run)?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("{program}: {e}"))? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "`{shown}` didn't finish within {} seconds, so wrath stopped it",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if status.success() {
        return Ok(());
    }
    let mut message = String::new();
    let _ = errors.seek(SeekFrom::Start(0));
    let _ = errors.read_to_string(&mut message);
    Err(format!("{program} failed: {}", message.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running_starmole() -> Model {
        let mut model = Model::default();
        model
            .units
            .insert("starmole-join.service".to_owned(), Default::default());
        model
    }

    #[test]
    fn an_invite_is_read_from_what_starmole_printed_for_a_configuration_running_starmole() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("invite");
        let printed =
            "invite for n1, valid 1d 0h; on the new node run:\n  starmole join starmole1:4ba8\n";
        std::fs::write(&file, printed).unwrap();
        assert_eq!(
            invite(&file, &running_starmole()).unwrap(),
            "starmole1:4ba8"
        );
        std::fs::write(&file, "starmole1:4ba8\n").unwrap();
        assert_eq!(
            invite(&file, &running_starmole()).unwrap(),
            "starmole1:4ba8"
        );
        let refused = invite(&file, &Model::default()).unwrap_err();
        assert!(refused.contains("doesn't run starmole"), "{refused}");
        std::fs::write(&file, "ssh-ed25519 AAAA\n").unwrap();
        let refused = invite(&file, &running_starmole()).unwrap_err();
        assert!(refused.contains("has no starmole invite"), "{refused}");
        std::fs::write(&file, "starmole1:4ba8\nstarmole1:77ee\n").unwrap();
        let refused = invite(&file, &running_starmole()).unwrap_err();
        assert!(refused.contains("more than one"), "{refused}");
        assert!(invite(&dir.path().join("none"), &running_starmole()).is_err());
    }

    #[test]
    fn an_invite_is_placed_readable_only_by_root() {
        let target = tempfile::tempdir().unwrap();
        place_invite(target.path(), None).unwrap();
        assert!(
            !target.path().join("etc").exists(),
            "nothing placed without one"
        );
        place_invite(target.path(), Some("starmole1:4ba8edda0c")).unwrap();
        let file = target.path().join(JOIN);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "starmole1:4ba8edda0c\n"
        );
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
    }

    #[test]
    fn install_records_what_machines_toml_gives_the_machine() {
        let config = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("machines.toml"),
            "w1 = { role = \"worker\", address = \"10.0.0.4\" }\n",
        )
        .unwrap();
        let mut how = Install {
            config: config.path(),
            disks: BTreeMap::new(),
            name: Some("w1"),
            role: None,
            hardware: Some("box"),
            passphrase: None,
            identity: None,
            key_passphrase: None,
            target: target.path(),
            wipe: false,
            yes: true,
            prebuilt: None,
            test: false,
            answers: None,
            join: None,
            unattended: false,
            keys: None,
        };
        record_machine(&how).unwrap();
        let file = target
            .path()
            .join(machine::MACHINE_FILE.trim_start_matches('/'));
        let given = machine::Given::read(&file).unwrap();
        assert_eq!(given.role.as_deref(), Some("worker"));
        assert_eq!(given.hardware.as_deref(), Some("box"));
        assert_eq!(
            given.values.get("address").map(String::as_str),
            Some("10.0.0.4")
        );
        how.role = Some("control-plane");
        let error = record_machine(&how).unwrap_err();
        assert!(error.contains("lists w1 as worker"), "{error}");
    }

    #[test]
    fn a_tool_that_hangs_is_stopped_and_one_that_fails_says_why() {
        let started = std::time::Instant::now();
        let err = run_within(Command::new("sleep").arg("30"), Duration::from_secs(1)).unwrap_err();
        assert_eq!(
            err,
            "`sleep 30` didn't finish within 1 seconds, so wrath stopped it"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        // A process the tool leaves running doesn't hold up the install.
        let script = "sleep 30 & echo nope >&2; exit 3";
        let err = run_within(
            Command::new("sh").args(["-c", script]),
            Duration::from_secs(5),
        );
        assert_eq!(err.unwrap_err(), "sh failed: nope");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    fn partition(label: &str, device: i64, size: &str, format: &str, encrypt: bool) -> Partition {
        Partition {
            label: label.into(),
            disk: "nvme".into(),
            device,
            size: size.into(),
            format: format.into(),
            encrypt,
            base: false,
        }
    }

    #[test]
    fn each_disk_gets_its_own_partitions_in_order() {
        let partitions = [
            partition("nvme0-esp", 0, "1G", "vfat", false),
            partition("nvme0-swap", 0, "16G", "swap", true),
            partition("nvme0-system", 0, "rest", "", true),
            partition("nvme1-system", 1, "rest", "", true),
        ];

        let first: Vec<String> = repart_definitions(&partitions, "nvme", 0)
            .into_iter()
            .map(|(name, text)| format!("{name}\n{text}"))
            .collect();
        insta::assert_snapshot!(first.join("\n"), @"
        10-nvme0-esp.conf
        [Partition]
        Type=esp
        Label=nvme0-esp
        SizeMinBytes=1073741824
        SizeMaxBytes=1073741824
        Format=vfat

        11-nvme0-swap.conf
        [Partition]
        Type=swap
        Label=nvme0-swap
        SizeMinBytes=17179869184
        SizeMaxBytes=17179869184
        Encrypt=key-file
        Format=swap

        12-nvme0-system.conf
        [Partition]
        Type=linux-generic
        Label=nvme0-system
        ");
        let second = repart_definitions(&partitions, "nvme", 1);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].0, "10-nvme1-system.conf");
    }

    #[test]
    fn sizes_are_bytes() {
        assert_eq!(bytes("512M"), 512 << 20);
        assert_eq!(bytes("1G"), 1 << 30);
        assert_eq!(bytes("2T"), 2 << 40);
    }

    #[test]
    fn a_machines_keys_decrypt_with_an_identity_or_their_passphrase_before_any_disk_changes() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let keys = config.join("secrets/machines/w-01");
        std::fs::create_dir_all(&keys).unwrap();
        let right = dir.path().join("right");
        let wrong = dir.path().join("wrong");
        std::fs::write(&right, "horse battery\n").unwrap();
        std::fs::write(&wrong, "staple\n").unwrap();
        let install = |key_passphrase| Install {
            config: &config,
            disks: BTreeMap::new(),
            name: None,
            role: None,
            hardware: None,
            passphrase: None,
            identity: None,
            key_passphrase,
            target: dir.path(),
            wipe: false,
            yes: true,
            prebuilt: None,
            test: false,
            answers: None,
            join: None,
            unattended: false,
            keys: None,
        };

        // No keys made ahead, or no name to find them by: nothing to place.
        assert_eq!(machine_keys(&install(None), Some("w-01")), Ok(Vec::new()));
        std::fs::write(keys.join("ssh_host_ed25519_key.age"), "").unwrap();
        assert_eq!(machine_keys(&install(None), None), Ok(Vec::new()));
        // Encrypted only to keys: an identity has to be given.
        let err = machine_keys(&install(None), Some("w-01")).unwrap_err();
        assert!(err.contains("give `--identity`"), "{err}");
        // Encrypted to a passphrase too: that decrypts it, and nothing else does.
        let locked = crate::machine_keys::lock(b"host key", "horse battery").unwrap();
        std::fs::write(keys.join("ssh_host_ed25519_key.passphrase.age"), locked).unwrap();
        assert_eq!(
            machine_keys(&install(Some(&right)), Some("w-01")),
            Ok(vec![("etc/ssh/ssh_host_ed25519_key", b"host key".to_vec())])
        );
        let err = machine_keys(&install(Some(&wrong)), Some("w-01")).unwrap_err();
        assert!(err.contains("doesn't decrypt"), "{err}");
        // Keys `install --host` decrypted elsewhere are taken as they are, whatever the
        // configuration has.
        let given = dir.path().join("given");
        std::fs::create_dir_all(&given).unwrap();
        std::fs::write(given.join("initrd_ed25519_key"), "initrd key").unwrap();
        let how = Install {
            keys: Some(&given),
            ..install(Some(&wrong))
        };
        assert_eq!(
            machine_keys(&how, Some("w-01")),
            Ok(vec![("etc/ssh/initrd_ed25519_key", b"initrd key".to_vec())])
        );
    }

    const LSBLK: &str = r#"{"blockdevices": [
      {"name": "sda", "path": "/dev/sda", "size": 32000000000, "type": "disk", "tran": "usb",
       "pttype": "dos", "mountpoints": [null],
       "children": [{"name": "sda1", "path": "/dev/sda1", "size": 31000000000, "type": "part",
         "tran": null, "pttype": "dos", "mountpoints": ["/iso"]}]},
      {"name": "nvme0n1", "path": "/dev/nvme0n1", "size": 1000204886016, "type": "disk",
       "tran": "nvme", "pttype": null, "mountpoints": [null]},
      {"name": "nvme1n1", "path": "/dev/nvme1n1", "size": 1000204886016, "type": "disk",
       "tran": "nvme", "pttype": "gpt", "mountpoints": [null],
       "children": [{"name": "nvme1n1p1", "path": "/dev/nvme1n1p1", "size": 1000, "type": "part",
         "tran": "nvme", "pttype": "gpt", "mountpoints": [null]}]},
      {"name": "sdb", "path": "/dev/sdb", "size": 256000000000, "type": "disk", "tran": "sata",
       "pttype": null, "mountpoints": [null]},
      {"name": "sr0", "path": "/dev/sr0", "size": 1000, "type": "rom", "tran": "sata",
       "pttype": null, "mountpoints": [null]}
    ]}"#;

    fn wanting(disks: &[(&str, i64, &str, &str)]) -> Value {
        let disks = disks
            .iter()
            .map(|(name, count, kind, at_least)| {
                let disk = BTreeMap::from([
                    ("count".to_owned(), Value::Int(*count)),
                    ("kind".to_owned(), Value::Str((*kind).into())),
                    ("at_least".to_owned(), Value::Str((*at_least).into())),
                    ("paths".to_owned(), Value::List(vec![])),
                ]);
                ((*name).to_owned(), Value::Table(disk))
            })
            .collect();
        Value::Table(BTreeMap::from([("disks".to_owned(), Value::Table(disks))]))
    }

    #[test]
    fn lsblk_says_which_disks_are_free() {
        let blocks = blocks(LSBLK).unwrap();
        let names: Vec<(&str, bool, bool)> = blocks
            .iter()
            .map(|b| (b.name.as_str(), b.partitioned, b.mounted))
            .collect();
        assert_eq!(
            names,
            [
                ("sda", true, true),
                ("nvme0n1", false, false),
                ("nvme1n1", true, false),
                ("sdb", false, false)
            ]
        );
    }

    #[test]
    fn disks_are_matched_by_kind_and_size_and_never_guessed() {
        let blocks = blocks(LSBLK).unwrap();
        let matched = |storage: &Value, wipe| match_disks(storage, &blocks, wipe, None);

        let one = matched(&wanting(&[("main", 1, "nvme", "500G")]), false).unwrap();
        assert_eq!(one["main"], [PathBuf::from("/dev/nvme0n1")]);

        let both = matched(&wanting(&[("nvme", 2, "nvme", "500G")]), true).unwrap();
        assert_eq!(both["nvme"].len(), 2);

        let err = matched(&wanting(&[("nvme", 2, "nvme", "500G")]), false).unwrap_err();
        assert_eq!(
            err,
            "the disk `nvme` is 2 nvme disks of at least 500G, and this machine has 1 that fit: \
             /dev/nvme0n1 (931G); disks with partitions count with `--wipe`; name them with \
             `--disk nvme=/dev/...`"
        );

        // The live system's USB stick is mounted, so it never fits, even with `--wipe`.
        let err = matched(&wanting(&[("main", 1, "any", "")]), true).unwrap_err();
        assert!(err.contains("has 3 that fit"), "{err}");
        assert!(!err.contains("/dev/sda "), "{err}");

        let split = matched(
            &wanting(&[("fast", 1, "nvme", "500G"), ("slow", 1, "sata", "100G")]),
            false,
        )
        .unwrap();
        assert_eq!(split["slow"], [PathBuf::from("/dev/sdb")]);
    }

    #[test]
    fn on_base_the_disk_base_runs_from_is_the_one_its_partition_names() {
        let lsblk = r#"{"blockdevices": [
          {"name": "vda", "path": "/dev/vda", "size": 8000000000, "type": "disk", "tran": null,
           "pttype": "gpt", "mountpoints": [null],
           "children": [{"name": "vda1", "path": "/dev/vda1", "size": 500000000, "type": "part",
             "partlabel": "main0-base", "mountpoints": ["/"]}]},
          {"name": "vdb", "path": "/dev/vdb", "size": 8000000000, "type": "disk", "tran": null,
           "pttype": "gpt", "mountpoints": [null],
           "children": [{"name": "vdb1", "path": "/dev/vdb1", "size": 500000000, "type": "part",
             "partlabel": "data0-x", "mountpoints": [null]}]}
        ]}"#;
        let blocks = blocks(lsblk).unwrap();
        let base = |disk: &str| Partition {
            label: format!("{disk}0-base"),
            disk: disk.into(),
            device: 0,
            size: "8G".into(),
            format: String::new(),
            encrypt: false,
            base: true,
        };
        let main = wanting(&[("main", 1, "any", "")]);
        let chosen = match_disks(&main, &blocks, false, Some(&base("main"))).unwrap();
        assert_eq!(chosen["main"], [PathBuf::from("/dev/vda")]);
        // Off base, or for another disk, it's mounted and partitioned like any other.
        assert!(match_disks(&main, &blocks, false, None).is_err());
        let other = wanting(&[("other", 1, "any", "")]);
        assert!(match_disks(&other, &blocks, false, Some(&base("main"))).is_err());
    }
}
