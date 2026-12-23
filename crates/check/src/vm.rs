//! Running scenarios in QEMU virtual machines.
//!
//! A scenario names a configuration, which `wrath build` makes into a UEFI-bootable disk image
//! from wrath's own store whose system runs the guest agent. Later systems are copied into the
//! guest from the host's store. Each run gets its own directory with a copy-on-write overlay of
//! the disk, writable UEFI variables, an optional software TPM, logs, and a script that boots the
//! same VM interactively.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use vsock::VsockStream;
use wrath_agent::{Client, Request, Response};
use wrath_build::chain;
use wrath_build::store::{Lab, STORE_DIR, StorePath};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawVmSpec")]
pub struct VmSpec {
    /// The configuration directory the VM boots, relative to the repository root.
    pub config: String,
    pub firmware: Firmware,
    pub tpm: bool,
    /// Conditions to wait for, in order, before the expectations run.
    pub wait_for: Vec<WaitFor>,
    pub expect: Vec<Expect>,
    /// Run in order after the expectations.
    pub steps: Vec<Step>,
    /// Sizes of empty disks attached to the VM, such as `8G`, for `wrath install` to lay out.
    pub blank_disks: Vec<String>,
    /// Hardware QEMU emulates beside what every VM has, for what reads the hardware.
    pub emulated: Vec<Emulated>,
    /// Whether the guest reaches a cache of what the host built, at `http://10.0.2.100`, and finds
    /// the `[caches]` table that trusts it in `/run/wrath-share/cache.toml`.
    pub cache: bool,
    /// Whether builds run in it: the host's work directory read-only as `wrath-work`, a writable
    /// `out` in the run as `wrath-out`, its clock a year ahead, and room to build.
    pub builder: bool,
    /// Limit for booting and checking. Building the image and systems is not counted.
    pub timeout_secs: u64,
    /// Other VMs, booted beside this one on a network of their own.
    pub peers: Vec<Peer>,
    /// Whether it and its peers each get one more NIC, the last, with DHCP and a way out. Only for
    /// what can't be had beforehand: such a scenario depends on what others serve.
    pub internet: bool,
    /// How large its disk and its peers' are, such as `20G`, for one that needs more room than
    /// its image leaves.
    pub disk: Option<String>,
}

/// Another VM in a scenario. They and the first each get a NIC on a network that has nothing
/// else on it, for the configurations to give addresses. It comes after any other NIC: `eth0`
/// in a VM with no other, `eth1` in one that reaches the cache or is reached over SSH.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    /// What steps call it, as `on = "NAME"`.
    pub name: String,
    /// The configuration it boots, relative to the repository root. Without one it's a machine
    /// with nothing on it, which `boot_peer` turns on: its firmware starts what its disks have, or
    /// else what the network gives it, and nothing but the network reaches it.
    pub config: Option<String>,
    /// Whether it has a TPM, as the VM itself has with `tpm`.
    #[serde(default)]
    pub tpm: bool,
    /// Sizes of empty disks attached to it, as the VM's own `blank_disks`.
    #[serde(default)]
    pub blank_disks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Builds the configuration on the host, copies the system into the VM and switches to it.
    /// The plan from the configuration before must contain each of `expect_plan`.
    /// With `try_for`, it tries the system for that long instead, as `wrath try --for`. With a
    /// nonzero `exit`, the switch must fail with it.
    ApplyConfig {
        config: String,
        expect_plan: Vec<String>,
        try_for: Option<String>,
        exit: i32,
    },
    /// Builds `config` on the host and switches the VM to it with `wrath apply --host`, over SSH
    /// as root with a key made for the run, and leaves the configuration in
    /// `/run/wrath-share/configs/<name>`. The VM's configuration needs SSH and DHCP.
    ApplyHost { config: String },
    /// Installs `config` on the VM's disks from the host with `wrath install --host`, over SSH as
    /// `ApplyHost` reaches it, with `args` for install too, such as `--disk`. The VM runs a live
    /// system with SSH, DHCP and the tools install needs; `boot_installed` boots what it installed.
    InstallHost { config: String, args: Vec<String> },
    /// Builds `config` on the host and copies it into the guest's store, leaving its path in
    /// `/run/wrath-share/system` and the configuration in `/run/wrath-share/configs/<name>`,
    /// for a step that installs it.
    PrepareBuild { config: String },
    /// Stops the VM and boots what was installed on its blank disks, with UEFI, typing
    /// `passphrase` on the console when the disks ask for one.
    BootInstalled {
        passphrase: Option<String>,
        /// The PIN typed on the console when the TPM asks for one.
        pin: Option<String>,
        /// A private key, relative to the repository, that logs in to the initrd over SSH, where
        /// the passphrase is typed instead of at the console.
        ssh_key: Option<String>,
        /// The public key the initrd must present, relative to the repository.
        ssh_host_key: Option<String>,
        /// Text the console shows when the boot is refused, as it's expected to be. The system
        /// never comes up, so nothing can follow.
        refused: Option<String>,
    },
    /// Reboots the VM from inside, as someone would, and waits for it to come back.
    Reboot,
    /// Soft-reboots the VM, starting its userspace again on the same kernel, and waits for it.
    SoftReboot,
    /// Shares `config` in `/run/wrath-share/configs/<name>` with the scenario's cache in it, and
    /// builds that on the host and pushes it to the cache, for the guest to fetch.
    CacheBuild { config: String },
    /// Builds `config` on the host to boot over the network, as `wrath build --netboot`, and shares
    /// it as `/run/wrath-share/netboot`, for the VM to serve.
    NetbootBuild { config: String },
    /// Runs wrath on the host with `args`, reaching the VM over SSH as `root@127.0.0.1`, and
    /// checks how it exits and what it says, with any host name reaching it. An argument
    /// `private:PATH` is a copy of the file at `PATH` only its owner reads, as SSH keys must be,
    /// and `copy:DIR` a copy of the directory at `DIR`, made once, for a command that changes it.
    HostWrath { args: Vec<String>, expect: Expect },
    /// Runs a command in the VM, like an expectation.
    Run(Expect),
    /// Runs a command in one of the scenario's peers.
    RunOn { peer: String, expect: Expect },
    /// Runs a command in the VM until it succeeds, reconnecting whenever the VM reboots on its
    /// own, as a boot that fails its checks does.
    Until(String),
    /// As [`Self::Until`], in one of the scenario's peers.
    UntilOn { peer: String, run: String },
    /// The VM has not rebooted since it booted for the scenario.
    ExpectNoReboot,
    /// The VM powers itself off, as a wipe ends. It's the last step, since nothing runs after.
    PowersOff,
    /// Turns on a peer that has no configuration, or starts another's live system again from the
    /// start, with the kernel options in the file at `kernel_options_from` in the VM added to its
    /// command line, as a network boot hands an installer an invite. The firmware passes them to
    /// the kernel, so nothing reaches the peer any other way.
    BootPeer {
        peer: String,
        kernel_options_from: Option<String>,
    },
    /// As [`Self::BootInstalled`], in one of the scenario's peers, with its disks unlocked by its
    /// TPM.
    BootInstalledOn { peer: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVmSpec {
    config: String,
    #[serde(default)]
    firmware: Firmware,
    #[serde(default)]
    tpm: bool,
    #[serde(default)]
    wait_for: Vec<WaitFor>,
    #[serde(default)]
    expect: Vec<Expect>,
    #[serde(default)]
    steps: Vec<RawStep>,
    /// Accepted for scenarios that still say `store = "wrath"`, the only store.
    #[serde(default, rename = "store")]
    _store: Option<Store>,
    #[serde(default)]
    blank_disks: Vec<String>,
    #[serde(default)]
    emulated: Vec<Emulated>,
    #[serde(default)]
    cache: bool,
    #[serde(default)]
    builder: bool,
    #[serde(default = "default_timeout_secs")]
    timeout_secs: u64,
    #[serde(default)]
    peers: Vec<Peer>,
    #[serde(default)]
    internet: bool,
    disk: Option<String>,
}

impl TryFrom<RawVmSpec> for VmSpec {
    type Error = String;

    fn try_from(raw: RawVmSpec) -> Result<Self, Self::Error> {
        let steps: Vec<Step> = raw
            .steps
            .into_iter()
            .map(Step::try_from)
            .collect::<Result<_, _>>()?;
        for step in &steps {
            if let Step::RunOn { peer, .. }
            | Step::UntilOn { peer, .. }
            | Step::BootPeer { peer, .. }
            | Step::BootInstalledOn { peer } = step
                && !raw.peers.iter().any(|p| p.name == *peer)
            {
                return Err(format!(
                    "a step runs `on = \"{peer}\"`, and none of `peers` is called that"
                ));
            }
        }
        for step in &steps {
            if let Step::RunOn { peer, .. }
            | Step::UntilOn { peer, .. }
            | Step::BootInstalledOn { peer } = step
                && raw
                    .peers
                    .iter()
                    .any(|p| p.name == *peer && p.config.is_none())
            {
                return Err(format!(
                    "`{peer}` has no `config`, so only the network reaches it: a step can turn it \
                     on with `boot_peer` and nothing else"
                ));
            }
        }
        if let Some(n) = steps.iter().position(|step| *step == Step::PowersOff)
            && n + 1 != steps.len()
        {
            return Err("nothing runs after a step that powers the VM off".into());
        }
        for (n, peer) in raw.peers.iter().enumerate() {
            // Each has a directory in the run called that.
            if peer.name.is_empty() || peer.name.contains(['/', '.', ',']) {
                return Err(format!("`{}` can't be a peer's name", peer.name));
            }
            if raw.peers[..n].iter().any(|other| other.name == peer.name) {
                return Err(format!("two of `peers` are called `{}`", peer.name));
            }
        }
        Ok(Self {
            config: raw.config,
            firmware: raw.firmware,
            tpm: raw.tpm,
            wait_for: raw.wait_for,
            expect: raw.expect,
            steps,
            blank_disks: raw.blank_disks,
            emulated: raw.emulated,
            cache: raw.cache,
            builder: raw.builder,
            timeout_secs: raw.timeout_secs,
            peers: raw.peers,
            internet: raw.internet,
            disk: raw.disk,
        })
    }
}

/// Every field a step may have, so scenarios using steps from later milestones can wait for them.
pub const STEP_FIELDS: [&str; 28] = [
    "boot_peer",
    "kernel_options_from",
    "run_as",
    "host_wrath",
    "on",
    "apply_config",
    "apply_host",
    "install_host",
    "args",
    "prepare_build",
    "boot_installed",
    "passphrase",
    "pin",
    "ssh_key",
    "ssh_host_key",
    "refused",
    "expect_plan",
    "try_for",
    "run",
    "exit",
    "stdout_contains",
    "expect_no_reboot",
    "reboot",
    "soft_reboot",
    "powers_off",
    "cache_build",
    "netboot_build",
    "until",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    boot_peer: Option<String>,
    kernel_options_from: Option<String>,
    host_wrath: Option<Vec<String>>,
    apply_config: Option<String>,
    apply_host: Option<String>,
    install_host: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    prepare_build: Option<String>,
    boot_installed: Option<bool>,
    passphrase: Option<String>,
    pin: Option<String>,
    ssh_key: Option<String>,
    ssh_host_key: Option<String>,
    refused: Option<String>,
    #[serde(default)]
    expect_plan: Vec<String>,
    try_for: Option<String>,
    run: Option<String>,
    run_as: Option<String>,
    #[serde(default)]
    exit: i32,
    stdout_contains: Option<String>,
    expect_no_reboot: Option<bool>,
    reboot: Option<bool>,
    soft_reboot: Option<bool>,
    powers_off: Option<bool>,
    cache_build: Option<String>,
    netboot_build: Option<String>,
    until: Option<String>,
    on: Option<String>,
}

impl TryFrom<RawStep> for Step {
    type Error = String;

    fn try_from(mut raw: RawStep) -> Result<Self, Self::Error> {
        if let Some(peer) = raw.boot_peer {
            return Ok(Self::BootPeer {
                peer,
                kernel_options_from: raw.kernel_options_from,
            });
        }
        if let Some(peer) = raw.on.take() {
            if raw.boot_installed == Some(true) {
                let unlocking = raw.passphrase.is_some() || raw.pin.is_some();
                if unlocking || raw.ssh_key.is_some() || raw.refused.is_some() {
                    return Err("a peer's installed system boots with its TPM, so \
                                `boot_installed` with `on` takes nothing else"
                        .into());
                }
                return Ok(Self::BootInstalledOn { peer });
            }
            if (raw.run.is_none() && raw.until.is_none()) || raw.run_as.is_some() {
                return Err("only a `run` or `until` step, without `run_as`, can say `on`".into());
            }
            return match Self::try_from(raw)? {
                Self::Run(expect) => Ok(Self::RunOn { peer, expect }),
                Self::Until(run) => Ok(Self::UntilOn { peer, run }),
                _ => Err("only a `run` or `until` step can say `on`".into()),
            };
        }
        if let Some(config) = raw.prepare_build {
            return Ok(Self::PrepareBuild { config });
        }
        if raw.boot_installed == Some(true) {
            return Ok(Self::BootInstalled {
                passphrase: raw.passphrase,
                pin: raw.pin,
                ssh_key: raw.ssh_key,
                ssh_host_key: raw.ssh_host_key,
                refused: raw.refused,
            });
        }
        if raw.reboot == Some(true) {
            return Ok(Self::Reboot);
        }
        if raw.soft_reboot == Some(true) {
            return Ok(Self::SoftReboot);
        }
        if raw.powers_off == Some(true) {
            return Ok(Self::PowersOff);
        }
        if let Some(config) = raw.cache_build {
            return Ok(Self::CacheBuild { config });
        }
        if let Some(config) = raw.netboot_build {
            return Ok(Self::NetbootBuild { config });
        }
        if let Some(run) = raw.until {
            return Ok(Self::Until(run));
        }
        if let Some(config) = raw.apply_host {
            return Ok(Self::ApplyHost { config });
        }
        if let Some(args) = raw.host_wrath {
            return Ok(Self::HostWrath {
                expect: Expect {
                    run: args.join(" "),
                    exit: raw.exit,
                    stdout_contains: raw.stdout_contains,
                },
                args,
            });
        }
        if let Some(config) = raw.install_host {
            return Ok(Self::InstallHost {
                config,
                args: raw.args,
            });
        }
        let run_fields = raw.exit != 0 || raw.stdout_contains.is_some();
        let apply_fields = !raw.expect_plan.is_empty() || raw.try_for.is_some();
        match (raw.apply_config, raw.run, raw.expect_no_reboot) {
            (Some(config), None, None) if raw.stdout_contains.is_none() => Ok(Self::ApplyConfig {
                config,
                expect_plan: raw.expect_plan,
                try_for: raw.try_for,
                exit: raw.exit,
            }),
            (None, Some(run), None) if !apply_fields => Ok(Self::Run(Expect {
                run: match raw.run_as {
                    // As the user, through su, which root runs without a password.
                    Some(user) => format!("su {user} -c '{}'", run.replace('\'', "'\\''")),
                    None => run,
                },
                exit: raw.exit,
                stdout_contains: raw.stdout_contains,
            })),
            (None, None, Some(true)) if !run_fields && !apply_fields => Ok(Self::ExpectNoReboot),
            _ => Err(
                "a step is one of `apply_config` (with `expect_plan`, `try_for` and `exit`), \
                 `apply_host`, `install_host` (with `args`), `run` (with `run_as`, `exit` and \
                 `stdout_contains`), \
                 `until`, `reboot = true` or `expect_no_reboot = true`"
                    .into(),
            ),
        }
    }
}

fn default_timeout_secs() -> u64 {
    300
}

/// An [`Step::ApplyConfig`] as it runs.
struct Switching<'a> {
    config: &'a str,
    expect_plan: &'a [String],
    try_for: Option<&'a str>,
    exit: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Firmware {
    #[default]
    Uefi,
    /// UEFI that can do Secure Boot, starting in setup mode: no keys enrolled, so it boots
    /// anything until a boot loader enrolls some.
    SecureBoot,
}

/// A device QEMU emulates for a scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Emulated {
    /// A display controller with a driver in the kernel.
    Gpu,
    /// An NVMe disk of 10G that reads as zeros, with a serial number.
    Nvme,
    /// An Intel NIC on a network of its own that reaches nothing, with its link up.
    Nic,
    /// A USB controller with a tablet plugged in.
    Usb,
}

