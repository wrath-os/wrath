//! The modules a configuration builds on: grapes', or those a platform from a source lists in
//! its `platform.toml`, and a project's own, from the directories and sources it lists.

use std::path::{Component, Path, PathBuf};

use wrath_eval::{
    ConfigFs, ConfigKind, ConfigReader, Module, ModuleSet, OptionPath, OptionSpec, OptionUses,
    Output, Platform, RenderError, Sources,
};

use crate::system::{ModuleOrder, load_modules, load_modules_as};

/// What a platform's `platform.toml` lists.
#[derive(Debug, PartialEq, Eq)]
struct Listed {
    /// Directories of the platform's own modules, relative to the file.
    modules: Vec<String>,
    /// Grapes' modules the platform keeps, by name.
    from_grapes: Vec<String>,
}

/// The modules for `config`: those of the platform its starting file for `role` chooses, with
/// grapes' modules in `grapes`, and a project's own.
pub fn modules(
    config: &dyn ConfigFs,
    role: Option<&str>,
    grapes: &Path,
    sources: &mut Sources,
    order: ModuleOrder,
) -> Result<Vec<Box<dyn Module>>, String> {
    let mut modules = platform_modules(config, role, grapes, sources, order)?;
    modules.extend(project_modules(config, sources, order)?);
    Ok(modules)
}

fn platform_modules(
    config: &dyn ConfigFs,
    role: Option<&str>,
    grapes: &Path,
    sources: &mut Sources,
    order: ModuleOrder,
) -> Result<Vec<Box<dyn Module>>, String> {
    let Platform::Source { name, url, path } = wrath_eval::platform(config, role)? else {
        return load_modules(grapes, sources, order);
    };
    let tree = config
        .source(&name, &url)
        .map_err(|e| format!("cannot fetch the platform's source `{name}`: {e}"))?;
    let root = tree
        .dir()
        .ok_or_else(|| format!("the platform's source `{name}` isn't on disk"))?;
    let file = inside(root, &path)
        .ok_or_else(|| format!("the platform's `path` must stay inside `{name}`: {path}"))?;
    let shown = format!("{name}: {path}");
    let text = std::fs::read_to_string(&file)
        .map_err(|e| format!("{shown}: {e}; a platform lists its modules in it"))?;
    let listed = listed(&text).map_err(|e| format!("{shown}: {e}"))?;
    let base = Path::new(&path).parent().unwrap_or(Path::new(""));
    let mut modules = Vec::new();
    for dir in &listed.modules {
        let dir = inside(root, base.join(dir)).ok_or_else(|| {
            format!("{shown}: module directory `{dir}` must stay inside `{name}`")
        })?;
        modules.extend(load_modules(&dir, sources, order)?);
    }
    modules.extend(from_grapes(grapes, &listed.from_grapes, sources, order)?);
    Ok(modules)
}

/// A project's own modules, from the directories in it and the sources its `modules` lists, each
/// named after where it comes from: `wrath/postgres`, `team:postgres` (0055).
fn project_modules(
    config: &dyn ConfigFs,
    sources: &mut Sources,
    order: ModuleOrder,
) -> Result<Vec<Box<dyn Module>>, String> {
    let mut modules: Vec<Box<dyn Module>> = Vec::new();
    for set in wrath_eval::project_modules(config) {
        match set {
            ModuleSet::Dir(path) => {
                let root = config.dir().ok_or("the project isn't on disk")?;
                for module in load_modules_as(&root.join(&path), &path, sources, order)? {
                    if !module.configurations().contains(&ConfigKind::Project) {
                        return Err(format!(
                            "module `{}` in `{path}/` isn't for projects; a project's own modules \
                             say `configurations = [\"project\"]`",
                            module.name()
                        ));
                    }
                    modules.push(Box::new(Named::new(format!("{path}/"), module)));
                }
            }
            ModuleSet::Source { name, url, only } => {
                let tree = config
                    .source(&name, &url)
                    .map_err(|e| format!("cannot fetch source `{name}`: {e}"))?;
                let root = tree
                    .dir()
                    .ok_or_else(|| format!("source `{name}` isn't on disk"))?;
                let shown = format!("{name}: modules");
                let mut found = load_modules_as(&root.join("modules"), &shown, sources, order)?;
                found.retain(|module| module.configurations().contains(&ConfigKind::Project));
                let known: Vec<&str> = found.iter().map(|module| module.name()).collect();
                if let Some(unknown) = only.iter().find(|name| !known.contains(&name.as_str())) {
                    let hint = wrath_eval::closest(unknown, known.iter().copied())
                        .map(|close| format!("; did you mean `{close}`?"))
                        .unwrap_or_default();
                    return Err(format!(
                        "source `{name}` has no module `{unknown}` for projects{hint}"
                    ));
                }
                found.retain(|module| only.is_empty() || only.iter().any(|n| n == module.name()));
                for module in found {
                    modules.push(Box::new(Named::new(format!("{name}:"), module)));
                }
            }
        }
    }
    Ok(modules)
}

