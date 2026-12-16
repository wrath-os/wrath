//! Signed releases (decision 0066): records that pin a commit and each machine's system, signed
//! with SSH keys a machine's configuration lists.

// Until following releases uses them (0066, step 3).
#[allow(dead_code)]
pub(crate) mod accept;
#[allow(dead_code)]
pub(crate) mod record;
#[allow(dead_code)]
pub(crate) mod signature;
