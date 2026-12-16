//! Signed releases (decision 0066): records that pin a commit and each machine's system, signed
//! with SSH keys a machine's configuration lists.

use std::path::PathBuf;

pub(crate) mod accept;
pub(crate) mod follow;
pub(crate) mod make;
pub(crate) mod record;
pub(crate) mod signature;

#[derive(clap::Subcommand, Debug)]
pub enum ReleaseCommand {
    /// Build every machine of the configuration `-C` names, fetched as machines fetch it, and
    /// write a release of them into a checkout of the releases branch, to sign and push
    Make {
        /// The checkout of the releases branch
        #[arg(long, value_name = "DIR")]
        into: PathBuf,
    },
    /// Say who signed a release, and which machines would take it
    Check {
        /// The release, such as `releases/1042.toml`, with its signatures beside it
        file: PathBuf,
    },
}
