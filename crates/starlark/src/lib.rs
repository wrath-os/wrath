//! Modules written in Starlark.
//!
//! Starlark is deterministic by design: dictionaries keep insertion order, there is no I/O,
//! clock or randomness, and values are frozen once a file has been evaluated. A module file
//! calls `module(...)`:
//!
//! ```python
//! module(
//!     name = "syncthing",
//!     options = {"services.syncthing": types.map(instance)},
//!     render = render,
//! )
//! ```
//!
//! What a module writes, which orders the modules, comes from its code (see `analysis`).

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]
// starlark-rust's derive macros (`ProvidesStaticType`, `starlark_value`) emit `unsafe impl`s.
#![allow(unsafe_code)]

mod analysis;
mod convert;
mod reference;
pub mod style;

pub use reference::module_api;

/// The version of the host API, what modules and styles call, that this wrath provides. A set
/// says the one it needs in its `set.toml`. Raised whenever what modules and styles can call
/// changes, which a test holds it to against `host-api.txt`, and when what a recipe can say does,
/// such as lines of a package (0065), so an older wrath doesn't misread its recipes.
pub const HOST_API: u32 = 12;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use allocative::Allocative;
use starlark::any::ProvidesStaticType;
use starlark::codemap::FileSpan;
use starlark::collections::SmallMap;
use starlark::environment::{
    FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Methods, MethodsBuilder,
    MethodsStatic, Module as StarModule,
};
use starlark::eval::{Evaluator, ReturnFileLoader};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::syntax::{AstModule, Dialect, DialectTypes};
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{
    Heap, NoSerialize, StarlarkPagablePanic, StarlarkValue, Value as StarValue, ValueLike,
};
use starlark_derive::starlark_value;
use wrath_eval::{
    Build, Command, ConfigKind, ConfigReader, Diagnostic, EVERY, File, FileId, Generator, Guard,
    Level, ListMerge, MACHINE_VALUES, Module, OptionPath, OptionSpec, OptionUse, OptionUses,
    Output, Overridden, RELOAD_SIGNALS, ReadError, Reload, RenderError, RuntimePart, Secret,
    Setting, Sources, Span, Template, Type, Unit, UnitAction, Value, Wrapper, formats, home_path,
};

/// The module variable that holds the render function after `module(...)` runs.
const RENDER: &str = "module_render";

#[cfg(not(test))]
const TIME_LIMIT: Duration = Duration::from_secs(10);
#[cfg(test)]
const TIME_LIMIT: Duration = Duration::from_secs(1);

/// Loads a module from source. `path` is how errors refer to the file, and `root` the modules
/// directory, which libraries the module loads, as `load("lib/merge.star", "merge")`, are in.
pub fn load(
    sources: &mut Sources,
    path: &str,
    text: String,
    root: &Path,
) -> Result<Box<dyn Module>, Diagnostic> {
    let file = sources.add(path, text);
    let locate = Locate {
        file,
        path: path.to_owned(),
    };
    let ast = parse(path, sources.text(file)).map_err(|e| locate.diagnostic(&e))?;
    let own = analysis::accesses(&ast).map_err(|refused| locate.refused(&refused))?;
    let globals = globals();
    let mut libraries = Libraries::new();
    let mut reached = vec![own];
    load_libraries(
        sources,
        root,
        &ast,
        &globals,
        &mut libraries,
        &mut reached,
        &mut Vec::new(),
    )
    .map_err(|message| Diagnostic::error(format!("{path}: {message}")))?;
    let declared = RefCell::new(None);
    StarModule::with_temp_heap(|module| {
        let loading = Loading(&declared);
        let loader = loader(&libraries);
        let file_loader = ReturnFileLoader { modules: &loader };
        let mut eval = Evaluator::new(&module);
        eval.enable_static_typechecking(true);
        eval.extra = Some(&loading);
        eval.set_loader(&file_loader);
        set_time_limit(&mut eval);
        eval.eval_module(ast, &globals)
            .map(|_| ())
            .map_err(|e| locate.diagnostic(&e))
    })?;
    let declared = declared.into_inner().ok_or_else(|| {
        Diagnostic::error(format!("{path}: the module never calls `module(...)`"))
    })?;
    Ok(Box::new(StarlarkModule {
        declared,
        reached,
        source: sources.text(file).to_owned(),
        globals,
        libraries,
        locate,
        root: root.to_owned(),
    }))
}

/// Libraries by the path modules load them by, evaluated once and shared by every render.
type Libraries = HashMap<String, FrozenModule>;

/// The evaluator's `extra` while a library loads, so `module(...)` can refuse.
#[derive(ProvidesStaticType)]
struct LoadingLibrary;

fn loader(libraries: &Libraries) -> HashMap<&str, &FrozenModule> {
    libraries
        .iter()
        .map(|(path, module)| (path.as_str(), module))
        .collect()
}

/// Loads the libraries `ast` loads, and theirs, into `libraries`, and adds each one's text to
/// `sources` once, so an apply keeps the code its modules ran. `stack` holds the libraries being
/// loaded, to catch one that ends up loading itself. What each library reads and writes goes in
/// `reached`.
fn load_libraries(
    sources: &mut Sources,
    root: &Path,
    ast: &AstModule,
    globals: &Globals,
    libraries: &mut Libraries,
    reached: &mut Vec<analysis::Accesses>,
    stack: &mut Vec<String>,
) -> Result<(), String> {
    for load in ast.loads() {
        let path = load.module_id;
        if libraries.contains_key(path) {
            continue;
        }
        if stack.iter().any(|loading| loading == path) {
            return Err(format!("`{path}` loads itself"));
        }
        let relative = Path::new(path);
        if relative.is_absolute()
            || relative.extension().is_none_or(|e| e != "star")
            || relative.components().any(|c| c == Component::ParentDir)
        {
            return Err(format!(
                "`{path}` isn't a library: libraries are `.star` files in the modules directory"
            ));
        }
        let file = root.join(relative);
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("cannot load `{path}`: {e}"))?;
        let library = parse(path, &text).map_err(|e| format!("`{path}`: {e}"))?;
        let accesses = analysis::accesses(&library)
            .map_err(|refused| format!("{}: {}", refused.at, refused.message))?;
        reached.push(accesses);
        let name = file.display().to_string();
        if !sources.files().any(|id| sources.name(id) == name) {
            sources.add(name, text);
        }
        stack.push(path.to_owned());
        load_libraries(sources, root, &library, globals, libraries, reached, stack)?;
        stack.pop();
        let frozen = StarModule::with_temp_heap(|module| {
            {
                let loader = loader(libraries);
                let file_loader = ReturnFileLoader { modules: &loader };
                let mut eval = Evaluator::new(&module);
                eval.enable_static_typechecking(true);
                eval.extra = Some(&LoadingLibrary);
                eval.set_loader(&file_loader);
                set_time_limit(&mut eval);
                eval.eval_module(library, globals)
                    .map_err(|e| format!("`{path}`: {e}"))?;
            }
            module.freeze().map_err(|e| format!("`{path}`: {e:?}"))
        })?;
        libraries.insert(path.to_owned(), frozen);
    }
    Ok(())
}

