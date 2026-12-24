//! Changes to the code that goes over packages which make no difference to any of them.
//!
//! That code's digest, its rules, is in what packages are recorded and keyed by, so a change to it
//! goes over every package again, and builds what stays at its build's path again. One that only
//! does the same in another way is listed here instead, and keeps the digest from before it.
//! Listing one takes going over every package grapes has with it and finding each record the same.

/// Digests of code, each with the one it stands for: what its packages were made with before.
const SAME: [(&str, &str); 2] = [
    // Big files are mapped, and edited in place.
    (
        "2b14528275b8026efb8eb740db2a47b6325b4ae1ad4804120570ceb19f2ef8a8",
        "18b22035c62a0e6e224023fd3e8d2195e59f97da00f34f415cd489dbf2786a47",
    ),
    (
        "a36eca8e0944340d0fdaf70d4fa9864221d11bdc2b3910f8aa8793585f353cbf",
        "c78b61644ac47d7951bc3c86c601961d4ad4e69263f466434ce69ad77491f8fe",
    ),
];

/// The digest to record for code with `digest`.
pub(crate) fn before(digest: String) -> String {
    SAME.iter()
        .find(|(now, _)| *now == digest)
        .map_or(digest, |(_, before)| (*before).to_owned())
}