/// A module known by where it comes from as well as its name.
struct Named {
    name: String,
    module: Box<dyn Module>,
}

impl Named {
    fn new(prefix: String, module: Box<dyn Module>) -> Self {
        Self {
            name: format!("{prefix}{}", module.name()),
            module,
        }
    }
}

impl Module for Named {
    fn name(&self) -> &str {
        &self.name
    }

    fn options(&self) -> Vec<(OptionPath, OptionSpec)> {
        self.module.options()
    }

    fn writes(&self) -> Vec<OptionPath> {
        self.module.writes()
    }

    fn option_uses(&self) -> OptionUses {
        self.module.option_uses()
    }

    fn configurations(&self) -> &[ConfigKind] {
        self.module.configurations()
    }

    fn render(&self, config: &mut dyn ConfigReader) -> Result<Output, RenderError> {
        self.module.render(config)
    }
}

/// Grapes' modules named in `names`.
fn from_grapes(
    grapes: &Path,
    names: &[String],
    sources: &mut Sources,
    order: ModuleOrder,
) -> Result<Vec<Box<dyn Module>>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let all = load_modules(grapes, sources, order)?;
    let known: Vec<&str> = all.iter().map(|module| module.name()).collect();
    if let Some(unknown) = names.iter().find(|name| !known.contains(&name.as_str())) {
        let hint = wrath_eval::closest(unknown, known.iter().copied())
            .map(|close| format!("; did you mean `{close}`?"))
            .unwrap_or_default();
        return Err(format!("grapes has no module `{unknown}`{hint}"));
    }
    Ok(all
        .into_iter()
        .filter(|module| names.iter().any(|name| name == module.name()))
        .collect())
}

/// Reads a `platform.toml`.
fn listed(text: &str) -> Result<Listed, String> {
    let document: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    if let Some((key, _)) = document
        .iter()
        .find(|(key, _)| !["modules", "from-grapes"].contains(key))
    {
        return Err(format!(
            "unknown key `{key}`; a platform has `modules` and `from-grapes`"
        ));
    }
    let strings = |key: &str| -> Result<Vec<String>, String> {
        let Some(item) = document.get(key) else {
            return Ok(Vec::new());
        };
        let list = item
            .as_array()
            .ok_or_else(|| format!("`{key}` is a list of strings"))?;
        list.iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`{key}` is a list of strings"))
            })
            .collect()
    };
    Ok(Listed {
        modules: strings("modules")?,
        from_grapes: strings("from-grapes")?,
    })
}