fn parse(path: &str, source: &str) -> starlark::Result<AstModule> {
    // Annotations are checked when a function is called. The evaluators also turn on static
    // type checking, so a misspelt or mistyped call fails before anything runs.
    let dialect = Dialect {
        enable_types: DialectTypes::Enable,
        ..Dialect::Standard
    };
    AstModule::parse(path, source.to_owned(), &dialect)
}

fn set_time_limit(eval: &mut Evaluator<'_, '_, '_>) {
    let deadline = Instant::now() + TIME_LIMIT;
    eval.set_check_cancelled(Box::new(move || Instant::now() > deadline));
}

/// What `module(...)` declared.
struct Declared {
    name: String,
    options: Vec<(OptionPath, OptionSpec)>,
    configurations: Vec<ConfigKind>,
    /// The `enable` option that turns the module on, when it has one.
    switch: Option<OptionPath>,
}

/// The evaluator's `extra` while a module file loads.
#[derive(ProvidesStaticType)]
struct Loading<'a>(&'a RefCell<Option<Declared>>);

/// Turns Starlark locations into spans in the module's source file.
struct Locate {
    file: FileId,
    path: String,
}

impl Locate {
    fn span(&self, span: &FileSpan) -> Option<Span> {
        (span.filename() == self.path).then(|| Span {
            file: self.file,
            start: span.span.begin().get() as usize,
            end: span.span.end().get() as usize,
        })
    }

    fn refused(&self, refused: &analysis::Refused) -> Diagnostic {
        Diagnostic::error(refused.message.clone()).label_opt(self.span(&refused.at), "here")
    }

    fn diagnostic(&self, error: &starlark::Error) -> Diagnostic {
        let message = error.kind().to_string();
        let message = message.lines().next().unwrap_or_default().to_owned();
        Diagnostic::error(message).label_opt(error.span().and_then(|span| self.span(span)), "here")
    }
}

/// A type in a module's option declarations.
#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
struct StarType(#[allocative(skip)] Type);

starlark_simple_value!(StarType);

impl fmt::Display for StarType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<type: {}>", self.0.describe())
    }
}

#[starlark_value(type = "type")]
impl<'v> StarlarkValue<'v> for StarType {}

/// An option: a type with a default, documentation and flags.
#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
struct StarOption(#[allocative(skip)] OptionSpec);

starlark_simple_value!(StarOption);

impl fmt::Display for StarOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<option: {}>", self.0.ty.describe())
    }
}

#[starlark_value(type = "option")]
impl<'v> StarlarkValue<'v> for StarOption {}

fn type_of(value: StarValue<'_>) -> anyhow::Result<Type> {
    match value.downcast_ref::<StarType>() {
        Some(ty) => Ok(ty.0.clone()),
        None => Err(anyhow::anyhow!(
            "expected a type such as `types.str`, found a {}; options only go in records, maps and `options`",
            value.get_type()
        )),
    }
}

/// A type or an option, as an option.
fn spec_of(value: StarValue<'_>) -> anyhow::Result<OptionSpec> {
    match value.downcast_ref::<StarOption>() {
        Some(option) => Ok(option.0.clone()),
        None => type_of(value).map(OptionSpec::new),
    }
}

/// How a program reads a file again, from what a module passed as `reload`.
fn reload_of(value: StarValue<'_>) -> Result<Reload, String> {
    match convert::from_starlark(value) {
        Ok(Value::Str(word)) if word == "watched" => Ok(Reload::Watched),
        Ok(Value::List(_)) => {
            let command = strings(value).map_err(|e| format!("reload: {e}"))?;
            if command.is_empty() {
                return Err("reload is an empty command".to_owned());
            }
            Ok(Reload::Command(command))
        }
        Ok(Value::Table(mut fields)) => {
            let mut take = |key: &str| match fields.remove(key) {
                Some(Value::Str(text)) => Ok(text),
                _ => Err(format!("a reload signal has `{key}`, a string")),
            };
            let (signal, program) = (take("signal")?, take("program")?);
            if let Some(key) = fields.keys().next() {
                return Err(format!("a reload signal has no `{key}`"));
            }
            if !RELOAD_SIGNALS.contains(&signal.as_str()) {
                return Err(format!(
                    "a reload signal is HUP, USR1 or USR2, not `{signal}`"
                ));
            }
            Ok(Reload::Signal { signal, program })
        }
        _ => Err(
            "reload is `\"watched\"`, a command as a list of strings, or \
                  `{\"signal\": ..., \"program\": ...}`"
                .to_owned(),
        ),
    }
}

/// The files a program keeps of its own that go over a file in `user`'s home, from what a module
/// passed as `overridden_by` and `hint`.
fn overridden_of(
    by: Option<StarValue<'_>>,
    hint: Option<&str>,
    user: Option<&str>,
) -> Result<Option<Overridden>, String> {
    let Some(by) = by else {
        return match hint {
            Some(_) => Err("a hint goes with `overridden_by`".to_owned()),
            None => Ok(None),
        };
    };
    if user.is_none() {
        return Err("`overridden_by` is for a file in a home".to_owned());
    }
    let by = strings(by).map_err(|e| format!("overridden_by: {e}"))?;
    if by.is_empty() {
        return Err("`overridden_by` names no files".to_owned());
    }
    for path in &by {
        if !path.starts_with("~/") {
            return Err(format!(
                "overridden_by: `{path}` is in the same home, so it starts with `~/`"
            ));
        }
        named_plainly(path).map_err(|message| format!("overridden_by: `{path}` {message}"))?;
    }
    Ok(Some(Overridden {
        by,
        hint: hint.map(str::to_owned),
    }))
}

/// A list of strings, such as `configurations`.
fn strings(value: StarValue<'_>) -> anyhow::Result<Vec<String>> {
    match convert::from_starlark(value) {
        Ok(Value::List(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::Str(text) => Ok(text),
                other => Err(anyhow::anyhow!("expected a string, found {other}")),
            })
            .collect(),
        _ => Err(anyhow::anyhow!(
            "expected a list of strings, found a {}",
            value.get_type()
        )),
    }
}

fn globals() -> Globals {
    base_globals().build()
}

/// What modules and build styles both have: `option`, `types` and `formats`.
fn base_globals() -> GlobalsBuilder {
    GlobalsBuilder::extended_by(&[
        LibraryExtension::StructType,
        LibraryExtension::Json,
        LibraryExtension::Typing,
    ])
    .with(std_globals)
    .with_namespace("types", types_namespace)
    .with_namespace("formats", formats_functions)
}

/// The types options are declared with: the functions that make them, and the plain ones.
fn types_namespace(builder: &mut GlobalsBuilder) {
    types_functions(builder);
    for (name, ty) in PLAIN_TYPES {
        builder.set(name, StarType(ty()));
    }
}

