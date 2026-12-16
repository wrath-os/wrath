//! Signed releases (decision 0066): records that pin a commit and each machine's system, signed
//! with SSH keys a machine's configuration lists.

// Until following releases reads them (0066, step 3).
#[allow(dead_code)]
pub(crate) mod signature;
