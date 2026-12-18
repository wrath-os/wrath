//! Hardware profiles (0068): what a machine is, apart from what it does. A profile is a file in
//! `hardware/`, or one of grapes' as `grapes:NAME`, that sets hardware options and says in
//! `[matches]` which machines it fits.

use toml::Spanned;
use toml::de::{DeTable, DeValue};
use wrath_inventory::matching::{self, Condition, FIELDS, Kind, Test, kind_of};

use crate::diag::Diagnostic;
use crate::source::{FileId, Span};
use crate::suggest::closest;
use crate::walk::only_keys;

/// The table of a profile that says which machines it fits.
pub(crate) const MATCHES: &str = "matches";

/// How many of a list's items have to fit what's said about them.
const COUNT: &str = "count";

/// The options a profile may set, by their first part.
pub(crate) const HARDWARE_OPTIONS: [&str; 3] = ["hardware", "kernel", "boot"];

/// The profile a machine is said to be, and what a machine has to be for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Hardware {
    /// As it was named: `framework-desktop`, or `grapes:framework-desktop`.
    pub name: String,
    pub matches: Vec<Condition<Span>>,
}

/// Reads a profile's `[matches]`, adding each condition to `out`.
pub(crate) fn read_matches(
    table: &DeTable<'_>,
    file: FileId,
    out: &mut Vec<Condition<Span>>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut reader = Reader { file, diagnostics };
    reader.conditions(FIELDS, &[], table, out, &|span| span, &[]);
}

/// The conditions in the `[matches]` of a profile's text, without those of what it includes,
/// with what's wrong rendered as errors are, naming the profile as `name`.
pub fn profile_matches(name: &str, text: &str) -> Result<Vec<Condition<()>>, String> {
    let mut sources = crate::Sources::default();
    let file = sources.add(name, text);
    let table = DeTable::parse(sources.text(file)).map_err(|e| format!("{name}: {e}"))?;
    let mut matches = Vec::new();
    let mut diagnostics = Vec::new();
    if let Some(DeValue::Table(table)) = table.get_ref().get(MATCHES).map(Spanned::get_ref) {
        read_matches(table, file, &mut matches, &mut diagnostics);
    }
    if !diagnostics.is_empty() {
        return Err(crate::render(&diagnostics, &sources));
    }
    let matches = matches.into_iter().map(|condition| Condition {
        path: condition.path,
        kind: condition.kind,
        test: condition.test,
        at: (),
    });
    Ok(matches.collect())
}

struct Reader<'a> {
    file: FileId,
    diagnostics: &'a mut Vec<Diagnostic>,
}