/// `relative` under `root`, when it doesn't climb out of it.
fn inside(root: &Path, relative: impl AsRef<Path>) -> Option<PathBuf> {
    let path = relative.as_ref();
    let stays = path
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    stays.then(|| root.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_platform_lists_its_own_module_directories_and_wrath_modules_by_name() {
        let text = "modules = [\"modules\"]\nfrom-grapes = [\"dbus\", \"users\"]\n";
        assert_eq!(
            listed(text).unwrap(),
            Listed {
                modules: vec!["modules".into()],
                from_grapes: vec!["dbus".into(), "users".into()],
            }
        );
        assert_eq!(listed("").unwrap().modules, Vec::<String>::new());
    }

    #[test]
    fn error_a_platform_file_with_something_else_in_it() {
        assert!(
            listed("modules = \"modules\"\n")
                .unwrap_err()
                .contains("list of strings")
        );
        assert!(
            listed("module = []\n")
                .unwrap_err()
                .contains("unknown key `module`")
        );
    }

    /// A system on acme's platform: acme's own `motd` module and grapes' `users`, with the
    /// lock pinning acme. Gives the configuration's directory and acme's.
    fn on_acme(from_grapes: &str) -> (tempfile::TempDir, tempfile::TempDir) {
        let acme = tempfile::tempdir().unwrap();
        let platform = format!("modules = [\"modules\"]\nfrom-grapes = [{from_grapes}]\n");
        std::fs::write(acme.path().join("platform.toml"), platform).unwrap();
        std::fs::create_dir(acme.path().join("modules")).unwrap();
        let motd = "def render(ctx: Context) -> None:\n    \
                    ctx.file(\"/etc/motd\", ctx.read(\"motd\") + \"\\n\")\n\n\
                    module(\n    name = \"motd\",\n    \
                    options = {\"motd\": option(types.str, default = \"acme\")},\n    \
                    render = render,\n)\n";
        std::fs::write(acme.path().join("modules/motd.star"), motd).unwrap();

        let config = tempfile::tempdir().unwrap();
        let url = format!("path:{}", acme.path().display());
        let system = format!(
            "platform = {{ source = \"acme\" }}\nmotd = \"hello\"\n\n\
             [users.ann]\n\n[sources.acme]\nurl = \"{url}\"\n"
        );
        std::fs::write(config.path().join("system.toml"), system).unwrap();
        let (source, _) = crate::trees::follow(&url).unwrap();
        let mut lock = wrath_model::Lock::default();
        lock.sources.insert("acme".into(), source);
        std::fs::write(config.path().join("wrath.lock"), lock.to_toml()).unwrap();
        (config, acme)
    }

    fn grapes_modules() -> PathBuf {
        crate::places::checkout_for_tests().join("modules")
    }

    #[test]
    fn a_system_on_a_platform_has_its_modules_and_the_wrath_ones_it_keeps() {
        let (config, _acme) = on_acme("\"users\"");
        let evaluation = crate::system::evaluate_dir(
            config.path(),
            &grapes_modules(),
            ModuleOrder::Sorted,
            None,
        )
        .unwrap();
        let names: Vec<&str> = evaluation
            .modules()
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(names, ["motd", "users"]);
        let model = wrath_model::Model::from_evaluation(&evaluation);
        assert_eq!(model.files["/etc/motd"].text, "hello\n");
        assert_eq!(model.platform.as_deref(), Some("acme"));
    }

    #[test]
    fn error_a_platform_keeping_a_module_wrath_doesnt_have() {
        let (config, _acme) = on_acme("\"userz\"");
        let error = crate::system::evaluate_dir(
            config.path(),
            &grapes_modules(),
            ModuleOrder::Sorted,
            None,
        )
        .unwrap_err();
        assert_eq!(error, "grapes has no module `userz`; did you mean `users`?");
    }

    #[test]
    fn paths_in_a_platform_stay_inside_its_source() {
        let root = Path::new("/src");
        assert_eq!(inside(root, "a/b"), Some(PathBuf::from("/src/a/b")));
        assert_eq!(inside(root, "../x"), None);
        assert_eq!(inside(root, "/etc"), None);
    }

    /// A project module that sets `environment.TOOLCHAIN` from `toolchain.txt` in the project.
    const TOOLCHAIN: &str = "def render(ctx: Context) -> None:\n    \
        text = ctx.project_file(\"toolchain.txt\")\n    \
        ctx.set(\"environment.TOOLCHAIN\", text.strip() if text else \"none\")\n\n\
        module(\n    name = \"toolchain\",\n    \
        options = {\"toolchain\": option(types.bool, default = True)},\n    \
        render = render,\n    configurations = [\"project\"],\n)\n";

    /// A module named `name`, declaring `option`, for `kind` configurations.
    fn declaring(name: &str, option: &str, kind: &str) -> String {
        format!(
            "def render(ctx: Context) -> None:\n    pass\n\n\
             module(\n    name = \"{name}\",\n    \
             options = {{\"{option}\": option(types.bool, default = True)}},\n    \
             render = render,\n    configurations = [\"{kind}\"],\n)\n"
        )
    }

    /// A project with `wrath_toml` and the files in `files`.
    fn project(wrath_toml: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wrath.toml"), wrath_toml).unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    /// The team source, with project modules `pg` and `minio` and a system module `nginx`, and
    /// the project in `config` pinning it as `team`.
    fn team_source(config: &Path) -> tempfile::TempDir {
        let team = tempfile::tempdir().unwrap();
        std::fs::create_dir(team.path().join("modules")).unwrap();
        for (name, kind) in [("pg", "project"), ("minio", "project"), ("nginx", "system")] {
            let text = declaring(name, name, kind);
            std::fs::write(team.path().join(format!("modules/{name}.star")), text).unwrap();
        }
        let url = format!("path:{}", team.path().display());
        let toml = std::fs::read_to_string(config.join("wrath.toml")).unwrap();
        let toml = format!("{toml}\n[sources.team]\nurl = \"{url}\"\n");
        std::fs::write(config.join("wrath.toml"), toml).unwrap();
        let (source, _) = crate::trees::follow(&url).unwrap();
        let mut lock = wrath_model::Lock::default();
        lock.sources.insert("team".into(), source);
        std::fs::write(config.join("wrath.lock"), lock.to_toml()).unwrap();
        team
    }

    fn evaluate(config: &Path) -> Result<wrath_eval::Evaluation, String> {
        crate::system::evaluate_dir(config, &grapes_modules(), ModuleOrder::Sorted, None)
    }

    fn own_modules(evaluation: &wrath_eval::Evaluation) -> Vec<&str> {
        let names = evaluation.modules().iter().map(|m| m.name.as_str());
        names.filter(|name| name.contains(['/', ':'])).collect()
    }

    fn variable(evaluation: &wrath_eval::Evaluation, name: &str) -> wrath_eval::Value {
        let path = OptionPath::root().child("environment").child(name);
        evaluation.options()[&path].value.clone()
    }

    #[test]
    fn a_project_has_its_own_modules_from_wrath() {
        let config = project(
            "",
            &[
                ("wrath/toolchain.star", TOOLCHAIN),
                ("toolchain.txt", "1.99\n"),
            ],
        );
        let evaluation = evaluate(config.path()).unwrap();
        assert_eq!(own_modules(&evaluation), ["wrath/toolchain"]);
        assert_eq!(
            variable(&evaluation, "TOOLCHAIN"),
            wrath_eval::Value::Str("1.99".into())
        );

        std::fs::remove_file(config.path().join("toolchain.txt")).unwrap();
        let evaluation = evaluate(config.path()).unwrap();
        assert_eq!(
            variable(&evaluation, "TOOLCHAIN"),
            wrath_eval::Value::Str("none".into())
        );
    }

    #[test]
    fn a_project_takes_a_sources_project_modules_or_only_those_it_names() {
        let config = project("modules = [{ source = \"team\" }]\n", &[]);
        let _team = team_source(config.path());
        let evaluation = evaluate(config.path()).unwrap();
        assert_eq!(own_modules(&evaluation), ["team:minio", "team:pg"]);

        let config = project("modules = [{ source = \"team\", only = [\"pg\"] }]\n", &[]);
        let _team = team_source(config.path());
        assert_eq!(own_modules(&evaluate(config.path()).unwrap()), ["team:pg"]);
    }

    #[test]
    fn error_only_naming_a_module_the_source_has_no_project_module_by() {
        let config = project("modules = [{ source = \"team\", only = [\"pq\"] }]\n", &[]);
        let _team = team_source(config.path());
        assert_eq!(
            evaluate(config.path()).unwrap_err(),
            "source `team` has no module `pq` for projects; did you mean `pg`?"
        );
    }

    #[test]
    fn error_two_modules_declaring_one_option_names_both() {
        let toml = "modules = [\"wrath\", { source = \"team\" }]\n";
        let config = project(
            toml,
            &[("wrath/pg.star", &declaring("pg", "pg", "project"))],
        );
        let _team = team_source(config.path());
        let error = evaluate(config.path()).unwrap_err();
        assert!(error.contains("`pg` is declared twice"), "{error}");
        assert!(
            error.contains("module `wrath/pg` declares it too"),
            "{error}"
        );
        assert!(error.contains("with `only` in `modules`"), "{error}");
    }

    #[test]
    fn error_a_projects_own_module_for_systems() {
        let config = project(
            "",
            &[("wrath/web.star", &declaring("web", "web", "system"))],
        );
        let error = evaluate(config.path()).unwrap_err();
        assert!(
            error.contains("module `web` in `wrath/` isn't for projects"),
            "{error}"
        );
    }

    #[test]
    fn error_a_project_setting_a_system_modules_option_names_the_module() {
        let config = project("[networking.firewall]\nenable = true\n", &[]);
        let error = evaluate(config.path()).unwrap_err();
        assert!(error.contains("unknown option `networking`"), "{error}");
        assert!(
            error.contains("options under `networking` are for systems, such as"),
            "{error}"
        );

        let config = project("[users.ann]\n", &[]);
        let error = evaluate(config.path()).unwrap_err();
        assert!(error.contains("`users` belongs to module"), "{error}");
    }

    #[test]
    fn error_a_module_reading_outside_the_project() {
        let module = TOOLCHAIN.replace("toolchain.txt", "../secret");
        let config = project("", &[("wrath/toolchain.star", &module)]);
        let error = evaluate(config.path()).unwrap_err();
        assert!(error.contains("isn't a path in the project"), "{error}");
    }
}
