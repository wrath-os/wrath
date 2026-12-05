//! A home's secrets (0053): encrypted with age to the home's `secret_recipients`, carried in each
//! home generation as they are, and decrypted only by their owner, with the home's own key, into
//! `$XDG_RUNTIME_DIR/wrath`, at apply and by a user unit at login. Files that use a secret are
//! filled in there too, and linked into the home from there, so plain text never reaches the
//! store.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use age::secrecy::ExposeSecret;
use serde_json::{Map, Value, json};
use wrath_model::Model;

/// The home's key, under its state: an age identity made by the first apply, readable by its
/// owner only.
const KEY: &str = "key";
/// What a generation says about its secrets and the files filled in with them.
const SPEC: &str = "secrets.json";
/// The user unit that decrypts the secrets at login.
const UNIT: &str = "wrath-secrets.service";

/// The home's key, made the first time it's asked for.
fn key(state: &Path) -> Result<age::x25519::Identity, String> {
    let file = state.join(KEY);
    match fs::read_to_string(&file) {
        Ok(text) => text
            .trim()
            .parse()
            .map_err(|e| format!("{}: not an age key: {e}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(state).map_err(|e| at(state, e))?;
            let identity = age::x25519::Identity::generate();
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
                .map_err(|e| at(&file, e))?;
            writeln!(out, "{}", identity.to_string().expose_secret()).map_err(|e| at(&file, e))?;
            Ok(identity)
        }
        Err(e) => Err(at(&file, e)),
    }
}

/// The home's key on this machine, to encrypt its secrets to, as `wrath secret recipients`
/// prints it.
pub fn recipient(state: &Path) -> Result<String, String> {
    key(state).map(|identity| identity.to_public().to_string())
}

/// The private key `wrath secret edit` decrypts a home's secrets with, besides the user's own,
/// once the home has one.
pub fn identity_file(state: &Path) -> Option<PathBuf> {
    Some(state.join(KEY)).filter(|file| file.is_file())
}

/// Adds the home's secrets to the tree of a generation of `user`'s home: each encrypted file, as
/// age armors it, what to decrypt and fill in, and the unit that does it at login with `wrath`,
/// the program at that path. Makes the home's key, so the home has one from its first apply.
pub fn add(
    model: &Model,
    after: &Value,
    user: &str,
    state: &Path,
    wrath: &Path,
    entries: &mut Value,
    objects: &mut Map<String, Value>,
) -> Result<(), String> {
    let templates = after["homes"][user]["templates"].as_object();
    if model.secrets.is_empty() && templates.is_none_or(Map::is_empty) {
        return Ok(());
    }
    key(state)?;
    let mut put = |path: String, mode: u32, text: String| {
        let object = wrath_build::graph::object_name(text.as_bytes());
        entries[path] = json!({"kind": "file", "mode": mode, "object": object});
        objects.insert(object, json!(text));
    };
    let mut secrets = Map::new();
    for (name, bytes) in crate::generations::encrypted_secrets(model)? {
        put(format!("secrets/{name}.age"), 0o444, armored(&bytes)?);
        let secret = &model.secrets[&name];
        let link = secret.link.as_deref().map(in_home);
        secrets.insert(name, json!({"mode": secret.mode, "link": link}));
    }
    let templates: Map<String, Value> = templates
        .into_iter()
        .flatten()
        .map(|(path, template)| {
            let filled = json!({"mode": template["mode"], "parts": template["parts"]});
            (in_home(path), filled)
        })
        .collect();
    let spec = json!({"secrets": secrets, "templates": templates});
    put(SPEC.to_owned(), 0o444, spec.to_string());
    let unit = format!(
        "[Unit]\nDescription=Decrypt this home's secrets\n\n[Service]\nType=oneshot\n\
         RemainAfterExit=yes\nExecStart={} home-secrets\n\n[Install]\nWantedBy=default.target\n",
        wrath.display()
    );
    let units = "files/.config/systemd/user";
    put(format!("{units}/{UNIT}"), 0o444, unit);
    entries[format!("{units}/default.target.wants/{UNIT}")] =
        json!({"kind": "link", "target": format!("../{UNIT}")});
    Ok(())
}

/// A path in the home, as `~/.netrc`, relative to it.
fn in_home(path: &str) -> String {
    path.strip_prefix("~/").unwrap_or(path).to_owned()
}

/// An encrypted file as age armors it, which is text, as a tree's files are.
fn armored(bytes: &[u8]) -> Result<String, String> {
    if bytes.starts_with(b"-----BEGIN AGE ENCRYPTED FILE-----") {
        return String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string());
    }
    let mut writer =
        age::armor::ArmoredWriter::wrap_output(Vec::new(), age::armor::Format::AsciiArmor)
            .map_err(|e| e.to_string())?;
    writer.write_all(bytes).map_err(|e| e.to_string())?;
    let out = writer.finish().map_err(|e| e.to_string())?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

/// Decrypts the secrets of the home generation at `generation` with the home's key, fills in the
/// files that use them, in `$XDG_RUNTIME_DIR/wrath`, and links those into `home`. Returns notes
/// about files left alone.
pub fn unlock(
    state: &Path,
    generation: &Path,
    user: &str,
    home: &Path,
) -> Result<Vec<String>, String> {
    let linked = state.join("linked-secrets");
    if !generation.join(SPEC).exists() && !linked.exists() {
        return Ok(Vec::new());
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or(
            "there's no `XDG_RUNTIME_DIR` here, so the home's secrets wait for your next login",
        )?;
    let dir = runtime.join("wrath");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| at(&dir, e))?;
    let fresh = dir.join(format!(".new-{}", std::process::id()));
    let _ = fs::remove_dir_all(&fresh);
    private_dir(&fresh)?;
    let made = fill(state, generation, &dir, &fresh);
    if made.is_ok() {
        for part in ["secrets", "files"] {
            let (now, new) = (dir.join(part), fresh.join(part));
            if now.exists() {
                fs::rename(&now, fresh.join(format!("old-{part}"))).map_err(|e| at(&now, e))?;
            }
            if new.exists() {
                fs::rename(&new, &now).map_err(|e| at(&new, e))?;
            }
        }
    }
    let _ = fs::remove_dir_all(&fresh);
    made?;
    let through = dir.join("files");
    let files = crate::homes::Files {
        user,
        home,
        owner: None,
        source: &through,
        through: &through,
    };
    crate::homes::link(Path::new("/"), &files, &linked)
}

/// Decrypts and fills in, in `fresh`, what the generation at `generation` says, for `dir`, where
/// it ends up.
fn fill(state: &Path, generation: &Path, dir: &Path, fresh: &Path) -> Result<(), String> {
    let file = generation.join(SPEC);
    let spec: Value = match fs::read_to_string(&file) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(at(&file, e)),
    };
    let identity = key(state)?;
    let secrets = fresh.join("secrets");
    let files = fresh.join("files");
    private_dir(&secrets)?;
    private_dir(&files)?;
    for (name, secret) in spec["secrets"].as_object().into_iter().flatten() {
        let encrypted = generation.join(format!("secrets/{name}.age"));
        let bytes = fs::read(&encrypted).map_err(|e| at(&encrypted, e))?;
        let plain = age::decrypt(&identity, &bytes).map_err(|_| {
            format!(
                "this home's key can't decrypt secret `{name}`; add it to `secret_recipients` \
                 (`wrath secret recipients` prints it), then `wrath secret rekey`"
            )
        })?;
        write(&secrets.join(name), mode(secret), &plain)?;
        if let Some(link) = secret["link"].as_str() {
            let path = files.join(link);
            make_parent(&path)?;
            symlink(dir.join("secrets").join(name), &path).map_err(|e| at(&path, e))?;
        }
    }
    let Some(templates) = spec["templates"].as_object().filter(|t| !t.is_empty()) else {
        return Ok(());
    };
    let flat = |path: &str| path.replace('/', "_");
    let parts: Map<String, Value> = templates
        .iter()
        .map(|(path, template)| (flat(path), template["parts"].clone()))
        .collect();
    let spec_file = fresh.join("templates.json");
    let filled = fresh.join("filled");
    private_dir(&filled)?;
    write(
        &spec_file,
        0o600,
        Value::Object(parts).to_string().as_bytes(),
    )?;
    let machine = crate::templates::machine_values().unwrap_or_default();
    crate::templates::fill(&spec_file, &secrets, &machine, &filled)?;
    for (path, template) in templates {
        let (from, to) = (filled.join(flat(path)), files.join(path));
        if !from.exists() {
            continue;
        }
        make_parent(&to)?;
        fs::rename(&from, &to).map_err(|e| at(&to, e))?;
        fs::set_permissions(&to, fs::Permissions::from_mode(mode(template)))
            .map_err(|e| at(&to, e))?;
    }
    Ok(())
}

