//! Commands modules add to `wrath`, as the running system lists them: each runs a program from
//! its module with a `PATH` of only the packages it uses, and its input in `WRATH_INPUT`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use wrath_build::graph::COMMANDS;
use wrath_eval::{Diagnostic, Evaluation};

use crate::style;

/// A command as the system lists it.
#[derive(Debug)]
pub struct Listed {
    pub module: String,
    pub doc: String,
    pub root: bool,
    pub operation: bool,
    /// The program and its input, by their place in the system.
    pub run: String,
    pub input: String,
    pub path: String,
}

impl Listed {
    /// The program, as it runs in the system at `system`, which lists it.
    pub fn to_run(&self, system: &Path) -> Command {
        let mut command = Command::new(system.join(&self.run));
        command
            .env("PATH", &self.path)
            .env("WRATH_INPUT", system.join(&self.input));
        command
    }
}

/// The commands the system at `system` has, by name. A system without any lists none.
pub fn listed(system: &Path) -> Result<BTreeMap<String, Listed>, String> {
    let file = system.join(COMMANDS);
    let bad = |e: &dyn std::fmt::Display| format!("{}: {e}", file.display());
    match fs::read(&file) {
        Ok(bytes) => {
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| bad(&e))?;
            let commands = value
                .as_object()
                .ok_or_else(|| bad(&"not a table of commands"))?;
            let listed = commands.iter().map(|(name, command)| {
                let text = |key: &str| command[key].as_str().unwrap_or_default().to_owned();
                let listed = Listed {
                    module: text("module"),
                    doc: text("doc"),
                    root: command["root"] == true,
                    operation: command["operation"] == true,
                    run: text("run"),
                    input: text("input"),
                    path: text("path"),
                };
                (name.clone(), listed)
            });
            Ok(listed.collect())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(bad(&e)),
    }
}

/// The command `args` start with, the longest name that matches, and the arguments after it.
pub fn find<'a, 'l>(
    listed: &'l BTreeMap<String, Listed>,
    args: &'a [String],
) -> Option<(&'l str, &'l Listed, &'a [String])> {
    (1..=args.len().min(3)).rev().find_map(|words| {
        let (name, listed) = listed.get_key_value(&args[..words].join(" "))?;
        Some((name.as_str(), listed, &args[words..]))
    })
}

/// What `wrath --help` says of the running system's commands, when it has any.
pub fn help() -> Option<String> {
    let listed = listed(&running())
        .ok()
        .filter(|listed| !listed.is_empty())?;
    let width = listed.keys().map(String::len).max().unwrap_or(0);
    let mut text = String::from("Commands this system's modules add:\n");
    for (name, command) in &listed {
        text.push_str(&format!(
            "  {name:width$}  {} ({})\n",
            command.doc, command.module
        ));
    }
    Some(text)
}

/// What `wrath WORD` says when the system has commands that start with it, such as `kube status`,
/// and none that's only it: the commands there are.
fn under(listed: &BTreeMap<String, Listed>, word: &str) -> Option<String> {
    let prefix = format!("{word} ");
    let mut under = listed
        .iter()
        .filter(|(name, _)| name.starts_with(&prefix))
        .peekable();
    under.peek()?;
    let mut text = format!("`wrath {word}` needs one of:\n");
    for (name, command) in under {
        text.push_str(&format!("  wrath {name}  {}\n", command.doc));
    }
    Some(text.trim_end().to_owned())
}

/// Whether `args` only ask for help.
fn is_help(args: &[String]) -> bool {
    matches!(args, [] | [_]) && args.iter().all(|arg| arg == "--help" || arg == "-h")
}

fn running() -> PathBuf {
    fs::canonicalize("/run/system").unwrap_or_else(|_| PathBuf::from("/run/system"))
}

