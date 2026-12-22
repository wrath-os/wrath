//! Base: the machine's own configuration as a live system, on a partition of its own, with a boot
//! menu entry beside its generations. A generation links the live system as `base`; install and
//! each switch write it to the partition when it changed. A machine with a TPM also keeps its
//! identity, sealed to that TPM, on the ESP, so base can reinstall it with nobody decrypting it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use wrath_build::whole;
use wrath_model::Model;

use crate::install::base_partition;

/// The entry for base, under the ESP. It never matches the default, `wrath-*`.
pub const ENTRY: &str = "loader/entries/base.conf";

/// The entry's name, as `systemctl reboot --boot-loader-entry=` takes it.
pub const ENTRY_NAME: &str = "base.conf";

/// Where base's kernel, initrd and the sealed identity are, under the ESP. Apart from
/// `EFI/wrath`, whose files the generations' entries own.
const DIR: &str = "EFI/base";

/// What base needs to know of the installed machine, under the ESP: its name, the keys that
/// sign reset requests and the partitions a reset erases.
const MACHINE: &str = "EFI/base/machine.json";

/// Where a reset request the agent took waits for base, under the ESP.
const RESET: &str = "EFI/base/reset";

/// The label of base's file system.
const LABEL: &str = "wrath-base";

/// What base's kernel command line has, beside the live system's own, so units can tell base
/// from an image.
const PARAM: &str = "wrath.base";

/// Writes base for `system`, switched to or installed at `root`: the live system it links as
/// `base` on the partition its disks name, then base's entry. Nothing is written when the entry
/// already starts that live system. The entry goes first and comes back last, so a write that
/// stops partway leaves no entry and the generations boot as before. A system without base has
/// its entry and files removed.
pub fn write(root: &Path, system: &Path) -> Result<(), String> {
    let esp = root.join("boot");
    if !esp.join("loader").is_dir() {
        return Ok(());
    }
    let entry = esp.join(ENTRY);
    let written = fs::read_to_string(&entry).ok();
    let model = crate::activate::model_of(system).ok();
    let label = model
        .as_ref()
        .and_then(base_partition)
        .map(|partition| partition.label);
    let (Ok(live), Some(label), Some(model)) = (fs::read_link(system.join("base")), label, model)
    else {
        if written.is_some() {
            remove(&entry)?;
            remove_files(&esp.join(DIR))?;
        }
        return Ok(());
    };
    describe(&esp, root, &model)?;
    if written.as_deref().is_some_and(|text| starts(text, &live)) {
        return Ok(());
    }
    if on_base() {
        // Its partition is the root base runs from now; the next switch writes it.
        println!("base runs now, so it's written again at the next switch");
        return Ok(());
    }
    println!("writing base, {}", live.display());
    remove(&entry)?;
    let device = PathBuf::from("/dev/disk/by-partlabel").join(&label);
    fill(root, system, &live, &device)?;
    let text = entry_text(&esp, root, &live, &label)?;
    whole::replace(&entry, text, 0o644).map_err(|e| format!("{}: {e}", entry.display()))?;
    whole::on_disk(&esp.join("loader/entries")).map_err(|e| format!("{}: {e}", esp.display()))
}

/// Whether base's entry `text` starts `live`.
fn starts(text: &str, live: &Path) -> bool {
    let init = format!("init={}/init", live.display());
    text.lines()
        .filter_map(|line| line.strip_prefix("options "))
        .any(|options| options.split(' ').any(|param| param == init))
}

