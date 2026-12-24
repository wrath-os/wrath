//! What a machine has room to build at once, by its cores and its memory.

use std::fs;
use std::path::Path;

/// The memory one job of a build is counted as taking. A compiler of C++ or Rust takes about
/// this much at worst.
const JOB: u64 = 2 << 30;

/// The jobs a build has when a machine is full of builds.
const SHARE: usize = 8;

/// What a machine has room for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Room {
    /// How many builds run at once.
    builds: usize,
    cores: usize,
    /// How many jobs there's memory for, over all builds.
    jobs: usize,
}

impl Room {
    /// What this machine has room for now, with up to `WRATH_BUILDS` builds at once when it's set.
    pub fn here() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let builds = std::env::var("WRATH_BUILDS").ok();
        Self::new(cores, memory(), builds.and_then(|text| text.parse().ok()))
    }

    pub fn new(cores: usize, memory: u64, builds: Option<usize>) -> Self {
        let jobs = usize::try_from(memory / JOB).unwrap_or(usize::MAX).max(1);
        let builds = builds.unwrap_or(cores.min(jobs) / SHARE).max(1);
        Self {
            builds,
            cores,
            jobs,
        }
    }

    /// How many jobs a build starting now runs, with `taken` the jobs of each build that's running
    /// and `ready` builds that could start, itself among them. `None` when it should wait: as many
    /// run as may, or the memory is spoken for. A build keeps its jobs until it's done, so one
    /// starting alone gets every core, and those joining it a full house's share.
    pub fn jobs(&self, taken: &[usize], ready: usize) -> Option<usize> {
        let left = self.builds.checked_sub(taken.len()).filter(|&n| n > 0)?;
        let used: usize = taken.iter().sum();
        let cores = self.cores.min(self.jobs);
        let least = (cores / self.builds).max(1);
        let free = self.jobs.saturating_sub(used);
        if !taken.is_empty() && free < least {
            return None;
        }
        let share = cores.saturating_sub(used) / ready.clamp(1, left);
        // Room in memory is kept for one more to join, which it would otherwise wait for.
        let kept = if left > 1 { least } else { 0 };
        let most = free.saturating_sub(kept).max(least);
        Some(share.clamp(least, most))
    }
}

/// The memory builds can use, in bytes: what's available, or what this process may have at most
/// when that's less, as in a container. No limit when neither can be read.
fn memory() -> u64 {
    let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
    let available = available(&read("/proc/meminfo"));
    let limit = limit(Path::new("/sys/fs/cgroup"), &read("/proc/self/cgroup"));
    available.into_iter().chain(limit).min().unwrap_or(u64::MAX)
}

/// The memory available, as `/proc/meminfo` says it.
fn available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kilobytes: u64 = line.trim().strip_suffix(" kB")?.parse().ok()?;
    Some(kilobytes * 1024)
}

/// The lowest memory limit on the control group `cgroup` names, as `/proc/self/cgroup` does, or
/// on one it's in.
fn limit(root: &Path, cgroup: &str) -> Option<u64> {
    let group = cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
    root.join(group)
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .filter_map(|dir| fs::read_to_string(dir.join("memory.max")).ok())
        .filter_map(|text| text.trim().parse().ok())
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// The jobs of builds starting one after another, with `ready` that could start at first and
    /// always more to come, until one has to wait.
    fn started(room: Room, mut ready: usize) -> Vec<usize> {
        let mut taken = Vec::new();
        while let Some(jobs) = room.jobs(&taken, ready) {
            taken.push(jobs);
            ready = ready.saturating_sub(1).max(1);
        }
        taken
    }

    #[test]
    fn builds_share_the_cores_and_never_more_jobs_than_there_is_memory_for() {
        for (cores, memory, alone, together) in [
            // Memory for all: one alone has every core.
            (32, 124, vec![32, 8, 8, 8], vec![8, 8, 8, 8]),
            (32, 64, vec![24, 8], vec![8, 8, 8, 8]),
            // A machine with many cores and little memory.
            (32, 24, vec![12], vec![12]),
            (64, 48, vec![16, 8], vec![8, 8, 8]),
            (8, 24, vec![8], vec![8]),
            (4, 4, vec![2], vec![2]),
            (1, 1, vec![1], vec![1]),
        ] {
            let room = Room::new(cores, memory * GIB, None);
            assert_eq!(started(room, 1), alone, "{cores} cores, {memory} GiB");
            assert_eq!(started(room, 9), together, "{cores} cores, {memory} GiB");
        }
    }

    #[test]
    fn as_many_builds_as_asked_for_run_when_there_is_memory() {
        let room = |memory| Room::new(8, memory * GIB, Some(4));
        assert_eq!(started(room(64), 9), [2, 2, 2, 2]);
        assert_eq!(started(room(2), 9), [1]);
        assert_eq!(started(Room::new(32, 124 * GIB, Some(1)), 9), [32]);
    }

    #[test]
    fn the_memory_available_is_read() {
        let meminfo = "MemTotal:       131000000 kB\nMemAvailable:       2048 kB\n";
        assert_eq!(available(meminfo), Some(2 << 20));
        assert_eq!(available("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn the_lowest_limit_on_the_way_up_counts() {
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("ci/step");
        fs::create_dir_all(&inner).unwrap();
        assert_eq!(limit(root.path(), "0::/ci/step\n"), None);
        fs::write(inner.join("memory.max"), "max\n").unwrap();
        fs::write(root.path().join("ci/memory.max"), "4096\n").unwrap();
        assert_eq!(limit(root.path(), "0::/ci/step\n"), Some(4096));
        fs::write(inner.join("memory.max"), "1024\n").unwrap();
        assert_eq!(limit(root.path(), "0::/ci/step\n"), Some(1024));
        assert_eq!(limit(root.path(), ""), None);
    }
}