/// A type that takes nothing, such as `types.str`, by name.
type PlainType = (&'static str, fn() -> Type);

/// The types that take nothing.
const PLAIN_TYPES: [PlainType; 8] = [
    ("bool", || Type::Bool),
    ("int", Type::int),
    ("float", || Type::Float),
    ("str", || Type::Str),
    ("path", || Type::Path),
    ("file", || Type::File),
    ("port", Type::port),
    ("freeform", || Type::Freeform),
];

#[starlark_module]
#[starlark_types(Ctx as Context, StarOption as Option)]
fn std_globals(builder: &mut GlobalsBuilder) {
    /// A machine value, such as `machine_value("machine.name")`, filled in on the machine when it
    /// switches. Only options and files filled in there take it, like a secret.
    fn machine_value<'v>(
        #[starlark(require = pos)] name: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<StarValue<'v>> {
        if !MACHINE_VALUES.contains(&name) {
            anyhow::bail!(
                "unknown machine value `{name}`; the machine values are {}",
                MACHINE_VALUES.join(", ")
            );
        }
        let part = RuntimePart::Machine(name.to_owned());
        Ok(heap.alloc(convert::Runtime(vec![part])))
    }

    /// Declares an option: a type with a default, documentation and flags. A list or table is
    /// empty when nothing sets it, unless it's `optional` or `required`.
    fn option<'v>(
        #[starlark(require = pos)] r#type: StarValue<'v>,
        #[starlark(require = named)] default: Option<StarValue<'v>>,
        #[starlark(require = named, default = false)] optional: bool,
        #[starlark(require = named, default = false)] required: bool,
        #[starlark(require = named, default = false)] runtime: bool,
        #[starlark(require = named, default = false)] account: bool,
        #[starlark(require = named, default = "")] doc: &str,
    ) -> anyhow::Result<StarOption> {
        if required && (optional || default.is_some()) {
            anyhow::bail!("an option that has to be set can't be optional or have a default");
        }
        let mut spec = OptionSpec::new(type_of(r#type)?);
        spec.default = default
            .map(convert::from_starlark)
            .transpose()
            .map_err(anyhow::Error::msg)?;
        if spec.default.is_none() && !optional && !required {
            spec.default = match spec.ty {
                Type::List { .. } => Some(Value::List(Vec::new())),
                Type::Map(_) => Some(Value::Table(Default::default())),
                _ => None,
            };
        }
        spec.optional = optional;
        spec.runtime = runtime;
        spec.account = account;
        spec.doc = doc.to_owned();
        Ok(StarOption(spec))
    }

    /// The lines of `items`, each ending in a newline, as a file holds them.
    fn lines(#[starlark(require = pos)] items: UnpackList<String>) -> anyhow::Result<String> {
        Ok(items.items.iter().map(|line| format!("{line}\n")).collect())
    }

    /// Declares the module. Every module file calls this once. `user_options` are options every
    /// user has, under `users.<name>`.
    #[allow(clippy::too_many_arguments)]
    fn module<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] options: SmallMap<String, StarValue<'v>>,
        #[starlark(require = named)] user_options: Option<SmallMap<String, StarValue<'v>>>,
        #[starlark(require = named)] render: StarValue<'v>,
        #[starlark(require = named)] configurations: Option<StarValue<'v>>,
        #[starlark(require = named)] enable: Option<bool>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let every_user = OptionPath::root().child("users").child(EVERY);
        let parse = |path: &str| OptionPath::parse(path).map_err(anyhow::Error::msg);
        let user_options = user_options
            .unwrap_or_default()
            .into_iter()
            .map(|(path, spec)| {
                let path = parse(&path)?
                    .segments()
                    .iter()
                    .fold(every_user.clone(), |path, segment| {
                        path.child(segment.as_str())
                    });
                Ok((path, spec_of(spec)?))
            });
        let mut options = options
            .into_iter()
            .map(|(path, spec)| Ok((parse(&path)?, spec_of(spec)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let switch = enable.map(|on| add_switch(&mut options, on)).transpose()?;
        options.extend(user_options.collect::<anyhow::Result<Vec<_>>>()?);
        options.sort_by(|a, b| a.0.cmp(&b.0));
        let configurations = match configurations {
            None => vec![ConfigKind::System],
            Some(value) => strings(value)?
                .iter()
                .map(|kind| match kind.as_str() {
                    "system" => Ok(ConfigKind::System),
                    "project" => Ok(ConfigKind::Project),
                    "home" => Ok(ConfigKind::Home),
                    other => Err(anyhow::anyhow!(
                        "a module is for \"system\", \"project\" or \"home\" configurations, \
                         not `{other}`"
                    )),
                })
                .collect::<anyhow::Result<_>>()?,
        };
        if eval
            .extra
            .is_some_and(|extra| extra.downcast_ref::<LoadingLibrary>().is_some())
        {
            return Err(anyhow::anyhow!(
                "only a module calls `module(...)`; a library holds helpers for modules"
            ));
        }
        // While rendering, the file runs again; only the render function matters then.
        if let Some(loading) = eval.extra.and_then(|extra| extra.downcast_ref::<Loading>()) {
            if loading.0.borrow().is_some() {
                return Err(anyhow::anyhow!("`module(...)` is called twice"));
            }
            *loading.0.borrow_mut() = Some(Declared {
                name: name.to_owned(),
                options,
                configurations,
                switch,
            });
        }
        eval.module().set(RENDER, render);
        Ok(NoneType)
    }
}

/// Adds `enable`, defaulting to `on`, to the module's one table of options, and returns its path.
fn add_switch(options: &mut [(OptionPath, OptionSpec)], on: bool) -> anyhow::Result<OptionPath> {
    let [
        (
            path,
            OptionSpec {
                ty: Type::Record(record),
                ..
            },
        ),
    ] = options
    else {
        anyhow::bail!("`enable` turns on a module with one table of options");
    };
    if record.fields.contains_key(ENABLE) {
        anyhow::bail!("`enable = ...` adds the option, and the module declares `enable` itself");
    }
    let switch = OptionSpec::new(Type::Bool)
        .default(Value::Bool(on))
        .doc("Whether it's on.");
    record.fields.insert(ENABLE.to_owned(), switch);
    Ok(path.child(ENABLE))
}

/// The option that turns a module on.
const ENABLE: &str = "enable";

#[starlark_module]
fn types_functions(builder: &mut GlobalsBuilder) {
    /// A list where one value wins as a whole.
    fn list<'v>(item: StarValue<'v>) -> anyhow::Result<StarType> {
        Ok(StarType(Type::list(type_of(item)?, ListMerge::Atomic)))
    }

    /// A list merged from every definition, sorted and without duplicates.
    fn set<'v>(item: StarValue<'v>) -> anyhow::Result<StarType> {
        Ok(StarType(Type::list(type_of(item)?, ListMerge::Set)))
    }

    /// A list of named items placed with `before` and `after` anchors.
    fn ordered<'v>(item: StarValue<'v>) -> anyhow::Result<StarType> {
        Ok(StarType(Type::list(type_of(item)?, ListMerge::Ordered)))
    }

    /// Named entries chosen by the configuration.
    fn map<'v>(item: StarValue<'v>) -> anyhow::Result<StarType> {
        Ok(StarType(Type::map(spec_of(item)?)))
    }

    /// A table with these fields.
    fn record<'v>(
        #[starlark(kwargs)] fields: SmallMap<String, StarValue<'v>>,
    ) -> anyhow::Result<StarType> {
        let fields = fields
            .iter()
            .map(|(name, field)| Ok((name.as_str(), spec_of(*field)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(StarType(Type::record(fields)))
    }

    /// One of these strings.
    fn one_of<'v>(choices: StarValue<'v>) -> anyhow::Result<StarType> {
        Ok(StarType(Type::Enum(strings(choices)?)))
    }

    /// An integer from `min` to `max`.
    fn range(min: i64, max: i64) -> anyhow::Result<StarType> {
        Ok(StarType(Type::Int {
            min: Some(min),
            max: Some(max),
        }))
    }
}

/// Formats render values with secrets in them too. The result is then a runtime value, text
/// with the secrets left to fill in on the machine, which only `ctx.file` takes.
#[starlark_module]
fn formats_functions(builder: &mut GlobalsBuilder) {
    /// Pretty-printed JSON with sorted keys.
    fn json<'v>(value: StarValue<'v>, heap: Heap<'v>) -> anyhow::Result<StarValue<'v>> {
        render(value, heap, formats::json_parts)
    }

    /// A systemd-style file, such as a `.network` file, from a dictionary of sections. A list
    /// value repeats its key.
    fn systemd<'v>(sections: StarValue<'v>, heap: Heap<'v>) -> anyhow::Result<StarValue<'v>> {
        render(sections, heap, formats::systemd_parts)
    }

    /// A TOML document from a dictionary, with keys sorted.
    fn toml<'v>(value: StarValue<'v>, heap: Heap<'v>) -> anyhow::Result<StarValue<'v>> {
        render(value, heap, formats::toml_parts)
    }

    /// A KDL document, as niri reads, from a dictionary of nodes. Each key is written as it is,
    /// arguments and properties included, such as `output "eDP-1"`. A string, number or list of
    /// them gives the node's arguments, `True` makes it a flag and `False` leaves it out, a
    /// dictionary gives its children, and a list of dictionaries or lists repeats it.
    fn kdl<'v>(value: StarValue<'v>, heap: Heap<'v>) -> anyhow::Result<StarValue<'v>> {
        render(value, heap, formats::kdl_parts)
    }
}

/// `value` rendered by `format`: a string, or a runtime value when it has secrets.
fn render<'v>(
    value: StarValue<'v>,
    heap: Heap<'v>,
    format: fn(&Value) -> Result<Vec<RuntimePart>, String>,
) -> anyhow::Result<StarValue<'v>> {
    let value = convert::from_starlark(value).map_err(anyhow::Error::msg)?;
    let parts = format(&value).map_err(anyhow::Error::msg)?;
    Ok(match parts.as_slice() {
        [] => heap.alloc(""),
        [RuntimePart::Text(text)] => heap.alloc(text.as_str()),
        _ => heap.alloc(convert::Runtime(parts)),
    })
}

