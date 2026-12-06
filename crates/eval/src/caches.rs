//! `[caches]`: binary caches to fetch builds from, each with the keys whose signatures on what it
//! holds are trusted. Part of the configuration's frame, read while loading like `[sources]`.
//! Every configuration fetches from wrath's public cache unless it says otherwise.

use std::collections::BTreeMap;

use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::diag::Diagnostic;
use crate::load::ConfigKind;
use crate::source::{FileId, Span};
use crate::walk::only_keys;

/// The table of caches.
pub(crate) const CACHES: &str = "caches";

/// The name of the public cache grapes' packages are pushed to. A configuration replaces it with
/// a cache of its own by that name, or turns it off with `wrath = false`.
pub const PUBLIC: &str = "wrath";
const PUBLIC_URL: &str = "https://cache.wrath.build";
const PUBLIC_KEY: &str = "wrath-1:793b2ee271f76e8012a4a25411e9e9a09a432787ee0f693d5d34cfa204b3ba45";

/// A cache as a configuration declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredCache {
    /// A directory, or an `http(s)://` URL.
    pub url: String,
    /// The keys trusted to sign what it holds, as `name:hex`. Only a system trusts keys of its
    /// own; the public cache's is trusted everywhere.
    pub keys: Vec<String>,
    /// Where it's declared, unless it's the public cache.
    pub at: Option<Span>,
}

/// Adds the public cache to `declared`, unless a cache of that name is there already or `off`
/// says where the configuration turned it off.
pub(crate) fn with_public(declared: &mut BTreeMap<String, DeclaredCache>, off: Option<Span>) {
    if off.is_some() {
        return;
    }
    declared
        .entry(PUBLIC.to_owned())
        .or_insert_with(|| DeclaredCache {
            url: PUBLIC_URL.to_owned(),
            keys: vec![PUBLIC_KEY.to_owned()],
            at: None,
        });
}

/// Reads `[caches]` from a file of a configuration of `kind` into `declared`, and into `off` where
/// it turns the public cache off.
pub(crate) fn declare(
    value: &Spanned<DeValue<'_>>,
    file: FileId,
    kind: ConfigKind,
    declared: &mut BTreeMap<String, DeclaredCache>,
    off: &mut Option<Span>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let DeValue::Table(caches) = value.get_ref() else {
        return diagnostics.push(
            Diagnostic::error("`caches` is a table of caches by name")
                .label(Span::new(file, value.span()), "expected `[caches.NAME]`")
                .note("help: for example `[caches.home]` with `url = \"https://...\"`"),
        );
    };
    for (name, cache) in caches.iter() {
        let name = name.get_ref();
        let at = Span::new(file, cache.span());
        let found = match cache.get_ref() {
            DeValue::Boolean(false) if name == PUBLIC => {
                match declared.get(PUBLIC) {
                    Some(existing) => diagnostics.push(twice(name, existing.at, at)),
                    None => *off = Some(at),
                }
                continue;
            }
            DeValue::Table(table) => read(name, table, at, kind),
            other => {
                let mut error =
                    Diagnostic::error(format!("cache `{name}` is a table with its `url`"))
                        .label(at, "expected `{ url = \"...\" }`");
                if matches!(other, DeValue::Boolean(_)) {
                    error = error.note(format!(
                        "help: only the public cache is turned off, with `{PUBLIC} = false`"
                    ));
                }
                Err(error)
            }
        };
        let cache = match found {
            Ok((url, keys)) => DeclaredCache {
                url,
                keys,
                at: Some(at),
            },
            Err(diagnostic) => {
                diagnostics.push(diagnostic);
                continue;
            }
        };
        match declared.get(name.as_ref()) {
            None if name == PUBLIC && off.is_some() => diagnostics.push(twice(name, *off, at)),
            None => {
                declared.insert(name.to_string(), cache);
            }
            Some(existing) if (&existing.url, &existing.keys) == (&cache.url, &cache.keys) => {}
            Some(existing) => diagnostics.push(twice(name, existing.at, at)),
        }
    }
}

fn twice(name: &str, once: Option<Span>, again: Span) -> Diagnostic {
    Diagnostic::error(format!("cache `{name}` is defined twice, differently"))
        .label_opt(once, "once here")
        .label(again, "and again here")
}

