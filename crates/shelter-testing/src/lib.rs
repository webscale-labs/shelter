//! What the tests of the workspace share.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use tempfile::TempDir;

const MEMORY: &str = "/dev/shm";
/// Below this, the tests of a whole run might not fit.
const NEEDED: u64 = 4 << 30;

/// A temporary directory in memory if there is room, and else on the disk. A test syncs hundreds of
/// files, so tests that run at once would mostly wait for the disk.
///
/// # Panics
///
/// If the directory can't be made.
#[must_use]
pub fn temp_dir() -> TempDir {
    static IN_MEMORY: LazyLock<bool> = LazyLock::new(|| free(Path::new(MEMORY)) >= NEEDED);
    if *IN_MEMORY {
        tempfile::tempdir_in(MEMORY)
    } else {
        tempfile::tempdir()
    }
    .expect("a temporary directory")
}

/// # Panics
///
/// If `text` is without `part`.
#[track_caller]
pub fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "no {part:?} in: {text}");
}

/// The processor time that this thread took so far. A limit on it holds also while other tests have
/// the machine.
///
/// # Panics
///
/// If the system has no such clock.
#[cfg(unix)]
#[must_use]
pub fn thread_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid `timespec` for the time of the call.
    let done = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) };
    assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[cfg(target_os = "linux")]
fn free(dir: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).expect("a path without NUL");
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `dir` ends with NUL, and `stats` is only read once the call has filled it in.
    let stats = unsafe {
        if libc::statvfs(dir.as_ptr(), stats.as_mut_ptr()) != 0 {
            return 0;
        }
        stats.assume_init()
    };
    stats.f_bavail * stats.f_frsize
}

#[cfg(not(target_os = "linux"))]
fn free(_: &Path) -> u64 {
    0
}
