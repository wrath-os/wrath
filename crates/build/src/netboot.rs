//! A generation to boot over the network: a kernel, an initrd that brings the whole root with it,
//! and an iPXE script that starts them. The machine needs no disk and nothing more from the
//! network, and runs from memory.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;

use crate::chain::fresh;
use crate::image;
use crate::initrd::{self, Node, Nodes};
use crate::process::run;
use crate::store::{Lab, StorePath, with_path};
use crate::whole;

const KERNEL: &str = "kernel";
const INITRD: &str = "initrd";
const SCRIPT: &str = "boot.ipxe";

/// What the directory holds, the script that names the others last.
pub const FILES: [&str; 3] = [KERNEL, INITRD, SCRIPT];

/// The root's image in the initrd, which `system/netboot-root` mounts.
const ROOT_IMAGE: &str = "wrath-root.erofs";

/// The initrd's unit that puts the root together, before the one that readies it to switch to.
const UNIT: &str = "[Unit]\nDescription=Mount the root the network boot brought\n\
    DefaultDependencies=no\nAfter=systemd-modules-load.service\n\
    Before=initrd-root-fs.target wrath-root.service\n\n[Service]\nType=oneshot\n\
    RemainAfterExit=yes\nExecStart=/bin/sh /etc/wrath-netboot\n";

/// Makes the directory `out` with what boots `generation` over the network. `configuration`,
/// `install`, `options` and `work` are as for [`image::image`].
pub fn netboot(
    lab: &Lab,
    generation: &StorePath,
    configuration: Option<&Path>,
    install: Option<&StorePath>,
    options: &str,
    work: &Path,
    out: &Path,
) -> Result<(), String> {
    let _turn = image::turn(work)?;
    let root = work.join("root");
    image::whole_root(lab, generation, configuration, install, &root)?;
    let packed = work.join(ROOT_IMAGE);
    pack(&root, &packed)?;

    fresh(out)?;
    let (kernel, _) = image::boot_file(lab, generation, "kernel")?;
    let (own_initrd, _) = image::boot_file(lab, generation, "initrd")?;
    image::copy(&kernel, &out.join(KERNEL))?;
    write_initrd(&own_initrd, &packed, &out.join(INITRD))?;
    fs::remove_file(&packed).map_err(with_path(&packed))?;
    let params = image::params(lab, generation, options)?;
    image::write(&out.join(SCRIPT), &script(&params))
}

/// The iPXE script, beside the kernel and initrd it names. `${options}`, set by the script that
/// chains to this one, goes on the kernel's command line; unset, it's empty.
fn script(params: &str) -> String {
    // The root comes with the initrd, not from a disk.
    let params = params
        .split_whitespace()
        .filter(|param| !param.starts_with("root=") && *param != "rw")
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "#!ipxe\nkernel {KERNEL} initrd={INITRD} {params} ${{options}}\ninitrd {INITRD}\nboot\n"
    )
}

/// A compressed read-only file system of `root`, owned by root inside.
fn pack(root: &Path, image: &Path) -> Result<(), String> {
    run(
        Command::new("mkfs.erofs")
            .args(["--quiet", "-zzstd,level=9", "-C65536", "--all-root"])
            .args(["-L", crate::graph::ROOT_LABEL])
            .arg(image)
            .arg(root),
        "compressing the root",
    )
}

/// Writes `own`, a system's initrd, to `out` with an archive after it that adds the root's image
/// and what mounts it. The kernel unpacks one after the other.
fn write_initrd(own: &Path, root_image: &Path, out: &Path) -> Result<(), String> {
    let mut nodes = Nodes::new();
    let file = |mode, text: &str| Node::File {
        mode,
        bytes: text.as_bytes().to_vec(),
    };
    let units = "etc/systemd/system";
    initrd::insert(
        &mut nodes,
        "etc/wrath-netboot",
        file(0o755, include_str!("../system/netboot-root")),
    );
    initrd::insert(
        &mut nodes,
        &format!("{units}/wrath-netboot.service"),
        file(0o644, UNIT),
    );
    for target in ["initrd-root-fs.target", "wrath-root.service"] {
        initrd::insert(
            &mut nodes,
            &format!("{units}/{target}.requires/wrath-netboot.service"),
            Node::Link("../wrath-netboot.service".to_owned()),
        );
    }
    let mut own = fs::read(own).map_err(with_path(own))?;
    // An archive starts at a multiple of four bytes.
    initrd::pad(&mut own);
    let mut to = BufWriter::new(whole::draft::create(out).map_err(with_path(out))?);
    to.write_all(&own).map_err(with_path(out))?;
    initrd::write_with_file(&nodes, ROOT_IMAGE, root_image, &mut to)?;
    to.flush().map_err(with_path(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_starts_the_kernel_without_a_disk_and_with_the_servers_options() {
        let text = script("root=LABEL=wrath-root rw console=ttyS0 init=/wrath/store/a/init");
        assert_eq!(
            text,
            "#!ipxe\nkernel kernel initrd=initrd console=ttyS0 init=/wrath/store/a/init \
             ${options}\ninitrd initrd\nboot\n"
        );
    }

    #[test]
    fn the_root_and_what_mounts_it_follow_the_systems_own_initrd() {
        let dir = tempfile::tempdir().unwrap();
        let (own, root, out) = (
            dir.path().join("own"),
            dir.path().join("root.erofs"),
            dir.path().join("initrd"),
        );
        fs::write(&own, "own!!").unwrap();
        fs::write(&root, "ROOT IMAGE").unwrap();
        write_initrd(&own, &root, &out).unwrap();
        let bytes = fs::read(&out).unwrap();
        assert!(bytes.starts_with(b"own!!\0\0\x00070701"));
        assert_eq!(bytes.len() % 4, 0);
        let at = |part: &[u8]| bytes.windows(part.len()).position(|w| w == part);
        assert!(at(b"wrath-root.erofs\0").unwrap() < at(b"ROOT IMAGE").unwrap());
        assert!(at(b"wrath-root.service.requires/wrath-netboot.service\0").is_some());
        assert!(at(b"ROOT IMAGE").unwrap() < at(b"TRAILER!!!").unwrap());
    }
}
