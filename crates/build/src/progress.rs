//! How builds show their progress on stderr: a line as each starts, a status line kept up to date
//! on a terminal, or everything each build prints with `--verbose`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A line as each build starts, for logs and pipes.
    Lines,
    /// A line per build that shows its time and latest output while it runs.
    Live,
    /// Everything each build prints, as it prints it.
    Verbose,
}

static MODE: OnceLock<Mode> = OnceLock::new();

/// How many builds are running at once now. A status line kept up to date is one build's, so
/// with more than one, builds show a line each as they start.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Sets how builds show progress, once, before the first build.
pub fn set(mode: Mode) {
    let _ = MODE.set(mode);
}

/// How builds are shown: as the command line chose, or a line each while several run.
pub fn mode() -> Mode {
    with_running(picked(), RUNNING.load(Ordering::Relaxed))
}

/// How `running` builds are shown when the command line chose `picked`.
fn with_running(picked: Mode, running: usize) -> Mode {
    match picked {
        Mode::Live if running > 1 => Mode::Lines,
        mode => mode,
    }
}

/// How this command shows progress, as the command line chose, however many builds run. What
/// goes on besides builds, such as fetching, has the status line whenever there can be one.
pub(crate) fn picked() -> Mode {
    MODE.get().copied().unwrap_or(Mode::Lines)
}

/// Whether a status line is on the terminal now, which anything printed clears first.
static SHOWN: AtomicBool = AtomicBool::new(false);

/// Shows `line` as the status line on a terminal, in place of the one before.
pub(crate) fn show(line: &str) {
    if picked() == Mode::Live {
        eprint!("\r\x1b[2K{line}");
        SHOWN.store(true, Ordering::Relaxed);
    }
}

/// Says `what` is going on, such as `unpack  the seed`: in the status line on a terminal, and as a
/// line of its own otherwise.
pub(crate) fn step(what: &str) {
    match picked() {
        Mode::Live => show(&format!("  {what}")),
        Mode::Lines | Mode::Verbose => eprintln!("  {what}"),
    }
}

/// Clears the status line, if one is shown, so what's printed next starts a line of its own.
pub fn clear() {
    if SHOWN.swap(false, Ordering::Relaxed) {
        eprint!("\r\x1b[2K");
    }
}

/// How many packages a plan has worked out, of how many, while it works them out.
static PLANNED: AtomicUsize = AtomicUsize::new(0);
static PLANNING: AtomicUsize = AtomicUsize::new(0);

/// Starts a plan of `total` packages, which shows how far it is.
pub(crate) fn planning(total: usize) {
    PLANNED.store(0, Ordering::Relaxed);
    PLANNING.store(total, Ordering::Relaxed);
}

/// Counts one more package worked out, and says so, or ends the plan once all are.
pub(crate) fn planned_one() {
    let done = PLANNED.fetch_add(1, Ordering::Relaxed) + 1;
    let total = PLANNING.load(Ordering::Relaxed);
    if done >= total {
        PLANNING.store(0, Ordering::Relaxed);
        clear();
    } else {
        show(&format!("  planning  {done} of {total}"));
    }
}

/// How far a plan is, as `120 of 640`, while one is worked out.
pub(crate) fn plan_shown() -> Option<String> {
    let total = PLANNING.load(Ordering::Relaxed);
    (total > 0).then(|| format!("{} of {total}", PLANNED.load(Ordering::Relaxed)))
}

/// Counts a build as running until what this returns is dropped.
pub(crate) fn running() -> Running {
    RUNNING.fetch_add(1, Ordering::Relaxed);
    Running
}

pub(crate) struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What's being fetched, as the status line says it, and the bytes fetched so far by this
/// command, which the line adds as they arrive.
static FETCHING: Mutex<String> = Mutex::new(String::new());
static RECEIVED: AtomicU64 = AtomicU64::new(0);

/// How many bytes arrive between updates of the status line.
const RECEIVED_STEP: u64 = 256 * 1024;

/// Shows that `name` is being fetched, the `count`th path this command fetches.
pub(crate) fn fetching(name: &str, count: usize) {
    *FETCHING.lock().expect("what's fetched is writable") =
        format!("  fetch  {name}  ({count} so far, ");
    show_fetching();
}

/// Shows that the seed is being fetched, which comes before anything else a build needs.
pub(crate) fn fetching_seed() {
    if picked() == Mode::Live {
        RECEIVED.store(0, Ordering::Relaxed);
        *FETCHING.lock().expect("what's fetched is writable") = "  fetch  the seed  (".to_owned();
        show_fetching();
    } else {
        step("fetch  the seed");
    }
}

/// Counts `bytes` more of what's being fetched, which the status line shows every so often.
pub(crate) fn received(bytes: u64) {
    let before = RECEIVED.fetch_add(bytes, Ordering::Relaxed);
    if before / RECEIVED_STEP != (before + bytes) / RECEIVED_STEP {
        show_fetching();
    }
}

/// Counts one path as here. While several builds run, nothing else replaces its line, which would
/// then say it's still being fetched.
pub(crate) fn fetched_one() {
    if mode() != Mode::Live {
        clear();
    }
}

/// How often the status line of a source being fetched is drawn again.
const SOURCE_STEP: Duration = Duration::from_millis(500);

