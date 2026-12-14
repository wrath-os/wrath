//! `wrath options --editor`: has an editor complete, check and explain a configuration's files. The
//! schemas go in a directory beside them that version control leaves out, and each file names its
//! own in its first line, which a TOML language server finds wherever the editor was opened. From
//! then on `check` and `update` keep the schemas at what the configuration's grapes has.

use std::path::Path;
use std::process::ExitCode;

use wrath_build::whole;
use wrath_eval::{ConfigFs, ConfigKind, DirFs};

use crate::options;

/// The directory of schemas, beside the configuration's files.
const DIR: &str = ".wrath-schema";
/// What starts the line that names a file's schema.
const DIRECTIVE: &str = "#:schema ";
/// The schema for the files a configuration starts from.
const WHOLE: &str = "config.json";
/// The schema for the files in `users/`.
const USER: &str = "user.json";

/// Writes the schemas for the configuration at `config` and names them in its files.
pub fn set_up(config: &Path, modules: &Path) -> Result<ExitCode, String> {
    if let Some(url) = crate::config_from::fetched_url() {
        return Err(format!(
            "{url} is read as it is, so there's nowhere to set an editor up; run this in a checkout"
        ));
    }
    let fs = DirFs::new(config);
    let kind = wrath_eval::kind_of(&fs);
    write_schemas(config, modules, kind)?;
    println!("wrote {DIR}, which `wrath check` and `wrath update` keep up to date");
    for (file, schema) in files(&fs, kind)? {
        let path = config.join(&file);
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{file}: {e}"))?;
        let up = match file.matches('/').count() {
            0 => "./".to_owned(),
            depth => "../".repeat(depth),
        };
        let line = format!("{DIRECTIVE}{up}{DIR}/{schema}");
        let mut comments = text.lines().take_while(|line| line.starts_with('#'));
        match comments.find(|line| line.starts_with(DIRECTIVE)) {
            Some(named) if named == line => {}
            Some(_) => println!("{file} names another schema, left as it is"),
            None => {
                whole::write(&path, format!("{line}\n{text}"))
                    .map_err(|e| format!("{file}: {e}"))?;
                println!("{file} names its schema in its first line");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Writes the schemas again where `config` was set up for them, whether or not the configuration
/// evaluates: completing is most useful while fixing it. Failing to is only a warning.
pub fn refresh(config: &Path, modules: &Path) {
    if crate::config_from::fetched_url().is_some() || !config.join(DIR).is_dir() {
        return;
    }
    let kind = wrath_eval::kind_of(&DirFs::new(config));
    if let Err(message) = write_schemas(config, modules, kind) {
        eprintln!("warning: the schemas for editors are as they were: {message}");
    }
}

fn write_schemas(config: &Path, modules: &Path, kind: ConfigKind) -> Result<(), String> {
    let dir = config.join(DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let write = |name: &str, text: String| {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(());
        }
        whole::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    // Every user has the same options, so any name does.
    let user = "users.name";
    // It leaves itself out too, so nobody has to know of it.
    write(".gitignore", "*\n".to_owned())?;
    let prefix = (kind == ConfigKind::Home).then_some(user);
    let schema = options::schema_json(modules, kind, prefix, Some(kind))?;
    write(WHOLE, schema.to_string())?;
    if kind == ConfigKind::System {
        let schema = options::schema_json(modules, kind, Some(user), None)?;
        write(USER, schema.to_string())?;
    }
    Ok(())
}

/// The files of a configuration of `kind`, each with its schema's name.
fn files(fs: &DirFs, kind: ConfigKind) -> Result<Vec<(String, &'static str)>, String> {
    let (starts, dirs): (&[&str], &[(&str, &str)]) = match kind {
        ConfigKind::System => (
            &["system.toml"],
            &[("roles", WHOLE), ("services", WHOLE), ("users", USER)],
        ),
        ConfigKind::Project => (&["wrath.toml", "wrath.local.toml"], &[]),
        ConfigKind::Home => (&["home.toml"], &[]),
    };
    let mut files: Vec<_> = starts
        .iter()
        .filter(|file| fs.read(file).is_ok())
        .map(|file| ((*file).to_owned(), WHOLE))
        .collect();
    for (dir, schema) in dirs {
        let listed = fs.toml_files(dir).map_err(|e| format!("{dir}: {e}"))?;
        files.extend(listed.into_iter().map(|file| (file, *schema)));
    }
    Ok(files)
}
