//! Running one step of a build in its sandbox and showing it: what it prints goes to its log and,
//! as the progress mode says, the terminal, and a step that takes too long or goes quiet for too
//! long is stopped. None of this is in a build's key, so none of it may change what a step sees:
//! the command it runs comes whole from [`crate::sandbox::command`].

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::progress::{self, Mode, Tail};
use crate::sandbox::{self, Step};
use crate::store::{Lab, with_path};
use crate::whole;

/// How long a step may take, when there's a limit at all, and how long it may go without
/// printing anything, which is how a step that hangs is told from one that takes a while.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub total: Option<Duration>,
    pub silence: Duration,
}

impl Limits {
    /// No limit on time, and an hour without output.
    pub const DEFAULT: Self = Self {
        total: None,
        silence: Duration::from_secs(60 * 60),
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Passed,
    Failed,
    Timeout,
    Silent,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub name: String,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub milliseconds: u128,
}

/// Where what a step prints goes: its log, the time it last printed, and its last line.
#[derive(Clone)]
struct Output {
    log: Arc<Mutex<File>>,
    last: Arc<Mutex<Instant>>,
    tail: Arc<Mutex<Tail>>,
    /// Whether it's also copied to stderr, as `--verbose` asks.
    echo: bool,
}

/// Copies `from` to the log, noting the time of everything read and its last line.
fn pump(mut from: impl Read + Send + 'static, output: Output) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(count) = from.read(&mut buffer) {
            if count == 0 {
                break;
            }
            let read = &buffer[..count];
            *output.last.lock().unwrap() = Instant::now();
            output.tail.lock().unwrap().push(read);
            let _ = output.log.lock().unwrap().write_all(read);
            if output.echo {
                let _ = std::io::stderr().lock().write_all(read);
            }
        }
    })
}

/// Runs `step` and writes what happened next to its log, as `<log>.json`.
pub fn run(lab: &Lab, step: &Step) -> Result<Outcome, String> {
    run_shown(lab, step, None)
}

/// Runs `step` as [`run`] does, showing it on stderr by `verbs`, such as `("build", "built")` for
/// while it runs and once it has, the way the progress mode says: a line as it starts, a status
/// line kept up to date, or all it prints.
pub fn run_shown(lab: &Lab, step: &Step, verbs: Option<(&str, &str)>) -> Result<Outcome, String> {
    progress::clear();
    let mode = progress::mode();
    let live = verbs.filter(|_| mode == Mode::Live);
    if let Some((verb, _)) = verbs.filter(|_| mode != Mode::Live) {
        eprintln!("  {verb}  {}", step.name);
    }
    let mut command = sandbox::command(lab, step)?;
    if let Some(parent) = step.log.parent() {
        fs::create_dir_all(parent).map_err(with_path(parent))?;
    }
    let log = whole::draft::create(&step.log).map_err(with_path(&step.log))?;
    let log = Arc::new(Mutex::new(log));

    let start = Instant::now();
    let mut child = command.spawn().map_err(|e| {
        format!(
            "cannot run setarch: {e}; builds run in a sandbox that bubblewrap makes, started \
                 by setarch from util-linux, so both need to be installed"
        )
    })?;
    // When memory runs out, a build goes before anything else the machine does. Where the kernel
    // doesn't take it, it goes by size as everything does.
    let _ = whole::draft::write(format!("/proc/{}/oom_score_adj", child.id()), "800");
    let output = Output {
        log,
        last: Arc::new(Mutex::new(Instant::now())),
        tail: Arc::default(),
        echo: verbs.is_some() && mode == Mode::Verbose,
    };
    let pumps = [
        pump(child.stdout.take().expect("piped"), output.clone()),
        pump(child.stderr.take().expect("piped"), output.clone()),
    ];
    let width = progress::width();
    let mut drawn: Option<Instant> = None;

    let (status, exit_code) = loop {
        if let Some(exit) = child.try_wait().map_err(|e| format!("waiting: {e}"))? {
            let status = if exit.success() {
                Status::Passed
            } else {
                Status::Failed
            };
            break (status, exit.code());
        }
        let stopped = if step
            .limits
            .total
            .is_some_and(|total| start.elapsed() > total)
        {
            Some(Status::Timeout)
        } else if output.last.lock().unwrap().elapsed() > step.limits.silence {
            Some(Status::Silent)
        } else {
            None
        };
        if let Some(status) = stopped {
            // Everything else in the sandbox goes with it, through --die-with-parent.
            let _ = child.kill();
            let _ = child.wait();
            break (status, None);
        }
        // Once others run with it, the status line isn't this build's.
        if let Some((verb, _)) = live
            && progress::mode() == Mode::Live
            && drawn.is_none_or(|at| at.elapsed() >= Duration::from_millis(250))
        {
            let tail = output.tail.lock().unwrap().line().to_owned();
            let line = progress::status(verb, &step.name, start.elapsed(), &tail, width);
            progress::show(&line);
            drawn = Some(Instant::now());
        }
        thread::sleep(Duration::from_millis(50));
    };
    for pump in pumps {
        let _ = pump.join();
    }
    sandbox::reclaim(lab, step)?;
    if let Some((_, done)) = verbs.filter(|_| mode != Mode::Lines) {
        let how = match status {
            Status::Passed => String::new(),
            other => format!("  {other:?}").to_lowercase(),
        };
        let time = progress::clock(start.elapsed());
        progress::clear();
        eprintln!("  {done}  {}  {time}{how}", step.name);
    }

    let outcome = Outcome {
        name: step.name.clone(),
        status,
        exit_code,
        milliseconds: start.elapsed().as_millis(),
    };
    let record = PathBuf::from(format!("{}.json", step.log.display()));
    let json = serde_json::to_string_pretty(&outcome).map_err(|e| e.to_string())?;
    whole::draft::write(&record, json + "\n").map_err(with_path(&record))?;
    Ok(outcome)
}
