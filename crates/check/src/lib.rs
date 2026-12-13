//! Acceptance scenarios and the progress scoreboard.
//!
//! Milestones are defined by executable scenarios that start out failing. `wrath dev test
//! acceptance` loads them, runs what can be run and prints how many pass; `wrath dev test` on
//! one file runs that scenario.

#![allow(
    clippy::disallowed_methods,
    reason = "a test run loses nothing to a power cut"
)]

mod runner;
mod scenario;
mod scoreboard;
mod served;
mod vm;

pub use runner::{Failure, Outcome, RunContext, run};
pub use scenario::{
    CommandSpec, LoadError, ManualSpec, Milestone, Runner, SIGNOFF_DIR, Scenario, Suite,
    parse_scenario,
};
pub use scoreboard::{render, render_list};
pub use vm::{Expect, Firmware, Reproduction, Step, VmSpec, WaitFor};
