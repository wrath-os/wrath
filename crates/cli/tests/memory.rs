//! How much memory evaluation takes. Alone in its file, since what's measured is the most any
//! program this process ran took.

use std::path::{Path, PathBuf};
use std::process::Command;

use nix::sys::resource::{UsageWho, getrusage};

/// About twice what a debug build takes, in KiB. When something needs more than this, look for
/// what it holds on to before raising it.
const MOST: i64 = 128 << 10;

/// Going over a whole configuration, and over every recipe.
#[test]
fn evaluation_stays_small() {
    let grapes = std::env::var_os("WRATH_GRAPES").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../grapes"),
        PathBuf::from,
    );
    for args in [["check", "--locked"], ["search", "zlib"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_wrath"))
            .args(["--offline", "-C", "fixtures/configs/basic"])
            .args(args)
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .env("WRATH_GRAPES", &grapes)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{said}");
        let taken = getrusage(UsageWho::RUSAGE_CHILDREN).unwrap().max_rss();
        assert!(taken > 0 && taken < MOST, "{args:?} took {taken} KiB");
    }
}