/// A loaded module. Each render evaluates the file again on a fresh heap and calls the render
/// function it declares, so no Starlark values outlive a render.
struct StarlarkModule {
    declared: Declared,
    /// What the module's code reads and writes, then each library's it loads. A library's calls
    /// count for every module that loads it, which only ever orders more than needed.
    reached: Vec<analysis::Accesses>,
    source: String,
    globals: Globals,
    libraries: Libraries,
    locate: Locate,
    /// The modules directory, which the programs of its commands are in.
    root: PathBuf,
}

/// Why a render stopped early from inside a method.
enum Stop {
    /// Something the module read failed; the error is already reported.
    Failed,
    Error(Diagnostic),
}

/// The evaluator's `extra` while a module renders.
#[derive(ProvidesStaticType)]
struct Rendering<'a> {
    config: RefCell<&'a mut dyn ConfigReader>,
    output: RefCell<Output>,
    stop: RefCell<Option<Stop>>,
    locate: &'a Locate,
    root: &'a Path,
}

impl Rendering<'_> {
    /// Records why a method failed and returns the error that unwinds the module.
    fn stop(&self, stop: Stop) -> anyhow::Error {
        let message = match &stop {
            Stop::Failed => "stopped because a value it read failed".to_owned(),
            Stop::Error(diagnostic) => diagnostic.message.clone(),
        };
        self.stop.borrow_mut().get_or_insert(stop);
        anyhow::Error::msg(message)
    }

    fn invalid(&self, at: Option<Span>, message: impl Into<String>) -> anyhow::Error {
        self.stop(Stop::Error(
            Diagnostic::error(message).label_opt(at, "here"),
        ))
    }
}

/// The current render and where in the module the running method was called from.
fn rendering<'a, 'e>(
    eval: &'a Evaluator<'_, 'a, 'e>,
) -> anyhow::Result<(&'a Rendering<'e>, Option<Span>)> {
    let rendering = eval
        .extra
        .and_then(|extra| extra.downcast_ref::<Rendering>())
        .ok_or_else(|| anyhow::anyhow!("`ctx` can only be used while a module renders"))?;
    let at = eval
        .call_stack_top_location()
        .and_then(|span| rendering.locate.span(&span));
    Ok((rendering, at))
}

/// `diagnostic` pointing at where the configuration sets the option at `path`, or the first
/// option under it, else at `at` in the module. `path` is dotted, or a list of keys for keys
/// with dots in them.
fn pointed(
    rendering: &Rendering,
    at: Option<Span>,
    path: StarValue,
    diagnostic: Diagnostic,
) -> anyhow::Result<Diagnostic> {
    let option = match path.unpack_str() {
        Some(dotted) => OptionPath::parse(dotted).map_err(|e| rendering.invalid(at, e))?,
        None => strings(path)?
            .iter()
            .fold(OptionPath::root(), |path, key| path.child(key.as_str())),
    };
    let located = rendering.config.borrow().locate(&option);
    Ok(match located {
        Some(span) => diagnostic
            .label(span, format!("`{option}` is set here"))
            .note(format!("reported by {}", rendering.locate.path)),
        None => diagnostic.label_opt(at, "here"),
    })
}

/// The `ctx` argument of a module's render function.
#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
struct Ctx;

starlark_simple_value!(Ctx);

impl fmt::Display for Ctx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<ctx>")
    }
}

#[starlark_value(type = "Context")]
impl<'v> StarlarkValue<'v> for Ctx {
    fn get_methods() -> Option<&'static Methods> {
        static METHODS: MethodsStatic = MethodsStatic::new("ctx", ctx_methods);
        Some(METHODS.methods())
    }
}