impl Emulated {
    /// QEMU's arguments for it; `n` keeps two of the same apart.
    fn qemu_args(self, n: usize) -> Vec<String> {
        match self {
            Emulated::Gpu => vec!["-device".into(), "VGA".into()],
            Emulated::Nvme => vec![
                "-blockdev".into(),
                format!("driver=null-co,node-name=nvme{n},size=10737418240,read-zeroes=on"),
                "-device".into(),
                format!("nvme,serial=wrath-{n},drive=nvme{n}"),
            ],
            Emulated::Nic => vec![
                "-netdev".into(),
                format!("user,id=emulated{n},restrict=on"),
                "-device".into(),
                format!("e1000e,netdev=emulated{n}"),
            ],
            Emulated::Usb => vec![
                "-device".into(),
                format!("qemu-xhci,id=usb{n}"),
                "-device".into(),
                format!("usb-tablet,bus=usb{n}.0"),
            ],
        }
    }
}

/// The only store a scenario may name: wrath's own. The guest boots a disk image from it and
/// sees the host's store read-only at `/run/wrath-store`, from which later systems are copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Store {
    Wrath,
}

/// How the VM boots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boot {
    /// The raw disk image the configuration was built into, with UEFI.
    Image,
    /// What `wrath install` put on the VM's blank disks, with UEFI.
    Installed,
    /// Whatever the firmware finds: on the blank disks, or else on the network.
    Found,
}

