//! Evaluates TOML configuration against module schemas.
//!
//! Configuration files are loaded from a [`ConfigFs`], checked against a [`Schema`] and merged
//! into one value per option. String values can reference other options and machine facts with
//! `${path}`. Every value keeps the file and line that set it, for error messages and `why`.

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests lose no power")
)]

mod caches;
mod cycles;
mod diag;
mod eval;
pub mod formats;
mod fs;
mod ids;
mod load;
mod machines;
mod module;
mod ordered;
mod path;
mod platform;
mod profile;
mod project_modules;
mod requires;
mod schema;
mod source;
mod suggest;
mod template;
mod value;
mod walk;
mod why;
mod writers;

pub use caches::{DeclaredCache, PUBLIC as PUBLIC_CACHE, explain as explain_caches};
pub use diag::{Diagnostic, Label, render};
pub use eval::{
    Contribution, EvalError, Evaluation, Input, MACHINE_KEYS, MACHINE_VALUES, MachineSecret,
    Rendered, Resolved, SECURE_BOOT_KEYS, Use, evaluate,
};
pub use fs::{ConfigFs, DirFs, MemFs};
pub use ids::{Ids, LOCK_FILE};
pub use load::{ConfigKind, DeclaredSource, GRAPES_URL, HARDWARE, kind_of, roles, starting_file};
pub use machines::{Machine, TPM, UUID, is_digest};
pub use module::{
    Build, Command, ConfigReader, File, Generator, Guard, HOME_SECRETS_DIR, Home, Module, ModuleId,
    OptionUse, OptionUses, Output, Overridden, READ_AT_START, RELOAD_SIGNALS, ReadError, Reload,
    RenderError, SECRETS_DIR, Secret, Section, Setting, Template, Unit, UnitAction, WRAPPERS_DIR,
    WRATH_SOURCE, Wrapper, home_path, package_source,
};
pub use path::OptionPath;
pub use platform::{Platform, declared_caches, declared_source, declared_sources, platform};
pub use profile::{Hardware, profile_matches};
pub use project_modules::{ModuleSet, project_modules};
pub use requires::{Check, FACTS, Kind, Requirement};
pub use schema::{EVERY, ListMerge, OptionSpec, Record, Schema, Type};
pub use source::{FileId, Position, Sources, Span};
pub use suggest::closest;
pub use template::Part;
pub use value::{RuntimePart, Value};
pub use walk::{Action, Definition, Level, Raw, Site};
pub use why::{describe_outputs, explain, explain_output, origin, outputs_of};

#[cfg(test)]
mod tests;