/// Runs `fetch`, where another program fetches the source `name`, and shows meanwhile how long
/// it's been and how much of `file` is there.
pub(crate) fn fetching_source<T>(name: &str, file: Option<&Path>, fetch: impl FnOnce() -> T) -> T {
    if picked() != Mode::Live {
        return fetch();
    }
    let (done, waiting) = mpsc::channel::<()>();
    let result = std::thread::scope(|scope| {
        scope.spawn(move || {
            let (start, width) = (Instant::now(), width());
            while waiting.recv_timeout(SOURCE_STEP) == Err(mpsc::RecvTimeoutError::Timeout) {
                let received = file
                    .and_then(|file| file.metadata().ok())
                    .map_or_else(String::new, |meta| size(meta.len()));
                show(&status("fetch", name, start.elapsed(), &received, width));
            }
        });
        let result = fetch();
        drop(done);
        result
    });
    clear();
    result
}

/// Ends what [`fetching`] shows.
pub(crate) fn fetched() {
    FETCHING.lock().expect("what's fetched is writable").clear();
    RECEIVED.store(0, Ordering::Relaxed);
    clear();
}

fn show_fetching() {
    let line = FETCHING.lock().expect("what's fetched is readable");
    if !line.is_empty() {
        let received = size(RECEIVED.load(Ordering::Relaxed));
        show(&format!("{line}{received})"));
    }
}

/// `bytes` as people read sizes, such as `40 MB` or `1.2 GB`.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// Whether `--verbose` was given.
pub fn verbose() -> bool {
    mode() == Mode::Verbose
}

/// The mode for `--verbose` and for whether stderr is a terminal.
pub fn chosen(verbose: bool, terminal: bool) -> Mode {
    match (verbose, terminal) {
        (true, _) => Mode::Verbose,
        (false, true) => Mode::Live,
        (false, false) => Mode::Lines,
    }
}

/// `elapsed` as people read a build's time: `42s`, `3m 05s`, `1h 02m`.
pub(crate) fn clock(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// The status line of a running build, cut to `width` columns.
pub(crate) fn status(
    verb: &str,
    name: &str,
    elapsed: Duration,
    last: &str,
    width: usize,
) -> String {
    let head = format!("  {verb}  {name}  {}", clock(elapsed));
    let room = width.saturating_sub(head.chars().count() + 3);
    let tail: String = last.chars().take(room).collect();
    if tail.is_empty() {
        head.chars().take(width.saturating_sub(1)).collect()
    } else {
        format!("{head}  {tail}")
    }
}

/// The last whole line a build printed, without colors or other control characters.
#[derive(Debug, Default)]
pub(crate) struct Tail {
    partial: Vec<u8>,
    line: String,
}

impl Tail {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' || byte == b'\r' {
                let text = plain(&self.partial);
                if !text.is_empty() {
                    self.line = text;
                }
                self.partial.clear();
            } else {
                self.partial.push(byte);
            }
        }
    }

    pub(crate) fn line(&self) -> &str {
        &self.line
    }
}

/// `bytes` as text without terminal escape sequences or control characters, trimmed.
fn plain(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            // An escape sequence such as `ESC[1;31m` ends at its first letter.
            '\u{1b}' => {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_owned()
}

/// How wide the terminal on stderr is, or 80 columns.
pub(crate) fn width() -> usize {
    rustix::termios::tcgetwinsize(std::io::stderr())
        .ok()
        .map(|size| usize::from(size.ws_col))
        .filter(|&columns| columns > 0)
        .unwrap_or(80)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_people_say_them() {
        assert_eq!(size(999), "999 B");
        assert_eq!(size(1_250_000), "1.2 MB");
        assert_eq!(size(3_400_000_000), "3.4 GB");
    }

    #[test]
    fn verbose_wins_and_a_terminal_gets_a_live_line() {
        assert_eq!(chosen(true, true), Mode::Verbose);
        assert_eq!(chosen(true, false), Mode::Verbose);
        assert_eq!(chosen(false, true), Mode::Live);
        assert_eq!(chosen(false, false), Mode::Lines);
    }

    #[test]
    fn several_builds_have_a_line_each_and_one_the_status_line() {
        assert_eq!(with_running(Mode::Live, 0), Mode::Live);
        assert_eq!(with_running(Mode::Live, 1), Mode::Live);
        assert_eq!(with_running(Mode::Live, 2), Mode::Lines);
        assert_eq!(with_running(Mode::Verbose, 2), Mode::Verbose);
    }

    #[test]
    fn times_read_in_the_largest_units_that_matter() {
        let s = Duration::from_secs;
        assert_eq!(clock(s(0)), "0s");
        assert_eq!(clock(s(59)), "59s");
        assert_eq!(clock(s(185)), "3m 05s");
        assert_eq!(clock(s(3720)), "1h 02m");
    }

    #[test]
    fn the_status_line_shows_the_latest_output_cut_to_the_width() {
        let line = status(
            "build",
            "foot",
            Duration::from_secs(65),
            "[12/80] cc vt.c",
            80,
        );
        assert_eq!(line, "  build  foot  1m 05s  [12/80] cc vt.c");
        let narrow = status(
            "build",
            "foot",
            Duration::from_secs(5),
            "[12/80] cc vt.c",
            25,
        );
        assert_eq!(narrow, "  build  foot  5s  [12/8");
        assert!(narrow.chars().count() < 25);
        assert_eq!(
            status("build", "foot", Duration::ZERO, "", 80),
            "  build  foot  0s"
        );
    }

    #[test]
    fn the_tail_keeps_the_last_whole_line_without_colors() {
        let mut tail = Tail::default();
        tail.push(b"checking for cc... yes\n\x1b[1;32m[3/9] Compiling\x1b[0m vt.c\r\n[4/");
        assert_eq!(tail.line(), "[3/9] Compiling vt.c");
        tail.push(b"9] Linking foot\n\n   \n");
        assert_eq!(tail.line(), "[4/9] Linking foot");
    }
}