/// Checks that `image` is a disk image file to boot.
fn check_image(image: &Path) -> Result<(), String> {
    if image.is_file() {
        Ok(())
    } else {
        Err(format!("{} is not a disk image", image.display()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum WaitFor {
    /// The guest agent answers.
    Agent,
    /// A systemd unit is active.
    Unit(String),
    /// A unit of a user's systemd instance is active.
    UserUnit { user: String, unit: String },
}

impl TryFrom<String> for WaitFor {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == "agent" {
            return Ok(Self::Agent);
        }
        if let Some(unit) = value.strip_prefix("unit:")
            && !unit.is_empty()
        {
            return Ok(Self::Unit(unit.to_owned()));
        }
        if let Some((user, unit)) = value
            .strip_prefix("user-unit:")
            .and_then(|rest| rest.split_once(':'))
            && !user.is_empty()
            && !unit.is_empty()
        {
            return Ok(Self::UserUnit {
                user: user.to_owned(),
                unit: unit.to_owned(),
            });
        }
        Err(format!(
            "unknown wait condition `{value}`: use `agent`, `unit:<name>` or \
             `user-unit:<user>:<name>`"
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    /// Shell command run in the guest with `/bin/sh -c`.
    pub run: String,
    #[serde(default)]
    pub exit: i32,
    pub stdout_contains: Option<String>,
}

/// How to rerun a failed VM scenario against the exact same image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reproduction {
    pub image: PathBuf,
    pub command: String,
}

/// Where a VM run happens and what it leaves behind.
pub struct VmRun<'a> {
    pub spec: &'a VmSpec,
    /// The disk image to boot, already built.
    pub image: &'a Path,
    /// Directory for this run's state and logs. Emptied before the run.
    pub dir: &'a Path,
    /// For steps that build on the host.
    pub host: Host<'a>,
}

/// Where host-side steps run.
#[derive(Debug, Clone, Copy)]
pub struct Host<'a> {
    /// The `wrath` binary that builds and plans configurations.
    pub wrath: &'a Path,
    /// Where configuration paths are relative to, and commands run.
    pub workdir: &'a Path,
    /// Where wrath's own builder keeps its store on the host.
    pub work: &'a Path,
    /// `--source` arguments, `NAME=DIR` each, that every `wrath` the harness runs gets.
    pub sources: &'a [String],
}

/// Builds the disk image that boots a configuration, with `wrath build`.
pub fn build_config_image(host: Host<'_>, config: &str) -> Result<PathBuf, String> {
    let out = PathBuf::from(
        host.wrath(&["build", "--config", config, "--image", "--test"])?
            .trim(),
    );
    check_image(&out)?;
    Ok(out)
}

/// Where the images built for the run in `dir` are listed: beside it, as each run makes it anew.
fn images_list(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_owned();
    name.push(".images");
    dir.with_file_name(name)
}

/// Lists `image` as built for the run in `dir`, so it's removed with that run whatever stops it.
/// Best effort: one that isn't listed only takes up room.
pub fn record_image(dir: &Path, image: &Path) {
    let list = images_list(dir);
    if let Some(parent) = list.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(list) {
        let _ = writeln!(file, "{}", image.display());
    }
}

/// Removes the images built for the last run in `dir`, all but `keep`, which stays listed when it's
/// one of them. Scenarios with the same configuration share an image, so one that another run
/// lists stays too, and goes with that run.
pub fn forget_images(dir: &Path, keep: Option<&Path>) {
    let list = images_list(dir);
    let Ok(listed) = fs::read_to_string(&list) else {
        return;
    };
    let _ = fs::remove_file(&list);
    let elsewhere = listed_beside(&list);
    let keep = keep.and_then(|path| std::path::absolute(path).ok());
    for image in listed.lines().map(Path::new) {
        if keep.as_deref() == Some(image) {
            record_image(dir, image);
        } else if !elsewhere.contains(image) {
            let _ = fs::remove_file(image);
        }
    }
}

/// The images named in the other lists beside `list`.
fn listed_beside(list: &Path) -> BTreeSet<PathBuf> {
    let files = list.parent().and_then(|dir| fs::read_dir(dir).ok());
    let lists = files
        .into_iter()
        .flatten()
        .flatten()
        .map(|file| file.path())
        .filter(|path| path != list && path.extension().is_some_and(|ext| ext == "images"));
    let mut images = BTreeSet::new();
    for listed in lists.filter_map(|path| fs::read_to_string(path).ok()) {
        images.extend(listed.lines().map(PathBuf::from));
    }
    images
}

/// Removes the disks of the VMs that ran in `dir` and its peers' directories, leaving their logs.
pub fn remove_disks(dir: &Path) {
    let peers = fs::read_dir(dir.join(PEERS))
        .into_iter()
        .flatten()
        .flatten();
    for dir in peers.map(|peer| peer.path()).chain([dir.to_path_buf()]) {
        for file in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = file.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "qcow2")
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl VmRun<'_> {
    /// Boots the VM, waits for the declared conditions and checks the expectations. On failure,
    /// the run directory keeps the console log, the guest journal when the agent answered, and a
    /// screenshot.
    pub fn execute(&self) -> Result<(), String> {
        let firmware = FirmwarePaths::from_env(self.spec.firmware)?;
        check_kvm()?;
        check_image(self.image)?;
        self.prepare_dir(&firmware)?;
        let mut peers = self.start_peers(&firmware)?;

        let _tpm = self.spec.tpm.then(|| self.start_swtpm()).transpose()?;
        let args = self.qemu_args(Boot::Image, &firmware, pick_cid(), &self.hub())?;
        self.write_interactive_script(&args)?;

        let mut qemu = self.spawn(&args)?;

        let deadline = Instant::now() + Duration::from_secs(self.spec.timeout_secs);
        let result = self
            .connect(args.cid, &mut qemu.0, deadline)
            .and_then(|mut agent| {
                let result = peers
                    .iter_mut()
                    .filter(|peer| !peer.blank)
                    .try_for_each(|peer| peer.connect(self.host, deadline))
                    .and_then(|()| {
                        let cid = args.cid;
                        self.check(&mut qemu, &mut agent, &mut peers, &firmware, cid, deadline)
                    });
                if result.is_err() {
                    self.save_journal(&mut agent);
                }
                result
            });
        if result.is_err() {
            for peer in &mut peers {
                if let Some(agent) = &mut peer.agent {
                    peer.vm.run(self.host).save_journal(agent);
                }
            }
            // Best effort: a missing screenshot shouldn't hide the real failure.
            let _ = screendump(&self.dir.join("qmp.sock"));
        }
        result
    }

    /// Builds and boots the scenario's peers, each in a run directory of its own inside this one.
    fn start_peers(&self, firmware: &FirmwarePaths) -> Result<Vec<PeerVm>, String> {
        let mut peers = Vec::new();
        // Peers with one configuration share one image: building it again would make a new one
        // under the overlays of those already running, which then break on their next boot.
        let mut images = BTreeMap::from([(self.spec.config.clone(), self.image.to_path_buf())]);
        for (n, peer) in self.spec.peers.iter().enumerate() {
            if let Some(config) = &peer.config
                && !images.contains_key(config)
            {
                let image = build_config_image(self.host, config)?;
                record_image(self.dir, &image);
                images.insert(config.clone(), image);
            }
            // One with nothing on it has the image too, which it never boots.
            let config = peer.config.as_ref().unwrap_or(&self.spec.config);
            let spec = VmSpec {
                config: config.clone(),
                firmware: self.spec.firmware,
                tpm: peer.tpm,
                wait_for: Vec::new(),
                expect: Vec::new(),
                steps: Vec::new(),
                blank_disks: peer.blank_disks.clone(),
                emulated: Vec::new(),
                cache: false,
                builder: false,
                timeout_secs: self.spec.timeout_secs,
                peers: Vec::new(),
                internet: self.spec.internet,
                disk: self.spec.disk.clone(),
            };
            let vm = OwnedVm {
                spec,
                image: images[config].clone(),
                dir: self.dir.join(PEERS).join(&peer.name),
            };
            let cid = pick_cid();
            let run = vm.run(self.host);
            run.prepare_dir(firmware)?;
            let swtpm = peer.tpm.then(|| run.start_swtpm()).transpose()?;
            let mut lan = link("lan", "lan.sock", "hub.sock");
            lan.extend(lan_nic(n + 2));
            let blank = peer.config.is_none();
            let boot = if blank { Boot::Found } else { Boot::Image };
            let mut args = run.qemu_args(boot, firmware, cid, &lan)?;
            if blank {
                // Off, until a step turns it on.
                args.argv.push("-S".into());
            }
            run.write_interactive_script(&args)?;
            let qemu = run.spawn(&args)?;
            peers.push(PeerVm {
                name: peer.name.clone(),
                vm,
                cid,
                qemu,
                lan,
                blank,
                swtpm,
                agent: None,
            });
        }
        Ok(peers)
    }

    fn spawn(&self, args: &QemuArgs) -> Result<KillOnDrop, String> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("qemu.log"))
            .map_err(io_err("qemu.log"))?;
        let qemu = dies_with_us("qemu-system-x86_64")
            .args(&args.argv)
            .current_dir(self.dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(io_err("qemu.log"))?)
            .stderr(log)
            .spawn()
            .map_err(|e| format!("could not start qemu-system-x86_64: {e}"))?;
        Ok(KillOnDrop(qemu))
    }

    fn prepare_dir(&self, firmware: &FirmwarePaths) -> Result<(), String> {
        if self.dir.exists() {
            fs::remove_dir_all(self.dir).map_err(io_err("the old run directory"))?;
        }
        fs::create_dir_all(self.dir).map_err(io_err("the run directory"))?;
        fs::create_dir(self.dir.join(SHARE)).map_err(io_err("the share directory"))?;
        // The configuration it boots, as later steps share theirs.
        self.share_config(&self.spec.config)?;
        if self.spec.cache {
            let table = &crate::served::cache(self.host)?.table;
            fs::write(self.dir.join(SHARE).join("cache.toml"), table)
                .map_err(io_err("the cache's table"))?;
        }
        for (n, size) in self.spec.blank_disks.iter().enumerate() {
            let status = Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2"])
                .arg(self.dir.join(format!("blank{n}.qcow2")))
                .arg(size)
                .status()
                .map_err(|e| format!("could not run qemu-img: {e}"))?;
            if !status.success() {
                return Err(format!("qemu-img could not create a {size} disk"));
            }
        }
        let status = Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b"])
            .arg(self.image)
            .arg(self.dir.join("disk.qcow2"))
            .args(&self.spec.disk)
            .status()
            .map_err(|e| format!("could not run qemu-img: {e}"))?;
        if !status.success() {
            return Err(format!(
                "qemu-img could not create an overlay for {}",
                self.image.display()
            ));
        }

        let vars = self.dir.join("ovmf-vars.fd");
        fs::copy(&firmware.vars, &vars).map_err(io_err("the UEFI variables"))?;
        fs::set_permissions(&vars, fs::Permissions::from_mode(0o644))
            .map_err(io_err("the UEFI variables"))
    }

    fn start_swtpm(&self) -> Result<KillOnDrop, String> {
        fs::create_dir_all(self.dir.join("tpm")).map_err(io_err("the TPM state directory"))?;
        let child = dies_with_us("swtpm")
            .args(swtpm_args())
            .current_dir(self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("could not start swtpm: {e}"))?;
        let swtpm = KillOnDrop(child);

        let socket = self.dir.join("swtpm.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() {
            if Instant::now() >= deadline {
                return Err("swtpm did not create its socket within 5s".into());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(swtpm)
    }

    fn qemu_args(
        &self,
        boot: Boot,
        firmware: &FirmwarePaths,
        cid: u32,
        lan: &[String],
    ) -> Result<QemuArgs, String> {
        let mut argv: Vec<String> = [
            "-machine",
            "q35,accel=kvm",
            "-cpu",
            "host",
            "-smp",
            "2",
            "-display",
            "none",
            "-monitor",
            "none",
            "-qmp",
            "unix:qmp.sock,server=on,wait=off",
            "-serial",
            "file:console.log",
            "-virtfs",
            "local,path=share,mount_tag=wrath-share,security_model=none,readonly=on",
        ]
        .map(str::to_owned)
        .into();
        // A firmware UUID of its own, as hardware has, which wrath tells machines apart by.
        argv.extend([
            "-uuid".into(),
            format!("00000000-0000-4000-8000-{cid:012x}"),
        ]);
        if firmware.secure_boot {
            // Secure Boot firmware keeps its variables in flash only code in SMM may write.
            argv[1].push_str(",smm=on");
            argv.extend([
                "-global".into(),
                "driver=cfi.pflash01,property=secure,value=on".into(),
            ]);
        }
        match boot {
            Boot::Image => {
                argv.extend([
                    "-m".into(),
                    "2048".into(),
                    "-drive".into(),
                    "if=virtio,format=qcow2,file=disk.qcow2".into(),
                ]);
                if self.spec.builder {
                    // KVM's clock would give the guest the host's time, whatever its RTC says, and
                    // a network would let it ask a time server.
                    if let Some(cpu) = argv.iter().position(|arg| arg == "-cpu") {
                        argv[cpu + 1] = "host,kvmclock=off".into();
                    }
                    argv.extend(self.builder_args()?);
                    if !self.reached_over_ssh() && !self.spec.cache {
                        argv.extend(["-nic".into(), "none".into()]);
                    }
                }
                argv.extend(uefi_drives(firmware));
                argv.extend(self.store_share()?);
                // It reaches nothing but the cache it asked for, and only the host reaches it, at
                // its SSH port.
                let mut nic = String::from("user,model=virtio-net-pci,restrict=on");
                if self.reached_over_ssh() {
                    nic.push_str(&format!(",hostfwd=tcp:127.0.0.1:{}-:22", ssh_port(cid)));
                }
                if self.spec.cache {
                    let port = crate::served::cache(self.host)?.port;
                    let guest = crate::served::GUEST;
                    // A command for each connection: a `tcp:` target is one connection for all.
                    nic.push_str(&format!(
                        ",guestfwd=tcp:{guest}:80-cmd:socat - TCP:127.0.0.1:{port}"
                    ));
                }
                if self.reached_over_ssh() || self.spec.cache {
                    argv.extend(["-nic".into(), nic]);
                }
            }
            Boot::Found => {
                // An installer that booted from the network runs from memory, and holds the system
                // it's sent there as well.
                argv.extend(["-m".into(), "4096".into()]);
                argv.extend(uefi_drives(firmware));
            }
            Boot::Installed => {
                // The console takes input, so a passphrase can be typed at it.
                let serial = argv.iter().position(|arg| arg == "file:console.log");
                if let Some(at) = serial {
                    argv.splice(
                        at - 1..=at,
                        [
                            "-chardev".into(),
                            "socket,id=serial0,path=serial.sock,server=on,wait=off,\
                             logfile=console.log"
                                .into(),
                            "-serial".into(),
                            "chardev:serial0".into(),
                        ],
                    );
                }
                argv.extend(["-m".into(), "2048".into()]);
                argv.extend(uefi_drives(firmware));
                // So later systems can be copied in, as into the image's.
                argv.extend(self.store_share()?);
                // A scenario that drives it from the host reaches it at its SSH port, as the live
                // system before it.
                if self.reached_over_ssh() {
                    argv.extend([
                        "-nic".into(),
                        format!(
                            "user,model=virtio-net-pci,restrict=on,hostfwd=tcp:127.0.0.1:{}-:22",
                            ssh_port(cid)
                        ),
                    ]);
                }
            }
        }
        for n in 0..self.spec.blank_disks.len() {
            argv.extend([
                "-drive".into(),
                format!("if=virtio,format=qcow2,file=blank{n}.qcow2"),
            ]);
        }
        for (n, device) in self.spec.emulated.iter().enumerate() {
            argv.extend(device.qemu_args(n));
        }
        argv.extend(["-device".into(), format!("vhost-vsock-pci,guest-cid={cid}")]);
        if self.spec.tpm {
            argv.extend(
                [
                    "-chardev",
                    "socket,id=chrtpm,path=swtpm.sock",
                    "-tpmdev",
                    "emulator,id=tpm0,chardev=chrtpm",
                    "-device",
                    "tpm-crb,tpmdev=tpm0",
                ]
                .map(str::to_owned),
            );
        }
        argv.extend_from_slice(lan);
        if self.spec.internet {
            argv.extend(
                [
                    "-netdev",
                    "user,id=out",
                    "-device",
                    "virtio-net-pci,netdev=out,addr=0x11",
                ]
                .map(str::to_owned),
            );
        }
        Ok(QemuArgs { argv, cid })
    }

    /// The network between this VM and the scenario's peers, when it has any: this VM's QEMU
    /// joins its NIC and a link to each of them, so it passes on what peers say to each other too.
    fn hub(&self) -> Vec<String> {
        if self.spec.peers.is_empty() {
            return Vec::new();
        }
        let mut args = vec!["-netdev".into(), "hubport,id=lan,hubid=0".into()];
        args.extend(lan_nic(1));
        for (n, peer) in self.spec.peers.iter().enumerate() {
            let dir = format!("{PEERS}/{}", peer.name);
            let id = format!("link{n}");
            args.extend(link(
                &id,
                &format!("{dir}/hub.sock"),
                &format!("{dir}/lan.sock"),
            ));
            args.extend([
                "-netdev".into(),
                format!("hubport,id=port{n},hubid=0,netdev={id}"),
            ]);
        }
        args
    }

    /// What a VM builds in has besides: the host's work directory and a writable `out`, a clock a
    /// year ahead, so what a build reads of the time differs from the host's, and half the host's
    /// cores and memory, after the `-m` and `-smp` that would give it less.
    fn builder_args(&self) -> Result<Vec<String>, String> {
        let store = self.host.store()?;
        let work = store
            .parent()
            .ok_or("the host's store has no work directory around it")?;
        let out = self.dir.join("out");
        fs::create_dir_all(&out).map_err(io_err("the builder's out directory"))?;
        let out = std::path::absolute(&out).map_err(io_err("the builder's out directory"))?;
        let ahead = Command::new("date")
            .args(["-u", "-d", "+365 days", "+%Y-%m-%dT%H:%M:%S"])
            .output()
            .map_err(|e| format!("could not run date: {e}"))?;
        let ahead = String::from_utf8_lossy(&ahead.stdout).trim().to_owned();
        let cores = thread::available_parallelism()
            .map_or(2, |n| n.get() / 2)
            .max(2);
        let memory = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| {
                let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
                line.split_whitespace().nth(1)?.parse::<u64>().ok()
            })
            .map_or(4096, |kib| (kib / 1024 / 2).max(4096));
        Ok(vec![
            "-virtfs".into(),
            format!(
                "local,path={},mount_tag=wrath-work,security_model=none,readonly=on",
                work.display()
            ),
            "-virtfs".into(),
            format!(
                "local,path={},mount_tag=wrath-out,security_model=none",
                out.display()
            ),
            "-rtc".into(),
            format!("base={ahead},clock=vm"),
            "-smp".into(),
            cores.to_string(),
            "-m".into(),
            memory.to_string(),
        ])
    }

    /// The host's store, shared read-only with the guest as `wrath-store`.
    fn store_share(&self) -> Result<[String; 2], String> {
        let store = self.host.store()?;
        Ok([
            "-virtfs".into(),
            format!(
                "local,path={},mount_tag=wrath-store,security_model=none,readonly=on",
                store.display()
            ),
        ])
    }

    /// Writes `interactive.sh`, which boots this run's VM with the serial console on the terminal.
    fn write_interactive_script(&self, args: &QemuArgs) -> Result<(), String> {
        let qemu_args: Vec<_> = args
            .argv
            .iter()
            .map(|arg| {
                if arg == "file:console.log" {
                    "mon:stdio".to_owned()
                } else {
                    shell_quote(arg)
                }
            })
            .collect();
        let mut script = String::from(
            "#!/bin/sh\n\
             # Boots the VM from this run with the serial console on this terminal.\n\
             # Run it inside the devenv shell. Quit with Ctrl-a x.\n\
             set -e\n\
             cd \"$(dirname \"$0\")\"\n",
        );
        if self.spec.tpm {
            let swtpm: Vec<_> = swtpm_args().iter().map(|a| shell_quote(a)).collect();
            script.push_str(&format!("swtpm {} &\nsleep 1\n", swtpm.join(" ")));
        }
        script.push_str(&format!(
            "exec qemu-system-x86_64 {}\n",
            qemu_args.join(" ")
        ));

        let path = self.dir.join("interactive.sh");
        fs::write(&path, script).map_err(io_err("interactive.sh"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .map_err(io_err("interactive.sh"))
    }

    fn connect(
        &self,
        cid: u32,
        qemu: &mut Child,
        deadline: Instant,
    ) -> Result<Client<VsockStream>, String> {
        loop {
            if let Ok(Some(status)) = qemu.try_wait() {
                let log = fs::read_to_string(self.dir.join("qemu.log")).unwrap_or_default();
                let last = log.lines().rev().find(|l| !l.trim().is_empty());
                return Err(match last {
                    Some(line) => format!("QEMU exited early ({status}): {}", line.trim()),
                    None => format!("QEMU exited early ({status})"),
                });
            }
            if let Ok(stream) = VsockStream::connect_with_cid_port(cid, wrath_agent::DEFAULT_PORT) {
                let mut client = Client::new(stream);
                if request(&mut client, &Request::Ping, deadline).is_ok() {
                    return Ok(client);
                }
            }
            if let Some(stuck) = stuck(&self.dir.join("console.log")) {
                return Err(format!("the guest won't come up: {stuck}"));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "the guest agent did not answer within {}s",
                    self.spec.timeout_secs
                ));
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    fn check(
        &self,
        qemu: &mut KillOnDrop,
        agent: &mut Client<VsockStream>,
        peers: &mut [PeerVm],
        firmware: &FirmwarePaths,
        cid: u32,
        deadline: Instant,
    ) -> Result<(), String> {
        for condition in &self.spec.wait_for {
            match condition {
                WaitFor::Agent => {}
                WaitFor::Unit(unit) => {
                    let argv = argv(&["systemctl", "is-active", unit]);
                    wait_for_active(agent, argv, &format!("unit `{unit}`"), deadline)?;
                }
                WaitFor::UserUnit { user, unit } => {
                    let machine = format!("{user}@");
                    let argv = argv(&[
                        "systemctl",
                        "--user",
                        "--machine",
                        &machine,
                        "is-active",
                        unit,
                    ]);
                    let what = format!("unit `{unit}` of user `{user}`");
                    wait_for_active(agent, argv, &what, deadline)?;
                }
            }
        }
        for expect in &self.spec.expect {
            check_expect(agent, expect, deadline)?;
        }
        if !self.spec.steps.is_empty() {
            self.run_steps(qemu, agent, peers, firmware, cid, deadline)?;
        }
        Ok(())
    }

    fn save_journal(&self, agent: &mut Client<VsockStream>) {
        let journal = Request::Run {
            argv: argv(&["journalctl", "-b", "--no-pager"]),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        if let Ok(Response::Exited { stdout, .. }) = request(agent, &journal, deadline) {
            // Best effort: the failure itself is already known.
            let _ = fs::write(self.dir.join("journal.log"), stdout);
        }
    }
}

/// How the installed system's disks are unlocked when it boots.
struct Unlock<'a> {
    passphrase: Option<&'a str>,
    pin: Option<&'a str>,
    ssh_key: Option<&'a str>,
    ssh_host_key: Option<&'a str>,
}

/// The port the initrd's SSH listens on, as `unlock.ssh.port` defaults to.
const INITRD_SSH: u16 = 2222;

/// The directory in a run that the guest mounts read-only at `/run/wrath-share`.
const SHARE: &str = "share";

/// The peers' run directories, inside the first VM's.
const PEERS: &str = "peers";

/// QEMU's arguments for a link to another VM's: datagram sockets, at paths in the run directory.
fn link(id: &str, here: &str, there: &str) -> Vec<String> {
    vec![
        "-netdev".into(),
        format!(
            "dgram,id={id},local.type=unix,local.path={here},remote.type=unix,remote.path={there}"
        ),
    ]
}

/// QEMU's arguments for the NIC of the scenario's `n`th VM on the network between them.
fn lan_nic(n: usize) -> [String; 2] {
    // Without QEMU's own network boot program, so one that boots over the network does it with
    // its firmware's, as hardware does.
    [
        "-device".into(),
        format!("virtio-net-pci,netdev=lan,mac=52:54:00:00:10:{n:02x},addr=0x10,romfile="),
    ]
}

/// A command for `program` that the kernel kills when the process starting it ends, however it
/// ends, so a run that's stopped leaves no VM behind. `setpriv` asks for that where it's found.
fn dies_with_us(program: &str) -> Command {
    let setpriv = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("setpriv"))
            .find(|candidate| candidate.is_file())
    });
    match setpriv {
        Some(setpriv) => {
            let mut command = Command::new(setpriv);
            command.args(["--pdeathsig", "KILL", "--", program]);
            command
        }
        None => Command::new(program),
    }
}

/// QEMU's arguments that add `options` to the kernel's command line of a system booted through
/// systemd's stub, which takes them from the firmware's SMBIOS strings unless Secure Boot is on.
fn kernel_options(options: &str) -> Vec<String> {
    if options.is_empty() {
        return Vec::new();
    }
    // A comma ends a QEMU option's value unless it's doubled.
    let value = options.replace(',', ",,");
    vec![
        "-smbios".into(),
        format!("type=11,value=io.systemd.stub.kernel-cmdline-extra={value}"),
    ]
}

/// One of a scenario's peers as it runs.
struct PeerVm {
    name: String,
    vm: OwnedVm,
    cid: u32,
    qemu: KillOnDrop,
    /// Its NIC on the scenario's network, which it keeps across boots.
    lan: Vec<String>,
    /// Whether it has no configuration, so nothing but the network reaches it.
    blank: bool,
    /// The peer's TPM, which goes with it.
    swtpm: Option<KillOnDrop>,
    agent: Option<Client<VsockStream>>,
}

/// What a peer's [`VmRun`] borrows.
struct OwnedVm {
    spec: VmSpec,
    image: PathBuf,
    dir: PathBuf,
}

impl OwnedVm {
    fn run<'a>(&'a self, host: Host<'a>) -> VmRun<'a> {
        VmRun {
            spec: &self.spec,
            image: &self.image,
            dir: &self.dir,
            host,
        }
    }
}

impl PeerVm {
    /// Reaches its agent once its system is up.
    fn connect(&mut self, host: Host<'_>, deadline: Instant) -> Result<(), String> {
        let agent = self
            .vm
            .run(host)
            .connect(self.cid, &mut self.qemu.0, deadline)
            .map_err(|e| format!("{}: {e}", self.name))?;
        let up = argv(&["systemctl", "is-active", "multi-user.target"]);
        let what = format!("{}'s multi-user.target", self.name);
        wait_for_active(self.agent.insert(agent), up, &what, deadline)
    }

    /// Powers it off as someone at it would, so its disks are left whole for the next boot, and
    /// stops QEMU when that takes longer than two minutes.
    fn power_off(&mut self, deadline: Instant) {
        if let Some(mut agent) = self.agent.take() {
            let off = argv(&["systemctl", "poweroff", "--no-block"]);
            let _ = run_shell(&mut agent, off, deadline);
            self.wait_exit(Duration::from_secs(120));
        }
        // QEMU ends on SIGTERM as it would on power-off, writing out the disk image's tables it
        // holds in memory; killed outright, it loses them and the next boot finds the disk broken.
        if matches!(self.qemu.0.try_wait(), Ok(None)) {
            let pid = self.qemu.0.id().to_string();
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
            self.wait_exit(Duration::from_secs(30));
        }
        let _ = self.qemu.0.kill();
        let _ = self.qemu.0.wait();
    }

    /// Waits up to `limit` for QEMU to end.
    fn wait_exit(&mut self, limit: Duration) {
        let until = Instant::now() + limit;
        while Instant::now() < until && matches!(self.qemu.0.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Stops it and boots it again as `boot` says, with `extra` QEMU arguments, and reaches its
    /// agent once its system is up.
    fn restart(
        &mut self,
        host: Host<'_>,
        firmware: &FirmwarePaths,
        boot: Boot,
        extra: &[String],
        deadline: Instant,
    ) -> Result<(), String> {
        self.power_off(deadline);
        // The boot before keeps its console, beside the next one's.
        let dir = &self.vm.dir;
        let _ = fs::rename(dir.join("console.log"), dir.join("console-before.log"));
        let run = self.vm.run(host);
        // QEMU tells the TPM to shut down as it powers off cleanly, which ends swtpm; its state
        // stays in the peer's directory for the next one.
        if let Some(swtpm) = &mut self.swtpm
            && !matches!(swtpm.0.try_wait(), Ok(None))
        {
            *swtpm = run.start_swtpm()?;
        }
        let mut args = run.qemu_args(boot, firmware, pick_cid(), &self.lan)?;
        args.argv.extend_from_slice(extra);
        self.qemu = run.spawn(&args)?;
        self.cid = args.cid;
        if self.blank {
            return Ok(());
        }
        self.connect(host, deadline)
    }
}

/// The one of `peers` called `name`.
fn peer_named<'a>(peers: &'a mut [PeerVm], name: &str) -> Result<&'a mut PeerVm, String> {
    peers
        .iter_mut()
        .find(|peer| peer.name == name)
        .ok_or_else(|| format!("there's no peer called `{name}`"))
}

impl VmRun<'_> {
    fn run_steps(
        &self,
        qemu: &mut KillOnDrop,
        agent: &mut Client<VsockStream>,
        peers: &mut [PeerVm],
        firmware: &FirmwarePaths,
        cid: u32,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut booted = boot_id(agent, deadline)?;
        let mut cid = cid;
        let mut current = self.spec.config.as_str();
        for step in &self.spec.steps {
            match step {
                Step::ApplyConfig {
                    config,
                    expect_plan,
                    try_for,
                    exit,
                } => {
                    let switch = Switching {
                        config,
                        expect_plan,
                        try_for: try_for.as_deref(),
                        exit: *exit,
                    };
                    self.apply_config(agent, current, switch, deadline)?;
                    current = config;
                }
                Step::ApplyHost { config } => {
                    self.apply_host(agent, config, ssh_port(cid), deadline)?;
                    current = config;
                }
                Step::HostWrath { args, expect } => {
                    self.host_wrath(agent, args, expect, ssh_port(cid), deadline)?;
                }
                Step::InstallHost { config, args } => {
                    self.install_host(agent, config, args, ssh_port(cid), deadline)?;
                    current = config;
                }
                Step::PrepareBuild { config } => self.prepare_build(agent, config, deadline)?,
                Step::BootInstalled {
                    passphrase,
                    pin,
                    ssh_key,
                    ssh_host_key,
                    refused,
                } => {
                    let unlock = Unlock {
                        passphrase: passphrase.as_deref(),
                        pin: pin.as_deref(),
                        ssh_key: ssh_key.as_deref(),
                        ssh_host_key: ssh_host_key.as_deref(),
                    };
                    if let Some(refused) = refused {
                        return self.boot_refused(qemu, firmware, &unlock, refused, deadline);
                    }
                    cid = self.boot_installed(qemu, agent, firmware, &unlock, deadline)?;
                    booted = boot_id(agent, deadline)?;
                }
                Step::Reboot => {
                    *agent = self.reboot(agent, qemu, cid, &booted, deadline)?;
                    booted = boot_id(agent, deadline)?;
                }
                Step::SoftReboot => *agent = self.soft_reboot(agent, qemu, cid, deadline)?,
                Step::CacheBuild { config } => self.cache_build(config)?,
                Step::NetbootBuild { config } => self.netboot_build(config)?,
                Step::Run(expect) => check_expect(agent, expect, deadline)?,
                Step::RunOn { peer: name, expect } => {
                    // The spec checked that `on` names a peer, and all were reached.
                    let agent = peers
                        .iter_mut()
                        .find(|peer| peer.name == *name)
                        .and_then(|peer| peer.agent.as_mut())
                        .ok_or_else(|| format!("there's no peer called `{name}`"))?;
                    check_expect(agent, expect, deadline).map_err(|e| format!("on {name}: {e}"))?;
                }
                Step::Until(run) => {
                    self.until(agent, qemu, cid, run, deadline)?;
                    booted = boot_id(agent, deadline)?;
                }
                Step::UntilOn { peer: name, run } => {
                    let peer = peers.iter_mut().find(|peer| peer.name == *name);
                    let PeerVm {
                        vm,
                        cid,
                        qemu,
                        agent: Some(agent),
                        ..
                    } = peer.ok_or_else(|| format!("there's no peer called `{name}`"))?
                    else {
                        return Err(format!("{name} was never reached"));
                    };
                    vm.run(self.host)
                        .until(agent, qemu, *cid, run, deadline)
                        .map_err(|e| format!("on {name}: {e}"))?;
                }
                Step::ExpectNoReboot => {
                    if boot_id(agent, deadline)? != booted {
                        return Err("the VM rebooted".into());
                    }
                }
                Step::BootPeer {
                    peer: name,
                    kernel_options_from,
                } => {
                    let extra = match kernel_options_from {
                        Some(file) => {
                            let (code, stdout, stderr) =
                                run_shell(agent, argv(&["cat", file]), deadline)?;
                            if code != Some(0) {
                                return Err(format!("reading {file}{}", said(&stdout, &stderr)));
                            }
                            kernel_options(stdout.trim())
                        }
                        None => Vec::new(),
                    };
                    let peer = peer_named(peers, name)?;
                    let boot = if peer.blank { Boot::Found } else { Boot::Image };
                    peer.restart(self.host, firmware, boot, &extra, deadline)
                        .map_err(|e| format!("booting {name} again: {e}"))?;
                }
                Step::BootInstalledOn { peer: name } => {
                    peer_named(peers, name)?
                        .restart(self.host, firmware, Boot::Installed, &[], deadline)
                        .map_err(|e| format!("booting {name}'s installed system: {e}"))?;
                }
                Step::PowersOff => loop {
                    match qemu.0.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(200));
                        }
                        Ok(None) => return Err("the VM never powered off".into()),
                        Err(e) => return Err(format!("waiting for the VM to power off: {e}")),
                    }
                },
            }
        }
        Ok(())
    }

    /// Checks the plan from `current` to `config`, then builds `config` on the host, copies it
    /// into the VM and switches to it.
    fn apply_config(
        &self,
        agent: &mut Client<VsockStream>,
        current: &str,
        Switching {
            config,
            expect_plan,
            try_for,
            exit,
        }: Switching,
        deadline: Instant,
    ) -> Result<(), String> {
        let plan = self
            .host
            .wrath(&["plan", "--config", config, "--against", current])?;
        if let Some(missing) = expect_plan
            .iter()
            .find(|needle| !plan.contains(needle.as_str()))
        {
            return Err(format!(
                "the plan for `{config}` does not contain {missing:?}:\n{plan}"
            ));
        }
        let name = self.copy_generation(agent, config, deadline)?;
        let system = format!("{STORE_DIR}/{name}");
        let system = system.as_str();
        let switch = match try_for {
            Some(duration) => argv(&["wrath", "try", "-y", "--for", duration, system]),
            None => argv(&["wrath", "apply", "-y", system]),
        };
        let (code, _, stderr) = run_shell(agent, switch, deadline)?;
        match code {
            Some(code) if code == exit => Ok(()),
            _ if exit == 0 => Err(format!("switching to `{config}` failed: {}", stderr.trim())),
            _ => Err(format!(
                "switching to `{config}` was to exit with {exit}, but exited with {code:?}: {}",
                stderr.trim()
            )),
        }
    }

    /// Reboots the VM with `systemctl reboot` and returns the agent of its next boot, after
    /// `booted`.
    fn reboot(
        &self,
        agent: &mut Client<VsockStream>,
        qemu: &mut KillOnDrop,
        cid: u32,
        booted: &str,
        deadline: Instant,
    ) -> Result<Client<VsockStream>, String> {
        // The agent goes down with it, so it may never answer.
        let _ = run_shell(agent, argv(&["systemctl", "reboot"]), deadline);
        loop {
            let mut next = self.connect(cid, &mut qemu.0, deadline)?;
            // Until it goes down, the agent of the boot before still answers.
            if boot_id(&mut next, deadline).is_ok_and(|id| id != booted) {
                return Ok(next);
            }
            if Instant::now() >= deadline {
                return Err("the VM didn't come back from its reboot".into());
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    /// Runs `run` in the VM until it exits 0, reconnecting to the agent of each boot when the VM
    /// reboots on its own.
    fn until(
        &self,
        agent: &mut Client<VsockStream>,
        qemu: &mut KillOnDrop,
        cid: u32,
        run: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        loop {
            // When the VM loses power in a command, the connection stays open and never answers.
            let answer_by = deadline.min(Instant::now() + UNTIL_ANSWERS);
            match run_shell(agent, argv(&["/bin/sh", "-c", run]), answer_by) {
                Ok((Some(0), ..)) => return Ok(()),
                Ok(_) => {}
                // The VM went down with the agent, or the try took too long: connect again.
                Err(_) => *agent = self.connect(cid, &mut qemu.0, deadline)?,
            }
            if Instant::now() >= deadline {
                return Err(format!("`{run}` never succeeded"));
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

    /// Soft-reboots the VM with `systemctl soft-reboot` and returns the agent of the userspace it
    /// starts, which keeps the boot's id: systemd counts soft reboots instead.
    fn soft_reboot(
        &self,
        agent: &mut Client<VsockStream>,
        qemu: &mut KillOnDrop,
        cid: u32,
        deadline: Instant,
    ) -> Result<Client<VsockStream>, String> {
        let before = soft_reboots(agent, deadline)?;
        // The agent goes down with userspace, so it may never answer.
        let _ = run_shell(agent, argv(&["systemctl", "soft-reboot"]), deadline);
        loop {
            let mut next = self.connect(cid, &mut qemu.0, deadline)?;
            if soft_reboots(&mut next, deadline).is_ok_and(|count| count > before) {
                return Ok(next);
            }
            if Instant::now() >= deadline {
                return Err("the VM didn't come back from its soft reboot".into());
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    /// Stops the VM and boots its blank disks, onto which `wrath install` put a system, typing
    /// `passphrase` on the console when the disks ask for it.
    fn boot_installed(
        &self,
        qemu: &mut KillOnDrop,
        agent: &mut Client<VsockStream>,
        firmware: &FirmwarePaths,
        unlock: &Unlock,
        deadline: Instant,
    ) -> Result<u32, String> {
        let cid = self.start_installed(qemu, firmware, unlock, deadline)?;
        *agent = self.connect(cid, &mut qemu.0, deadline)?;
        Ok(cid)
    }

    /// Starts the installed system and unlocks its disks as `unlock` says, expecting the boot to
    /// stop there with `refused` on the console.
    fn boot_refused(
        &self,
        qemu: &mut KillOnDrop,
        firmware: &FirmwarePaths,
        unlock: &Unlock,
        refused: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        self.start_installed(qemu, firmware, unlock, deadline)?;
        self.wait_for_console(refused, deadline)
            .map_err(|()| format!("the installed system's console never said `{refused}`"))
    }

    /// Starts the installed system from the start and unlocks its disks as `unlock` says. Gives the CID the guest's agent answers on.
    fn start_installed(
        &self,
        qemu: &mut KillOnDrop,
        firmware: &FirmwarePaths,
        unlock: &Unlock,
        deadline: Instant,
    ) -> Result<u32, String> {
        let _ = qemu.0.kill();
        let _ = qemu.0.wait();
        // The live system's console stays, beside the installed one's.
        let _ = fs::rename(
            self.dir.join("console.log"),
            self.dir.join("console-live.log"),
        );
        let mut args = self.qemu_args(Boot::Installed, firmware, pick_cid(), &self.hub())?;
        let port = 20000 + (args.cid % 20000) as u16;
        if unlock.ssh_key.is_some() {
            args.argv.extend([
                "-nic".into(),
                format!("user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{port}-:{INITRD_SSH}"),
            ]);
        }
        *qemu = self.spawn(&args)?;
        match (unlock.passphrase, unlock.ssh_key) {
            (Some(passphrase), Some(key)) => {
                self.unlock_over_ssh(port, key, unlock.ssh_host_key, passphrase, deadline)?
            }
            (Some(passphrase), None) => self.type_at_prompt("passphrase", passphrase, deadline)?,
            (None, _) => {}
        }
        if let Some(pin) = unlock.pin {
            self.type_at_prompt("Please enter TPM2 PIN", pin, deadline)?;
        }
        Ok(args.cid)
    }

    /// Logs in to the initrd over SSH on `port` with `key` until it answers, and types
    /// `passphrase` at the disks' prompt there.
    fn unlock_over_ssh(
        &self,
        port: u16,
        key: &str,
        host_key: Option<&str>,
        passphrase: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        // Only the initrd presenting `host_key` is trusted, when there is one.
        let known = self.dir.join("known_hosts");
        let checking = match host_key {
            Some(host_key) => {
                let key = fs::read_to_string(self.host.workdir.join(host_key))
                    .map_err(io_err("the initrd's host key"))?;
                let mut parts = key.split_whitespace();
                let (kind, key) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                fs::write(&known, format!("[127.0.0.1]:{port} {kind} {key}\n"))
                    .map_err(io_err("known_hosts"))?;
                "StrictHostKeyChecking=yes"
            }
            None => "StrictHostKeyChecking=no",
        };
        // ssh refuses a private key others can read.
        let copy = self.dir.join("ssh-key");
        fs::copy(self.host.workdir.join(key), &copy).map_err(io_err("the SSH key"))?;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o600))
            .map_err(io_err("the SSH key"))?;
        loop {
            let mut ssh = Command::new("ssh")
                .args(["-tt", "-o", checking, "-o"])
                .arg(format!("UserKnownHostsFile={}", known.display()))
                .args(["-o", "ConnectTimeout=3", "-i"])
                .arg(&copy)
                .args(["-p", &port.to_string(), "root@127.0.0.1"])
                .arg("systemd-tty-ask-password-agent --query")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("could not run ssh: {e}"))?;
            thread::sleep(Duration::from_secs(3));
            if let Some(mut stdin) = ssh.stdin.take() {
                // The agent over SSH ends the answer at a newline; a serial console sends `\r`.
                let _ = stdin.write_all(format!("{passphrase}\n").as_bytes());
            }
            if ssh.wait().is_ok_and(|status| status.success()) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("the installed system's initrd never let SSH unlock it".into());
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

    /// Waits until the console has shown `text`, or the deadline passes.
    fn wait_for_console(&self, text: &str, deadline: Instant) -> Result<(), ()> {
        let console = self.dir.join("console.log");
        loop {
            // The console has bytes that aren't UTF-8, such as the firmware's escapes.
            let shown = fs::read(&console).unwrap_or_default();
            if String::from_utf8_lossy(&shown).contains(text) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(());
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Waits for the console to show `prompt`, then types `answer` at it.
    fn type_at_prompt(&self, prompt: &str, answer: &str, deadline: Instant) -> Result<(), String> {
        self.wait_for_console(prompt, deadline)
            .map_err(|()| format!("the installed system's console never said `{prompt}`"))?;
        let mut serial =
            UnixStream::connect(self.dir.join("serial.sock")).map_err(io_err("the console"))?;
        // A key at a time, as someone types, then Enter, which a serial console sends as `\r`.
        thread::sleep(Duration::from_secs(1));
        for key in answer.bytes().chain(*b"\r") {
            serial.write_all(&[key]).map_err(io_err("the console"))?;
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Builds `config` on the host as a test generation, copies it into the guest's store and leaves its path in `/run/wrath-share/system` and the configuration in
    /// `/run/wrath-share/configs/<name>`, for a step that installs it.
    fn prepare_build(
        &self,
        agent: &mut Client<VsockStream>,
        config: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        let name = self.copy_generation(agent, config, deadline)?;
        fs::write(
            self.dir.join(SHARE).join("system"),
            format!("{STORE_DIR}/{name}\n"),
        )
        .map_err(io_err("the system's path"))?;
        self.share_config(config)
    }

    /// Shares `config` with the scenario's cache in it, builds that on the host as a test
    /// generation and as a generation and pushes both to the cache, so the guest installing or
    /// applying the shared configuration, or applying it to another machine, fetches all of it.
    fn cache_build(&self, config: &str) -> Result<(), String> {
        if !self.spec.cache {
            return Err("`cache_build` needs the scenario's cache: `cache = true`".into());
        }
        self.share_config(config)?;
        let name = Path::new(config)
            .file_name()
            .ok_or("a configuration needs a name")?;
        let shared = std::path::absolute(self.dir.join(SHARE).join("configs").join(name))
            .map_err(io_err("the shared configuration"))?;
        let table = &crate::served::cache(self.host)?.table;
        let roles = roles_of(&shared)?;
        // Each role is a starting file, as `system.toml` is for a configuration without them, with
        // the arguments that build it.
        let starts: Vec<(PathBuf, Vec<&str>)> = if roles.is_empty() {
            vec![(shared.join("system.toml"), Vec::new())]
        } else {
            let dir = shared.join("roles");
            roles
                .iter()
                .map(|role| (dir.join(format!("{role}.toml")), vec!["--role", role]))
                .collect()
        };
        for (start, _) in &starts {
            let text = fs::read_to_string(start).map_err(io_err("the shared configuration"))?;
            fs::write(start, format!("{text}\n{table}"))
                .map_err(io_err("the shared configuration"))?;
        }
        // Locked as a repository is before it's pushed, since a configuration read from a URL is
        // read as it is.
        let shared = shared.display().to_string();
        self.host.wrath(&["check", "--config", &shared])?;
        for (_, role) in starts {
            let mut words = vec!["build", "--config", &shared];
            words.extend(role);
            self.host.wrath(&[words.as_slice(), &["--test"]].concat())?;
            // And as a generation, as `apply --host` or `install --host` from the guest builds
            // one for another machine.
            self.host.wrath(&words)?;
        }
        crate::served::push(self.host)
    }

    /// Builds `config` to boot over the network, where the guest finds it.
    fn netboot_build(&self, config: &str) -> Result<(), String> {
        let to = std::path::absolute(self.dir.join(SHARE).join("netboot"))
            .map_err(io_err("the network boot's directory"))?;
        let to = to.display().to_string();
        self.host
            .wrath(&["build", "--config", config, "--netboot", "-o", &to])
            .map(drop)
    }

    /// Copies `config` into `/run/wrath-share/configs/<name>`.
    fn share_config(&self, config: &str) -> Result<(), String> {
        let name = Path::new(config)
            .file_name()
            .ok_or("a configuration needs a name")?;
        copy_dir(
            &self.host.workdir.join(config),
            &self.dir.join(SHARE).join("configs").join(name),
        )
    }

    fn reached_over_ssh(&self) -> bool {
        self.spec.steps.iter().any(|step| {
            matches!(
                step,
                Step::ApplyHost { .. } | Step::InstallHost { .. } | Step::HostWrath { .. }
            )
        })
    }

    /// Switches the VM to `config` from the host with `wrath apply --host`, over SSH on `port`.
    fn apply_host(
        &self,
        agent: &mut Client<VsockStream>,
        config: &str,
        port: u16,
        deadline: Instant,
    ) -> Result<(), String> {
        let ssh = self.ssh_as_root(agent, port, deadline)?;
        host_command(
            self.host
                .command(&[
                    "apply",
                    "--config",
                    config,
                    "--host",
                    "root@127.0.0.1",
                    "-y",
                ])
                .env("WRATH_SSH", ssh),
        )
        .map_err(|e| format!("applying `{config}` over SSH failed: {e}"))?;
        self.share_config(config)
    }

    /// Installs `config` on the VM's disks from the host with `wrath install --host`, over SSH
    /// on `port`, as a test generation the harness reaches once it boots.
    fn install_host(
        &self,
        agent: &mut Client<VsockStream>,
        config: &str,
        args: &[String],
        port: u16,
        deadline: Instant,
    ) -> Result<(), String> {
        let ssh = self.ssh_as_root(agent, port, deadline)?;
        let mut words = vec![
            "install",
            "--config",
            config,
            "--host",
            "root@127.0.0.1",
            "--test",
            "-y",
        ];
        words.extend(args.iter().map(String::as_str));
        host_command(self.host.command(&words).env("WRATH_SSH", ssh))
            .map_err(|e| format!("installing `{config}` over SSH failed: {e}"))?;
        self.share_config(config)
    }

    /// Runs wrath on the host with `args` against the VM over SSH on `port`, and checks it as
    /// `expect` says, with what it printed on both streams. The host's own starmole stays out of
    /// it, so nothing joins the network the host is in.
    fn host_wrath(
        &self,
        agent: &mut Client<VsockStream>,
        args: &[String],
        expect: &Expect,
        port: u16,
        deadline: Instant,
    ) -> Result<(), String> {
        let ssh = self.ssh_as_root(agent, port, deadline)?;
        let mut words = Vec::new();
        for arg in args {
            if let Some(dir) = arg.strip_prefix("copy:") {
                let name = Path::new(dir)
                    .file_name()
                    .ok_or("a copied directory has a name")?;
                let copy = self.dir.join(name);
                if !copy.exists() {
                    host_command(
                        Command::new("cp")
                            .arg("-r")
                            .arg(self.host.workdir.join(dir))
                            .arg(&copy),
                    )?;
                }
                words.push(copy.display().to_string());
            } else if let Some(file) = arg.strip_prefix("private:") {
                let name = Path::new(file)
                    .file_name()
                    .ok_or("a private file has a name")?;
                let copy = self.dir.join(name);
                let failed = |e: std::io::Error| format!("{file}: {e}");
                let text = fs::read(self.host.workdir.join(file)).map_err(failed)?;
                fs::write(&copy, text).map_err(failed)?;
                fs::set_permissions(&copy, fs::Permissions::from_mode(0o600)).map_err(failed)?;
                words.push(copy.display().to_string());
            } else {
                words.push(arg.clone());
            }
        }
        let output = self
            .host
            .command(&words)
            .env("WRATH_SSH", ssh)
            .env("WRATH_STARMOLE", "false")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("could not run wrath on the host: {e}"))?;
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let exit = output.status.code().unwrap_or(-1);
        if exit != expect.exit {
            return Err(format!(
                "`wrath {}` exited {exit}, not {}:\n{said}",
                expect.run, expect.exit
            ));
        }
        if let Some(wanted) = &expect.stdout_contains
            && !said.contains(wanted.as_str())
        {
            return Err(format!(
                "`wrath {}` didn't say {wanted:?}:\n{said}",
                expect.run
            ));
        }
        Ok(())
    }

    /// How the host reaches root on the VM over SSH on `port`, as `WRATH_SSH` says it: with a
    /// key made for the run, which root is given whenever it lacks it, as after booting another
    /// system.
    fn ssh_as_root(
        &self,
        agent: &mut Client<VsockStream>,
        port: u16,
        deadline: Instant,
    ) -> Result<String, String> {
        let key = self.dir.join("ssh-host-key");
        if !key.exists() {
            host_command(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-C", "wrath-check", "-f"])
                    .arg(&key),
            )?;
        }
        let public =
            fs::read_to_string(key.with_extension("pub")).map_err(io_err("the SSH key"))?;
        let public = shell_quote(public.trim());
        let authorize = format!(
            "install -d -m 700 /root/.ssh && {{ grep -qxF {public} /root/.ssh/authorized_keys \
             2>/dev/null || echo {public} >> /root/.ssh/authorized_keys; }}"
        );
        let (code, _, stderr) = run_shell(agent, argv(&["/bin/sh", "-c", &authorize]), deadline)?;
        if code != Some(0) {
            return Err(format!("giving root the SSH key failed: {}", stderr.trim()));
        }
        Ok(format!(
            "ssh -p {port} -i {} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
             -o LogLevel=ERROR -o BatchMode=yes -o ConnectTimeout=10 -o HostName=127.0.0.1 \
             -o User=root",
            key.display()
        ))
    }

    /// Builds `config` on the host as a test generation, copies it into the guest's store and
    /// returns its name there.
    fn copy_generation(
        &self,
        agent: &mut Client<VsockStream>,
        config: &str,
        deadline: Instant,
    ) -> Result<String, String> {
        let built = self.host.wrath(&["build", "--config", config, "--test"])?;
        let name = Path::new(built.trim())
            .file_name()
            .ok_or("a generation has a name")?
            .to_string_lossy()
            .into_owned();
        self.copy_from_store(agent, &name, deadline)?;
        Ok(name)
    }

    /// Copies generation `name` and what it needs from the host's store into the guest's, where
    /// it lacks them.
    fn copy_from_store(
        &self,
        agent: &mut Client<VsockStream>,
        name: &str,
        deadline: Instant,
    ) -> Result<(), String> {
        let lab = Lab::new(self.host.work());
        let generation = StorePath::from_hash(name);
        let closure = chain::runtime_closure(&lab, &generation)?;
        let hashes: Vec<&str> = closure.iter().map(|path| path.hash()).collect();
        let (_, have, _) = run_shell(agent, argv(&["ls", STORE_DIR]), deadline)?;
        let Some(copy) = copy_command(&have, &hashes) else {
            return Ok(());
        };
        let (code, _, stderr) = run_shell(agent, argv(&["/bin/sh", "-c", &copy]), deadline)?;
        if code != Some(0) {
            return Err(format!("copying into the VM failed: {}", stderr.trim()));
        }
        Ok(())
    }
}

/// The command that copies the paths of `closure` the guest lacks, as `ls /wrath/store` there says,
/// from the host's store into its own, or `None` when it has them all.
fn copy_command(have: &str, closure: &[&str]) -> Option<String> {
    let have: BTreeSet<&str> = have.lines().collect();
    let missing: Vec<String> = closure
        .iter()
        .filter(|hash| !have.contains(*hash))
        .map(|hash| format!("{GUEST_STORE}/{hash}"))
        .collect();
    (!missing.is_empty()).then(|| format!("cp -a {} {STORE_DIR}/", missing.join(" ")))
}

/// The host's port that reaches the VM's SSH, apart for VMs that run at once.
fn ssh_port(cid: u32) -> u16 {
    30000 + (cid % 20000) as u16
}

/// Where the guest sees the host's store, from wrath's own builder.
const GUEST_STORE: &str = "/run/wrath-store";

impl Host<'_> {
    fn work(&self) -> PathBuf {
        self.work.to_path_buf()
    }

    fn store(&self) -> Result<PathBuf, String> {
        let store = self.work().join("store");
        store
            .canonicalize()
            .map_err(|e| format!("{}: {e}", store.display()))
    }

    /// `wrath` on the host with `args`, after the sources the harness was given.
    pub(crate) fn command(&self, args: &[impl AsRef<std::ffi::OsStr>]) -> Command {
        let mut command = Command::new(self.wrath);
        for source in self.sources {
            command.args(["--source", source]);
        }
        command.args(args).current_dir(self.workdir);
        command
    }

    /// Runs `wrath` on the host and returns its output.
    pub(crate) fn wrath(&self, args: &[&str]) -> Result<String, String> {
        host_command(&mut self.command(args))
    }
}

/// The roles of the configuration at `dir`, by name: its `roles/*.toml`, sorted.
fn roles_of(dir: &Path) -> Result<Vec<String>, String> {
    let Ok(entries) = fs::read_dir(dir.join("roles")) else {
        return Ok(Vec::new());
    };
    let mut roles = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_err("the configuration's roles"))?.path();
        if path.extension().is_some_and(|e| e == "toml")
            && let Some(name) = path.file_stem()
        {
            roles.push(name.to_string_lossy().into_owned());
        }
    }
    roles.sort();
    Ok(roles)
}

/// Copies the directory `from` to `to`, files and subdirectories.
fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", from.display()))?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            copy_dir(&source, &target)?;
        } else {
            fs::copy(&source, &target).map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    Ok(())
}

/// Runs a host command to completion and returns its stdout, or its stderr on failure.
fn host_command(command: &mut Command) -> Result<String, String> {
    let shown = format!(
        "{} {}",
        command.get_program().to_string_lossy(),
        command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run `{shown}`: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "`{shown}` failed ({}):\n{}{}",
        output.status,
        stdout,
        stderr.trim_end()
    ))
}

/// Identifies the current boot of the guest.
fn boot_id(agent: &mut Client<VsockStream>, deadline: Instant) -> Result<String, String> {
    let (_, stdout, _) = run_shell(
        agent,
        argv(&["cat", "/proc/sys/kernel/random/boot_id"]),
        deadline,
    )?;
    Ok(stdout.trim().to_owned())
}

/// How many times the VM's userspace was soft-rebooted since it booted.
fn soft_reboots(agent: &mut Client<VsockStream>, deadline: Instant) -> Result<u32, String> {
    let (_, stdout, _) = run_shell(
        agent,
        argv(&[
            "systemctl",
            "show",
            "--value",
            "--property=SoftRebootsCount",
        ]),
        deadline,
    )?;
    stdout
        .trim()
        .parse()
        .map_err(|_| format!("systemd says it soft-rebooted {:?} times", stdout.trim()))
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

struct QemuArgs {
    argv: Vec<String>,
    cid: u32,
}

struct FirmwarePaths {
    code: PathBuf,
    vars: PathBuf,
    secure_boot: bool,
}

impl FirmwarePaths {
    /// The firmware `OVMF_CODE` and `OVMF_VARS` name (`OVMF_SECURE_*` with Secure Boot), or else
    /// the one edk2-ovmf installs, found in `XDG_DATA_DIRS` as packages give it.
    fn from_env(firmware: Firmware) -> Result<Self, String> {
        let data_dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
        let (code, vars, dir) = match firmware {
            Firmware::Uefi => ("OVMF_CODE", "OVMF_VARS", "OVMF"),
            Firmware::SecureBoot => ("OVMF_SECURE_CODE", "OVMF_SECURE_VARS", "OVMF/secure"),
        };
        let file = |var: &str, name: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .or_else(|| found_in(&data_dirs, &format!("{dir}/{name}")))
                .ok_or_else(|| {
                    format!(
                        "{var} is not set and no {dir}/{name} is in XDG_DATA_DIRS; \
                         add edk2-ovmf to the project's packages"
                    )
                })
        };
        Ok(Self {
            code: file(code, "OVMF_CODE.fd")?,
            vars: file(vars, "OVMF_VARS.fd")?,
            secure_boot: firmware == Firmware::SecureBoot,
        })
    }
}

/// The first of `data_dirs`, a list like `XDG_DATA_DIRS`, that has `relative`.
fn found_in(data_dirs: &str, relative: &str) -> Option<PathBuf> {
    data_dirs
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join(relative))
        .find(|path| path.is_file())
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // The process may already have exited, which is fine.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The UEFI firmware and the run's copy of its variables.
fn uefi_drives(firmware: &FirmwarePaths) -> [String; 4] {
    [
        "-drive".into(),
        "if=pflash,format=raw,unit=1,file=ovmf-vars.fd".into(),
        "-drive".into(),
        format!(
            "if=pflash,format=raw,unit=0,readonly=on,file={}",
            firmware.code.display()
        ),
    ]
}

fn swtpm_args() -> [&'static str; 8] {
    [
        "socket",
        "--tpm2",
        "--tpmstate",
        "dir=tpm",
        "--ctrl",
        "type=unixio,path=swtpm.sock",
        "--log",
        "file=swtpm.log",
    ]
}

fn check_kvm() -> Result<(), String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map(drop)
        .map_err(|e| format!("/dev/kvm is not accessible: {e}"))
}

/// Picks a vsock context ID for a new VM. IDs below 3 are reserved, and IDs must be unique on
/// the host, so mix the process ID with the clock to make collisions between runs unlikely.
fn pick_cid() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    1000 + (std::process::id().wrapping_mul(7919) ^ nanos) % 1_000_000_000
}

/// How long one try of an `until` may take before the agent is connected to again.
const UNTIL_ANSWERS: Duration = Duration::from_secs(300);

fn request(
    agent: &mut Client<VsockStream>,
    request: &Request,
    deadline: Instant,
) -> io::Result<Response> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_secs(1));
    agent.stream().set_read_timeout(Some(remaining))?;
    agent.request(request)
}

fn run_shell(
    agent: &mut Client<VsockStream>,
    argv: Vec<String>,
    deadline: Instant,
) -> Result<(Option<i32>, String, String), String> {
    let shown = argv.join(" ");
    match request(agent, &Request::Run { argv }, deadline) {
        Ok(Response::Exited {
            code,
            stdout,
            stderr,
        }) => Ok((code, stdout, stderr)),
        Ok(Response::Error { message }) => Err(format!("`{shown}`: {message}")),
        Ok(Response::Pong) => Err(format!("`{shown}`: unexpected response from the agent")),
        Err(e) => Err(format!("`{shown}`: lost the guest agent: {e}")),
    }
}

/// Polls `argv`, a `systemctl is-active` command, until it prints `active`.
fn wait_for_active(
    agent: &mut Client<VsockStream>,
    argv: Vec<String>,
    what: &str,
    deadline: Instant,
) -> Result<(), String> {
    loop {
        let (_, stdout, _) = run_shell(agent, argv.clone(), deadline)?;
        let state = stdout.trim();
        if state == "active" {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("{what} is not active (state: {state})"));
        }
        thread::sleep(Duration::from_millis(500));
    }
}

