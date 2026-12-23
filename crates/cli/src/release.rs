//! Signed releases (decision 0066): records that pin a commit and each machine's system, signed
//! with SSH keys a machine's configuration lists.

use std::path::PathBuf;

pub(crate) mod accept;
pub(crate) mod after;
pub(crate) mod follow;
pub(crate) mod halt;
pub(crate) mod make;
pub(crate) mod record;
pub(crate) mod signature;
pub(crate) mod soak;

#[derive(clap::Subcommand, Debug)]
pub enum ReleaseCommand {
    /// Build every machine of the configuration `-C` names, fetched as machines fetch it, and
    /// write a release of them into a checkout of the releases branch, to sign and push
    Make {
        /// The checkout of the releases branch
        #[arg(long, value_name = "DIR")]
        into: PathBuf,
        /// Have machines take it at once, without waiting for each other or for the one before to
        /// be good
        #[arg(long)]
        urgent: bool,
    },
    /// Write a halt of a release beside it, to sign and push, so machines pass the release over
    Halt {
        /// The release, such as `releases/1042.toml`
        file: PathBuf,
        /// What's wrong with it, in a line, which machines show
        #[arg(long, value_name = "TEXT")]
        why: String,
    },
    /// Say who signed or halted a release, and which machines would take it
    Check {
        /// The release, such as `releases/1042.toml`, with its signatures beside it
        file: PathBuf,
    },
}