fn read(
    name: &str,
    table: &DeTable<'_>,
    whole: Span,
    kind: ConfigKind,
) -> Result<(String, Vec<String>), Diagnostic> {
    let file = whole.file;
    only_keys(table, &["url", "keys"], "a cache", file)?;
    let url = match table.get("url").map(|url| (url.get_ref(), url.span())) {
        Some((DeValue::String(text), span)) => {
            let scheme = text.split_once("://").map(|(scheme, _)| scheme);
            if scheme.is_some_and(|scheme| !["http", "https", "file"].contains(&scheme)) {
                return Err(Diagnostic::error(format!(
                    "wrath can't fetch from `{text}`: a cache is a directory or an `http(s)://` URL"
                ))
                .label(Span::new(file, span), "not a directory or an HTTP URL"));
            }
            text.to_string()
        }
        Some((other, span)) => {
            return Err(Diagnostic::error(format!(
                "a cache's `url` is a string, found {}",
                other.type_str()
            ))
            .label(
                Span::new(file, span),
                "expected a directory or an `https://` URL",
            ));
        }
        None => {
            return Err(Diagnostic::error(format!("cache `{name}` has no `url`"))
                .label(whole, "expected `url = \"...\"`"));
        }
    };
    let Some(keys) = table.get("keys") else {
        return Ok((url, Vec::new()));
    };
    let at = Span::new(file, keys.span());
    if kind != ConfigKind::System {
        return Err(
            Diagnostic::error("only a system's configuration trusts a cache's keys")
                .label(at, "trusted here")
                .note(
                    "help: list the cache with its `url` alone; what it holds is fetched when \
                     the machine's own configuration trusts a key that signed it",
                ),
        );
    }
    let DeValue::Array(listed) = keys.get_ref() else {
        return Err(Diagnostic::error("a cache's `keys` is a list of keys")
            .label(at, "expected `keys = [\"name:...\"]`"));
    };
    listed
        .iter()
        .map(|key| match key.get_ref() {
            DeValue::String(text) if is_key(text) => Ok(text.to_string()),
            _ => Err(
                Diagnostic::error("a cache key is `name:` and 64 hex digits")
                    .label(Span::new(file, key.span()), "not a key")
                    .note("help: `wrath cache key` prints a key to paste here"),
            ),
        })
        .collect::<Result<_, _>>()
        .map(|keys| (url, keys))
}

/// Whether `text` is a public key as `wrath cache key` prints one: a name, `:`, and 32 bytes in
/// hex.
fn is_key(text: &str) -> bool {
    text.split_once(':').is_some_and(|(name, hex)| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            && hex.len() == 64
            && hex.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// Says which caches the configuration `evaluation` fetches from, or only the one named `name`:
/// each one's URL, the keys it trusts and where it comes from.
pub fn explain(evaluation: &crate::Evaluation, name: Option<&str>) -> Result<String, String> {
    use std::fmt::Write;
    let declared = evaluation.declared_caches();
    if let Some(name) = name.filter(|name| !declared.contains_key(*name)) {
        return Err(if name == PUBLIC {
            format!("the public cache, `{PUBLIC}`, is turned off")
        } else if declared.is_empty() {
            format!("no cache `{name}`: the configuration fetches from none")
        } else {
            let used: Vec<&str> = declared.keys().map(String::as_str).collect();
            format!("no cache `{name}`; there's {}", used.join(", "))
        });
    }
    let mut out = String::new();
    let shown = declared
        .iter()
        .filter(|(cache_name, _)| name.is_none_or(|name| name == *cache_name));
    for (cache_name, cache) in shown {
        // Writing to a String cannot fail.
        let _ = writeln!(out, "{CACHES}.{cache_name} = \"{}\"", cache.url);
        for key in &cache.keys {
            let _ = writeln!(out, "  trusts {key}");
        }
        let _ = match cache.at {
            Some(at) => writeln!(out, "  set at {}", evaluation.sources().location(at)),
            None => writeln!(
                out,
                "  built into wrath: `[{CACHES}.{PUBLIC}]` replaces it, `{PUBLIC} = false` turns \
                 it off"
            ),
        };
    }
    if name.is_none() && !declared.contains_key(PUBLIC) {
        let _ = writeln!(out, "the public cache, `{PUBLIC}`, is turned off");
    }
    Ok(out)
}