fn check_expect(
    agent: &mut Client<VsockStream>,
    expect: &Expect,
    deadline: Instant,
) -> Result<(), String> {
    let (code, stdout, stderr) = run_shell(agent, argv(&["/bin/sh", "-c", &expect.run]), deadline)?;
    if code != Some(expect.exit) {
        let got = code.map_or_else(
            || "killed by a signal".to_owned(),
            |c| format!("exit code {c}"),
        );
        return Err(format!(
            "`{}`: {got}, expected {}{}",
            expect.run,
            expect.exit,
            said(&stdout, &stderr)
        ));
    }
    match &expect.stdout_contains {
        Some(needle) if !stdout.contains(needle.as_str()) => Err(format!(
            "`{}`: stdout does not contain {needle:?}, it was {:?}",
            expect.run,
            truncate(&stdout, 500)
        )),
        _ => Ok(()),
    }
}

/// What a command that failed said: its first error, and the last of what it printed, where a script
/// of several commands says which one went wrong.
fn said(stdout: &str, stderr: &str) -> String {
    const LINES: usize = 30;
    let error = stderr.lines().map(str::trim).find(|l| !l.is_empty());
    let printed: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    let last = &printed[printed.len().saturating_sub(LINES)..];
    match (error, last) {
        (None, []) => String::new(),
        (Some(error), []) => format!(": {error}"),
        (None, [line]) => format!(": {}", line.trim()),
        (None, last) => format!("; it printed:\n{}", last.join("\n")),
        (Some(error), last) => format!(": {error}; it printed:\n{}", last.join("\n")),
    }
}

