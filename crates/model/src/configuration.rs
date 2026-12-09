//! The configuration a system was made from, as its generation keeps it: every file read while
//! evaluating it, so commands that only read, such as `why`, work from what the machine runs.
//! Only root may read it there, and what only root may read is hidden in it as in the model the
//! generation keeps, for wherever else the generation goes, such as a cache.

use std::collections::{BTreeMap, BTreeSet};

use wrath_eval::{Evaluation, Site, Value};

/// The files of a configuration, by their paths in it. Carried with a model to its generation,
/// but no part of what the model describes: never compared, hashed or written out with it.
#[derive(Debug, Clone, Default)]
pub struct Configuration(pub BTreeMap<String, Vec<u8>>);

impl PartialEq for Configuration {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// `evaluation`'s files with each of the `hidden` texts hidden: where the configuration sets an
/// option to one, its value is replaced, and anywhere else it's written, the text itself.
pub(crate) fn kept(evaluation: &Evaluation, hidden: &BTreeSet<String>) -> Configuration {
    let sources = evaluation.sources();
    // Where each hidden value is set, by the file it's in.
    let mut spans: BTreeMap<_, Vec<(usize, usize, &str)>> = BTreeMap::new();
    for resolved in evaluation.options().values() {
        for contribution in resolved.set_by.iter().chain(&resolved.overridden) {
            if let (Site::Config(span), Value::Str(text)) = (contribution.site, &contribution.value)
                && hidden.contains(text)
            {
                spans
                    .entry(span.file)
                    .or_default()
                    .push((span.start, span.end, text));
            }
        }
    }
    let files = evaluation.files_read().iter().map(|(path, bytes)| {
        let read_as = sources.files().find(|&file| {
            sources.name(file).ends_with(path.as_str()) && sources.text(file).as_bytes() == bytes
        });
        let mut bytes = bytes.clone();
        if let Some(mut set) = read_as.and_then(|file| spans.remove(&file)) {
            set.sort_unstable();
            for (start, end, text) in set.into_iter().rev() {
                let value = format!("\"{}\"", stand_in(text));
                bytes.splice(start..end, value.into_bytes());
            }
        }
        for text in hidden.iter().filter(|text| !text.is_empty()) {
            bytes = replaced(&bytes, text.as_bytes(), stand_in(text).as_bytes());
        }
        (path.clone(), bytes)
    });
    Configuration(files.collect())
}

/// `bytes` with every `from` in it replaced by `to`.
fn replaced(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(at) = rest.windows(from.len()).position(|window| window == from) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// What stands in the copy for `text`: shaped as a password hash is, so a configuration that
/// checks one still evaluates, and naming the hash of what it hides.
fn stand_in(text: &str) -> String {
    format!("$hidden$blake3${}", blake3::hash(text.as_bytes()).to_hex())
}
