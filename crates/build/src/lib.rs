//! The builder and store. See `design/store.md` for the design and the experiments behind it.

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

pub mod building;
pub mod cache;
pub mod chain;
pub mod collect;
pub mod content;
pub(crate) mod contents;
pub mod early;
pub mod fixup;
pub mod graph;
pub mod http;
pub mod image;
pub mod initrd;
pub(crate) mod integrity;
pub(crate) mod memo;
pub mod netboot;
pub mod process;
pub mod progress;
pub mod records;
pub mod repro;
pub mod requires;
pub(crate) mod room;
pub mod running;
pub mod runpath;
#[expect(
    clippy::disallowed_methods,
    reason = "its code is in every build's key"
)]
pub mod sandbox;
pub mod seed;
pub mod seed_pack;
#[expect(
    clippy::disallowed_methods,
    reason = "in a build's tree; its code is in build keys"
)]
pub(crate) mod settle;
pub mod split;
pub mod store;
pub(crate) mod syscalls;
pub mod uki;
pub(crate) mod unchanged;
pub mod untrusted;
pub mod upstream;
pub mod view;
pub use wrath_whole as whole;

#[cfg(test)]
mod sim;