impl Reader<'_> {
    fn span(&self, value: &Spanned<impl Sized>) -> Span {
        Span::new(self.file, value.span())
    }

    /// The conditions in `table`, on the fields in `fields` under `prefix`, each carrying what
    /// `at` makes of where it's written. Keys in `skip` are read elsewhere.
    fn conditions<T>(
        &mut self,
        fields: &[(&str, Kind)],
        prefix: &[String],
        table: &DeTable<'_>,
        out: &mut Vec<Condition<T>>,
        at: &dyn Fn(Span) -> T,
        skip: &[&str],
    ) {
        for (key, value) in table.iter() {
            let name: &str = key.get_ref();
            if skip.contains(&name) {
                continue;
            }
            let mut path = prefix.to_vec();
            path.push(name.to_owned());
            let Some(kind) = kind_of(fields, &[name]) else {
                self.unknown(&path, fields, self.span(key));
                continue;
            };
            match (kind, value.get_ref()) {
                (Kind::Record(inner), DeValue::Table(table)) => {
                    self.conditions(inner, &path, table, out, at, &[]);
                }
                (Kind::Items(inner), DeValue::Table(table)) => {
                    let test = self.items(inner, &path, table);
                    out.push(Condition {
                        path,
                        kind,
                        test,
                        at: at(self.span(key)),
                    });
                }
                _ => match self.test(kind, &path, value) {
                    Ok(test) => out.push(Condition {
                        path,
                        kind,
                        test,
                        at: at(self.span(key)),
                    }),
                    Err(diagnostic) => self.diagnostics.push(diagnostic),
                },
            }
        }
    }

    /// Conditions on a list's items, and how many of them have to fit, from `count`.
    fn items(
        &mut self,
        fields: &'static [(&'static str, Kind)],
        path: &[String],
        table: &DeTable<'_>,
    ) -> Test {
        let mut count = None;
        if let Some(value) = table.get(COUNT) {
            let mut counted = path.to_vec();
            counted.push(COUNT.to_owned());
            match self.test(Kind::Number, &counted, value) {
                Ok(test) => count = Some(Box::new(test)),
                Err(diagnostic) => self.diagnostics.push(diagnostic),
            }
        }
        let mut each = Vec::new();
        self.conditions(fields, path, table, &mut each, &|_| (), &[COUNT]);
        // Conditions on items look from the item.
        for condition in &mut each {
            condition.path.drain(..path.len());
        }
        Test::Items { each, count }
    }

    fn unknown(&mut self, path: &[String], fields: &[(&str, Kind)], at: Span) {
        let shown = path.join(".");
        let names = fields.iter().map(|(name, _)| *name);
        let last = path.last().map(String::as_str).unwrap_or_default();
        let diagnostic =
            Diagnostic::error(format!("a profile can't match `{shown}`")).label(at, "here");
        let known: Vec<String> = names.clone().map(|name| format!("`{name}`")).collect();
        self.diagnostics.push(match closest(last, names) {
            Some(name) => diagnostic.note(format!("help: did you mean `{name}`?")),
            None => diagnostic
                .note(format!("it can match {}", known.join(", ")))
                .note(
                    "only what says what the hardware is can be matched, and nothing that \
                     changes on its own, such as a disk's health",
                ),
        });
    }

    /// The test written for a field of `kind`.
    fn test(
        &self,
        kind: Kind,
        path: &[String],
        value: &Spanned<DeValue<'_>>,
    ) -> Result<Test, Diagnostic> {
        let span = self.span(value);
        let wrong = || {
            Diagnostic::error(format!("`{}` is matched as {kind}", path.join(".")))
                .label(span, format!("expected {kind}"))
        };
        let amount = |value: &DeValue<'_>| match (kind, value) {
            (_, DeValue::Integer(number)) => number.to_string().parse::<u64>().ok(),
            (Kind::Bytes, DeValue::String(text)) => matching::parse_size(text),
            _ => None,
        };
        match (kind, value.get_ref()) {
            (Kind::Name | Kind::Names, DeValue::String(name)) => Ok(Test::IsName(name.to_string())),
            (Kind::Bool, DeValue::Boolean(wanted)) => Ok(Test::IsBool(*wanted)),
            (Kind::Name, DeValue::Table(table)) => {
                only_keys(table, &["within"], "a condition on a name", self.file)?;
                let Some(DeValue::Array(names)) = table.get("within").map(Spanned::get_ref) else {
                    return Err(wrong());
                };
                let names: Option<Vec<String>> = names
                    .iter()
                    .map(|name| match name.get_ref() {
                        DeValue::String(name) => Some(name.to_string()),
                        _ => None,
                    })
                    .collect();
                names.map(Test::Within).ok_or_else(wrong)
            }
            (Kind::Number | Kind::Bytes, DeValue::Table(table)) => {
                only_keys(table, &["at_least"], "a condition on an amount", self.file)?;
                table
                    .get("at_least")
                    .and_then(|least| amount(least.get_ref()))
                    .map(Test::AtLeast)
                    .ok_or_else(wrong)
            }
            (Kind::Number | Kind::Bytes, value) => {
                amount(value).map(Test::IsNumber).ok_or_else(wrong)
            }
            _ => Err(wrong()),
        }
    }
}
