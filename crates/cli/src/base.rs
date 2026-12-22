//! Base: the machine's own configuration as a live system, on a partition of its own, with a boot
//! menu entry beside its generations. A generation links the live system as `base`; install and
//! each switch write it to the partition when it changed. A machine with a TPM also keeps its
//! identity, sealed to that TPM, on the ESP, so base can reinstall it with nobody decrypting it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use wrath_build::whole;
use wrath_model::Model;

use crate::install::base_partition;

/// The entry for base, under the ESP. It never matches the default, `wrath-*`.
const ENTRY: &str = "loader/entries/base.conf";

/// Where base's kernel, initrd and the sealed identity are, under the ESP. Apart from
/// `EFI/wrath`, whose files the generations' entries own.
const DIR: &str = "EFI/base";

/// The machine's identity, sealed to its TPM, under the ESP.
const IDENTITY: &str = "EFI/base/identity.cred";

/// The name the identity is sealed under, which decrypting it names too.
const IDENTITY_NAME: &str = "identity";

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
    let label = crate::activate::model_of(system)
        .ok()
        .as_ref()
        .and_then(base_partition)
        .map(|partition| partition.label);
    let (Ok(live), Some(label)) = (fs::read_link(system.join("base")), label) else {
        if written.is_some() {
            remove(&entry)?;
            remove_files(&esp.join(DIR))?;
        }
        return Ok(());
    };
    if written.as_deref().is_some_and(|text| starts(text, &live)) {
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
    let at = tempfile::tempdir().map_err(|e| format!("cannot make a mount point: {e}"))?;
    rustix::mount::mount(
        device,
        at.path(),
        "ext4",
        rustix::mount::MountFlags::empty(),
        None,
    )
    .map_err(|e| format!("mounting {}: {e}", device.display()))?;
    let filled = crate::switching::copy_onto(root, live, at.path()).and_then(|()| {
        for dir in wrath_build::image::ROOT_DIRS {
            let dir = at.path().join(dir);
            fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        rustix::fs::sync();
        Ok(())
    });
    let unmounted = rustix::mount::unmount(at.path(), rustix::mount::UnmountFlags::empty())
        .map_err(|e| format!("unmounting {}: {e}", device.display()));
    if unmounted.is_err() {
        // Still mounted: removing the mount point would empty what's on it.
        let _ = at.keep();
    }
    filled.and(unmounted)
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

/// Seals the identity the installed system at `target` has, its SSH host key, to this machine's
/// TPM, onto its ESP, with `system`'s `systemd-creds`. Bound to the TPM alone, so base, a
/// different system, can open it on this machine and nowhere else. Nothing is sealed without a
/// TPM, a host key, or base.
pub fn seal_identity(model: &Model, system: &Path, target: &Path) -> Result<(), String> {
    let key = target.join("etc/ssh/ssh_host_ed25519_key");
    if base_partition(model).is_none() || !Path::new("/dev/tpmrm0").exists() || !key.exists() {
        return Ok(());
    }
    let sealed = target.join("boot").join(IDENTITY);
    if let Some(dir) = sealed.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    crate::activate::run(
        Command::new(system.join("systemd/bin/systemd-creds"))
            .args(["encrypt", "--with-key=tpm2", "--tpm2-pcrs="])
            .arg(format!("--name={IDENTITY_NAME}"))
            .arg(&key)
            .arg(&sealed),
    )?;
    println!("sealed the machine's identity to its TPM, for base");
    Ok(())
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

/// Removes base's kernels and initrds from `dir`, keeping the sealed identity.
fn remove_files(dir: &Path) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    let keep = Path::new(IDENTITY).file_name();
    for entry in entries.flatten() {
        if Some(entry.file_name().as_os_str()) != keep {
            remove(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{params, starts};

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
}