/// Makes a file system on `device` and puts `live` on it as its only generation, with what it
/// needs from the store at `root`, using `system`'s tools.
fn fill(root: &Path, system: &Path, live: &Path, device: &Path) -> Result<(), String> {
    crate::activate::run(
        Command::new(system.join("bin/mke2fs"))
            .args(["-q", "-F", "-t", "ext4", "-L", LABEL])
            .arg(device),
    )?;
    mounted(device, |at| {
        crate::switching::copy_onto(root, live, at)?;
        for dir in wrath_build::image::ROOT_DIRS {
            let dir = at.join(dir);
            fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok(())
    })
}

/// Copies `system`, which the machine at `root` runs, to base's partition, with what it needs
/// from the store, so base can install it with nothing from the network.
pub fn carry(root: &Path, system: &Path) -> Result<(), String> {
    let on_root = root.join(system.strip_prefix("/").unwrap_or(system));
    let model = crate::activate::model_of(&on_root)?;
    let label = base_partition(&model)
        .ok_or("the system has no base partition")?
        .label;
    let device = root.join("dev/disk/by-partlabel").join(label);
    mounted(&device, |at| {
        crate::switching::copy_closure(root, system, at).map(drop)
    })
}

/// Runs `then` with the ext4 file system on `device` mounted, and unmounts it after, with what
/// was written on the disk.
fn mounted(device: &Path, then: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let at = tempfile::tempdir().map_err(|e| format!("cannot make a mount point: {e}"))?;
    rustix::mount::mount(
        device,
        at.path(),
        "ext4",
        rustix::mount::MountFlags::empty(),
        None,
    )
    .map_err(|e| format!("mounting {}: {e}", device.display()))?;
    let done = then(at.path()).inspect(|()| rustix::fs::sync());
    let unmounted = rustix::mount::unmount(at.path(), rustix::mount::UnmountFlags::empty())
        .map_err(|e| format!("unmounting {}: {e}", device.display()));
    if unmounted.is_err() {
        // Still mounted: removing the mount point would empty what's on it.
        let _ = at.keep();
    }
    done.and(unmounted)
}

/// Base's entry, with its kernel and initrd copied to the ESP first. Its command line is the live
/// system's, with its root on the partition labelled `label`.
fn entry_text(esp: &Path, root: &Path, live: &Path, label: &str) -> Result<String, String> {
    let on_root = |path: &Path| root.join(path.strip_prefix("/").unwrap_or(path));
    let system = on_root(live);
    let boot = crate::activate::Boot::of(&system)?;
    let dir = esp.join(DIR);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    remove_files(&dir)?;
    let kernel = crate::activate::esp_name(&boot.kernel);
    let initrd = crate::activate::esp_name(&boot.initrd);
    for (from, name) in [(&boot.kernel, &kernel), (&boot.initrd, &initrd)] {
        let to = dir.join(name);
        whole::draft::copy(on_root(from), &to).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    whole::on_disk(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let params = params(&boot.params.join(" "), label, live);
    let release = fs::read_to_string(system.join("etc/os-release")).unwrap_or_default();
    Ok(format!(
        "title {} (base)\nlinux /{DIR}/{kernel}\ninitrd /{DIR}/{initrd}\noptions {params}\n",
        wrath_build::image::release_name(&release),
    ))
}

/// Base's kernel command line: the live system's own, `own`, with its root on the partition
/// labelled `label` in place of an image's.
fn params(own: &str, label: &str, live: &Path) -> String {
    own.split_whitespace()
        .filter(|param| !param.starts_with("root=") && !param.starts_with("init="))
        .map(str::to_owned)
        .chain([
            format!("root=PARTLABEL={label}"),
            PARAM.to_owned(),
            format!("init={}/init", live.display()),
        ])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Seals the keys the installed system at `target` has, its SSH host key and the initrd's, to
/// this machine's TPM, onto its ESP, with `system`'s `systemd-creds`. Bound to the TPM alone, so
/// base, a different system, can open them on this machine and nowhere else. Nothing is sealed
/// without a TPM or base.
pub fn seal_identity(model: &Model, system: &Path, target: &Path) -> Result<(), String> {
    if base_partition(model).is_none() || !Path::new("/dev/tpmrm0").exists() {
        return Ok(());
    }
    let esp = target.join("boot");
    let dir = esp.join(DIR);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // On base, what it opened itself stays as it is, so a power cut has nothing to spoil.
    let kept = unseal()?;
    let mut sealed = false;
    for (key, file) in crate::machine_keys::KEYS {
        let secret = target.join(file);
        let text = match fs::read(&secret) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", secret.display())),
        };
        if kept.contains(&(file, text)) {
            continue;
        }
        let to = sealed_key(&esp, key);
        let draft = to.with_extension("new");
        crate::activate::run(
            Command::new(system.join("systemd/bin/systemd-creds"))
                .args(["encrypt", "--with-key=tpm2", "--tpm2-pcrs="])
                .arg(format!("--name={key}"))
                .arg(&secret)
                .arg(&draft),
        )?;
        whole::file(&draft, &to).map_err(|e| format!("{}: {e}", to.display()))?;
        sealed = true;
    }
    if sealed {
        println!("sealed the machine's identity to its TPM, for base");
    }
    Ok(())
}

/// The names of the machine's keys sealed on the ESP at `esp`, which base opens itself.
pub fn sealed(esp: &Path) -> Vec<&'static str> {
    crate::machine_keys::KEYS
        .iter()
        .map(|(key, _)| *key)
        .filter(|key| sealed_key(esp, key).is_file())
        .collect()
}

/// Where the machine's `key` is, sealed, on the ESP at `esp`.
fn sealed_key(esp: &Path, key: &str) -> PathBuf {
    esp.join(DIR).join(format!("{key}.cred"))
}

/// The machine's keys sealed on the ESP at `/boot`, opened with this machine's TPM, each with
/// the file it goes to. Only base has them to open.
pub fn unseal() -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    if !on_base() {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for (key, file) in crate::machine_keys::KEYS {
        let sealed = sealed_key(Path::new("/boot"), key);
        if !sealed.is_file() {
            continue;
        }
        let secret = wrath_build::process::output(
            Command::new("/run/system/systemd/bin/systemd-creds")
                .args(["decrypt", &format!("--name={key}")])
                .arg(&sealed)
                .arg("-"),
            &format!("cannot open {} with this machine's TPM", sealed.display()),
        )?;
        keys.push((file, secret));
    }
    Ok(keys)
}

/// What base needs to know of the installed machine, kept on the ESP.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Machine {
    name: String,
    /// The role and hardware profile it was installed as, which base installs it as again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hardware: Option<String>,
    /// The keys that may sign a reset request, `updates.signed_by`.
    signed_by: Vec<String>,
    /// The partitions a reset erases: all but the ESP and base's own.
    erase: Vec<Erase>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Erase {
    label: String,
    encrypted: bool,
}

impl Machine {
    fn of(model: &Model, given: crate::machine::Given, name: String) -> Machine {
        let erase = model
            .base
            .get("storage")
            .map(crate::install::partitions)
            .unwrap_or_default()
            .into_iter()
            .filter(|partition| !partition.base && partition.format != "vfat")
            .map(|partition| Erase {
                label: partition.label,
                encrypted: partition.encrypt,
            })
            .collect();
        let signed_by = crate::release::follow::Settings::of(model)
            .map(|settings| settings.signed_by)
            .unwrap_or_default();
        Machine {
            name,
            role: given.role,
            hardware: given.hardware,
            signed_by,
            erase,
        }
    }
}

/// Writes what base needs to know of the machine installed at `root`, running `model`, to the
/// ESP at `esp`, when it changed.
fn describe(esp: &Path, root: &Path, model: &Model) -> Result<(), String> {
    let given = crate::machine::Given::read(&root.join(crate::machine::MACHINE_FILE))?;
    let hostname = match model.options.get("system.hostname") {
        Some(wrath_eval::Value::Str(hostname)) => Some(hostname.clone()),
        _ => None,
    };
    let name = given.name.clone().or(hostname).unwrap_or_default();
    let machine = Machine::of(model, given, name);
    let text = serde_json::to_string_pretty(&machine).expect("JSON") + "\n";
    let file = esp.join(MACHINE);
    if fs::read_to_string(&file).is_ok_and(|written| written == text) {
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    whole::replace(&file, text, 0o644).map_err(|e| format!("{}: {e}", file.display()))
}

/// Puts a reset request the agent took on the ESP at `esp`, with its signature and the invite
/// base joins starmole with, for base to find at its next boot.
pub fn put_request(
    esp: &Path,
    text: &str,
    signature: &str,
    invite: Option<&str>,
) -> Result<(), String> {
    let dir = esp.join(RESET);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let _ = fs::remove_file(dir.join("invite"));
    let given = [
        ("request", Some(text)),
        ("request.sig", Some(signature)),
        ("invite", invite),
    ];
    for (name, text) in given {
        if let Some(text) = text {
            let file = dir.join(name);
            whole::replace(&file, text, 0o600).map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    whole::on_disk(&dir).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Whether this is base: the kernel command line says so.
pub fn on_base() -> bool {
    fs::read_to_string("/proc/cmdline")
        .is_ok_and(|line| line.split_whitespace().any(|param| param == PARAM))
}

/// `wrath base`, run by base as it starts: acts on the reset request the agent left on the ESP,
/// checked again against the keys the installed system wrote there. A reset erases the data
/// disks and installs the system the request names, or without one joins starmole with the invite
/// that came with it, as a pending machine for `install --host`; a wipe erases the sealed identity
/// too and powers off. Without a request it does nothing, as when base is chosen at the console.
///
/// Base is what the machine boots from before anything is erased until something is installed, and
/// the request stays until it's done, so after a power cut base starts over.
pub fn run() -> Result<(), String> {
    if !on_base() {
        return Err("this isn't base; `wrath base` runs as base starts".into());
    }
    let esp = Path::new("/boot");
    let dir = esp.join(RESET);
    let Ok(text) = fs::read_to_string(dir.join("request")) else {
        println!("no reset request, so base only waits for someone at the console or the network");
        return Ok(());
    };
    let (machine, request, kind) = check(esp, &text).inspect_err(|_| {
        // It won't pass at another boot either.
        let _ = forget_request(&dir);
    })?;
    let system = request.system.as_deref().map(stored);
    println!(
        "{} {}, as a signed request asks",
        kind.as_str(),
        machine.name
    );
    boot_by_default(ENTRY_NAME);
    erase(&machine.erase, request.clean)?;
    match kind {
        crate::reset::Kind::Reset => {
            if let Some(system) = system {
                return install(&machine, &system);
            }
            if let Ok(invite) = fs::read_to_string(dir.join("invite")) {
                rejoin(Path::new("/etc/starmole"), &invite)?;
                println!("joining starmole as a pending machine, for `wrath install --host`");
            }
            forget_request(&dir)
        }
        crate::reset::Kind::Wipe => {
            // What has to go goes before the request does, so a wipe cut short before that starts
            // over. After it, only base itself is left, which holds no secret.
            for (key, _) in crate::machine_keys::KEYS {
                remove(&sealed_key(esp, key))?;
            }
            // Asks the firmware to clear the TPM at the next boot, where it can: 5 is the physical
            // presence request to clear it. A kernel file, so nothing is kept to make durable.
            #[allow(clippy::disallowed_methods)]
            let _ = fs::write("/sys/class/tpm/tpm0/ppi/request", "5");
            forget_request(&dir)?;
            remove(&esp.join(ENTRY))?;
            boot_by_default("");
            remove_all(&esp.join(DIR))?;
            println!("wiped; powering off");
            crate::activate::run(
                Command::new("/run/system/systemd/bin/systemctl").args(["poweroff", "--no-block"]),
            )
        }
    }
}

/// The reset request in `text`, checked against what the ESP at `esp` says of the machine, with
/// what it asks. The system it names has to be on base already.
fn check(
    esp: &Path,
    text: &str,
) -> Result<(Machine, crate::reset::Request, crate::reset::Kind), String> {
    let signature = fs::read_to_string(esp.join(RESET).join("request.sig")).unwrap_or_default();
    let machine = fs::read_to_string(esp.join(MACHINE))
        .map_err(|e| format!("{MACHINE}: {e}"))
        .and_then(|text| serde_json::from_str::<Machine>(&text).map_err(|e| e.to_string()))?;
    let hardware = serde_json::json!({ "system": { "uuid":
        fs::read_to_string("/sys/class/dmi/id/product_uuid").unwrap_or_default().trim() } });
    // Base has a key of its own, so the node the request names was checked by the agent alone.
    let node = serde_json::from_str::<crate::reset::Request>(text)
        .ok()
        .and_then(|request| request.node);
    let me = crate::reset::Me {
        name: &machine.name,
        node: node.as_deref(),
        uuid: crate::machines::uuid(&hardware),
    };
    let keys = crate::reset::keys(&machine.signed_by)?;
    let (request, kind) = crate::reset::verify(text.as_bytes(), &signature, &keys, &me, None)?;
    if let Some(system) = &request.system {
        let needed = stored(system).join(crate::switching::MODEL);
        if !needed.is_file() {
            return Err(format!(
                "base has no {} to install with, so nothing was erased",
                needed.display()
            ));
        }
    }
    Ok((machine, request, kind))
}

/// Has starmole, whose files are in `dir`, join with `invite` when it starts. Base keeps its files
/// from one reset to the next, so what it was in the network last time goes: starmole joins only
/// when it has no certificate, and a node key is made for each reset.
fn rejoin(dir: &Path, invite: &str) -> Result<(), String> {
    for name in ["cert", "peers", "identity.key"] {
        remove(&dir.join(name))?;
    }
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let join = dir.join("join");
    whole::replace(&join, invite, 0o600).map_err(|e| format!("{}: {e}", join.display()))
}

/// The path of `system`, a name in the store.
fn stored(system: &str) -> PathBuf {
    Path::new(wrath_build::store::STORE_DIR).join(system)
}

/// Ends a reset once a system is on the disks, whoever installed it: the request goes, so choosing
/// base later doesn't erase that system, and the machine boots its generations again. Does nothing
/// away from base.
pub fn installed() -> Result<(), String> {
    if on_base() {
        forget_request(&Path::new("/boot").join(RESET))?;
        boot_by_default("");
    }
    Ok(())
}

/// Removes the reset request in `dir`, itself first: without it the rest does nothing.
fn forget_request(dir: &Path) -> Result<(), String> {
    for name in ["request", "request.sig", "invite"] {
        remove(&dir.join(name))?;
    }
    Ok(())
}

/// Has the boot loader start `entry` at every boot, before what `loader.conf` says, or with none
/// go by that again. Firmware that keeps no such setting only makes a reset need a person when
/// it's cut short, so it goes on.
fn boot_by_default(entry: &str) {
    let set = crate::activate::run(
        Command::new("/run/system/systemd/bin/bootctl").args(["set-default", entry]),
    );
    if let Err(e) = set {
        crate::style::warning(&format!(
            "cannot set what the machine boots by default: {e}"
        ));
    }
}

/// Installs `system` on the disks a reset erased, as the machine described in `machine`, with the
/// keys sealed to its TPM, and boots it. The disks get a passphrase nobody is told: the TPM
/// unlocks them, and a recovery key, where the configuration keeps one, opens them without it.
/// The installed system signs in to starmole by its identity once it's up.
fn install(machine: &Machine, system: &Path) -> Result<(), String> {
    let passphrase = Path::new("/run/wrath-base-passphrase");
    let mut random = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut random))
        .map_err(|e| format!("cannot make a passphrase: {e}"))?;
    let text: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    whole::replace(passphrase, text, 0o600)
        .map_err(|e| format!("{}: {e}", passphrase.display()))?;
    let mut install = Command::new("/run/system/bin/wrath");
    install
        .args(["install", "--yes", "--unattended", "--config"])
        .arg(system.join(wrath_build::graph::CONFIGURATION))
        .arg(format!("--built={}", system.display()))
        .arg(format!("--passphrase-file={}", passphrase.display()))
        .arg(format!("--name={}", machine.name));
    for (flag, value) in [("role", &machine.role), ("hardware", &machine.hardware)] {
        if let Some(value) = value {
            install.arg(format!("--{flag}={value}"));
        }
    }
    println!("installing {} again", machine.name);
    let installed = crate::activate::run(&mut install);
    let _ = fs::remove_file(passphrase);
    installed?;
    println!("installed; rebooting into it");
    crate::activate::run(
        Command::new("/run/system/systemd/bin/systemctl").args(["reboot", "--no-block"]),
    )
}

/// Erases the partitions in `erase`: an encrypted one's keys, every one's signatures, and with
/// `clean` every block, then takes them off their disks, so install lays them out again.
fn erase(erase: &[Erase], clean: bool) -> Result<(), String> {
    let tool = |name: &str| Command::new(Path::new("/run/system/bin").join(name));
    for partition in erase {
        let device = Path::new("/dev/disk/by-partlabel").join(&partition.label);
        let Ok(device) = fs::canonicalize(&device) else {
            println!("{} isn't there", partition.label);
            continue;
        };
        println!("erasing {}", partition.label);
        let luks = partition.encrypted
            && tool("cryptsetup")
                .arg("isLuks")
                .arg(&device)
                .status()
                .is_ok_and(|status| status.success());
        if luks {
            crate::activate::run(
                tool("cryptsetup")
                    .args(["erase", "--batch-mode"])
                    .arg(&device),
            )?;
        }
        crate::activate::run(tool("wipefs").args(["--all", "--quiet"]).arg(&device))?;
        if clean && crate::activate::run(tool("blkdiscard").arg("--force").arg(&device)).is_err() {
            crate::style::warning(&format!("{} can't discard its blocks", partition.label));
        }
        let (disk, number) = disk_and_number(&device)?;
        crate::activate::run(tool("sfdisk").arg("--delete").arg(&disk).arg(&number))?;
    }
    Ok(())
}

/// The disk partition `device` is on, and its number there.
fn disk_and_number(device: &Path) -> Result<(PathBuf, String), String> {
    let name = device.file_name().ok_or("a partition has a name")?;
    let sys = fs::canonicalize(Path::new("/sys/class/block").join(name))
        .map_err(|e| format!("{}: {e}", device.display()))?;
    let number = fs::read_to_string(sys.join("partition"))
        .map_err(|_| format!("{} isn't a partition", device.display()))?;
    let disk = sys
        .parent()
        .and_then(Path::file_name)
        .ok_or_else(|| format!("{} is on no disk", device.display()))?;
    Ok((Path::new("/dev").join(disk), number.trim().to_owned()))
}

fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => {
            let dir = path.parent().unwrap_or(Path::new("/"));
            whole::on_disk(dir).map_err(|e| format!("{}: {e}", dir.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Removes base's kernels and initrds from `dir`, keeping the sealed keys, what base knows of the
/// machine and a request waiting for it.
fn remove_files(dir: &Path) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    let machine = Path::new(MACHINE).file_name();
    for entry in entries.flatten() {
        let path = entry.path();
        let kept = path.is_dir()
            || path
                .extension()
                .is_some_and(|extension| extension == "cred")
            || path.file_name() == machine;
        if !kept {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Removes everything in `dir`, a wipe's end.
fn remove_all(dir: &Path) -> Result<(), String> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{RESET, forget_request, params, put_request, rejoin, starts};

    #[test]
    fn base_boots_the_live_system_from_its_partition() {
        let live = Path::new("/wrath/store/abc-system");
        assert_eq!(
            params("root=LABEL=wrath-root rw quiet", "main0-base", live),
            "rw quiet root=PARTLABEL=main0-base wrath.base init=/wrath/store/abc-system/init"
        );
    }

    #[test]
    fn base_is_written_again_only_for_another_live_system() {
        let live = Path::new("/wrath/store/abc-system");
        let text = format!(
            "title wrath (base)\nlinux /EFI/base/k\noptions {}\n",
            params("rw", "main0-base", live)
        );
        assert!(starts(&text, live));
        assert!(!starts(&text, Path::new("/wrath/store/def-system")));
        assert!(!starts("title wrath (base)\n", live));
    }

    #[test]
    fn base_joins_again_as_a_new_node_at_each_reset() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("starmole");
        rejoin(&dir, "starmole1:4ba8").unwrap();
        for name in ["cert", "peers", "identity.key", "config.toml"] {
            std::fs::write(dir.join(name), "last time").unwrap();
        }
        rejoin(&dir, "starmole1:77ee").unwrap();
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["config.toml", "join"]);
        assert_eq!(
            std::fs::read_to_string(dir.join("join")).unwrap(),
            "starmole1:77ee"
        );
    }

    #[test]
    fn a_reset_request_goes_whole_and_one_already_gone_is_fine() {
        let esp = tempfile::tempdir().unwrap();
        put_request(esp.path(), "{}", "signature", Some("starmole1:4ba8")).unwrap();
        let dir = esp.path().join(RESET);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        forget_request(&dir).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        forget_request(&dir).unwrap();
    }
}
