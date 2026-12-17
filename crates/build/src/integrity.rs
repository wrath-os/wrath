//! Subresource integrity strings, as npm's and pnpm's locks give a package's hash:
//! `sha512-<base64>`, sometimes several separated by spaces.

use std::fs;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::store::with_path;

/// The strongest hash in `sri` that's worth checking, as its algorithm and base64 digest. SHA-1,
/// which old locks still carry, isn't: such a source is pinned on its first fetch instead.
fn strongest(sri: &str) -> Option<(&str, &str)> {
    let hashes: Vec<(&str, &str)> = sri
        .split_whitespace()
        .filter_map(|hash| {
            let (algorithm, rest) = hash.split_once('-')?;
            Some((algorithm, rest.split('?').next().unwrap_or(rest)))
        })
        .collect();
    ["sha512", "sha384", "sha256"]
        .into_iter()
        .find_map(|wanted| {
            hashes
                .iter()
                .find(|(algorithm, _)| *algorithm == wanted)
                .copied()
        })
}

/// Checks the file at `path`, fetched from `url`, against `sri`. One with no hash worth checking
/// passes, and its lock pins what was fetched.
pub(crate) fn check(path: &Path, url: &str, sri: &str) -> Result<(), String> {
    let Some((algorithm, expected)) = strongest(sri) else {
        return Ok(());
    };
    let bytes = fs::read(path).map_err(with_path(path))?;
    let digest = match algorithm {
        "sha512" => Sha512::digest(&bytes).to_vec(),
        "sha384" => Sha384::digest(&bytes).to_vec(),
        _ => Sha256::digest(&bytes).to_vec(),
    };
    let found = STANDARD.encode(&digest);
    if found == expected {
        Ok(())
    } else {
        Err(format!(
            "{url} has {algorithm}-{found}, and {algorithm}-{expected} was expected"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_SHA512: &str = "sha512-3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyknw==";

    fn abc() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.tgz");
        fs::write(&path, "abc").unwrap();
        (dir, path)
    }

    #[test]
    fn a_file_with_the_locked_hash_passes() {
        let (_dir, path) = abc();
        check(&path, "https://registry/abc.tgz", ABC_SHA512).unwrap();
        let sha384 = "sha384-ywB1P0WjXou1oD1pmsZQBycsMqsO3tFjGotgWkP/W+2AhgcroefMI1i67KE0yCWn";
        check(&path, "https://registry/abc.tgz", sha384).unwrap();
    }

    #[test]
    fn a_file_with_another_hash_is_refused_with_both() {
        let (_dir, path) = abc();
        fs::write(&path, "abd").unwrap();
        let error = check(&path, "https://registry/abc.tgz", ABC_SHA512).unwrap_err();
        assert!(
            error.starts_with("https://registry/abc.tgz has sha512-"),
            "{error}"
        );
        assert!(
            error.ends_with(&format!("and {ABC_SHA512} was expected")),
            "{error}"
        );
    }

    #[test]
    fn the_strongest_hash_is_checked_and_sha1_alone_isnt() {
        let (_dir, path) = abc();
        let both = format!("sha1-wrongbutignored= {ABC_SHA512}");
        check(&path, "https://registry/abc.tgz", &both).unwrap();
        check(
            &path,
            "https://registry/abc.tgz",
            "sha1-qZk+NkcGgWq6PiVxeFDCbJzQ2J0=",
        )
        .unwrap();
        assert_eq!(
            strongest("sha1-x sha256-y?opt sha512-z"),
            Some(("sha512", "z"))
        );
    }
}