/// The first `max` bytes of `text`, cut at a character boundary, with `…` if anything is left.
fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().map(|(at, _)| at).find(|&at| at >= max) {
        Some(at) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// Saves a PNG of the VM's display to `screen.png` next to the QMP socket.
fn screendump(qmp_socket: &Path) -> io::Result<()> {
    let stream = UnixStream::connect(qmp_socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;

    let commands = [
        r#"{"execute":"qmp_capabilities"}"#,
        r#"{"execute":"screendump","arguments":{"filename":"screen.png","format":"png"}}"#,
    ];
    for command in commands {
        writeln!(writer, "{command}")?;
        // Skip asynchronous events until the command's own reply arrives.
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if line.contains("\"return\"") || line.contains("\"error\"") {
                break;
            }
        }
    }
    Ok(())
}

fn shell_quote(arg: &str) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_=,.:/".contains(c))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn io_err(what: &'static str) -> impl Fn(io::Error) -> String {
    move |e| format!("could not write {what}: {e}")
}

/// What the console says when a guest won't come up by itself, so waiting longer is pointless:
/// the kernel panicked, or systemd gave up and waits in emergency mode for someone at the
/// console.
fn stuck(console: &Path) -> Option<&'static str> {
    let text = fs::read(console).ok()?;
    let text = String::from_utf8_lossy(&text);
    if text.contains("Kernel panic") {
        Some("the kernel panicked; see the console log")
    } else if text.contains("You are in emergency mode") {
        Some("it stopped in emergency mode; see the console log")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_step_shows_its_error_and_the_last_it_printed() {
        assert_eq!(said("", ""), "");
        assert_eq!(said("\n", "\nerror: no\nmore\n"), ": error: no");
        assert_eq!(said("only this\n", ""), ": only this");
        assert_eq!(said("a\n\nb\n", "oops"), ": oops; it printed:\na\nb");

        let many: String = (0..40).map(|n| format!("line {n}\n")).collect();
        let shown = said(&many, "");
        assert!(
            !shown.contains("line 9\n") && shown.ends_with("line 39"),
            "{shown}"
        );
    }

    #[test]
    fn every_wrath_the_harness_runs_gets_its_sources() {
        let sources = ["wrath=/w".to_owned()];
        let host = Host {
            wrath: Path::new("/bin/wrath"),
            workdir: Path::new("/repo"),
            work: Path::new("/repo/build/work"),
            sources: &sources,
        };
        let command = host.command(&["build", "--image"]);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--source", "wrath=/w", "build", "--image"]
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/repo")));
    }

    fn spec(text: &str) -> Result<VmSpec, toml::de::Error> {
        toml::from_str(text)
    }

    #[test]
    fn a_run_s_images_go_with_it_but_one_to_try_again_stays() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("scenarios-a");
        let image = |name: &str| {
            let path = root.path().join(name);
            fs::write(&path, "image").unwrap();
            path
        };
        let (own, peer, other) = (image("own.img"), image("peer.img"), image("other.img"));
        forget_images(&dir, None);
        record_image(&dir, &own);
        record_image(&dir, &peer);
        // Tried again with `--image`: that one stays, and goes with the next run that builds.
        forget_images(&dir, Some(&own));
        assert!(own.exists() && !peer.exists());
        forget_images(&dir, None);
        assert!(!own.exists() && other.exists());
        assert!(!images_list(&dir).exists());
    }

    #[test]
    fn an_image_two_runs_share_goes_with_the_last_of_them() {
        let root = tempfile::tempdir().unwrap();
        let (a, b) = (
            root.path().join("scenarios-a"),
            root.path().join("scenarios-b"),
        );
        let shared = root.path().join("shared.img");
        fs::write(&shared, "image").unwrap();
        record_image(&a, &shared);
        record_image(&b, &shared);
        forget_images(&b, None);
        assert!(shared.exists());
        forget_images(&a, None);
        assert!(!shared.exists());
    }

    #[test]
    fn a_run_s_disks_go_and_its_logs_stay() {
        let dir = tempfile::tempdir().unwrap();
        let peer = dir.path().join(PEERS).join("home");
        fs::create_dir_all(&peer).unwrap();
        for at in [dir.path(), peer.as_path()] {
            for name in ["disk.qcow2", "blank0.qcow2", "console.log"] {
                fs::write(at.join(name), "").unwrap();
            }
        }
        remove_disks(dir.path());
        for at in [dir.path(), peer.as_path()] {
            assert!(at.join("console.log").exists());
            assert!(!at.join("disk.qcow2").exists() && !at.join("blank0.qcow2").exists());
        }
    }

    #[test]
    fn powering_off_is_the_last_step() {
        let last = spec("config = \"a\"\nsteps = [{ run = \"x\" }, { powers_off = true }]\n");
        assert_eq!(last.unwrap().steps.last(), Some(&Step::PowersOff));
        let error = spec("config = \"a\"\nsteps = [{ powers_off = true }, { run = \"x\" }]\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("nothing runs after"), "{error}");
    }

    #[test]
    fn a_peer_boots_again_with_kernel_options_and_boots_what_it_installed() {
        let peers = "peers = [{ name = \"n1\", config = \"b\", blank_disks = [\"8G\"] }]\n";
        let parsed = spec(&format!(
            "config = \"a\"\n{peers}steps = [\
             {{ boot_peer = \"n1\", kernel_options_from = \"/tmp/options\" }}, \
             {{ on = \"n1\", boot_installed = true }}]\n"
        ))
        .unwrap();
        assert_eq!(parsed.peers[0].blank_disks, ["8G"]);
        assert_eq!(
            parsed.steps,
            [
                Step::BootPeer {
                    peer: "n1".into(),
                    kernel_options_from: Some("/tmp/options".into()),
                },
                Step::BootInstalledOn { peer: "n1".into() },
            ]
        );
        let unknown = spec("config = \"a\"\nsteps = [{ boot_peer = \"n2\" }]\n").unwrap_err();
        assert!(unknown.to_string().contains("none of `peers`"), "{unknown}");
        let unlocked = spec(&format!(
            "config = \"a\"\n{peers}steps = [{{ on = \"n1\", boot_installed = true, \
             passphrase = \"x\" }}]\n"
        ))
        .unwrap_err();
        assert!(unlocked.to_string().contains("with its TPM"), "{unlocked}");
    }

    #[test]
    fn kernel_options_reach_the_stub_with_commas_doubled() {
        assert!(kernel_options("").is_empty());
        assert_eq!(
            kernel_options("starmole.invite=a,b"),
            [
                "-smbios",
                "type=11,value=io.systemd.stub.kernel-cmdline-extra=starmole.invite=a,,b"
            ]
        );
    }

    #[test]
    fn firmware_is_found_in_the_first_data_dir_that_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let (empty, first, second) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("c"),
        );
        for with in [&first, &second] {
            fs::create_dir_all(with.join("OVMF")).unwrap();
            fs::write(with.join("OVMF/OVMF_CODE.fd"), "").unwrap();
        }
        let dirs = format!(
            "{}::{}:{}",
            empty.display(),
            first.display(),
            second.display()
        );

        assert_eq!(
            found_in(&dirs, "OVMF/OVMF_CODE.fd"),
            Some(first.join("OVMF/OVMF_CODE.fd"))
        );
        assert_eq!(found_in(&dirs, "OVMF/secure/OVMF_CODE.fd"), None);
        assert_eq!(found_in("", "OVMF/OVMF_CODE.fd"), None);
    }

    #[test]
    fn parses_spec_with_defaults() {
        let spec = spec("config = \"x\"\n").unwrap();

        assert_eq!(spec.config, "x");
        assert_eq!(spec.firmware, Firmware::Uefi);
        assert!(!spec.tpm);
        assert!(spec.wait_for.is_empty());
        assert!(spec.expect.is_empty());
        assert_eq!(spec.timeout_secs, 300);
    }

    #[test]
    fn a_scenario_can_start_in_secure_boot_setup_mode() {
        let spec = spec("config = \"x\"\nfirmware = \"secure-boot\"\n").unwrap();
        assert_eq!(spec.firmware, Firmware::SecureBoot);
    }

    #[test]
    fn wrath_is_the_only_store_a_scenario_may_name() {
        assert_eq!(
            spec("config = \"x\"\nstore = \"wrath\"\n").unwrap().config,
            "x"
        );

        for other in ["host", "image", "nfs"] {
            let err = spec_err(&format!("config = \"x\"\nstore = \"{other}\"\n"));
            assert!(err.contains(&format!("unknown variant `{other}`")), "{err}");
        }
    }

    #[test]
    fn a_scenario_needs_a_config() {
        assert!(spec_err("").contains("missing field `config`"));
        let err = spec_err("image = \"x\"\nconfig = \"y\"\n");
        assert!(err.contains("unknown field `image`"), "{err}");
    }

    #[test]
    fn only_a_disk_image_file_boots() {
        let dir = tempfile::tempdir().unwrap();
        let err = check_image(dir.path()).unwrap_err();
        assert!(err.ends_with("is not a disk image"), "{err}");

        let image = dir.path().join("system.img");
        fs::write(&image, "").unwrap();
        assert_eq!(check_image(&image), Ok(()));
    }

    #[test]
    fn a_system_in_wraths_store_is_copied_in_by_what_the_guest_lacks() {
        let have = "aaa\nbbb\n";
        let closure = ["aaa", "ccc", "bbb", "ddd"];
        assert_eq!(
            copy_command(have, &closure),
            Some("cp -a /run/wrath-store/ccc /run/wrath-store/ddd /wrath/store/".to_owned())
        );
        assert_eq!(copy_command("aaa\nccc\nbbb\nddd\n", &closure), None);
    }

    fn spec_err(text: &str) -> String {
        spec(text).unwrap_err().message().to_owned()
    }

    #[test]
    fn parses_wait_conditions_and_expectations() {
        let spec = spec(
            r#"
            config = "x"
            tpm = true
            wait_for = ["agent", "unit:multi-user.target"]
            expect = [{ run = "uname", stdout_contains = "Linux" }]
            "#,
        )
        .unwrap();

        assert_eq!(
            spec.wait_for,
            [WaitFor::Agent, WaitFor::Unit("multi-user.target".into())]
        );
        assert_eq!(
            spec.expect,
            [Expect {
                run: "uname".into(),
                exit: 0,
                stdout_contains: Some("Linux".into()),
            }]
        );
    }

    #[test]
    fn rejects_unknown_wait_condition_and_firmware() {
        for bad in [
            "config = \"x\"\nwait_for = [\"port:80\"]\n",
            "config = \"x\"\nwait_for = [\"unit:\"]\n",
        ] {
            let err = spec(bad).unwrap_err();
            assert!(err.message().starts_with("unknown wait condition"), "{err}");
        }

        let err = spec("config = \"x\"\nfirmware = \"bios\"\n").unwrap_err();
        assert!(err.message().contains("unknown variant `bios`"), "{err}");
    }

    #[test]
    fn truncate_cuts_long_output_at_a_character() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("exactly", 7), "exactly");
        assert_eq!(truncate("åäö and more", 3), "åä…");
    }

    #[test]
    fn shell_quote_leaves_plain_args_and_quotes_the_rest() {
        assert_eq!(shell_quote("-drive"), "-drive");
        assert_eq!(
            shell_quote("if=virtio,file=disk.qcow2"),
            "if=virtio,file=disk.qcow2"
        );
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn cids_are_never_reserved() {
        assert!(pick_cid() >= 1000);
    }

    #[test]
    fn a_config_scenario_has_steps() {
        let spec = spec(
            r#"
            config = "fixtures/configs/basic"
            wait_for = ["user-unit:demo:niri.service"]
            steps = [
              { apply_config = "fixtures/configs/basic-changed", expect_plan = ["8081"] },
              { apply_config = "fixtures/configs/basic", try_for = "20s" },
              { apply_host = "fixtures/configs/basic-changed" },
              { reboot = true },
              { run = "curl localhost", stdout_contains = "200" },
              { expect_no_reboot = true },
            ]
            "#,
        )
        .unwrap();

        assert_eq!(spec.config, "fixtures/configs/basic");
        assert_eq!(
            spec.wait_for,
            [WaitFor::UserUnit {
                user: "demo".into(),
                unit: "niri.service".into()
            }]
        );
        assert_eq!(
            spec.steps,
            [
                Step::ApplyConfig {
                    config: "fixtures/configs/basic-changed".into(),
                    expect_plan: vec!["8081".into()],
                    try_for: None,
                    exit: 0,
                },
                Step::ApplyConfig {
                    config: "fixtures/configs/basic".into(),
                    expect_plan: Vec::new(),
                    try_for: Some("20s".into()),
                    exit: 0,
                },
                Step::ApplyHost {
                    config: "fixtures/configs/basic-changed".into(),
                },
                Step::Reboot,
                Step::Run(Expect {
                    run: "curl localhost".into(),
                    exit: 0,
                    stdout_contains: Some("200".into()),
                }),
                Step::ExpectNoReboot,
            ]
        );
    }

    #[test]
    fn a_command_can_run_as_a_user() {
        let spec = spec(
            "config = \"c\"\n\
             steps = [{ run_as = \"demo\", run = \"echo 'hi'\", stdout_contains = \"hi\" }]\n",
        )
        .unwrap();
        assert_eq!(
            spec.steps,
            [Step::Run(Expect {
                run: "su demo -c 'echo '\\''hi'\\'''".into(),
                exit: 0,
                stdout_contains: Some("hi".into()),
            })]
        );
    }

    #[test]
    fn a_step_does_one_thing() {
        for bad in [
            "config = \"c\"\nsteps = [{ run = \"x\", apply_config = \"y\" }]\n",
            "config = \"c\"\nsteps = [{}]\n",
            "config = \"c\"\nsteps = [{ expect_no_reboot = false }]\n",
            "config = \"c\"\nsteps = [{ run = \"x\", expect_plan = [\"y\"] }]\n",
        ] {
            let err = spec(bad).unwrap_err();
            assert!(err.message().contains("step"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_command_can_run_on_a_peer() {
        let parsed = spec(
            "config = \"a\"\npeers = [{ name = \"server\", config = \"b\" }]\n\
             steps = [{ run = \"x\", on = \"server\" }, { run = \"y\" }]\n",
        )
        .unwrap();
        assert_eq!(
            parsed.peers,
            [Peer {
                name: "server".into(),
                config: Some("b".into()),
                tpm: false,
                blank_disks: Vec::new(),
            }]
        );
        let expect = |run: &str| Expect {
            run: run.into(),
            exit: 0,
            stdout_contains: None,
        };
        assert_eq!(
            parsed.steps,
            [
                Step::RunOn {
                    peer: "server".into(),
                    expect: expect("x")
                },
                Step::Run(expect("y")),
            ]
        );
    }

    #[test]
    fn only_a_command_runs_on_a_peer_the_scenario_has() {
        for (bad, says) in [
            (
                "steps = [{ run = \"x\", on = \"server\" }]",
                "none of `peers` is called that",
            ),
            (
                "peers = [{ name = \"other\", config = \"b\" }]\n\
                 steps = [{ run = \"x\", on = \"server\" }]",
                "none of `peers` is called that",
            ),
            (
                "peers = [{ name = \"blank\" }]\nsteps = [{ run = \"x\", on = \"blank\" }]",
                "only the network reaches it",
            ),
            (
                "peers = [{ name = \"server\", config = \"b\" }]\n\
                 steps = [{ reboot = true, on = \"server\" }]",
                "only a `run` or `until` step",
            ),
            (
                "peers = [{ name = \"server\", config = \"b\" }]\n\
                 steps = [{ run = \"x\", run_as = \"john\", on = \"server\" }]",
                "only a `run` or `until` step",
            ),
            (
                "peers = [{ name = \"a\", config = \"b\" }, { name = \"a\", config = \"c\" }]",
                "two of `peers` are called `a`",
            ),
            (
                "peers = [{ name = \"../a\", config = \"b\" }]",
                "can't be a peer's name",
            ),
        ] {
            let err = spec(&format!("config = \"a\"\n{bad}\n")).unwrap_err();
            assert!(err.message().contains(says), "{bad}: {err}");
        }
    }

    #[test]
    fn user_units_name_the_user() {
        let err = spec("config = \"x\"\nwait_for = [\"user-unit:niri.service\"]\n").unwrap_err();
        assert!(err.message().starts_with("unknown wait condition"), "{err}");
    }
}
