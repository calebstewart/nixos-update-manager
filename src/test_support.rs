//! Helpers for the tests that run an executable they wrote themselves.
//!
//! libtest runs tests as threads of one process, and other tests are forking
//! children all the time. A script written with `std::fs::write` is open for
//! writing in *this* process, and a fork on any other thread inherits that
//! descriptor until the child execs (`O_CLOEXEC` closes it only at exec). If
//! the script is exec'd inside that window, `execve` fails with `ETXTBSY`,
//! "Text file busy" (issue #24). So the file is written by a short-lived
//! `/bin/sh` child instead, and this process never holds it open for writing.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// The environment is process-global, and the stand-ins are chosen through
/// it (`NIXOS_UPDATE_NIX` and the seams next to `apply_helper` in
/// `updater/mod.rs`). Every test that sets one of those variables holds this
/// for as long as they are set, so no two of them see each other's fakes. A
/// test that panicked while holding it poisoned nothing worth refusing over.
pub fn env_lock() -> MutexGuard<'static, ()> {
    static ENV: Mutex<()> = Mutex::new(());
    ENV.lock().unwrap_or_else(|e| e.into_inner())
}

/// A scratch directory under the temp dir, unique to this test process, so
/// two `cargo test` runs on one machine do not rewrite each other's scripts.
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("nixos-update-manager-tests-{}", std::process::id()))
        .join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write `contents` to `path` byte for byte and make it executable, without
/// this process ever holding a writable descriptor to it.
pub fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;

    // `printf '%s'`, not `echo` or `printf "$2"`: the contents are passed
    // through untouched, backslashes and `%` included.
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s' \"$2\" > \"$1\"")
        .arg("sh")
        .arg(path)
        .arg(contents)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
    // chmod is a path syscall: no descriptor is opened here.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// Guards the bug itself (and the wrong fix of an in-process write): with
    /// other threads forking all the time, a freshly written script must
    /// never be busy when it is exec'd straight away.
    #[test]
    fn a_script_written_while_other_threads_fork_is_never_busy() {
        let stop = Arc::new(AtomicBool::new(false));
        let forkers: Vec<_> = (0..8)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = std::process::Command::new("/bin/sh")
                            .arg("-c")
                            .arg(":")
                            .status();
                    }
                })
            })
            .collect();

        let dir = scratch_dir("etxtbsy");
        let script = dir.join("probe.sh");
        let mut busy = 0;
        for _ in 0..500 {
            write_executable(&script, "#!/bin/sh\n:\n");
            match std::process::Command::new(&script).status() {
                Ok(status) => assert!(status.success()),
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => busy += 1,
                Err(e) => panic!("unexpected error running the probe: {e}"),
            }
        }

        stop.store(true, Ordering::Relaxed);
        for t in forkers {
            t.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(busy, 0, "exec of a just-written script hit ETXTBSY");
    }

    /// Guards against a writer that interprets the contents (`echo`,
    /// `printf "$2"`, a heredoc): backslashes and `%` must survive.
    #[test]
    fn writes_the_contents_byte_for_byte() {
        use std::os::unix::fs::PermissionsExt;

        let contents = "#!/bin/sh\nprintf '%s\\n' 'a\\b %d \"q\"'\n\n";
        let path = scratch_dir("verbatim").join("verbatim.sh");
        write_executable(&path, contents);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(std::process::Command::new(&path)
            .status()
            .unwrap()
            .success());
    }
}
