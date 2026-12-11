//! Error messages that point at the configuration that caused them.

use std::fmt::Write;

use crate::source::{Sources, Span};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub message: String,
    /// Places in the source the message refers to. The first one is the primary location.
    pub labels: Vec<Label>,
    /// Lines shown after the source, such as `help: did you mean ...`.
    pub notes: Vec<String>,
    /// Something the configuration may not mean, which doesn't stop it.
    pub warning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub span: Span,
    pub message: String,
}

impl Diagnostic {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            labels: Vec::new(),
            notes: Vec::new(),
            warning: false,
        }
    }

    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            warning: true,
            ..Self::error(message)
        }
    }

    pub fn label(mut self, span: Span, message: impl Into<String>) -> Self {
        self.labels.push(Label {
            span,
            message: message.into(),
        });
        self
    }

    /// Adds a label if there is a span to put it on.
    pub fn label_opt(self, span: Option<Span>, message: impl Into<String>) -> Self {
        match span {
            Some(span) => self.label(span, message),
            None => self,
        }
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }
}

/// How a tab in a source line is shown, so markers under the line stay aligned.
const TAB: &str = "    ";

fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| if c == '\t' { TAB.len() } else { 1 })
        .sum()
}

/// Renders diagnostics in the style of compiler errors, without colour.
pub fn render(diagnostics: &[Diagnostic], sources: &Sources) -> String {
    // Several modules can find the same mistake; it's said once.
    let mut shown = std::collections::BTreeSet::new();
    let mut out = String::new();
    for diagnostic in diagnostics {
        let mut one = String::new();
        render_one(diagnostic, sources, &mut one);
        if shown.insert(one.clone()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&one);
        }
    }
    out
}

fn render_one(diagnostic: &Diagnostic, sources: &Sources, out: &mut String) {
    // Writing to a String cannot fail.
    let level = if diagnostic.warning {
        "warning"
    } else {
        "error"
    };
    let _ = writeln!(out, "{level}: {}", diagnostic.message);
    let width = diagnostic
        .labels
        .iter()
        .map(|label| {
            let line = sources.position(label.span.file, label.span.start).line;
            line.to_string().len()
        })
        .max()
        .unwrap_or(0);
    let pad = " ".repeat(width);

    for label in &diagnostic.labels {
        let file = label.span.file;
        let start = sources.position(file, label.span.start);
        let end = sources.position(file, label.span.end);
        let text = sources.line(file, start.line);
        let before: String = text.chars().take(start.column - 1).collect();
        let spanned: String = if end.line == start.line {
            text.chars()
                .skip(start.column - 1)
                .take(end.column.saturating_sub(start.column))
                .collect()
        } else {
            text.chars().skip(start.column - 1).collect()
        };
        let indent = display_width(&before);
        let underline = display_width(&spanned).max(1);
        let text = text.replace('\t', TAB);
        let _ = writeln!(
            out,
            "{pad}--> {}:{}:{}",
            sources.name(file),
            start.line,
            start.column
        );
        let _ = writeln!(out, "{pad} |");
        let _ = writeln!(out, "{:>width$} | {text}", start.line);
        let marker = format!(
            "{}{} {}",
            " ".repeat(indent),
            "^".repeat(underline),
            label.message
        );
        let _ = writeln!(out, "{pad} | {}", marker.trim_end());
    }
    for note in &diagnostic.notes {
        let _ = writeln!(out, "{pad} = {note}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_mistake_found_twice_is_said_once() {
        let mut sources = Sources::default();
        let file = sources.add("system.toml", "source = \"a.lua\"\n");
        let missing = || {
            Diagnostic::error("cannot read `a.lua`").label(Span::new(file, 9..16), "no such file")
        };
        let other = Diagnostic::error("something else");
        let rendered = render(&[missing(), other, missing()], &sources);
        assert_eq!(rendered.matches("cannot read").count(), 1, "{rendered}");
        assert!(rendered.contains("something else"), "{rendered}");
    }

    #[test]
    fn renders_labels_and_notes() {
        let mut sources = Sources::default();
        let file = sources.add("system.toml", "[system]\nhostnme = \"box\"\n");
        let start = sources.text(file).find("hostnme").unwrap();
        let diagnostic = Diagnostic::error("unknown option `system.hostnme`")
            .label(
                Span::new(file, start..start + 7),
                "no option with this name",
            )
            .note("help: did you mean `hostname`?");

        assert_eq!(
            render(&[diagnostic], &sources),
            "\
error: unknown option `system.hostnme`
 --> system.toml:2:1
  |
2 | hostnme = \"box\"
  | ^^^^^^^ no option with this name
  = help: did you mean `hostname`?
"
        );
    }

    #[test]
    fn tabs_are_expanded_so_markers_line_up() {
        let mut sources = Sources::default();
        let file = sources.add("m.luau", "\t\tlocal x = y\n");
        let start = sources.text(file).find('y').unwrap();
        let diagnostic =
            Diagnostic::error("unknown").label(Span::new(file, start..start + 1), "here");

        assert_eq!(
            render(&[diagnostic], &sources),
            "error: unknown\n --> m.luau:1:13\n  |\n1 |         local x = y\n  |                   ^ here\n"
        );
    }

    #[test]
    fn renders_a_diagnostic_without_labels() {
        let diagnostic = Diagnostic::error("no system.toml in `config`").note("help: create it");

        assert_eq!(
            render(&[diagnostic], &Sources::default()),
            "error: no system.toml in `config`\n = help: create it\n"
        );
    }
}
