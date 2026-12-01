//! The module API as Markdown, made from the doc comments of what modules can call, so the
//! reference can't drift from the code.

use std::fmt::Write;

use starlark::docs::{DocFunction, DocItem, DocMember, DocParam, DocType};
use starlark::environment::GlobalsBuilder;

use super::{Ctx, PLAIN_TYPES, formats_functions, std_globals, types_namespace};

/// Every function a module can call, the `types` and `formats` namespaces, and the methods of
/// the `ctx` its `render` gets.
pub fn module_api() -> String {
    let globals = GlobalsBuilder::new()
        .with(std_globals)
        .with_namespace("types", types_namespace)
        .with_namespace("formats", formats_functions)
        .build()
        .documentation();
    let mut out = String::new();
    let _ = writeln!(out, "## Functions\n");
    for (name, item) in &globals.members {
        if let DocItem::Member(DocMember::Function(function)) = item {
            describe(&mut out, name, function);
        }
    }
    for (namespace, item) in &globals.members {
        let DocItem::Module(module) = item else {
            continue;
        };
        let _ = writeln!(out, "## `{namespace}`\n");
        if namespace == "types" {
            let plain: Vec<String> = PLAIN_TYPES
                .iter()
                .map(|(name, _)| format!("`types.{name}`"))
                .collect();
            let _ = writeln!(out, "Types that take nothing: {}.\n", plain.join(", "));
        }
        for (name, item) in &module.members {
            if let DocItem::Member(DocMember::Function(function)) = item {
                describe(&mut out, &format!("{namespace}.{name}"), function);
            }
        }
    }
    let _ = writeln!(out, "## `ctx`\n");
    let _ = writeln!(
        out,
        "What a module's `render` is given, to read options and say what the system gets.\n"
    );
    for (name, member) in &DocType::from_starlark_value::<Ctx>().members {
        if let DocMember::Function(function) = member {
            describe(&mut out, &format!("ctx.{name}"), function);
        }
    }
    out
}

/// A heading with the call's signature, then its documentation.
fn describe(out: &mut String, name: &str, function: &DocFunction) {
    let params = parameters(function, param, |p| p.name.clone());
    let _ = writeln!(out, "### `{name}({params})`\n");
    if let Some(docs) = &function.docs {
        let _ = writeln!(out, "{}\n", docs.summary);
        if let Some(details) = &docs.details {
            let _ = writeln!(out, "{details}\n");
        }
    }
}

/// A call's parameters as its signature lists them: each named one written by `named`, and
/// `*args` and `**kwargs` by `rest`.
fn parameters(
    function: &DocFunction,
    named: impl Fn(&DocParam) -> String,
    rest: impl Fn(&DocParam) -> String,
) -> String {
    let params = &function.params;
    let mut parts: Vec<String> = params
        .pos_only
        .iter()
        .chain(&params.pos_or_named)
        .map(&named)
        .collect();
    if let Some(args) = &params.args {
        parts.push(format!("*{}", rest(args)));
    } else if !params.named_only.is_empty() {
        parts.push("*".to_owned());
    }
    parts.extend(params.named_only.iter().map(&named));
    if let Some(kwargs) = &params.kwargs {
        parts.push(format!("**{}", rest(kwargs)));
    }
    parts.join(", ")
}

fn param(param: &DocParam) -> String {
    match &param.default_value {
        Some(default) => format!("{} = {default}", param.name),
        None => param.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_has_the_functions_namespaces_and_ctx_with_their_docs() {
        let text = module_api();
        assert!(text.contains("### `module("), "{text}");
        assert!(text.contains("### `types.list(item)`"), "{text}");
        assert!(text.contains("`types.str`"), "{text}");
        assert!(text.contains("### `formats.json(value)`"), "{text}");
        assert!(
            text.contains("### `ctx.read(path)`\n\nThe value of an option"),
            "{text}"
        );
    }

    /// What modules and styles can call, a line per function, attribute and namespace with its
    /// signature and types, and no docs: what [`crate::HOST_API`] versions, so a change to it
    /// shows.
    fn host_api() -> String {
        let mut lines = Vec::new();
        let surfaces = [
            ("module", crate::globals().documentation()),
            ("style", crate::style::globals().documentation()),
        ];
        for (surface, globals) in surfaces {
            for (name, item) in &globals.members {
                list_item(&mut lines, &format!("{surface}: {name}"), item);
            }
        }
        let types = [
            ("ctx", DocType::from_starlark_value::<Ctx>()),
            ("recipe", crate::style::recipe_type()),
        ];
        for (name, ty) in types {
            for (member, doc) in &ty.members {
                list_member(&mut lines, &format!("{name}.{member}"), doc);
            }
        }
        lines.sort();
        lines.dedup();
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn list_item(lines: &mut Vec<String>, name: &str, item: &DocItem) {
        match item {
            DocItem::Module(module) => {
                for (member, item) in &module.members {
                    list_item(lines, &format!("{name}.{member}"), item);
                }
            }
            DocItem::Type(ty) => lines.push(format!("{name}: type {}", ty.ty)),
            DocItem::Member(member) => list_member(lines, name, member),
        }
    }

    fn list_member(lines: &mut Vec<String>, name: &str, member: &DocMember) {
        match member {
            DocMember::Property(property) => lines.push(format!("{name}: {}", property.typ)),
            DocMember::Function(function) => {
                let typed = |p: &DocParam| format!("{}: {}", param(p), p.typ);
                let params = parameters(function, typed, typed);
                lines.push(format!("{name}({params}) -> {}", function.ret.typ));
            }
        }
    }

    #[test]
    fn the_host_api_changes_only_with_its_version() {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("host-api.txt");
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let recorded = text
            .lines()
            .find_map(|line| line.strip_prefix("api = ")?.parse::<u32>().ok());
        let listed: String = text
            .lines()
            .filter(|line| !line.starts_with('#') && !line.starts_with("api = "))
            .map(|line| format!("{line}\n"))
            .collect();
        let now = host_api();
        if recorded == Some(crate::HOST_API) {
            let gone: Vec<&str> = listed.lines().filter(|l| !now.contains(l)).collect();
            let new: Vec<&str> = now.lines().filter(|l| !listed.contains(l)).collect();
            assert!(
                listed == now,
                "what modules and styles can call changed, so raise HOST_API and grapes' `api` \
                 with it, then run this with WRATH_BLESS=1; gone: {gone:#?}; new: {new:#?}"
            );
            return;
        }
        assert!(
            std::env::var_os("WRATH_BLESS").is_some(),
            "HOST_API is {} and {} records {recorded:?}; run this with WRATH_BLESS=1 to record it",
            crate::HOST_API,
            file.display()
        );
        let header = "# What modules and styles can call in this version of wrath's host API. A \
                      test holds the code to it:\n# when the code changes it, raise HOST_API, and \
                      grapes' `api` with it.\n";
        std::fs::write(&file, format!("{header}api = {}\n{now}", crate::HOST_API)).unwrap();
    }
}
