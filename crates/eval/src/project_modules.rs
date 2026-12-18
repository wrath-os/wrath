//! Where a project's own modules come from: `modules` in its files lists directories in the
//! project and sources, and without it a project takes `wrath/` if it has one (0055).

use std::collections::BTreeMap;

use toml::Spanned;
use toml::de::DeValue;

use crate::diag::Diagnostic;
use crate::fs::ConfigFs;
use crate::load::{self, ConfigKind, DeclaredSource};
use crate::source::{FileId, Sources, Span};
use crate::suggest::did_you_mean;
use crate::walk::only_keys;

/// The key in a project's files that lists its modules.
pub(crate) const MODULES: &str = "modules";

/// The directory a project's own modules are in, when it doesn't list them.
const PROJECT_MODULES: &str = "wrath";

/// A place a project takes modules from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleSet {
    /// A directory in the project, relative to it.
    Dir(String),
    /// The project modules in a source's `modules/`: every one, or those `only` names.
    Source {
        name: String,
        url: String,
        only: Vec<String>,
    },
}

/// An entry of `modules` as written, before its source is looked up.
#[derive(Debug, Clone)]
pub(crate) enum Listed {
    Dir(String),
    Source {
        name: String,
        at: Span,
        only: Vec<String>,
    },
}

/// The places the project in `fs` takes modules from, read before anything is evaluated.
/// Entries that can't be read are left out; evaluating the project says why.
pub fn project_modules(fs: &dyn ConfigFs) -> Vec<ModuleSet> {
    if load::kind_of(fs) != ConfigKind::Project {
        return Vec::new();
    }
    let mut sources = Sources::default();
    let loaded = load::load(fs, &mut sources, ConfigKind::Project, None, None, None);
    loaded.modules.unwrap_or_else(|| default(fs))
}

/// `wrath/`, when the project has it.
fn default(fs: &dyn ConfigFs) -> Vec<ModuleSet> {
    let has = fs
        .subdirs("")
        .is_ok_and(|dirs| dirs.iter().any(|dir| dir == PROJECT_MODULES));
    if has {
        vec![ModuleSet::Dir(PROJECT_MODULES.to_owned())]
    } else {
        Vec::new()
    }
}

/// Each entry with its source's URL. A source nobody declared is reported.
pub(crate) fn resolve(
    listed: Vec<Listed>,
    declared: &BTreeMap<String, DeclaredSource>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<ModuleSet> {
    listed
        .into_iter()
        .filter_map(|entry| match entry {
            Listed::Dir(path) => Some(ModuleSet::Dir(path)),
            Listed::Source { name, at, only } => {
                let Some(source) = declared.get(&name) else {
                    let note = did_you_mean(&name, declared.keys()).unwrap_or_else(|| {
                        format!("help: declare it with `[sources.{name}]` and the `url` it follows")
                    });
                    diagnostics.push(
                        Diagnostic::error(format!("there's no source `{name}`"))
                            .label(at, "modules taken from here")
                            .note(note),
                    );
                    return None;
                };
                Some(ModuleSet::Source {
                    name,
                    url: source.url.clone(),
                    only,
                })
            }
        })
        .collect()
}

/// `modules`' value in `file`: a list of directories in the project and `{ source, only }`. Each
/// entry that's wrong is reported.
pub(crate) fn parse(
    value: &Spanned<DeValue<'_>>,
    file: FileId,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Listed> {
    let span = Span::new(file, value.span());
    let DeValue::Array(items) = value.get_ref() else {
        diagnostics.push(
            Diagnostic::error("`modules` is a list")
                .label(span, "expected a list")
                .note("help: `modules = [\"wrath\", { source = \"team\" }]`"),
        );
        return Vec::new();
    };
    let mut listed = Vec::new();
    for item in items {
        match entry(item, file) {
            Ok(entry) => listed.push(entry),
            Err(diagnostic) => diagnostics.push(diagnostic),
        }
    }
    listed
}

fn entry(item: &Spanned<DeValue<'_>>, file: FileId) -> Result<Listed, Diagnostic> {
    let span = Span::new(file, item.span());
    match item.get_ref() {
        DeValue::String(path) => {
            plain_dir(path).map_err(|why| {
                Diagnostic::error(format!("module directory `{path}` {why}"))
                    .label(span, "listed here")
            })?;
            Ok(Listed::Dir(path.to_string()))
        }
        DeValue::Table(table) => {
            only_keys(table, &["source", "only"], "a source of modules", file)?;
            let (name, at) = match table.get("source").map(|v| (v.get_ref(), v.span())) {
                Some((DeValue::String(name), at)) => (name.to_string(), Span::new(file, at)),
                Some((_, at)) => {
                    return Err(Diagnostic::error("`source` is the name of a source")
                        .label(Span::new(file, at), "expected a string"));
                }
                None => {
                    return Err(Diagnostic::error("modules from a source say which one")
                        .label(span, "no `source` here")
                        .note("help: `{ source = \"team\" }`"));
                }
            };
            let only = match table.get("only") {
                None => Vec::new(),
                Some(only) => names(only, file)?,
            };
            Ok(Listed::Source { name, at, only })
        }
        other => Err(Diagnostic::error(format!(
            "an entry of `modules` is a directory or a source, found {}",
            other.type_str()
        ))
        .label(span, "expected a string or a table")),
    }
}

fn names(value: &Spanned<DeValue<'_>>, file: FileId) -> Result<Vec<String>, Diagnostic> {
    let wrong = || {
        Diagnostic::error("`only` is a list of module names")
            .label(Span::new(file, value.span()), "expected a list of strings")
    };
    let DeValue::Array(items) = value.get_ref() else {
        return Err(wrong());
    };
    items
        .iter()
        .map(|item| match item.get_ref() {
            DeValue::String(name) => Ok(name.to_string()),
            _ => Err(wrong()),
        })
        .collect()
}

/// Whether `path` names a directory inside the project, written plainly.
fn plain_dir(path: &str) -> Result<(), &'static str> {
    if path.is_empty() || path.starts_with('/') {
        return Err("must be a directory in the project, relative to it");
    }
    if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err("must stay inside the project and be written plainly, as `tools/wrath`");
    }
    Ok(())
}
