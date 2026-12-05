//! `wrath search`: the packages the configuration's grapes has, found by name and description.

use std::process::ExitCode;

use wrath_build::graph::Described;
use wrath_model::Model;

/// How well a recipe matches, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    Name,
    NameStart,
    InName,
    InDescription,
}

/// How well `recipe` matches every one of `terms`, which are lowercase, by the worst of them;
/// nothing when one of them doesn't match at all. No terms match everything.
fn matches(recipe: &Described, terms: &[String]) -> Option<Match> {
    let id = recipe.id.to_lowercase();
    let description = recipe
        .description
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    terms.iter().try_fold(Match::Name, |worst, term| {
        let this = if id == *term {
            Match::Name
        } else if id.starts_with(term.as_str()) {
            Match::NameStart
        } else if id.contains(term.as_str()) {
            Match::InName
        } else if description.contains(term.as_str()) {
            Match::InDescription
        } else {
            return None;
        };
        Some(worst.max(this))
    })
}

/// The recipes matching `terms`, best first, then by name.
pub fn found(recipes: Vec<Described>, terms: &[String]) -> Vec<Described> {
    let terms: Vec<String> = terms.iter().map(|term| term.to_lowercase()).collect();
    let mut found: Vec<(Match, Described)> = recipes
        .into_iter()
        .filter_map(|recipe| matches(&recipe, &terms).map(|how| (how, recipe)))
        .collect();
    found.sort_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.id.cmp(&y.id)));
    found.into_iter().map(|(_, recipe)| recipe).collect()
}

/// Lines for `found`, in columns: name, version and description.
pub fn shown(found: &[Described], color: bool) -> String {
    let width = |of: fn(&Described) -> usize| found.iter().map(of).max().unwrap_or(0);
    let names = width(|recipe| recipe.id.len());
    let versions = width(|recipe| recipe.version.as_deref().map_or(0, str::len));
    found
        .iter()
        .map(|recipe| {
            let name = format!("{:names$}", recipe.id);
            let name = if color {
                format!("\x1b[1m{name}\x1b[0m")
            } else {
                name
            };
            let version = recipe.version.as_deref().unwrap_or_default();
            let line = format!(
                "{name}  {version:versions$}  {}",
                recipe.description.as_deref().unwrap_or_default()
            );
            format!("{}\n", line.trim_end())
        })
        .collect()
}

/// Prints the packages of `model`'s grapes that `terms` find, as JSON with `json`.
pub fn run(model: &Model, terms: &[String], json: bool) -> Result<ExitCode, String> {
    let recipes = wrath_build::graph::described(&crate::places::grapes()?)?;
    let names: Vec<String> = recipes.iter().map(|recipe| recipe.id.clone()).collect();
    let found = found(recipes, terms);
    eprintln!("packages in {}", crate::run::describe(model));
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&found).map_err(|e| e.to_string())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    if found.is_empty() {
        let near = match terms {
            [one] => wrath_eval::closest(one, names.iter().map(String::as_str)),
            _ => None,
        };
        let mut message = format!("nothing matches {}", quoted(terms));
        if let Some(near) = near {
            message.push_str(&format!("; did you mean `{near}`?"));
        }
        return Err(message);
    }
    print!("{}", shown(&found, crate::style::stdout()));
    Ok(ExitCode::SUCCESS)
}

fn quoted(terms: &[String]) -> String {
    let quoted: Vec<String> = terms.iter().map(|term| format!("`{term}`")).collect();
    quoted.join(" and ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(id: &str, version: &str, description: &str) -> Described {
        Described {
            id: id.into(),
            version: Some(version.into()),
            description: Some(description.into()),
            homepage: None,
        }
    }

    fn recipes() -> Vec<Described> {
        vec![
            recipe("gojq", "0.12.17", "jq written in Go"),
            recipe("jq", "1.8.1", "Command-line JSON processor"),
            recipe("jql", "8.0.4", "JSON query language for the terminal"),
            recipe(
                "ripgrep",
                "14.1.1",
                "Searches directories for a regex, respecting .gitignore",
            ),
        ]
    }

    fn ids(found: &[Described]) -> Vec<&str> {
        found.iter().map(|recipe| recipe.id.as_str()).collect()
    }

    #[test]
    fn the_name_itself_comes_first_then_names_starting_with_it_then_the_rest() {
        let found = found(recipes(), &["jq".into()]);
        assert_eq!(ids(&found), ["jq", "jql", "gojq"]);
    }

    #[test]
    fn descriptions_are_searched_without_case_and_every_term_must_match() {
        assert_eq!(ids(&found(recipes(), &["JSON".into()])), ["jq", "jql"]);
        assert_eq!(
            ids(&found(recipes(), &["json".into(), "terminal".into()])),
            ["jql"]
        );
        assert!(found(recipes(), &["json".into(), "regex".into()]).is_empty());
    }

    #[test]
    fn no_terms_list_everything_by_name() {
        assert_eq!(
            ids(&found(recipes(), &[])),
            ["gojq", "jq", "jql", "ripgrep"]
        );
    }

    #[test]
    fn lines_line_up_in_columns() {
        let found = found(recipes(), &["jq".into()]);
        assert_eq!(
            shown(&found, false),
            "jq    1.8.1    Command-line JSON processor\n\
             jql   8.0.4    JSON query language for the terminal\n\
             gojq  0.12.17  jq written in Go\n"
        );
    }

    #[test]
    fn a_recipe_without_a_description_still_shows() {
        let bare = Described {
            id: "zz".into(),
            version: None,
            description: None,
            homepage: None,
        };
        assert_eq!(shown(&[bare], false), "zz\n");
    }
}
