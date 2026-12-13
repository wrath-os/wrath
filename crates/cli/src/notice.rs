//! What logins show about the machine: a file per subject in `/wrath/system/notice.d`, there only
//! while there's something to say. grapes has PAM show the directory at console and SSH logins.

use std::path::Path;

use wrath_build::whole;

const DIR: &str = "wrath/system/notice.d";

/// Says `text` about `subject` as people log in to the machine at `root`, or nothing when `None`.
pub fn set(root: &Path, subject: &str, text: Option<&str>) -> Result<(), String> {
    let path = root.join(DIR).join(subject);
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    match text {
        Some(text) => {
            std::fs::create_dir_all(root.join(DIR)).map_err(failed)?;
            whole::write(&path, format!("wrath: {text}\n")).map_err(failed)
        }
        None => remove(&path).map_err(failed),
    }
}

/// Removes the file at `path`, if it's there.
pub(crate) fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// What logins show about `subject` on the machine at `root`.
#[cfg(test)]
pub fn get(root: &Path, subject: &str) -> Option<String> {
    std::fs::read_to_string(root.join(DIR).join(subject)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_subject_has_its_own_notice() {
        let root = tempfile::tempdir().unwrap();
        set(root.path(), "upgrade", Some("it failed")).unwrap();
        set(root.path(), "boot", Some("it fell back")).unwrap();
        assert_eq!(get(root.path(), "upgrade").unwrap(), "wrath: it failed\n");
        set(root.path(), "upgrade", None).unwrap();
        set(root.path(), "upgrade", None).unwrap();
        assert_eq!(get(root.path(), "upgrade"), None);
        assert_eq!(get(root.path(), "boot").unwrap(), "wrath: it fell back\n");
    }
}