fn mode(entry: &Value) -> u32 {
    entry["mode"]
        .as_u64()
        .and_then(|mode| u32::try_from(mode).ok())
        .unwrap_or(0o400)
}

fn private_dir(dir: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| at(dir, e))
}

fn make_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(parent) => fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| at(parent, e)),
        None => Ok(()),
    }
}

fn write(path: &Path, mode: u32, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode | 0o200)
        .open(path)
        .map_err(|e| at(path, e))?;
    file.write_all(bytes).map_err(|e| at(path, e))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| at(path, e))
}

fn at(path: &Path, e: std::io::Error) -> String {
    format!("{}: {e}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_homes_key_is_made_once_and_decrypts_what_is_encrypted_to_it() {
        let state = tempfile::tempdir().unwrap();
        let recipient = recipient(state.path()).unwrap();
        assert_eq!(super::recipient(state.path()).unwrap(), recipient);
        let file = state.path().join(KEY);
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let to: age::x25519::Recipient = recipient.parse().unwrap();
        let encrypted = age::encrypt(&to, b"tok-123").unwrap();
        let text = armored(&encrypted).unwrap();
        assert!(text.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));
        assert_eq!(armored(text.as_bytes()).unwrap(), text);
        let identity = key(state.path()).unwrap();
        assert_eq!(
            age::decrypt(&identity, text.as_bytes()).unwrap(),
            b"tok-123"
        );
    }

    #[test]
    fn secrets_and_the_files_that_use_them_are_filled_in_away_from_the_store() {
        let state = tempfile::tempdir().unwrap();
        let generation = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let to: age::x25519::Recipient = recipient(state.path()).unwrap().parse().unwrap();
        let secrets = generation.path().join("secrets");
        fs::create_dir_all(&secrets).unwrap();
        let encrypted = armored(&age::encrypt(&to, b"tok-123\n").unwrap()).unwrap();
        fs::write(secrets.join("token.age"), encrypted).unwrap();
        let spec = json!({
            "secrets": {"token": {"mode": 0o400, "link": ".config/token"}},
            "templates": {".netrc": {"mode": 0o600, "parts": [
                {"text": "password "}, {"secret": "token"}, {"text": "\n"}
            ]}},
        });
        fs::write(generation.path().join(SPEC), spec.to_string()).unwrap();
        let dir = runtime.path().join("wrath");
        let fresh = runtime.path().join("fresh");
        fs::create_dir_all(&fresh).unwrap();
        fill(state.path(), generation.path(), &dir, &fresh).unwrap();
        let netrc = fresh.join("files/.netrc");
        assert_eq!(fs::read_to_string(&netrc).unwrap(), "password tok-123\n");
        assert_eq!(
            fs::metadata(&netrc).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let token = fresh.join("secrets/token");
        assert_eq!(
            fs::metadata(&token).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(
            fs::read_link(fresh.join("files/.config/token")).unwrap(),
            dir.join("secrets/token")
        );

        let other = tempfile::tempdir().unwrap();
        let fresh = runtime.path().join("fresh-2");
        fs::create_dir_all(&fresh).unwrap();
        let error = fill(other.path(), generation.path(), &dir, &fresh).unwrap_err();
        assert!(error.contains("can't decrypt secret `token`"), "{error}");
    }
}