fn set_option(
    eval: &mut Evaluator<'_, '_, '_>,
    path: &str,
    value: StarValue<'_>,
    level: Level,
    removes: bool,
) -> anyhow::Result<NoneType> {
    let (rendering, at) = rendering(eval)?;
    let path = OptionPath::parse(path).map_err(|e| rendering.invalid(at, e))?;
    let mut value = convert::from_starlark(value).map_err(|e| rendering.invalid(at, e))?;
    if removes {
        value = Value::Table([("remove".to_owned(), value)].into_iter().collect());
    }
    rendering.output.borrow_mut().settings.push(Setting {
        path,
        value,
        level,
        at,
    });
    Ok(NoneType)
}

/// Inserts a keyed setting into the map of the output that `pick` selects. Each key can be set
/// once per module.
fn insert_setting(
    eval: &mut Evaluator<'_, '_, '_>,
    what: &str,
    key: &str,
    value: StarValue<'_>,
    pick: fn(&mut Output) -> &mut std::collections::BTreeMap<String, Value>,
) -> anyhow::Result<NoneType> {
    let (rendering, at) = rendering(eval)?;
    let value = convert::from_starlark(value)
        .map_err(|e| rendering.invalid(at, format!("{what} `{key}`: {e}")))?;
    let replaced = pick(&mut rendering.output.borrow_mut()).insert(key.to_owned(), value);
    if replaced.is_some() {
        return Err(rendering.invalid(at, format!("{what} `{key}` is set twice")));
    }
    Ok(NoneType)
}

fn insert_trigger(
    eval: &mut Evaluator<'_, '_, '_>,
    unit: &str,
    action: UnitAction,
    on: StarValue<'_>,
) -> anyhow::Result<NoneType> {
    let (rendering, at) = rendering(eval)?;
    let paths = strings(on)
        .map_err(|e| rendering.invalid(at, format!("{} `{unit}`: on: {e}", action.as_str())))?;
    rendering
        .output
        .borrow_mut()
        .triggers
        .entry((unit.to_owned(), action))
        .or_default()
        .extend(paths);
    Ok(NoneType)
}

/// The text of the script at `run` beside the modules.
fn script(rendering: &Rendering, run: &str) -> Result<String, String> {
    let relative = Path::new(run);
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!(
            "`{run}` is a path inside the modules directory, such as `unlock/enroll.sh`"
        ));
    }
    let text = std::fs::read_to_string(rendering.root.join(relative))
        .map_err(|e| format!("cannot read `{run}` beside the module: {e}"))?;
    if !text.starts_with("#!") {
        return Err(format!("`{run}` starts with `#!`, naming what runs it"));
    }
    Ok(text)
}

/// What a script gets as its input: values the module read, none of them secret.
fn script_input(input: NoneOr<StarValue<'_>>) -> Result<Value, String> {
    let input = match input.into_option() {
        None => Value::Table(Default::default()),
        Some(value) => convert::from_starlark(value)?,
    };
    if has_runtime(&input) {
        return Err("its input has secrets in it, which are only there on the machine".into());
    }
    Ok(input)
}

/// Refuses a file path written other than plainly: `/etc//sudoers` and `/etc/x/../shadow` name
/// `/etc/sudoers` and `/etc/shadow`, and would get around one module owning each file.
fn named_plainly(path: &str) -> Result<(), String> {
    let (root, rest) = match (path.strip_prefix("~/"), path.strip_prefix('/')) {
        (Some(rest), _) => ("~/", rest),
        (None, Some(rest)) => ("/", rest),
        (None, None) => return Err("isn't a path: it starts with `/`, or `~/` in a home".into()),
    };
    let mut plain: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                plain.pop();
            }
            name => plain.push(name),
        }
    }
    let plain = format!("{root}{}", plain.join("/"));
    if plain == path {
        Ok(())
    } else {
        Err(format!("isn't written plainly: write it as `{plain}`"))
    }
}

