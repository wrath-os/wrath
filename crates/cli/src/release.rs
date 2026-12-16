//! Signed releases (decision 0066): records that pin a commit and each machine's system, signed
//! with SSH keys a machine's configuration lists.

pub(crate) mod accept;
pub(crate) mod follow;
pub(crate) mod record;
pub(crate) mod signature;
