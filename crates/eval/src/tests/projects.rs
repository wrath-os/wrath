//! Projects: a configuration that starts from `wrath.toml`, or `wrath.local.toml` over it.

use crate::{ConfigKind, Input, MemFs, ModuleSet, Sources, evaluate};

use super::{schema, why};

fn eval_project(files: &[(&str, &str)]) -> Result<crate::Evaluation, String> {
    evaluate(Input {
        sources: Sources::default(),
        config: &MemFs::new(files.iter().copied()),
        kind: ConfigKind::Project,
        user: None,
        role: None,
        hardware: None,
        schema: schema(),
        modules: &[],
    })
    .map_err(|e| e.to_string())
}

fn starting(evaluation: &crate::Evaluation) -> Vec<&str> {
    evaluation
        .sources()
        .files()
        .filter(|&file| evaluation.is_starting_file(file))
        .map(|file| evaluation.sources().name(file))
        .collect()
}

#[test]
fn a_project_is_its_wrath_toml_and_what_that_includes() {
    let evaluation = eval_project(&[
        ("wrath.toml", "include = [\"tools.toml\"]\n"),
        (
            "tools.toml",
            "[system]\ntimezone = \"Europe/Stockholm\"\nhostname = \"dev\"\n",
        ),
        // A project's own directories aren't part of its configuration.
        ("services/app.toml", "not = \"an option\"\n"),
        ("users/john.toml", "nor = \"this\"\n"),
    ])
    .unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(starting(&evaluation), ["wrath.toml"]);
    insta::assert_snapshot!(why(&evaluation, "system.timezone"), @r#"
    system.timezone = "Europe/Stockholm"
      set at tools.toml:2:12
      overrides "UTC", default
    "#);
}

#[test]
fn a_local_file_starts_the_project_when_there_is_one() {
    let evaluation = eval_project(&[
        (
            "wrath.toml",
            "[system]\ntimezone = \"Europe/Stockholm\"\nhostname = \"dev\"\n",
        ),
        (
            "wrath.local.toml",
            "include = [{ path = \"wrath.toml\", as = \"defaults\" }]\n\n\
             [system]\ntimezone = \"Europe/Oslo\"\n",
        ),
    ])
    .unwrap_or_else(|e| panic!("{e}"));

    assert_eq!(starting(&evaluation), ["wrath.local.toml"]);
    insta::assert_snapshot!(why(&evaluation, "system"), @r#"
    system.hostname = "dev"
      default at wrath.toml:3:12
    system.timezone = "Europe/Oslo"
      set at wrath.local.toml:4:12
      overrides "Europe/Stockholm", default at wrath.toml:2:12
      overrides "UTC", default
    "#);
}

#[test]
fn error_a_project_without_wrath_toml() {
    insta::assert_snapshot!(eval_project(&[("system.toml", "")]).unwrap_err(), @"
    error: `wrath.toml` does not exist
     = help: a project starts from `wrath.toml`
    ");
}

#[test]
fn error_a_project_choosing_a_platform() {
    let errors = eval_project(&[("wrath.toml", "platform = \"wrath\"\n")]).unwrap_err();
    assert!(
        errors.contains("only a system chooses its platform"),
        "{errors}"
    );
    let config = MemFs::new([("wrath.toml", "platform = { source = \"acme\" }\n")]);
    assert_eq!(crate::platform(&config, None), Ok(crate::Platform::Grapes));
}

#[test]
fn a_project_lists_the_directories_and_sources_its_modules_come_from() {
    let files = [
        (
            "wrath.toml",
            "modules = [\"tools/wrath\", { source = \"team\", only = [\"pg\"] }]\n\n\
             [system]\nhostname = \"dev\"\n\n[sources.team]\nurl = \"github:acme/modules\"\n",
        ),
        (
            "wrath.local.toml",
            "include = [\"wrath.toml\"]\nmodules = [\"mine\"]\n",
        ),
    ];
    eval_project(&files).unwrap();
    assert_eq!(
        crate::project_modules(&MemFs::new(files)),
        [
            ModuleSet::Dir("mine".into()),
            ModuleSet::Dir("tools/wrath".into()),
            ModuleSet::Source {
                name: "team".into(),
                url: "github:acme/modules".into(),
                only: vec!["pg".into()],
            },
        ]
    );
}

#[test]
fn a_project_that_lists_no_modules_takes_wrath_if_it_has_it() {
    let with = MemFs::new([("wrath.toml", ""), ("wrath/pg.star", "")]);
    assert_eq!(
        crate::project_modules(&with),
        [ModuleSet::Dir("wrath".into())]
    );
    let without = MemFs::new([("wrath.toml", ""), ("src/main.rs", "")]);
    assert_eq!(crate::project_modules(&without), []);
}

#[test]
fn error_modules_listed_wrongly() {
    insta::assert_snapshot!(eval_project(&[(
        "wrath.toml",
        "modules = [\"../shared\", { source = \"teem\" }, { only = [\"pg\"] }, 3]\n\n\
         [sources.team]\nurl = \"github:acme/modules\"\n",
    )])
    .unwrap_err(), @r#"
    error: module directory `../shared` must stay inside the project and be written plainly, as `tools/wrath`
     --> wrath.toml:1:12
      |
    1 | modules = ["../shared", { source = "teem" }, { only = ["pg"] }, 3]
      |            ^^^^^^^^^^^ listed here

    error: modules from a source say which one
     --> wrath.toml:1:46
      |
    1 | modules = ["../shared", { source = "teem" }, { only = ["pg"] }, 3]
      |                                              ^^^^^^^^^^^^^^^^^ no `source` here
      = help: `{ source = "team" }`

    error: an entry of `modules` is a directory or a source, found integer
     --> wrath.toml:1:65
      |
    1 | modules = ["../shared", { source = "teem" }, { only = ["pg"] }, 3]
      |                                                                 ^ expected a string or a table

    error: there's no source `teem`
     --> wrath.toml:1:36
      |
    1 | modules = ["../shared", { source = "teem" }, { only = ["pg"] }, 3]
      |                                    ^^^^^^ modules taken from here
      = help: did you mean `team`?
    "#);
    insta::assert_snapshot!(
        eval_project(&[("wrath.toml", "modules = \"wrath\"\n")]).unwrap_err(),
        @r#"
    error: `modules` is a list
     --> wrath.toml:1:11
      |
    1 | modules = "wrath"
      |           ^^^^^^^ expected a list
      = help: `modules = ["wrath", { source = "team" }]`
    "#
    );
}

#[test]
fn error_a_system_listing_modules() {
    let errors = super::eval(&[("system.toml", "modules = [\"wrath\"]\n")]).unwrap_err();
    assert!(
        errors.contains("only a project lists its modules"),
        "{errors}"
    );
    assert!(errors.contains("come from its `platform`"), "{errors}");
}