#[starlark_module]
fn ctx_methods(builder: &mut MethodsBuilder) {
    /// The value of an option, or a dictionary of everything under a table of options.
    fn read<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarValue<'v>> {
        let heap = eval.heap();
        let (rendering, at) = rendering(eval)?;
        let path = OptionPath::parse(path).map_err(|e| rendering.invalid(at, e))?;
        let read = rendering.config.borrow_mut().read(&path, at);
        match read {
            Ok(Some(value)) => Ok(convert::to_starlark(heap, &value)),
            Ok(None) => Ok(StarValue::new_none()),
            Err(ReadError::Invalid(message)) => Err(rendering.invalid(at, message)),
            Err(ReadError::Failed) => Err(rendering.stop(Stop::Failed)),
        }
    }

    /// The uids and gids the lock keeps, as `{"users": {name: uid}, "groups": {name: gid}}`. A
    /// module that hands out new ones records them all with `ctx.base("ids", ...)`, and the lock
    /// keeps them from then on.
    fn locked_ids<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarValue<'v>> {
        let heap = eval.heap();
        let (rendering, _) = rendering(eval)?;
        let ids = rendering.config.borrow().locked_ids();
        Ok(convert::to_starlark(heap, &ids))
    }

    /// The text of a file in the project, by its path relative to the project, or `None` when
    /// it has no such file, such as `ctx.project_file("rust-toolchain.toml")`. Only a project's
    /// modules read its files, and a change to one changes what the module renders.
    fn project_file<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarValue<'v>> {
        let heap = eval.heap();
        let (rendering, at) = rendering(eval)?;
        let read = rendering.config.borrow_mut().project_file(path);
        match read {
            Ok(Some(text)) => Ok(heap.alloc(text)),
            Ok(None) => Ok(StarValue::new_none()),
            Err(ReadError::Invalid(message)) => Err(rendering.invalid(at, message)),
            Err(ReadError::Failed) => Err(rendering.stop(Stop::Failed)),
        }
    }

    /// Sets an option.
    fn set<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        #[starlark(require = pos)] value: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        set_option(eval, path, value, Level::Normal, false)
    }

    /// Sets an option at the default level, so configuration overrides it.
    fn default<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        #[starlark(require = pos)] value: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        set_option(eval, path, value, Level::ModuleDefault, false)
    }

    /// Removes items from a set or ordered list.
    fn remove<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        #[starlark(require = pos)] items: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        set_option(eval, path, items, Level::Normal, true)
    }

    /// Renders a systemd unit from a dictionary of sections. `restart_on` lists files the unit
    /// reads, so it restarts when one of them changes. With `user`, the unit runs in that
    /// user's systemd user manager.
    fn unit<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = pos)] sections: StarValue<'v>,
        #[starlark(require = named)] restart_on: Option<StarValue<'v>>,
        #[starlark(require = named)] user: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let mut unit = convert::from_starlark(sections)
            .and_then(|sections| Unit::from_value(&sections))
            .map_err(|e| rendering.invalid(at, format!("unit `{name}`: {e}")))?;
        if let Some(paths) = restart_on {
            if user.is_some() {
                return Err(rendering.invalid(
                    at,
                    format!("unit `{name}`: user units can't restart_on files yet"),
                ));
            }
            unit.restart_on = strings(paths)
                .map_err(|e| rendering.invalid(at, format!("unit `{name}`: restart_on: {e}")))?
                .into_iter()
                .collect();
        }
        let mut output = rendering.output.borrow_mut();
        let (units, shown) = match user {
            Some(user) => (
                &mut output.homes.entry(user.to_owned()).or_default().units,
                format!("{name} (for {user})"),
            ),
            None => (&mut output.units, name.to_owned()),
        };
        if units.insert(name.to_owned(), unit).is_some() {
            return Err(rendering.invalid(at, format!("unit `{shown}` is rendered twice")));
        }
        Ok(NoneType)
    }

    /// Reloads a service when one of the files in `on` changes: one the system provides, such as
    /// `systemd-networkd.service`, or one a module renders that can take a new configuration
    /// without stopping.
    fn reload<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] unit: &str,
        #[starlark(require = named)] on: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        insert_trigger(eval, unit, UnitAction::Reload, on)
    }

    /// Restarts a service the system provides when one of the files in `on` changes.
    fn restart<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] unit: &str,
        #[starlark(require = named)] on: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        insert_trigger(eval, unit, UnitAction::Restart, on)
    }

    /// Renders a file. With `user`, the path starts with `~/` and the file goes in that user's
    /// home. Text with secrets in it, a runtime value, makes a file the machine fills in,
    /// owned by `owner` and `group` with `mode` (0400 by default); other files are links into
    /// the store that anyone can read. `next_login` says the file is only read when a user logs
    /// in, so changing it takes effect at the next login. `setting` says it's a program's own
    /// settings, which a bad edit can't lock anyone out with, so watching applies a change to it
    /// without asking. `reload` says how a program that's running picks up a change: `"watched"`
    /// when it reads the file again on its own, a command such as `["makoctl", "reload"]`, or a
    /// signal such as `{"signal": "USR1", "program": "kitty"}`. A command or a signal is for a
    /// file in a home, since it's run or sent in the user's session. `overridden_by` names files
    /// in the same home the program keeps of its own and reads over this one, such as what its
    /// settings window saved; when a switch changes this file and one of them is there, it says
    /// so, with `hint` on how to see or undo what they hold.
    #[allow(clippy::too_many_arguments)]
    fn file<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        #[starlark(require = pos)] text: StarValue<'v>,
        #[starlark(require = pos, default = NoneOr::None)] mode: NoneOr<u32>,
        #[starlark(require = named)] user: Option<&str>,
        #[starlark(require = named, default = NoneOr::None)] owner: NoneOr<&str>,
        #[starlark(require = named, default = NoneOr::None)] group: NoneOr<&str>,
        #[starlark(require = named, default = false)] next_login: bool,
        #[starlark(require = named, default = false)] setting: bool,
        #[starlark(require = named, default = NoneOr::None)] reload: NoneOr<StarValue<'v>>,
        #[starlark(require = named, default = NoneOr::None)] overridden_by: NoneOr<StarValue<'v>>,
        #[starlark(require = named, default = NoneOr::None)] hint: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let overridden = overridden_of(overridden_by.into_option(), hint.into_option(), user)
            .map_err(|message| rendering.invalid(at, format!("file `{path}`: {message}")))?;
        let (mode, owner, group) = (mode.into_option(), owner.into_option(), group.into_option());
        let reload = reload
            .into_option()
            .map(|value| {
                reload_of(value)
                    .map_err(|message| rendering.invalid(at, format!("file `{path}`: {message}")))
            })
            .transpose()?;
        if user.is_none() && matches!(reload, Some(Reload::Command(_) | Reload::Signal { .. })) {
            return Err(rendering.invalid(
                at,
                format!(
                    "file `{path}`: a reload command or signal runs in a user's session, so it's \
                     for a file in a home"
                ),
            ));
        }
        let mut guard = rendering.output.borrow_mut();
        let output = &mut *guard;
        if user.is_some() && !path.starts_with("~/") {
            return Err(rendering.invalid(
                at,
                format!("file `{path}` is in a home, so it starts with `~/`"),
            ));
        }
        if let Err(message) = named_plainly(path) {
            return Err(rendering.invalid(at, format!("file `{path}` {message}")));
        }
        if let Some(runtime) = text.downcast_ref::<convert::Runtime>() {
            if setting {
                return Err(rendering.invalid(
                    at,
                    format!("file `{path}` has secrets in it, so it isn't a setting"),
                ));
            }
            let template = Template {
                parts: runtime.0.clone(),
                owner: owner.or(user).unwrap_or("root").to_owned(),
                group: group.map(str::to_owned),
                mode: mode.unwrap_or(0o400),
            };
            let (files, templates, shown) = match user {
                Some(user) => {
                    let home = output.homes.entry(user.to_owned()).or_default();
                    (&home.files, &mut home.templates, home_path(user, path))
                }
                None => (&output.files, &mut output.templates, path.to_owned()),
            };
            if files.contains_key(path) || templates.insert(path.to_owned(), template).is_some() {
                return Err(rendering.invalid(at, format!("file `{shown}` is rendered twice")));
            }
            if let Some(reload) = reload {
                output.reloads.insert(shown.clone(), reload);
            }
            if let Some(overridden) = overridden {
                output.overridden.insert(shown.clone(), overridden);
            }
            if next_login {
                output.next_login.insert(shown);
            }
            return Ok(NoneType);
        }
        let Some(text) = text.unpack_str() else {
            return Err(rendering.invalid(
                at,
                format!(
                    "file `{path}`: the text is {}, not a string",
                    text.get_type()
                ),
            ));
        };
        if owner.is_some() || group.is_some() {
            return Err(rendering.invalid(
                at,
                format!(
                    "file `{path}`: only a file with secrets in it has an owner; others are \
                     links into the store that anyone can read"
                ),
            ));
        }
        let file = File {
            text: text.to_owned(),
            mode: mode.unwrap_or(0o644),
        };
        let (files, templates, shown) = match user {
            Some(user) => {
                let home = output.homes.entry(user.to_owned()).or_default();
                (&mut home.files, &home.templates, home_path(user, path))
            }
            None => (&mut output.files, &output.templates, path.to_owned()),
        };
        if templates.contains_key(path) || files.insert(path.to_owned(), file).is_some() {
            return Err(rendering.invalid(at, format!("file `{shown}` is rendered twice")));
        }
        if setting {
            output.setting_files.insert(shown.clone());
        }
        if let Some(reload) = reload {
            output.reloads.insert(shown.clone(), reload);
        }
        if let Some(overridden) = overridden {
            output.overridden.insert(shown.clone(), overridden);
        }
        if next_login {
            output.next_login.insert(shown);
        }
        Ok(NoneType)
    }

    /// Stops the render with `message`, pointing at where the configuration sets the option at
    /// `path`, or the first option under it, so the error shows what to fix. `path` is dotted,
    /// or a list of keys for keys with dots in them. Without such a place, the error points at
    /// the module.
    fn error<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: StarValue<'v>,
        #[starlark(require = pos)] message: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let diagnostic = pointed(rendering, at, path, Diagnostic::error(message))?;
        Err(rendering.stop(Stop::Error(diagnostic)))
    }

    /// Warns with `message` and carries on, pointing at the option at `path` as `error` does,
    /// for what the configuration may not mean, such as handing out more than it needs to.
    fn warn<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: StarValue<'v>,
        #[starlark(require = pos)] message: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let diagnostic = pointed(rendering, at, path, Diagnostic::warning(message))?;
        rendering.output.borrow_mut().warnings.push(diagnostic);
        Ok(NoneType)
    }

    /// Declares a secret, kept encrypted in `file` and decrypted on the machine to
    /// `/run/wrath/secrets/<name>`, owned by `owner` and `group` with `mode`, and linked from
    /// `path`. `recipients` are who it's encrypted to, instead of everyone
    /// `system.secret_recipients` names.
    #[allow(clippy::too_many_arguments)]
    fn secret<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named)] file: &str,
        #[starlark(require = named, default = "root")] owner: &str,
        #[starlark(require = named, default = NoneOr::None)] group: NoneOr<&str>,
        #[starlark(require = named, default = 0o400)] mode: u32,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<&str>,
        #[starlark(require = named, default = NoneOr::None)] recipients: NoneOr<UnpackList<String>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let secret = Secret {
            file: file.to_owned(),
            owner: owner.to_owned(),
            group: group.into_option().map(str::to_owned),
            mode,
            link: path.into_option().map(str::to_owned),
            recipients: recipients.into_option().map(|list| list.items),
        };
        let replaced = rendering
            .output
            .borrow_mut()
            .secrets
            .insert(name.to_owned(), secret);
        if replaced.is_some() {
            return Err(rendering.invalid(at, format!("secret `{name}` is declared twice")));
        }
        Ok(NoneType)
    }

    /// Sets one top-level setting of the base system the backend provides, such as `audio`.
    fn base<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] value: StarValue<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        insert_setting(eval, "base setting", key, value, |output| &mut output.base)
    }

    /// Adds a package whose units, users, tmpfiles, udev rules and D-Bus services join the
    /// system, such as `dbus`. Its programs are added too.
    fn service_package<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, _) = rendering(eval)?;
        let mut output = rendering.output.borrow_mut();
        output.packages.insert(name.to_owned());
        output.service_packages.insert(name.to_owned());
        Ok(NoneType)
    }

    /// Enables a unit a service package ships, as `systemctl enable` does: by its [Install]
    /// section, or wanted by the targets in `wanted_by` instead. With `user`, a user unit, for
    /// every user.
    fn enable<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] unit: &str,
        #[starlark(require = named, default = false)] user: bool,
        #[starlark(require = named)] wanted_by: Option<StarValue<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let targets = match wanted_by {
            None => Vec::new(),
            Some(value) => match value.unpack_str() {
                Some(target) => vec![target.to_owned()],
                None => strings(value)
                    .map_err(|e| rendering.invalid(at, format!("unit `{unit}`: wanted_by: {e}")))?,
            },
        };
        let mut output = rendering.output.borrow_mut();
        let enabled = if user {
            &mut output.enabled_user
        } else {
            &mut output.enabled
        };
        enabled.entry(unit.to_owned()).or_default().extend(targets);
        Ok(NoneType)
    }

    /// Says a package the system has must ship `path` among what packages share, such as
    /// `share/applications/firefox.desktop`; the system doesn't build without one, and says
    /// `why`, such as "`mime.defaults` opens `text/html` with `firefox.desktop`".
    fn needs<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] path: &str,
        #[starlark(require = named)] why: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        if path.starts_with('/') || path.split('/').any(|part| part.is_empty() || part == "..") {
            let message = format!(
                "needs `{path}`: a path among what packages share, such as \
                 `share/applications/firefox.desktop`"
            );
            return Err(rendering.invalid(at, message));
        }
        rendering
            .output
            .borrow_mut()
            .needs
            .entry(path.to_owned())
            .or_default()
            .insert(why.to_owned());
        Ok(NoneType)
    }

    /// Puts a copy of `source` in `/run/wrath/wrappers/bin/<name>` with its own owner and mode,
    /// such as setuid root, for programs that run with more privilege than their caller.
    fn wrapper<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named)] source: &str,
        #[starlark(require = named)] owner: Option<&str>,
        #[starlark(require = named)] group: Option<&str>,
        #[starlark(require = named)] mode: Option<i32>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        if name.contains('/') || !source.starts_with('/') {
            return Err(rendering.invalid(
                at,
                format!("wrapper `{name}`: a name has no `/`, and the source is an absolute path"),
            ));
        }
        let wrapper = Wrapper {
            source: source.to_owned(),
            owner: owner.unwrap_or("root").to_owned(),
            group: group.unwrap_or("root").to_owned(),
            mode: mode.map_or(0o4755, |mode| mode as u32),
        };
        let mut output = rendering.output.borrow_mut();
        if output.wrappers.insert(name.to_owned(), wrapper).is_some() {
            return Err(rendering.invalid(at, format!("wrapper `{name}` is made twice")));
        }
        Ok(NoneType)
    }

    /// Makes `name` a package built from `package`, by default the one called `name`, with other
    /// values for its build's `options` and the `patches` applied, paths in the configuration.
    fn build<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = NoneOr::None)] package: NoneOr<&str>,
        #[starlark(require = named)] options: Option<StarValue<'v>>,
        #[starlark(require = named)] patches: Option<StarValue<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let options = match options.map(convert::from_starlark).transpose() {
            Ok(None) => std::collections::BTreeMap::new(),
            Ok(Some(Value::Table(options))) => options,
            Ok(Some(_)) => {
                let message = format!("build `{name}`: options must be a dictionary");
                return Err(rendering.invalid(at, message));
            }
            Err(e) => return Err(rendering.invalid(at, format!("build `{name}`: {e}"))),
        };
        let patches = patches.map(strings).transpose()?.unwrap_or_default();
        let build = Build {
            package: package.into_option().unwrap_or(name).to_owned(),
            options,
            patches,
        };
        let replaced = rendering
            .output
            .borrow_mut()
            .builds
            .insert(name.to_owned(), build);
        if replaced.is_some() {
            return Err(rendering.invalid(at, format!("build `{name}` is declared twice")));
        }
        Ok(NoneType)
    }

    /// Adds a command to `wrath`, such as `ctx.command("unlock enroll", ...)`, which runs `run`, a
    /// script beside the module, such as `unlock/enroll.sh`, with a `PATH` of only the packages
    /// it `uses`. `input`, values the module read, is in the JSON file `WRATH_INPUT` names. `root`
    /// says it needs root; `operation` that through the agent it outlives the call, as a switch
    /// does. `doc` is the line `wrath --help` shows.
    #[allow(clippy::too_many_arguments)]
    fn command<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named)] run: &str,
        #[starlark(require = named)] doc: &str,
        #[starlark(require = named)] uses: UnpackList<String>,
        #[starlark(require = named, default = NoneOr::None)] input: NoneOr<StarValue<'v>>,
        #[starlark(require = named, default = false)] root: bool,
        #[starlark(require = named, default = false)] operation: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let invalid =
            |message: String| rendering.invalid(at, format!("command `{name}`: {message}"));
        if !command_name(name) {
            return Err(invalid(
                "a name is one to three words of lowercase letters, digits and `-`".into(),
            ));
        }
        let command = Command {
            doc: doc.to_owned(),
            text: script(rendering, run).map_err(invalid)?,
            uses: uses.items.into_iter().collect(),
            input: script_input(input).map_err(invalid)?,
            root,
            operation,
            at,
        };
        let mut output = rendering.output.borrow_mut();
        if output.commands.insert(name.to_owned(), command).is_some() {
            return Err(invalid("the module adds it twice".into()));
        }
        Ok(NoneType)
    }

    /// Has commands the module adds run around a switch that stops or restarts one of `units`, and
    /// before a reboot wrath does itself. `before` says whether to go on by how it exits: 0 goes
    /// on, 75 waits and is asked again, and anything else stops the switch before it changes
    /// anything. Why is what it prints. `after` runs once the switch is done; after a reboot
    /// that's for a unit of the module's own. A module has one guard.
    fn guard<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] units: UnpackList<String>,
        #[starlark(require = named)] before: &str,
        #[starlark(require = named)] after: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let guard = Guard {
            units: units.items.into_iter().collect(),
            before: before.to_owned(),
            after: after.map(str::to_owned),
            at,
        };
        if rendering.output.borrow_mut().guard.replace(guard).is_some() {
            return Err(rendering.invalid(at, "the module has a guard already"));
        }
        Ok(NoneType)
    }

    /// Says how `secrets`, such as `["restic-password"]`, are made when nobody has to pick them.
    /// `wrath secret generate` runs `run`, a script beside the module, with a `PATH` of only the
    /// packages it `uses` and `input` in the JSON file `WRATH_INPUT` names. It writes a file named
    /// after each secret where it's started, which are encrypted into the configuration.
    fn generate<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] secrets: UnpackList<String>,
        #[starlark(require = named)] run: &str,
        #[starlark(require = named)] uses: UnpackList<String>,
        #[starlark(require = named, default = NoneOr::None)] input: NoneOr<StarValue<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, at) = rendering(eval)?;
        let invalid = |message: String| {
            let made = secrets.items.join("`, `");
            rendering.invalid(at, format!("making `{made}`: {message}"))
        };
        let generator = Generator {
            text: script(rendering, run).map_err(invalid)?,
            input: script_input(input).map_err(invalid)?,
            secrets: secrets.items.iter().cloned().collect(),
            uses: uses.items.into_iter().collect(),
        };
        rendering.output.borrow_mut().generators.push(generator);
        Ok(NoneType)
    }

    /// Adds a package to the system, or with `user`, to that user's packages. `stable#git` is
    /// `git` from the source `stable`.
    fn package<'v>(
        #[starlark(this)] _this: StarValue<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named)] user: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let (rendering, _) = rendering(eval)?;
        let mut output = rendering.output.borrow_mut();
        let packages = match user {
            Some(user) => &mut output.homes.entry(user.to_owned()).or_default().packages,
            None => &mut output.packages,
        };
        packages.insert(name.to_owned());
        Ok(NoneType)
    }
}