/// Runs the command `args` name, on the running system.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let system = running();
    let listed = listed(&system)?;
    let Some((name, command, rest)) = find(&listed, args) else {
        let asked = args.first().map_or("", String::as_str);
        if let Some(text) = under(&listed, asked) {
            println!("{text}");
            return Ok(ExitCode::from(u8::from(!is_help(&args[1..]))));
        }
        let builtin = crate::builtin_commands();
        let firsts = listed.keys().filter_map(|name| name.split(' ').next());
        let names = builtin.iter().map(String::as_str).chain(firsts);
        return Err(match wrath_eval::closest(asked, names) {
            Some(near) => format!("there's no command `{asked}`; did you mean `{near}`?"),
            None => format!("there's no command `{asked}`; `wrath --help` lists them"),
        });
    };
    if command.root && !rustix::process::geteuid().is_root() {
        return Err(format!("`wrath {name}` needs root: run it with sudo"));
    }
    let status = command
        .to_run(&system)
        .args(rest)
        .status()
        .map_err(|e| format!("cannot run `wrath {name}`: {e}"))?;
    if status.success() {
        return Ok(ExitCode::SUCCESS);
    }
    let code = status.code().unwrap_or(1);
    style::error(&format!(
        "`wrath {name}`, from the `{}` module, ended with {code}",
        command.module
    ));
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

/// What's wrong with the commands modules add, pointing at where each is added: a name a built-in
/// command has, or another module's command has, and guards that run one their module doesn't add.
pub fn mistakes(evaluation: &Evaluation, builtin: &[String]) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for module in evaluation.modules() {
        for (name, command) in &module.output.commands {
            let first = name.split(' ').next().unwrap_or_default();
            let wrong = if builtin.iter().any(|taken| taken == first) {
                Some(format!("`wrath {first}` is one of wrath's own commands"))
            } else {
                seen.insert(name, &module.name)
                    .map(|other| format!("the `{other}` module adds `wrath {name}` too"))
            };
            if let Some(why) = wrong {
                let diagnostic = Diagnostic::error(format!("command `{name}`: {why}"));
                found.push(diagnostic.label_opt(command.at, "added here"));
            }
        }
        let Some(guard) = &module.output.guard else {
            continue;
        };
        for name in std::iter::once(&guard.before).chain(&guard.after) {
            if !module.output.commands.contains_key(name) {
                let why = format!("the guard runs `wrath {name}`, which the module doesn't add");
                found.push(Diagnostic::error(why).label_opt(guard.at, "declared here"));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing() -> BTreeMap<String, Listed> {
        let listed = |run: &str| Listed {
            module: "unlock".into(),
            doc: String::new(),
            root: false,
            operation: false,
            run: run.into(),
            input: String::new(),
            path: String::new(),
        };
        BTreeMap::from([
            ("unlock".to_owned(), listed("a")),
            ("unlock enroll".to_owned(), listed("b")),
        ])
    }

    #[test]
    fn the_longest_name_wins_and_the_rest_are_its_arguments() {
        let listed = listing();
        let args = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let asked = args(&["unlock", "enroll", "--now"]);
        let (name, command, rest) = find(&listed, &asked).unwrap();
        assert_eq!(
            (name, command.run.as_str(), rest),
            ("unlock enroll", "b", &asked[2..])
        );
        let asked = args(&["unlock", "status"]);
        let (name, _, rest) = find(&listed, &asked).unwrap();
        assert_eq!((name, rest), ("unlock", &asked[1..]));
        assert!(find(&listed, &args(&["nothing"])).is_none());
        assert!(find(&listed, &[]).is_none());
    }

    #[test]
    fn a_word_only_commands_start_with_lists_them() {
        let mut listed = listing();
        listed.remove("unlock");
        let text = under(&listed, "unlock").unwrap();
        assert!(text.contains("`wrath unlock` needs one of:"), "{text}");
        assert!(text.contains("wrath unlock enroll"), "{text}");
        assert!(under(&listed, "nothing").is_none());
        assert!(under(&listed, "unlock enroll").is_none());
        let help =
            |words: &[&str]| is_help(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>());
        assert!(help(&[]) && help(&["--help"]) && help(&["-h"]));
        assert!(!help(&["bogus"]) && !help(&["--help", "x"]));
    }
}
