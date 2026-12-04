//! Helpers shared by the unit tests.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A path in the temp directory that no other call returns, not created.
/// Unique within the test process (a counter) and across processes (the
/// pid), so tests running in parallel never share a file.
pub fn temp_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("rust-less-test-{}-{n}", std::process::id()))
}

/// Writes `contents` to a new `temp_path` and returns the path.
pub fn temp_file(contents: impl AsRef<[u8]>) -> PathBuf {
    let path = temp_path();
    std::fs::write(&path, contents).unwrap();
    path
}