/// Whether `name` is one to three words of lowercase letters, digits and `-`, each starting with
/// a letter.
fn command_name(name: &str) -> bool {
    let words: Vec<&str> = name.split(' ').collect();
    words.len() <= 3
        && words.iter().all(|word| {
            word.starts_with(|c: char| c.is_ascii_lowercase())
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

fn has_runtime(value: &Value) -> bool {
    match value {
        Value::Runtime(_) => true,
        Value::List(items) => items.iter().any(has_runtime),
        Value::Table(fields) => fields.values().any(has_runtime),
        _ => false,
    }
}

impl Module for StarlarkModule {
    fn name(&self) -> &str {
        &self.declared.name
    }

    fn options(&self) -> Vec<(OptionPath, OptionSpec)> {
        self.declared.options.clone()
    }

    fn writes(&self) -> Vec<OptionPath> {
        let mut writes: Vec<OptionPath> = self
            .reached
            .iter()
            .flat_map(|accesses| accesses.writes.iter().map(|access| access.path.clone()))
            .collect();
        writes.sort();
        writes.dedup();
        writes
    }

    fn option_uses(&self) -> OptionUses {
        let sites = |accesses: &[analysis::Access]| -> Vec<OptionUse> {
            accesses
                .iter()
                .map(|access| OptionUse {
                    path: access.path.clone(),
                    at: self.locate.span(&access.at),
                })
                .collect()
        };
        OptionUses {
            reads: self.reached.iter().flat_map(|a| sites(&a.reads)).collect(),
            writes: self.reached.iter().flat_map(|a| sites(&a.writes)).collect(),
            fields: self.reached.iter().flat_map(|a| sites(&a.fields)).collect(),
        }
    }

    fn configurations(&self) -> &[ConfigKind] {
        &self.declared.configurations
    }

    fn render(&self, config: &mut dyn ConfigReader) -> Result<Output, RenderError> {
        if let Some(switch) = &self.declared.switch {
            match config.read(switch, None) {
                Ok(Some(Value::Bool(false))) => return Ok(Output::default()),
                Ok(_) => {}
                Err(ReadError::Failed) => return Err(RenderError::Failed),
                Err(ReadError::Invalid(message)) => {
                    return Err(RenderError::Error(Diagnostic::error(message)));
                }
            }
        }
        let rendering = Rendering {
            config: RefCell::new(config),
            output: RefCell::new(Output::default()),
            stop: RefCell::new(None),
            locate: &self.locate,
            root: &self.root,
        };
        let ast = parse(&self.locate.path, &self.source);
        let result = StarModule::with_temp_heap(|module| {
            let loader = loader(&self.libraries);
            let file_loader = ReturnFileLoader { modules: &loader };
            let mut eval = Evaluator::new(&module);
            eval.enable_static_typechecking(true);
            eval.extra = Some(&rendering);
            eval.set_loader(&file_loader);
            set_time_limit(&mut eval);
            eval.eval_module(ast?, &self.globals)?;
            let render = module.get(RENDER).ok_or_else(|| {
                starlark::Error::new_other(anyhow::anyhow!(
                    "the module no longer calls `module(...)`"
                ))
            })?;
            let ctx = module.heap().alloc(Ctx);
            eval.eval_function(render, &[ctx], &[]).map(|_| ())
        });
        let Rendering { output, stop, .. } = rendering;
        match (stop.into_inner(), result) {
            (Some(Stop::Failed), _) => Err(RenderError::Failed),
            (Some(Stop::Error(diagnostic)), _) => Err(RenderError::Error(diagnostic)),
            (None, Err(e)) => Err(RenderError::Error(self.locate.diagnostic(&e))),
            (None, Ok(())) => Ok(output.into_inner()),
        }
    }
}

#[cfg(test)]
mod tests;
