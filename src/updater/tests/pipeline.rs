//! The worker's pipeline end to end, against stand-ins (#5).
//!
//! `fake_worker` gives the worker a real scratch checkout; `StandIns` gives
//! it everything else it runs: nix (`NIXOS_UPDATE_NIX`), run0 and the
//! privileged helper, `systemd-run` and the home generation's `activate`,
//! and the running system, system profile and home profile it compares
//! against -- plus, where `fake_worker` points `booted_system`, what the
//! machine booted. Each stand-in is a shell script that appends one line per call
//! to `calls` and is steered by knob files next to it, so a test reads as
//! "set these knobs, drive the worker, assert what the user was shown".

use super::*;

use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::MutexGuard;

/// The lock the stand-in `nix flake update` writes when an update exists.
const UPDATED_LOCK: &str = "updated\n";

/// What a check of the stand-ins finds, and a build of them installs:
/// firefox and eza upgraded, one package added.
const SUMMARY: &str = "2 updated, 1 new, 0 removed";

const ROOTS_SYSTEM_OLD: &str = r#"[{"name":"firefox","version":"154.0"}]"#;
const ROOTS_SYSTEM_NEW: &str = r#"[{"name":"firefox","version":"155.0"}]"#;
const ROOTS_HOME_OLD: &str = r#"[{"name":"eza","version":"0.23.5"}]"#;
const ROOTS_HOME_NEW: &str =
    r#"[{"name":"eza","version":"0.23.6"},{"name":"fresh","version":"1.0"}]"#;
const FLAKE_UPDATE_LOG: &str = "\
warning: updating lock file \"/w/flake.lock\":
\u{2022} Updated input 'nixpkgs':
    'github:NixOS/nixpkgs/801bef6abd86b91e51083066b83fb354a11fc640' (2026-08-20)
  \u{2192} 'github:NixOS/nixpkgs/56c02bcb2a1e1de4dcd0d1d0f7ab0b0e0c9d3f11' (2026-09-04)
";
/// A dev input and one of its own inputs, the way nix prints them when the
/// input's lock moved too.
const DEV_ENTRIES: &str = "\
\u{2022} Updated input 'my-dev':
    'git+file:///home/u/src/my-dev?rev=1111111111111111111111111111111111111111' (2026-12-01)
  \u{2192} 'git+file:///home/u/src/my-dev?rev=2222222222222222222222222222222222222222' (2026-12-02)
\u{2022} Updated input 'my-dev/nixpkgs':
    'github:NixOS/nixpkgs/801bef6abd86b91e51083066b83fb354a11fc640' (2026-08-20)
  \u{2192} 'github:NixOS/nixpkgs/56c02bcb2a1e1de4dcd0d1d0f7ab0b0e0c9d3f11' (2026-09-04)
";
const DRY_RUN_LOG: &str = "\
these 2 paths will be fetched (1.0 MiB download, 2.0 MiB unpacked):
  /nix/store/aaa-firefox-155.0
  /nix/store/bbb-eza-0.23.6
";
const DIFF_SYSTEM: &str = "firefox: 154.0 \u{2192} 155.0, +1.2 MiB\n";
const DIFF_HOME: &str = "\
eza: 0.23.5 \u{2192} 0.23.6, +10.0 KiB
fresh: \u{2205} \u{2192} 1.0, +2.0 KiB
";

/// `nix`, dispatched on its subcommand. `@D@` is the stand-ins' directory
/// and `@STORE@` their store, substituted when the script is written.
///
/// - `flake update` writes `update.lock` over the worktree's lock (and
///   logs the input that moved) if that knob exists, else changes nothing;
///   `update.fail` makes it fail with that file as its stderr.
/// - `eval` prints the new roots when the worktree holds `update.lock`,
///   the old ones otherwise -- so the old side is what `main` has. An
///   `.outPath` eval is the baseline, the same way: `@STORE@/<side>-old`
///   at main's lock, `<side>-new` at the update's. `baseline-<side>`
///   names another store leaf for main's lock (an unswitched commit), and
///   `baseline.fail` makes it fail.
/// - `build --dry-run` prints a two-path plan; a real build reports one
///   path done and points the out-link at `@STORE@/<side>-new`, unless
///   `build-<side>.hang` (sleep until interrupted) or `build-<side>.fail`
///   (fail with that file as its stderr) says otherwise.
/// - `store diff-closures` prints the canned diff for the side.
const NIX: &str = r#"#!/bin/sh
D='@D@'
[ "$1" = --extra-experimental-features ] && shift 2
echo "nix $*" >> "$D/calls"
case "$1" in
flake)
  if [ -f "$D/update.fail" ]; then cat "$D/update.fail" >&2; exit 1; fi
  if [ -f "$D/update.lock" ]; then
    cp "$D/update.lock" "$4/flake.lock"
    cat "$D/flake-update.log" >&2
  fi
  ;;
eval)
  case "$3" in *.outPath)
    case "$3" in *nixosConfigurations*) side=system ;; *) side=home ;; esac
    if [ -f "$D/baseline.fail" ]; then echo 'error: the baseline does not evaluate' >&2; exit 1; fi
    lock=old
    if [ -f "$D/update.lock" ] && [ "$(cat "${3%%#*}/flake.lock")" = "$(cat "$D/update.lock")" ]; then lock=new; fi
    leaf="$side-$lock"
    if [ $lock = old ] && [ -f "$D/baseline-$side" ]; then leaf=$(cat "$D/baseline-$side"); fi
    printf '%s' "@STORE@/$leaf"
    exit 0
    ;;
  esac
  case "$3" in *systemPackages) side=system ;; *) side=home ;; esac
  if [ -f "$D/update.lock" ] && [ "$(cat "${3%%#*}/flake.lock")" = "$(cat "$D/update.lock")" ]; then
    cat "$D/roots-$side-new.json"
  else
    cat "$D/roots-$side-old.json"
  fi
  ;;
build)
  if [ "$2" = --dry-run ]; then cat "$D/dry-run.log" >&2; exit 0; fi
  case "$2" in *nixosConfigurations*) side=system ;; *) side=home ;; esac
  if [ -f "$D/build-$side.hang" ]; then touch "$D/build-started"; exec sleep 30; fi
  if [ -f "$D/build-$side.fail" ]; then cat "$D/build-$side.fail" >&2; exit 1; fi
  echo '@nix {"action":"start","id":1,"type":103,"text":""}' >&2
  echo '@nix {"action":"result","id":1,"type":105,"fields":[1,1,0,0]}' >&2
  ln -sfn "@STORE@/$side-new" "$4"
  ;;
store)
  case "${4##*/}" in system-*) cat "$D/diff-system" ;; *) cat "$D/diff-home" ;; esac
  ;;
*)
  echo "stand-in nix: unexpected arguments: $*" >&2
  exit 1
  ;;
esac
"#;

/// `run0 --pipe <helper> <action> <path>`: runs the rest of its command
/// line, or with `run0.declined` refuses the way a dismissed polkit
/// dialog does.
const RUN0: &str = r#"#!/bin/sh
D='@D@'
echo "run0 $*" >> "$D/calls"
if [ -f "$D/run0.declined" ]; then
  echo 'Failed to start transient service unit: Access denied' >&2
  exit 1
fi
[ "$1" = --pipe ] && shift
exec "$@"
"#;

/// `systemctl`, for the NixOS module's apply unit. Without `unit.installed`
/// the template is missing, so `cat` fails the way it does on a host without
/// the module and the apply goes through run0. `start` exits with
/// `systemctl.declined` (as a dismissed prompt does: status 4, "Access
/// denied") or `systemctl.fail` (status 1, that file as its stderr) when
/// they exist; `list-units` prints `failed-units`, if any, the way
/// `--plain --no-legend` does.
const SYSTEMCTL: &str = r#"#!/bin/sh
D='@D@'
echo "systemctl $*" >> "$D/calls"
case "$1" in
cat)
  if [ -f "$D/unit.masked" ]; then echo '# Unit '"$3"' is masked.'; exit 0; fi
  if [ -f "$D/unit.installed" ]; then echo '# /etc/systemd/system/nixos-update-apply@.service'; exit 0; fi
  echo "No files found for $3." >&2
  exit 1
  ;;
start)
  if [ -f "$D/systemctl.declined" ]; then
    echo "Failed to start $2: Access denied" >&2
    exit 4
  fi
  if [ -f "$D/systemctl.fail" ]; then cat "$D/systemctl.fail" >&2; exit 1; fi
  ;;
list-units)
  if [ -f "$D/failed-units" ]; then cat "$D/failed-units"; fi
  ;;
*)
  echo "stand-in systemctl: unexpected arguments: $*" >&2
  exit 1
  ;;
esac
"#;

/// The privileged helper: sets the system profile and, for `switch`, the
/// running system, the way `nix-env --set` and `switch-to-configuration`
/// would. `helper.fail` fails before touching either;
/// `helper.moves-main` commits to `main` mid-apply, the way a user at the
/// keyboard might; `helper.units-failed` finishes the switch and exits 4
/// with that file as its stderr.
const HELPER: &str = r#"#!/bin/sh
D='@D@'
echo "helper $*" >> "$D/calls"
if [ -f "$D/helper.fail" ]; then cat "$D/helper.fail" >&2; exit 1; fi
ln -sfn "$2" "$D/system-profile"
if [ "$1" = switch ]; then ln -sfn "$2" "$D/current-system"; fi
if [ -f "$D/helper.moves-main" ]; then
  git -C '@FLAKE@' -c user.name=test -c user.email=test@example.invalid \
    -c commit.gpgsign=false commit -q --allow-empty -m 'committed during the apply'
fi
if [ -f "$D/helper.units-failed" ]; then cat "$D/helper.units-failed" >&2; exit 4; fi
exit 0
"#;

/// `systemd-run --user --wait ... <activate>`: runs its last argument, with
/// its output in the file `--property=StandardOutput=truncate:` names, as
/// the real one does.
const SYSTEMD_RUN: &str = r#"#!/bin/sh
D='@D@'
echo "systemd-run $*" >> "$D/calls"
out=/dev/null
while [ $# -gt 1 ]; do
  case "$1" in --property=StandardOutput=truncate:*) out="${1#*truncate:}" ;; esac
  shift
done
exec "$1" > "$out" 2>&1
"#;

/// The new home generation's `activate`: points the home profile at
/// itself, and records which lock the main branch carried when it ran -- the
/// merge has to have happened by then. `activate.fail` makes it fail
/// before switching the profile, with that file as its stderr.
const ACTIVATE: &str = r#"#!/bin/sh
echo "activate main-lock=$(git -C '@FLAKE@' show '@MAIN@':flake.lock)" >> '@D@/calls'
if [ -f '@D@/activate.fail' ]; then cat '@D@/activate.fail' >&2; exit 1; fi
ln -sfn '@STORE@/home-new' '@STATE@/nix/profiles/home-manager'
"#;

/// Every variable the stand-ins are chosen through.
const STAND_IN_VARS: [&str; 8] = [
    "NIXOS_UPDATE_NIX",
    "NIXOS_UPDATE_APPLY_HELPER",
    "NIXOS_UPDATE_RUN0",
    "NIXOS_UPDATE_SYSTEMCTL",
    "NIXOS_UPDATE_SYSTEMD_RUN",
    "NIXOS_UPDATE_CURRENT_SYSTEM",
    "NIXOS_UPDATE_SYSTEM_PROFILE",
    "XDG_STATE_HOME",
];

/// The stand-ins for one test, installed in the environment for as long
/// as this lives. Holds the crate's environment lock throughout, and puts
/// back whatever the variables were on drop -- panics included.
struct StandIns {
    dir: PathBuf,
    store: PathBuf,
    saved: Vec<(&'static str, Option<OsString>)>,
    _env: MutexGuard<'static, ()>,
}

impl StandIns {
    /// Next to the worker's scratch checkout, which `scratch_repo` wiped,
    /// so nothing survives from an earlier run. The system starts out
    /// running `system-old` and home on `home-old`.
    fn new(worker: &Worker) -> Self {
        use std::os::unix::fs::symlink;

        let env = crate::test_support::env_lock();
        let root = worker.cfg.flake.parent().unwrap();
        let dir = root.join("stand-ins");
        for side in ["system-old", "system-new", "home-old", "home-new"] {
            std::fs::create_dir_all(dir.join("store").join(side)).unwrap();
        }
        let dir = std::fs::canonicalize(&dir).unwrap();
        let store = dir.join("store");
        let state = dir.join("state");
        std::fs::create_dir_all(state.join("nix/profiles")).unwrap();
        symlink(store.join("system-old"), dir.join("current-system")).unwrap();
        symlink(store.join("system-old"), dir.join("system-profile")).unwrap();
        // No kernel links in either system unless a test adds them with
        // `kernel`, so nothing here needs a restart by default.
        symlink(store.join("system-old"), dir.join("booted-system")).unwrap();
        symlink(
            store.join("home-old"),
            state.join("nix/profiles/home-manager"),
        )
        .unwrap();

        for (name, contents) in [
            ("roots-system-old.json", ROOTS_SYSTEM_OLD),
            ("roots-system-new.json", ROOTS_SYSTEM_NEW),
            ("roots-home-old.json", ROOTS_HOME_OLD),
            ("roots-home-new.json", ROOTS_HOME_NEW),
            ("flake-update.log", FLAKE_UPDATE_LOG),
            ("dry-run.log", DRY_RUN_LOG),
            ("diff-system", DIFF_SYSTEM),
            ("diff-home", DIFF_HOME),
        ] {
            std::fs::write(dir.join(name), contents).unwrap();
        }

        let fill = |script: &str| {
            script
                .replace("@D@", &dir.display().to_string())
                .replace("@STORE@", &store.display().to_string())
                .replace("@STATE@", &state.display().to_string())
                .replace("@FLAKE@", &worker.cfg.flake.display().to_string())
                .replace("@MAIN@", &worker.cfg.main_branch)
        };
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, script) in [
            ("nix", NIX),
            ("run0", RUN0),
            ("systemctl", SYSTEMCTL),
            ("helper", HELPER),
            ("systemd-run", SYSTEMD_RUN),
        ] {
            crate::test_support::write_executable(&bin.join(name), &fill(script));
        }
        crate::test_support::write_executable(&store.join("home-new/activate"), &fill(ACTIVATE));

        let saved = STAND_IN_VARS
            .iter()
            .map(|var| (*var, std::env::var_os(var)))
            .collect();
        for (var, value) in [
            ("NIXOS_UPDATE_NIX", bin.join("nix")),
            ("NIXOS_UPDATE_APPLY_HELPER", bin.join("helper")),
            ("NIXOS_UPDATE_RUN0", bin.join("run0")),
            ("NIXOS_UPDATE_SYSTEMCTL", bin.join("systemctl")),
            ("NIXOS_UPDATE_SYSTEMD_RUN", bin.join("systemd-run")),
            ("NIXOS_UPDATE_CURRENT_SYSTEM", dir.join("current-system")),
            ("NIXOS_UPDATE_SYSTEM_PROFILE", dir.join("system-profile")),
            ("XDG_STATE_HOME", state),
        ] {
            std::env::set_var(var, value);
        }
        Self {
            dir,
            store,
            saved,
            _env: env,
        }
    }

    /// Create a knob file (see the scripts above for what each does).
    fn knob(&self, name: &str, contents: &str) {
        std::fs::write(self.dir.join(name), contents).unwrap();
    }

    /// Every stand-in call so far, one line each, in order.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count(&self, prefix: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.starts_with(prefix))
            .count()
    }

    fn link(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.dir.join(name)).unwrap()
    }

    fn home_profile(&self) -> PathBuf {
        self.link("state/nix/profiles/home-manager")
    }

    /// Give the `side` system (`system-old`, `system-new`) the kernel,
    /// initrd and modules of `version`, the way a NixOS toplevel links them.
    fn kernel(&self, side: &str, version: &str) {
        for (link, item) in [
            ("kernel", format!("linux-{version}")),
            ("initrd", format!("initrd-{version}")),
            ("kernel-modules", format!("modules-{version}")),
        ] {
            let target = self.store.join(item);
            std::fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(target, self.store.join(side).join(link)).unwrap();
        }
    }

    fn point(&self, name: &str, target: &str) {
        let link = self.dir.join(name);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(self.store.join(target), link).unwrap();
    }
}

impl Drop for StandIns {
    fn drop(&mut self) {
        for (var, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(var, value),
                None => std::env::remove_var(var),
            }
        }
    }
}

/// The log without the build's per-record progress, whose exact count
/// depends on how fast the stand-ins ran against the one-second throttle.
/// The progress notification's show and close stay in.
fn quiet(seen: Vec<Seen>) -> Vec<Seen> {
    seen.into_iter()
        .filter(|s| !matches!(s, Seen::Progress(_) | Seen::ProgressUpdated(_)))
        .collect()
}

fn pending_of(worker: &Worker) -> PendingUpdate {
    match &worker.state {
        State::UpdatesAvailable(pending) => pending.clone(),
        other => panic!("expected a pending update, got {}", state_name(other)),
    }
}

fn main_lock(worker: &Worker) -> String {
    git::blob_at(&worker.cfg.flake, &worker.cfg.main_branch, "flake.lock").unwrap()
}

/// The blob id `UPDATED_LOCK` has, which is what a check records.
fn updated_lock_hash(worker: &Worker) -> String {
    let path = worker.cfg.cache_dir.join("updated-lock-probe");
    std::fs::write(&path, UPDATED_LOCK).unwrap();
    git::git(
        &worker.cfg.flake,
        &["hash-object", "--", path.to_str().unwrap()],
    )
    .unwrap()
}

/// The same daemon after a restart: a fresh worker on the same
/// configuration, cache and checkout.
fn restart(worker: &Worker) -> (Worker, Log) {
    let log = Log::default();
    let worker = Worker::new(
        worker.cfg.clone(),
        Box::new(RecordingNotify(log.clone())),
        Box::new(RecordingUi(log.clone())),
        None,
        Canceller::default(),
    );
    (worker, log)
}

/// A worker that has checked and found the stand-ins' update, unbuilt.
fn checked(name: &str) -> (Worker, Log, StandIns) {
    checked_on(name, "main")
}

/// The same, on a checkout whose main branch has another name.
fn checked_on(name: &str, main: &str) -> (Worker, Log, StandIns) {
    let (mut worker, log, _repo) = fake_worker_on(name, main);
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    worker.check(Trigger::Manual);
    assert!(matches!(worker.state, State::UpdatesAvailable(_)));
    take(&log);
    (worker, log, s)
}

/// A worker holding the stand-ins' update, built.
fn built(name: &str) -> (Worker, Log, StandIns) {
    built_on(name, "main")
}

/// The same, on a checkout whose main branch has another name.
fn built_on(name: &str, main: &str) -> (Worker, Log, StandIns) {
    let (mut worker, log, s) = checked_on(name, main);
    worker.build(Trigger::Manual);
    assert!(pending_of(&worker).built());
    take(&log);
    (worker, log, s)
}

/// The sequence of a finished apply: offer withdrawn, banner up and
/// down, failure cleared, the outcome.
fn applied(outcome: Seen) -> Vec<Seen> {
    vec![
        Seen::ClearPending,
        Seen::State("Applying"),
        Seen::Status("Applying updates".into()),
        Seen::ClearStatus,
        Seen::ClearFailure,
        Seen::HasError(false),
        outcome,
        Seen::State("Idle"),
    ]
}

// Check.

#[test]
fn a_check_that_moves_nothing_is_up_to_date() {
    let (mut worker, log, _repo) = fake_worker("e2e-up-to-date");
    let s = StandIns::new(&worker);

    worker.check(Trigger::Manual);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::Status("Checking for updates".into()),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpToDate"),
            Seen::Info("Up to date".into(), "All flake inputs are current.".into()),
        ]
    );
    assert!(!worker.cfg.state_file().exists());
    // Evaluation of the old side and the update itself, nothing more:
    // the up-to-date path never reaches the dry run.
    assert_eq!(s.count("nix eval"), 2);
    assert_eq!(s.count("nix build"), 0);
}

#[test]
fn a_check_that_moves_the_lock_offers_an_unbuilt_update() {
    let (mut worker, log, repo) = fake_worker("e2e-updates");
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);

    worker.check(Trigger::Manual);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::Status("Checking for updates".into()),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::UpdatesAvailable {
                built: false,
                scheduled: false
            },
            Seen::State("UpdatesAvailable"),
        ]
    );
    let pending = pending_of(&worker);
    assert!(!pending.built());
    assert_eq!(pending.summary.short(), SUMMARY);
    assert_eq!(pending.main_rev, git::rev_parse(&repo, "main").unwrap());
    assert_eq!(pending.lock_hash, updated_lock_hash(&worker));
    assert_eq!(pending.roots.len(), 3);
    assert_eq!(pending.inputs.len(), 1);
    assert_eq!(pending.inputs[0].name, "nixpkgs");
    assert_eq!(pending.plan.map(|p| p.paths), Some(2));
    // The check never merges anything into `main`.
    assert_ne!(main_lock(&worker), pending.lock_hash);
    // Persisted exactly, so a restart finds the same update.
    assert_eq!(state::load_pending(&worker.cfg.state_file()), Some(pending));
    // Evaluation only: a dry run, never a real build.
    assert_eq!(s.count("nix build --dry-run"), 1);
    assert_eq!(s.count("nix build"), 1);
}

/// The same main with the same lock is the same update: a manual re-check
/// says so, and does not offer it again.
#[test]
fn a_manual_re_check_of_the_same_update_is_unchanged() {
    let (mut worker, log, _s) = checked("e2e-unchanged");
    let before = pending_of(&worker);

    worker.check(Trigger::Manual);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::Status("Checking for updates".into()),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::Info(
                "No new changes".into(),
                format!("The pending update is still current: {SUMMARY} \u{00b7} not built"),
            ),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(pending_of(&worker), before);
}

/// Guards against a re-check that rebuilds the pending update from
/// scratch: a *built* update survives a scheduled re-check built, with
/// its out-links, and the scheduled check says nothing at all.
#[test]
fn a_scheduled_re_check_leaves_a_built_update_alone_and_silent() {
    let (mut worker, log, s) = built("e2e-unchanged-built");
    let before = pending_of(&worker);
    let dry_runs = s.count("nix build --dry-run");

    worker.check(Trigger::Scheduled);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(pending_of(&worker), before);
    assert!(worker.cfg.result_system().exists());
    assert!(worker.cfg.result_home().exists());
    assert_eq!(s.count("nix build --dry-run"), dry_runs);
}

/// A commit on `main` makes the same lock a different update: the
/// re-check offers it afresh, and the superseded build's out-links go.
#[test]
fn a_re_check_after_main_moves_is_a_new_update() {
    let (mut worker, log, _s) = built("e2e-main-moved-check");
    let before = pending_of(&worker);
    std::fs::write(worker.cfg.flake.join("other.txt"), "moved\n").unwrap();
    commit_all(&worker.cfg.flake, "main moves on");

    worker.check(Trigger::Manual);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::Status("Checking for updates".into()),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::UpdatesAvailable {
                built: false,
                scheduled: false
            },
            Seen::State("UpdatesAvailable"),
        ]
    );
    let after = pending_of(&worker);
    assert!(!after.built());
    assert_ne!(after.main_rev, before.main_rev);
    assert_eq!(after.lock_hash, before.lock_hash);
    assert!(!worker.cfg.result_system().exists());
    assert!(!worker.cfg.result_home().exists());
}

/// `autoBuild` builds straight after a scheduled check that found
/// something, with no Build offer it would answer itself and no progress
/// notification -- only the built update is announced.
#[test]
fn a_scheduled_check_under_auto_build_announces_only_the_built_update() {
    let (mut worker, log, _repo) = fake_worker("e2e-auto-build");
    worker.cfg.auto_build = true;
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);

    worker.check(Trigger::Scheduled);

    assert_eq!(
        quiet(take(&log)),
        vec![
            Seen::State("Checking"),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpdatesAvailable"),
            Seen::ClearPending,
            Seen::State("Building"),
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::UpdatesAvailable {
                built: true,
                scheduled: true
            },
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert!(pending_of(&worker).built());
}

// Quiet inputs (#9).

fn dev_only_log() -> String {
    format!("warning: updating lock file \"/w/flake.lock\":\n{DEV_ENTRIES}")
}

fn mixed_log() -> String {
    format!("{FLAKE_UPDATE_LOG}{DEV_ENTRIES}")
}

/// What a scheduled check that says nothing logs.
fn silent_check() -> Vec<Seen> {
    vec![
        Seen::State("Checking"),
        Seen::ClearStatus,
        Seen::ClearFailure,
        Seen::HasError(false),
        Seen::State("UpdatesAvailable"),
    ]
}

/// What a scheduled check that announces its update logs.
fn announcing_check() -> Vec<Seen> {
    vec![
        Seen::State("Checking"),
        Seen::ClearStatus,
        Seen::ClearFailure,
        Seen::HasError(false),
        Seen::UpdatesAvailable {
            built: false,
            scheduled: true,
        },
        Seen::State("UpdatesAvailable"),
    ]
}

/// A worker whose only quiet input is `my-dev`, on the stand-ins, with the
/// update's lock and the given `nix flake update` output.
fn quiet_worker(name: &str, update_log: &str) -> (Worker, Log, StandIns) {
    let (mut worker, log, _repo) = fake_worker(name);
    worker.cfg.quiet_inputs = vec!["my-dev".into()];
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    s.knob("flake-update.log", update_log);
    (worker, log, s)
}

#[test]
fn a_scheduled_check_that_moves_only_quiet_inputs_is_silent() {
    let (mut worker, log, _s) = quiet_worker("e2e-quiet-silent", &dev_only_log());

    worker.check(Trigger::Scheduled);

    assert_eq!(take(&log), silent_check());
    let pending = pending_of(&worker);
    assert!(!pending.built());
    let names: Vec<_> = pending.inputs.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["my-dev", "my-dev/nixpkgs"]);
    // Still a pending update: persisted, and on the status surface.
    assert_eq!(state::load_pending(&worker.cfg.state_file()), Some(pending));
}

#[test]
fn a_manual_check_that_moves_only_quiet_inputs_still_reports() {
    let (mut worker, log, _s) = quiet_worker("e2e-quiet-manual", &dev_only_log());

    worker.check(Trigger::Manual);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::Status("Checking for updates".into()),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::UpdatesAvailable {
                built: false,
                scheduled: false
            },
            Seen::State("UpdatesAvailable"),
        ]
    );
}

#[test]
fn a_scheduled_check_that_moves_quiet_and_other_inputs_notifies() {
    let (mut worker, log, _s) = quiet_worker("e2e-quiet-mixed", &mixed_log());

    worker.check(Trigger::Scheduled);

    assert_eq!(take(&log), announcing_check());
}

#[test]
fn a_scheduled_check_whose_inputs_did_not_parse_notifies() {
    let (mut worker, log, _s) = quiet_worker(
        "e2e-quiet-unparsed",
        "warning: something nix now prints differently\n",
    );

    worker.check(Trigger::Scheduled);

    assert_eq!(take(&log), announcing_check());
    assert!(pending_of(&worker).inputs.is_empty());
}

#[test]
fn without_quiet_inputs_a_dev_only_scheduled_check_notifies() {
    let (mut worker, log, _s) = quiet_worker("e2e-quiet-none-configured", &dev_only_log());
    worker.cfg.quiet_inputs = Vec::new();

    worker.check(Trigger::Scheduled);

    assert_eq!(take(&log), announcing_check());
}

/// The unattended build of a quiet update is as silent as its check; only
/// the tray shows it.
#[test]
fn a_quiet_update_under_auto_build_is_built_without_announcing() {
    let (mut worker, log, _s) = quiet_worker("e2e-quiet-auto-build", &dev_only_log());
    worker.cfg.auto_build = true;

    worker.check(Trigger::Scheduled);

    assert_eq!(
        quiet(take(&log)),
        vec![
            Seen::State("Checking"),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpdatesAvailable"),
            Seen::ClearPending,
            Seen::State("Building"),
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert!(pending_of(&worker).built());
}

/// Moving a quiet input on top of an update the user was already told about
/// is not news -- but the announced input moving again is.
#[test]
fn quiet_movement_on_top_of_a_pending_update_is_silent_until_it_moves() {
    let (mut worker, log, s) = quiet_worker("e2e-quiet-on-top", FLAKE_UPDATE_LOG);

    worker.check(Trigger::Scheduled);
    assert_eq!(take(&log), announcing_check());
    let first = pending_of(&worker);

    s.knob("update.lock", "updated-again\n");
    s.knob("flake-update.log", &mixed_log());
    worker.check(Trigger::Scheduled);
    assert_eq!(take(&log), silent_check());
    assert_ne!(pending_of(&worker).lock_hash, first.lock_hash);

    s.knob("update.lock", "updated-thrice\n");
    s.knob(
        "flake-update.log",
        &format!(
            "{}{DEV_ENTRIES}",
            FLAKE_UPDATE_LOG.replace("56c02bcb2a1e1de4dcd0d1d0f7ab0b0e0c9d3f11", "aaaaaaa")
        ),
    );
    worker.check(Trigger::Scheduled);
    assert_eq!(take(&log), announcing_check());
}

/// A built update's "Apply now" would do nothing once a quiet update
/// supersedes it, so it is withdrawn.
#[test]
fn a_quiet_update_superseding_a_built_one_withdraws_its_offer() {
    let (mut worker, log, s) = built("e2e-quiet-supersedes-built");
    worker.cfg.quiet_inputs = vec!["my-dev".into()];
    s.knob("update.lock", "updated-again\n");
    s.knob("flake-update.log", &mixed_log());

    worker.check(Trigger::Scheduled);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::ClearPending,
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert!(!pending_of(&worker).built());
    assert!(!worker.cfg.result_system().exists());
    assert!(!worker.cfg.result_home().exists());
}

// The baseline and the refused apply (#7).

/// A store path for the stand-ins to point at that no check produced: a
/// generation rolled back to, or one built from uncommitted work.
fn other_generation(s: &StandIns, leaf: &str) {
    std::fs::create_dir_all(s.store.join(leaf)).unwrap();
}

fn dirty(worker: &Worker) -> PathBuf {
    let path = worker.cfg.flake.join("dirty.txt");
    std::fs::write(&path, "x\n").unwrap();
    path
}

/// The refusal for a dirty checkout under a differing baseline.
fn revert_refusal(worker: &Worker) -> String {
    format!(
        "The running system was not built from committed main, and {} has uncommitted \
         changes (dirty.txt). Applying would replace whatever is running with main plus the \
         update. Commit or discard the changes first.",
        worker.cfg.flake.display()
    )
}

/// Uncommitted work is invisible to a check and a build, which read only
/// committed `main` through the worktree, so neither waits for it.
#[test]
fn a_dirty_checkout_still_checks_and_builds() {
    let (mut worker, log, _repo) = fake_worker("e2e-dirty-check-build");
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    dirty(&worker);

    worker.check(Trigger::Manual);
    assert!(matches!(worker.state, State::UpdatesAvailable(_)));
    worker.build(Trigger::Manual);

    assert!(pending_of(&worker).built());
    assert!(!take(&log)
        .iter()
        .any(|seen| matches!(seen, Seen::Blocked(_) | Seen::State("Blocked"))));
    assert_eq!(s.count("nix build --dry-run"), 2);
}

/// The baseline is what `main` builds at its *own* lock -- not the update's
/// -- and the bumped lock is back in the worktree afterwards.
#[test]
fn a_check_records_the_baseline_at_main_s_lock() {
    let (worker, _log, s) = checked("e2e-baseline");

    let pending = pending_of(&worker);
    assert_eq!(
        pending.baseline,
        Some(Baseline {
            system: s.store.join("system-old").display().to_string(),
            home: s.store.join("home-old").display().to_string(),
            differs: Vec::new(),
        })
    );
    assert!(!pending.baseline_differs());
    assert!(pending.baseline_note().is_none());
    assert_eq!(
        git::hash_object(&worker.cfg.worktree(), "flake.lock").unwrap(),
        pending.lock_hash
    );
}

/// Done-when: a rollback is reported as a differing baseline.
#[test]
fn a_rollback_is_reported_as_a_differing_baseline() {
    let (mut worker, _log, _repo) = fake_worker("e2e-rollback");
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    other_generation(&s, "system-rolled-back");
    s.point("current-system", "system-rolled-back");

    worker.check(Trigger::Manual);

    let pending = pending_of(&worker);
    assert_eq!(pending.baseline.unwrap().differs, vec![Scope::System]);
    assert!(pending_of(&worker)
        .status_line()
        .contains("includes other changes"));
    assert!(pending_of(&worker)
        .baseline_note()
        .unwrap()
        .starts_with("The running system was not built"));
}

/// Done-when: a commit on `main` that was never switched to is reported as
/// a differing baseline too -- here, a home change.
#[test]
fn an_unswitched_commit_is_reported_as_a_differing_baseline() {
    let (mut worker, _log, repo) = fake_worker("e2e-unswitched");
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    std::fs::write(repo.join("home.nix"), "{ }\n").unwrap();
    commit_all(&repo, "a home change, not yet switched to");
    other_generation(&s, "home-main");
    s.knob("baseline-home", "home-main");

    worker.check(Trigger::Manual);

    let pending = pending_of(&worker);
    assert_eq!(pending.baseline.clone().unwrap().differs, vec![Scope::Home]);
    assert!(pending
        .baseline_note()
        .unwrap()
        .starts_with("The running home configuration was not built"));
}

/// What is running can move under an update without `main` moving, so an
/// unchanged re-check compares again.
#[test]
fn a_re_check_notices_a_rollback_under_an_unchanged_update() {
    let (mut worker, _log, s) = checked("e2e-recheck-rollback");
    assert!(!pending_of(&worker).baseline_differs());
    other_generation(&s, "system-rolled-back");
    s.point("current-system", "system-rolled-back");

    worker.check(Trigger::Manual);

    assert!(pending_of(&worker).baseline_differs());
}

/// Done-when: the revert case refuses the apply and says why, before run0
/// is ever asked; once the change is gone the next poll puts the update back.
#[test]
fn an_apply_that_would_revert_live_work_is_refused() {
    let (mut worker, log, s) = built("e2e-refused-revert");
    other_generation(&s, "system-from-dirty-tree");
    s.point("current-system", "system-from-dirty-tree");
    let path = dirty(&worker);

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        vec![
            Seen::Blocked(revert_refusal(&worker)),
            Seen::State("Blocked")
        ]
    );
    assert_eq!(s.count("run0"), 0);
    assert_eq!(
        s.link("current-system"),
        s.store.join("system-from-dirty-tree")
    );

    std::fs::remove_file(&path).unwrap();
    worker.schedule.blocked_poll = Some(Instant::now());
    worker.tick();

    assert_eq!(
        take(&log),
        vec![Seen::State("Idle"), Seen::State("UpdatesAvailable")]
    );
    assert!(pending_of(&worker).built());
}

/// Guards against a wrong fix that notifies on every refusal: a second
/// apply while still refused re-polls without nagging.
#[test]
fn a_second_refused_apply_does_not_notify_again() {
    let (mut worker, log, s) = built("e2e-refused-twice");
    other_generation(&s, "system-rolled-back");
    s.point("current-system", "system-rolled-back");
    dirty(&worker);
    worker.apply(ApplyMode::Full);
    take(&log);

    worker.apply(ApplyMode::Full);

    assert_eq!(take(&log), vec![Seen::State("Blocked")]);
    assert_eq!(s.count("run0"), 0);
}

/// When the system runs exactly what `main` builds, uncommitted work is
/// not live, and the update leaves it where it is: the apply goes ahead.
#[test]
fn a_dirty_checkout_with_a_matching_baseline_applies() {
    let (mut worker, log, s) = built("e2e-dirty-applies");
    let path = dirty(&worker);

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.link("current-system"), s.store.join("system-new"));
    assert_eq!(main_lock(&worker), updated_lock_hash(&worker));
    assert!(path.exists());
}

/// A modified `flake.lock` is refused even when nothing else is in doubt:
/// the merge back would fast-forward the checked lock over it.
#[test]
fn a_modified_lock_refuses_the_apply_even_with_a_matching_baseline() {
    let (mut worker, log, s) = built("e2e-refused-lock");
    std::fs::write(worker.cfg.flake.join("flake.lock"), "by hand\n").unwrap();

    worker.apply(ApplyMode::Full);

    let seen = take(&log);
    assert_eq!(seen.last(), Some(&Seen::State("Blocked")));
    assert!(
        matches!(&seen[0], Seen::Blocked(reason) if reason.starts_with("flake.lock has uncommitted changes")),
        "{seen:?}"
    );
    assert_eq!(s.count("run0"), 0);
}

/// A baseline that will not evaluate does not fail the check; it is
/// unknown, and an apply from a dirty checkout treats unknown as differing.
#[test]
fn an_unknown_baseline_refuses_a_dirty_apply_only() {
    let (mut worker, log, _repo) = fake_worker("e2e-baseline-unknown");
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    s.knob("baseline.fail", "");
    worker.check(Trigger::Manual);
    assert!(pending_of(&worker).baseline.is_none());
    assert!(!pending_of(&worker).baseline_differs());
    worker.build(Trigger::Manual);
    take(&log);
    dirty(&worker);

    worker.apply(ApplyMode::Full);

    let seen = take(&log);
    assert!(
        matches!(&seen[0], Seen::Blocked(reason) if reason.starts_with("The running system could not be compared")),
        "{seen:?}"
    );
    assert_eq!(s.count("run0"), 0);
}

/// A check never blocks, including one asked for while an apply is refused:
/// it starts from the refused update, which it finds unchanged.
#[test]
fn a_check_while_an_apply_is_refused_runs() {
    let (mut worker, log, s) = built("e2e-refused-check");
    other_generation(&s, "system-rolled-back");
    s.point("current-system", "system-rolled-back");
    dirty(&worker);
    worker.apply(ApplyMode::Full);
    take(&log);

    worker.check(Trigger::Manual);

    let seen = take(&log);
    assert_eq!(
        &seen[..2],
        &[Seen::State("Idle"), Seen::State("UpdatesAvailable")]
    );
    assert!(seen.contains(&Seen::State("Checking")));
    assert_eq!(seen.last(), Some(&Seen::State("UpdatesAvailable")));
    let pending = pending_of(&worker);
    assert!(pending.built(), "the unchanged update keeps its build");
    assert!(pending.baseline_differs());
}

/// A half that already runs the update's own build is a partial apply, not
/// drift: finishing it from a dirty checkout is not refused.
#[test]
fn a_partial_apply_is_not_drift_and_finishes_from_a_dirty_checkout() {
    let (mut worker, log, s) = built("e2e-partial-dirty");
    worker.apply(ApplyMode::SystemOnly);
    take(&log);
    dirty(&worker);

    worker.apply(ApplyMode::HomeOnly);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.home_profile(), s.store.join("home-new"));
}

/// What is running can move while the daemon is down: a restore compares
/// again rather than trusting the persisted comparison.
#[test]
fn a_restore_notices_a_rollback_while_the_daemon_was_down() {
    let (worker, _log, s) = built("e2e-restore-rollback");
    assert!(!pending_of(&worker).baseline_differs());
    other_generation(&s, "system-rolled-back");
    s.point("current-system", "system-rolled-back");

    let (mut worker, _log) = restart(&worker);
    worker.restore();

    assert!(pending_of(&worker).baseline_differs());
}

/// And so does the build, which can take long enough for a rollback.
#[test]
fn a_build_compares_the_baseline_again() {
    let (mut worker, _log, s) = checked("e2e-build-rollback");
    other_generation(&s, "system-rolled-back");
    s.point("current-system", "system-rolled-back");

    worker.build(Trigger::Manual);

    assert!(pending_of(&worker).built());
    assert!(pending_of(&worker).baseline_differs());
}

// Build.

#[test]
fn a_build_builds_both_closures_and_offers_the_apply() {
    let (mut worker, log, s) = checked("e2e-build");

    worker.build(Trigger::Manual);

    let seen = take(&log);
    assert_eq!(
        quiet(seen.clone()),
        vec![
            Seen::ClearPending,
            Seen::State("Building"),
            Seen::ProgressShown(0),
            Seen::ProgressClosed,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::UpdatesAvailable {
                built: true,
                scheduled: false
            },
            Seen::State("UpdatesAvailable"),
        ]
    );
    // The bar never runs backwards and ends at exactly 100 %.
    let bar: Vec<u8> = seen
        .iter()
        .filter_map(|s| match s {
            Seen::Progress(p) => Some(*p),
            _ => None,
        })
        .collect();
    assert!(bar.windows(2).all(|w| w[0] <= w[1]), "{bar:?}");
    assert_eq!(bar.last(), Some(&100));

    let pending = pending_of(&worker);
    assert_eq!(
        pending.system_path.as_deref(),
        Some(s.store.join("system-new").to_str().unwrap())
    );
    assert_eq!(
        pending.home_path.as_deref(),
        Some(s.store.join("home-new").to_str().unwrap())
    );
    assert_eq!(pending.summary.short(), SUMMARY);
    assert_eq!(pending.packages.len(), 3);
    assert_eq!(state::load_pending(&worker.cfg.state_file()), Some(pending));
    // Diffed against what is running, not against each other.
    let current = s.dir.join("current-system");
    assert_eq!(
        s.count(&format!(
            "nix store diff-closures {} {}",
            current.display(),
            s.store.join("system-new").display()
        )),
        1
    );
    assert_eq!(
        s.count(&format!(
            "nix store diff-closures {} {}",
            s.dir.join("state/nix/profiles/home-manager").display(),
            s.store.join("home-new").display()
        )),
        1
    );
}

#[test]
fn a_cancelled_build_leaves_the_update_pending_and_unbuilt() {
    let (mut worker, log, s) = checked("e2e-build-cancel");
    s.knob("build-system.hang", "");
    let started = s.dir.join("build-started");
    let canceller = worker.canceller.clone();
    let done = Arc::new(AtomicBool::new(false));
    // Cancelled from another thread, as the tray does. Repeated until the
    // build returns: the stand-in can be running before the worker has
    // armed the canceller with it, and a cancel then only records the
    // reason.
    let tray = {
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                if started.exists() {
                    canceller.cancel(CancelReason::User);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let begun = Instant::now();

    worker.build(Trigger::Manual);
    done.store(true, Ordering::SeqCst);
    tray.join().unwrap();

    assert!(begun.elapsed() < Duration::from_secs(20));
    assert_eq!(
        quiet(take(&log)),
        vec![
            Seen::ClearPending,
            Seen::State("Building"),
            Seen::ProgressShown(0),
            Seen::ProgressClosed,
            Seen::Info(
                "Build cancelled".into(),
                "The update is still pending; build it again when convenient.".into()
            ),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert!(!pending_of(&worker).built());
    assert!(worker.last_error.is_none());
    // The system build was interrupted and home was never started.
    let builds = s
        .calls()
        .iter()
        .filter(|c| c.contains("--out-link"))
        .count();
    assert_eq!(builds, 1);
    assert!(!state::load_pending(&worker.cfg.state_file())
        .unwrap()
        .built());
}

/// A failed build is a failure with a report, but the update stays
/// pending and unbuilt for the next check to supersede.
#[test]
fn a_failed_build_reports_and_leaves_the_update_unbuilt() {
    let (mut worker, log, s) = checked("e2e-build-fail");
    s.knob(
        "build-home.fail",
        "@nix {\"action\":\"msg\",\"level\":0,\"msg\":\"error: builder for '/nix/store/x-home.drv' failed with exit code 1\"}\n",
    );

    worker.build(Trigger::Manual);

    assert_eq!(
        quiet(take(&log)),
        vec![
            Seen::ClearPending,
            Seen::State("Building"),
            Seen::ProgressShown(0),
            Seen::ProgressClosed,
            Seen::HasError(true),
            Seen::Failure("Build failed".into()),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert!(!pending_of(&worker).built());
    let report = worker.last_error.as_ref().unwrap();
    assert_eq!(report.operation, Operation::Build);
    assert!(report.message.contains("builder for"), "{}", report.message);
    assert!(!state::load_pending(&worker.cfg.state_file())
        .unwrap()
        .built());
}

// Apply.

/// Guards the order of the apply as much as its result: the lock is in
/// `main` before the home activation starts, because that activation can
/// restart the daemon.
#[test]
fn a_full_apply_switches_merges_then_activates_home() {
    let (mut worker, log, s) = built("e2e-apply-full");
    let lock = pending_of(&worker).lock_hash;

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(
        s.count(&format!(
            "helper switch {}",
            s.store.join("system-new").display()
        )),
        1
    );
    assert_eq!(s.link("current-system"), s.store.join("system-new"));
    assert_eq!(s.link("system-profile"), s.store.join("system-new"));
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert_eq!(main_lock(&worker), lock);
    assert_eq!(
        git::git(&worker.cfg.flake, &["log", "-1", "--format=%B", "main"]).unwrap(),
        format!(
            "\
flake: update nixpkgs

Inputs:
  nixpkgs: 801bef6 (2026-08-20) \u{2192} 56c02bc (2026-09-04)

Packages on {}:
  eza 0.23.5 \u{2192} 0.23.6
  firefox 154.0 \u{2192} 155.0
  + fresh 1.0",
            worker.cfg.host
        )
    );
    assert_eq!(s.count("activate main-lock=updated"), 1);
    assert!(!worker.cfg.state_file().exists());
}

/// The system half alone is a partial apply: nothing is merged, since
/// home would still be built from the old lock; the update stays pending
/// and a later home-only apply finishes it without a second switch.
#[test]
fn a_system_only_apply_is_partial_and_home_only_finishes_it() {
    let (mut worker, log, s) = built("e2e-apply-system-then-home");
    let lock = pending_of(&worker).lock_hash;
    let main_before = main_lock(&worker);

    worker.apply(ApplyMode::SystemOnly);

    assert_eq!(
        take(&log),
        vec![
            Seen::ClearPending,
            Seen::State("Applying"),
            Seen::Status("Applying updates".into()),
            Seen::ClearStatus,
            Seen::Info(
                "Update partially applied".into(),
                "The system was updated. The home update is still pending.".into()
            ),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(s.link("current-system"), s.store.join("system-new"));
    assert_eq!(s.home_profile(), s.store.join("home-old"));
    assert_eq!(s.count("systemd-run"), 0);
    assert_eq!(main_lock(&worker), main_before);
    assert!(worker.cfg.state_file().exists());

    worker.apply(ApplyMode::HomeOnly);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.count("helper"), 1, "the switch is not repeated");
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert_eq!(main_lock(&worker), lock);
    assert_eq!(s.count("activate main-lock=updated"), 1);
    assert!(!worker.cfg.state_file().exists());
}

/// `boot` sets the profile and leaves the running system alone, which
/// counts as the OS half being done.
#[test]
fn a_home_and_boot_apply_sets_the_profile_but_not_the_running_system() {
    let (mut worker, log, s) = built("e2e-apply-boot");
    let lock = pending_of(&worker).lock_hash;

    worker.apply(ApplyMode::HomeAndBoot);

    assert_eq!(
        take(&log),
        applied(Seen::Info(
            "Update applied".into(),
            format!("{SUMMARY}. The system generation takes effect on the next boot."),
        ))
    );
    assert_eq!(
        s.count(&format!(
            "helper boot {}",
            s.store.join("system-new").display()
        )),
        1
    );
    assert_eq!(s.link("system-profile"), s.store.join("system-new"));
    assert_eq!(s.link("current-system"), s.store.join("system-old"));
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert_eq!(main_lock(&worker), lock);
}

#[test]
fn a_home_only_apply_never_escalates_and_merges_nothing() {
    let (mut worker, log, s) = built("e2e-apply-home");
    let main_before = main_lock(&worker);

    worker.apply(ApplyMode::HomeOnly);

    assert_eq!(
        take(&log),
        vec![
            Seen::ClearPending,
            Seen::State("Applying"),
            Seen::Status("Applying updates".into()),
            Seen::ClearStatus,
            Seen::Info(
                "Update partially applied".into(),
                "Home was updated. The system update is still pending.".into()
            ),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(s.count("run0"), 0);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert_eq!(s.link("current-system"), s.store.join("system-old"));
    assert_eq!(main_lock(&worker), main_before);
    assert!(worker.cfg.state_file().exists());
}

/// Exit status 4 is a finished switch with failed units. Guards against
/// the wrong fix of treating every non-zero status as a failure, which
/// left the new system running with the lock unmerged and home stale.
#[test]
fn a_switch_that_exits_4_is_applied_with_a_caveat() {
    let (mut worker, log, s) = built("e2e-apply-status-4");
    let lock = pending_of(&worker).lock_hash;
    s.knob(
        "helper.units-failed",
        "activating the configuration...\n\
             warning: the following units failed: fwupd-refresh.service\n",
    );

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Error(
            "Update applied with a caveat".into(),
            "The system was activated, but these units failed during the switch: \
                 fwupd-refresh.service. Check them with `systemctl --failed`."
                .into(),
        ))
    );
    assert_eq!(main_lock(&worker), lock);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert!(worker.last_error.is_none());
    assert!(!worker.cfg.state_file().exists());
}

/// And the other side of that line: any other status is a failure, with
/// a report, nothing merged and home left alone.
#[test]
fn a_failed_switch_is_a_retryable_failure() {
    let (mut worker, log, s) = built("e2e-apply-switch-fail");
    let main_before = main_lock(&worker);
    s.knob("helper.fail", "error: the switch failed\n");

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        vec![
            Seen::ClearPending,
            Seen::State("Applying"),
            Seen::Status("Applying updates".into()),
            Seen::ClearStatus,
            Seen::HasError(true),
            Seen::Failure("Apply failed".into()),
            Seen::State("UpdatesAvailable"),
        ]
    );
    let report = worker.last_error.as_ref().unwrap();
    assert_eq!(report.operation, Operation::Apply(ApplyMode::Full));
    assert!(report.message.contains("the switch failed"));
    assert_eq!(s.count("systemd-run"), 0);
    assert_eq!(main_lock(&worker), main_before);
    assert!(worker.cfg.state_file().exists());
}

/// A dismissed polkit dialog is not a failure: nothing changed, nothing
/// is reported, and the update is still there to apply.
#[test]
fn a_declined_authentication_cancels_the_apply() {
    let (mut worker, log, s) = built("e2e-apply-declined");
    let main_before = main_lock(&worker);
    s.knob("run0.declined", "");

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        vec![
            Seen::ClearPending,
            Seen::State("Applying"),
            Seen::Status("Applying updates".into()),
            Seen::ClearStatus,
            Seen::Info(
                "Apply cancelled".into(),
                "Authentication was declined; nothing was changed.".into()
            ),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(s.count("helper"), 0);
    assert_eq!(s.count("systemd-run"), 0);
    assert_eq!(s.link("current-system"), s.store.join("system-old"));
    assert_eq!(s.home_profile(), s.store.join("home-old"));
    assert_eq!(main_lock(&worker), main_before);
    assert!(worker.last_error.is_none());
    assert!(pending_of(&worker).built());
}

/// `main` moving under a running apply stops the merge, not the apply:
/// the switch is done, home is activated, and the unmerged lock is the
/// caveat.
#[test]
fn a_failed_lock_merge_is_a_caveat_on_a_finished_apply() {
    let (mut worker, log, s) = built("e2e-apply-merge-fail");
    let lock = pending_of(&worker).lock_hash;
    s.knob("helper.moves-main", "");

    worker.apply(ApplyMode::Full);

    let seen = take(&log);
    let Some(Seen::Error(summary, body)) = seen.get(6) else {
        panic!("expected the caveat in {seen:?}");
    };
    assert_eq!(summary, "Update applied with a caveat");
    assert!(body.contains("main moved during the apply"), "{body}");
    assert!(
        body.contains("Merge branch 'nixos-update' manually."),
        "{body}"
    );
    assert_eq!(seen, applied(seen[6].clone()));
    assert_ne!(main_lock(&worker), lock);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert!(!worker.cfg.state_file().exists());
}

/// A checkout whose branch is not called `main` can be checked, built and
/// applied: the issue's acceptance criterion. The merge into the main branch
/// has to land before home activation, as for any other.
#[test]
fn a_checkout_on_another_main_branch_checks_builds_and_applies() {
    let (mut worker, log, repo) = fake_worker_on("e2e-trunk", "trunk");
    let s = StandIns::new(&worker);
    s.knob("update.lock", UPDATED_LOCK);

    worker.check(Trigger::Manual);
    assert!(matches!(worker.state, State::UpdatesAvailable(_)));
    assert_eq!(
        pending_of(&worker).main_rev,
        git::rev_parse(&repo, "trunk").unwrap()
    );

    worker.build(Trigger::Manual);
    assert!(pending_of(&worker).built());

    take(&log);
    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(main_lock(&worker), updated_lock_hash(&worker));
    assert_eq!(s.count("activate main-lock=updated"), 1);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert!(!worker.cfg.state_file().exists());
    assert!(worker.last_error.is_none());
}

/// The stale message names the configured branch, not a hard-coded one.
#[test]
fn a_moved_main_branch_is_named_in_the_stale_message() {
    let (mut worker, log, _s) = built_on("e2e-trunk-stale", "trunk");
    std::fs::write(worker.cfg.flake.join("other.txt"), "moved\n").unwrap();
    commit_all(&worker.cfg.flake, "trunk moves on");

    worker.apply(ApplyMode::Full);

    assert!(take(&log).contains(&Seen::Error(
        "Update no longer applies".into(),
        "trunk moved since the last check; run Check for updates again.".into()
    )));
}

/// A built update whose `main` moved is refused before anything is
/// escalated.
#[test]
fn applying_after_main_moves_is_refused_as_stale() {
    let (mut worker, log, s) = built("e2e-apply-stale");
    std::fs::write(worker.cfg.flake.join("other.txt"), "moved\n").unwrap();
    commit_all(&worker.cfg.flake, "main moves on");

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        vec![
            Seen::ClearPending,
            Seen::State("Applying"),
            Seen::Status("Applying updates".into()),
            Seen::ClearStatus,
            Seen::Error(
                "Update no longer applies".into(),
                "main moved since the last check; run Check for updates again.".into()
            ),
            Seen::State("Idle"),
        ]
    );
    assert_eq!(s.count("run0"), 0);
    assert_eq!(s.count("systemd-run"), 0);
    assert!(!worker.cfg.state_file().exists());
}

// Restore.

#[test]
fn a_built_update_is_restored_built_after_a_restart() {
    let (worker, _log, _s) = built("e2e-restore-built");
    let before = pending_of(&worker);
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    assert_eq!(pending_of(&worker), before);
}

/// The previous daemon was stopped by the very activation it started, so
/// it never said the update was applied; the new one does. Checked before
/// `main_rev`, which the merge legitimately moved -- moved here by hand.
#[test]
fn an_update_applied_before_a_restart_is_reported_once() {
    let (worker, _log, s) = built("e2e-restore-applied");
    s.point("current-system", "system-new");
    s.point("system-profile", "system-new");
    s.point("state/nix/profiles/home-manager", "home-new");
    std::fs::write(worker.cfg.flake.join("other.txt"), "merged\n").unwrap();
    commit_all(&worker.cfg.flake, "the merge moved main");
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(
        take(&log),
        vec![Seen::Info("Update applied".into(), SUMMARY.into())]
    );
    assert!(matches!(worker.state, State::Idle));
    assert!(!worker.cfg.state_file().exists());
}

/// A built update whose out-link is gone describes nothing applyable.
#[test]
fn a_built_update_without_its_out_links_is_discarded_on_restore() {
    let (worker, _log, _s) = built("e2e-restore-stale");
    std::fs::remove_file(worker.cfg.result_home()).unwrap();
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), Vec::<Seen>::new());
    assert!(matches!(worker.state, State::Idle));
    assert!(!worker.cfg.state_file().exists());
}

/// A check that fails after `ensure_worktree` has reset the worktree leaves
/// the out-links but not the lock they were built from. Restored, that is
/// stale: applying it would switch the system with nothing to merge.
#[test]
fn a_built_update_whose_lock_was_reset_by_a_failed_check_is_discarded_on_restore() {
    let (mut worker, log, s) = built("e2e-restore-lock-reset");
    s.knob("update.fail", "error: cannot fetch input\n");
    worker.check(Trigger::Manual);
    assert!(worker.last_error.is_some(), "the check should have failed");
    take(&log);
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), Vec::<Seen>::new());
    assert!(matches!(worker.state, State::Idle));
    assert!(!worker.cfg.state_file().exists());
    worker.apply(ApplyMode::Full);
    assert_eq!(s.count("run0"), 0);
    assert_eq!(s.count("helper"), 0);
}

/// The same, one step earlier: the daemon was not restarted, so the apply
/// itself has to notice that the lock it would merge is gone.
#[test]
fn applying_a_built_update_whose_lock_was_reset_is_refused_before_the_helper() {
    let (mut worker, log, s) = built("e2e-apply-lock-reset");
    git::git(
        &worker.cfg.worktree(),
        &["reset", "--hard", "-q", &worker.cfg.main_branch],
    )
    .unwrap();
    assert_eq!(
        git::hash_object(&worker.cfg.worktree(), "flake.lock").unwrap(),
        git::hash_object(&worker.cfg.flake, "flake.lock").unwrap()
    );

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        vec![
            Seen::ClearPending,
            Seen::State("Applying"),
            Seen::Status("Applying updates".into()),
            Seen::ClearStatus,
            Seen::Error(
                "Update no longer applies".into(),
                "The checked lock file is gone from the worktree; run Check for updates again."
                    .into()
            ),
            Seen::State("Idle"),
        ]
    );
    assert_eq!(s.count("run0"), 0);
    assert_eq!(s.count("helper"), 0);
    assert_eq!(s.count("systemd-run"), 0);
}

/// `main` moving past `main_rev` while the daemon was down makes the
/// persisted update stale, whatever the out-links still say.
#[test]
fn a_built_update_is_discarded_on_restore_when_main_moved() {
    let (worker, _log, _s) = built("e2e-restore-main-moved");
    std::fs::write(worker.cfg.flake.join("other.txt"), "moved\n").unwrap();
    commit_all(&worker.cfg.flake, "main moves on");
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), Vec::<Seen>::new());
    assert!(matches!(worker.state, State::Idle));
    assert!(!worker.cfg.state_file().exists());
}

/// Under autoBuild the announcement is the build's, so a build that never
/// finished leaves an update nobody was told about; quiet movement on top of
/// it must not inherit its inputs as "announced".
#[test]
fn quiet_movement_on_top_of_an_unannounced_auto_build_update_still_notifies() {
    let (mut worker, log, s) = quiet_worker("e2e-quiet-unannounced", FLAKE_UPDATE_LOG);
    worker.cfg.auto_build = true;
    s.knob(
        "build-home.fail",
        "@nix {\"action\":\"msg\",\"level\":0,\"msg\":\"error: builder for '/nix/store/x-home.drv' failed with exit code 1\"}\n",
    );

    worker.check(Trigger::Scheduled);
    let first = quiet(take(&log));
    assert!(first.contains(&Seen::Failure("Build failed".into())));
    assert!(!pending_of(&worker).built());

    std::fs::remove_file(s.dir.join("build-home.fail")).unwrap();
    s.knob("update.lock", "updated-again\n");
    s.knob("flake-update.log", &mixed_log());
    worker.check(Trigger::Scheduled);

    let second = quiet(take(&log));
    assert!(second.contains(&Seen::UpdatesAvailable {
        built: true,
        scheduled: true
    }));
    assert!(pending_of(&worker).built());
}

/// Guards the restart path on a main branch that is not `main`: a failed
/// `rev_parse` there maps to Stale and silently drops the pending update.
#[test]
fn a_built_update_on_another_main_branch_survives_a_restart() {
    let (worker, _log, _s) = built_on("e2e-trunk-restore-built", "trunk");
    let before = pending_of(&worker);
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    assert_eq!(pending_of(&worker), before);
}

/// The same for an unbuilt update, which also goes through the worktree
/// lock check.
#[test]
fn an_unbuilt_update_on_another_main_branch_survives_a_restart() {
    let (worker, _log, _s) = checked_on("e2e-trunk-restore-unbuilt", "trunk");
    let before = pending_of(&worker);
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    assert_eq!(pending_of(&worker), before);
}

/// A re-check of the same update after a restart goes through
/// `restore_worktree_lock`: on another main branch it must still say
/// "unchanged" rather than fail or offer the update afresh.
#[test]
fn a_re_check_after_a_restart_on_another_main_branch_is_unchanged() {
    let (worker, _log, _s) = checked_on("e2e-trunk-recheck", "trunk");
    let before = pending_of(&worker);
    let (mut worker, log) = restart(&worker);
    worker.restore();
    take(&log);

    worker.check(Trigger::Manual);

    assert_eq!(pending_of(&worker), before);
    assert!(take(&log)
        .iter()
        .any(|s| matches!(s, Seen::Info(t, _) if t == "No new changes")));
}

/// A scheduled check that hits the API rate limit puts a pending update back
/// through `restore_worktree_lock`. On another main branch that must still
/// find the branch, or the update is silently discarded.
#[test]
fn a_rate_limited_check_keeps_a_pending_update_on_another_main_branch() {
    let (mut worker, _log, s) = checked_on("e2e-trunk-rate-limit", "trunk");
    let before = pending_of(&worker);
    s.knob(
        "update.fail",
        "error: unable to download: HTTP error 403 (API rate limit exceeded)\n",
    );

    worker.check(Trigger::Scheduled);

    assert_eq!(pending_of(&worker), before);
    assert!(worker.cfg.state_file().exists());
}

// The remote (#8). Every origin is a bare repository next to the checkout,
// so no test reaches a real remote.

/// Give the worker's checkout an `origin` holding its main branch, the way
/// a clone would have one.
fn add_origin(worker: &Worker) -> PathBuf {
    let root = worker.cfg.flake.parent().unwrap();
    let origin = root.join("origin.git");
    let main = &worker.cfg.main_branch;
    git::git(
        root,
        &["init", "-q", "--bare", "-b", main, origin.to_str().unwrap()],
    )
    .unwrap();
    git::git(
        &worker.cfg.flake,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    )
    .unwrap();
    git::git(&worker.cfg.flake, &["push", "-q", "origin", main]).unwrap();
    origin
}

/// Another host's clone of `origin`, fresh.
fn clone_of(origin: &Path, name: &str) -> PathBuf {
    let root = origin.parent().unwrap();
    let clone = root.join(name);
    let _ = std::fs::remove_dir_all(&clone);
    git::git(
        root,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    )
    .unwrap();
    clone
}

/// Another host commits `contents` to `file` on main and pushes it. The
/// pushed commit.
fn push_from_another_host(origin: &Path, file: &str, contents: &str) -> String {
    let other = clone_of(origin, "other-host");
    std::fs::write(other.join(file), contents).unwrap();
    commit_all(&other, "committed on another host");
    git::git(&other, &["push", "-q", "origin", "HEAD"]).unwrap();
    git::rev_parse(&other, "HEAD").unwrap()
}

/// A daemon on another host: a clone of `origin` with a cache of its own.
fn worker_on_another_host(worker: &Worker, origin: &Path) -> (Worker, Log) {
    let flake = clone_of(origin, "second-host");
    for (k, v) in [
        ("user.name", "test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git::git(&flake, &["config", k, v]).unwrap();
    }
    let mut cfg = worker.cfg.clone();
    cfg.cache_dir = flake.parent().unwrap().join("second-host-cache");
    let _ = std::fs::remove_dir_all(&cfg.cache_dir);
    std::fs::create_dir_all(&cfg.cache_dir).unwrap();
    cfg.flake = flake;
    let log = Log::default();
    let worker = Worker::new(
        cfg,
        Box::new(RecordingNotify(log.clone())),
        Box::new(RecordingUi(log.clone())),
        None,
        Canceller::default(),
    );
    (worker, log)
}

fn main_rev(worker: &Worker) -> String {
    git::rev_parse(&worker.cfg.flake, &git::branch_ref(&worker.cfg.main_branch)).unwrap()
}

fn origin_main(origin: &Path) -> String {
    git::rev_parse(origin, "refs/heads/main").unwrap()
}

/// A remote that is ahead is the update: its commit is built and applied
/// as it is, no `nix flake update` runs, and the apply fast-forwards `main`
/// to that commit rather than committing a lock of its own.
#[test]
fn a_remote_that_is_ahead_is_adopted_instead_of_updating_the_lock() {
    let (mut worker, log, _repo) = fake_worker("e2e-adopt");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    // Only so the stand-in evaluates the remote's lock as the new side.
    s.knob("update.lock", UPDATED_LOCK);
    let pushed = push_from_another_host(&origin, "flake.lock", UPDATED_LOCK);
    let main_before = main_rev(&worker);

    worker.check(Trigger::Manual);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::Status("Checking for updates".into()),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::UpdatesAvailable {
                built: false,
                scheduled: false
            },
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(s.count("nix flake"), 0);
    let pending = pending_of(&worker);
    assert_eq!(pending.adopted.as_deref(), Some(pushed.as_str()));
    assert_eq!(pending.main_rev, main_before);
    assert_eq!(pending.lock_hash, updated_lock_hash(&worker));
    assert_eq!(pending.summary.short(), SUMMARY);
    // Evaluated at main's own lock, before the worktree moved.
    assert!(!pending.baseline_differs());
    assert!(pending.baseline.is_some());
    // A check moves nothing of the user's.
    assert_eq!(main_rev(&worker), main_before);
    assert_eq!(state::load_pending(&worker.cfg.state_file()), Some(pending));

    worker.build(Trigger::Manual);
    assert!(pending_of(&worker).built());
    take(&log);
    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(main_rev(&worker), pushed);
    assert_eq!(s.count("activate main-lock=updated"), 1);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
}

/// The issue's acceptance criterion: the first host updates, applies and
/// pushes; the second adopts that lock instead of generating its own.
#[test]
fn a_second_clone_adopts_the_lock_the_first_pushed() {
    let (mut first, _log, _repo) = fake_worker("e2e-two-hosts");
    first.cfg.auto_push = true;
    let s = StandIns::new(&first);
    let origin = add_origin(&first);
    // Cloned before the first host has anything to push.
    let (mut second, _log) = worker_on_another_host(&first, &origin);
    s.knob("update.lock", UPDATED_LOCK);

    first.check(Trigger::Manual);
    assert_eq!(pending_of(&first).adopted, None);
    first.build(Trigger::Manual);
    first.apply(ApplyMode::Full);
    assert!(matches!(first.state, State::Idle));
    assert_eq!(origin_main(&origin), main_rev(&first));
    let updates = s.count("nix flake");
    assert_eq!(updates, 1);

    second.check(Trigger::Manual);

    let pending = pending_of(&second);
    assert_eq!(s.count("nix flake"), updates);
    assert_eq!(pending.adopted.as_deref(), Some(main_rev(&first).as_str()));
    assert_eq!(pending.lock_hash, main_lock(&first));
}

/// Without `autoPush` nothing leaves the machine.
#[test]
fn without_auto_push_an_apply_pushes_nothing() {
    let (mut worker, _log, _s) = built("e2e-no-push");
    let origin = add_origin(&worker);
    let before = origin_main(&origin);

    worker.apply(ApplyMode::Full);

    assert!(matches!(worker.state, State::Idle));
    assert_eq!(main_lock(&worker), updated_lock_hash(&worker));
    assert_eq!(origin_main(&origin), before);
}

/// A push the remote refuses -- another host got there first -- does not
/// undo the apply; it is a caveat on it, like a failed merge.
#[test]
fn a_rejected_push_is_a_caveat_on_the_applied_update() {
    let (mut worker, log, s) = built("e2e-push-rejected");
    worker.cfg.auto_push = true;
    let origin = add_origin(&worker);
    let theirs = push_from_another_host(&origin, "other.txt", "theirs\n");

    worker.apply(ApplyMode::Full);

    let seen = take(&log);
    let Some(Seen::Error(summary, body)) = seen.get(6) else {
        panic!("expected the caveat in {seen:?}");
    };
    assert_eq!(summary, "Update applied with a caveat");
    assert!(body.contains("could not be pushed to origin"), "{body}");
    assert_eq!(seen, applied(seen[6].clone()));
    assert_eq!(main_lock(&worker), updated_lock_hash(&worker));
    assert_eq!(origin_main(&origin), theirs);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
}

/// Both sides committed: nothing to fast-forward, so the check is local.
#[test]
fn a_diverged_remote_leaves_the_check_local() {
    let (mut worker, _log, _repo) = fake_worker("e2e-diverged");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    push_from_another_host(&origin, "other.txt", "theirs\n");
    std::fs::write(worker.cfg.flake.join("mine.txt"), "mine\n").unwrap();
    commit_all(&worker.cfg.flake, "committed here");

    worker.check(Trigger::Manual);

    let pending = pending_of(&worker);
    assert_eq!(s.count("nix flake update"), 1);
    assert_eq!(pending.adopted, None);
    assert_eq!(pending.main_rev, main_rev(&worker));
    assert_eq!(pending.lock_hash, updated_lock_hash(&worker));
}

/// Local commits the remote does not have yet are not a reason to adopt
/// anything either.
#[test]
fn a_remote_that_is_behind_leaves_the_check_local() {
    let (mut worker, _log, _repo) = fake_worker("e2e-behind");
    let s = StandIns::new(&worker);
    add_origin(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    std::fs::write(worker.cfg.flake.join("mine.txt"), "mine\n").unwrap();
    commit_all(&worker.cfg.flake, "committed here");

    worker.check(Trigger::Manual);

    assert_eq!(s.count("nix flake update"), 1);
    assert_eq!(pending_of(&worker).adopted, None);
}

/// Offline: the fetch fails, and with nothing fetched before, the check
/// is today's local one -- not a failure.
#[test]
fn an_unreachable_remote_leaves_the_check_local() {
    let (mut worker, log, _repo) = fake_worker("e2e-unreachable");
    let s = StandIns::new(&worker);
    let nowhere = worker.cfg.flake.parent().unwrap().join("nowhere.git");
    git::git(
        &worker.cfg.flake,
        &["remote", "add", "origin", nowhere.to_str().unwrap()],
    )
    .unwrap();
    s.knob("update.lock", UPDATED_LOCK);

    worker.check(Trigger::Manual);

    assert!(take(&log).contains(&Seen::UpdatesAvailable {
        built: false,
        scheduled: false
    }));
    assert!(worker.last_error.is_none());
    assert_eq!(s.count("nix flake update"), 1);
    assert_eq!(pending_of(&worker).adopted, None);
}

/// Offline after a fetch that saw the remote move: what was fetched is
/// still the remote's lock, and adopting it beats minting a second one.
#[test]
fn an_unreachable_remote_still_offers_what_was_last_fetched() {
    let (mut worker, _log, _repo) = fake_worker("e2e-offline-fetched");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    let pushed = push_from_another_host(&origin, "flake.lock", UPDATED_LOCK);
    git::git(&worker.cfg.flake, &["fetch", "-q", "origin"]).unwrap();
    let nowhere = worker.cfg.flake.parent().unwrap().join("nowhere.git");
    git::git(
        &worker.cfg.flake,
        &["remote", "set-url", "origin", nowhere.to_str().unwrap()],
    )
    .unwrap();

    worker.check(Trigger::Manual);

    assert_eq!(s.count("nix flake"), 0);
    assert_eq!(
        pending_of(&worker).adopted.as_deref(),
        Some(pushed.as_str())
    );
}

/// The same remote commit is the same update: a scheduled re-check leaves
/// it built and says nothing, as for a lock bump of our own.
#[test]
fn a_re_check_of_an_adopted_update_is_unchanged_and_keeps_the_build() {
    let (mut worker, log, _repo) = fake_worker("e2e-adopt-unchanged");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    push_from_another_host(&origin, "flake.lock", UPDATED_LOCK);
    worker.check(Trigger::Manual);
    worker.build(Trigger::Manual);
    let before = pending_of(&worker);
    assert!(before.built());
    assert!(before.adopted.is_some());
    let dry_runs = s.count("nix build --dry-run");
    take(&log);

    worker.check(Trigger::Scheduled);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpdatesAvailable"),
        ]
    );
    assert_eq!(pending_of(&worker), before);
    assert!(worker.cfg.result_system().exists());
    assert_eq!(s.count("nix build --dry-run"), dry_runs);

    // And it survives a restart, worktree and all.
    let (mut worker, log) = restart(&worker);
    worker.restore();
    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    assert_eq!(pending_of(&worker), before);
}

/// A remote commit that changed only the configuration carries `main`'s
/// own lock, so once a later check has reset the worktree the lock alone
/// would still pass for the update. The apply is refused before anything
/// is escalated.
#[test]
fn an_adopted_update_whose_worktree_was_reset_is_refused_before_the_helper() {
    let (mut worker, log, _repo) = fake_worker("e2e-adopt-reset");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    push_from_another_host(&origin, "configuration.nix", "{ }\n");
    worker.check(Trigger::Manual);
    assert!(pending_of(&worker).adopted.is_some());
    worker.build(Trigger::Manual);
    assert!(pending_of(&worker).built());
    git::ensure_worktree(
        &worker.cfg.flake,
        &worker.cfg.worktree(),
        &worker.cfg.branch,
        &worker.cfg.main_branch,
    )
    .unwrap();
    take(&log);

    worker.apply(ApplyMode::Full);

    assert!(take(&log).contains(&Seen::Error(
        "Update no longer applies".into(),
        "The checked lock file is gone from the worktree; run Check for updates again.".into()
    )));
    assert_eq!(s.count("run0"), 0);
}

/// A quiet retry puts an adopted update back on its commit, not just its
/// lock back on `main`: the check that failed reset the worktree onto
/// `main` first. Here the remote has gone, so the check was a local one.
#[test]
fn a_rate_limited_check_keeps_an_adopted_update() {
    let (mut worker, _log, _repo) = fake_worker("e2e-adopt-rate-limit");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    let pushed = push_from_another_host(&origin, "other.txt", "theirs\n");
    worker.check(Trigger::Manual);
    let before = pending_of(&worker);
    assert_eq!(before.adopted.as_deref(), Some(pushed.as_str()));
    git::git(&worker.cfg.flake, &["remote", "remove", "origin"]).unwrap();
    s.knob(
        "update.fail",
        "error: unable to download: HTTP error 403 (API rate limit exceeded)\n",
    );

    worker.check(Trigger::Scheduled);

    assert_eq!(pending_of(&worker), before);
    assert_eq!(
        git::rev_parse(&worker.cfg.worktree(), "HEAD").unwrap(),
        pushed
    );
    assert!(worker.cfg.state_file().exists());
}

/// An unbuilt config-only adopted update whose worktree a later check
/// reset onto `main`: `main`'s lock is still there, so only the adopted
/// commit tells the build, and a restart, that the update is gone.
fn adopted_unbuilt_then_reset(name: &str) -> (Worker, Log, StandIns) {
    let (mut worker, log, _repo) = fake_worker(name);
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    push_from_another_host(&origin, "configuration.nix", "{ }\n");
    worker.check(Trigger::Manual);
    assert!(pending_of(&worker).adopted.is_some());
    let (flake, wt) = (&worker.cfg.flake, worker.cfg.worktree());
    git::ensure_worktree(flake, &wt, &worker.cfg.branch, &worker.cfg.main_branch).unwrap();
    take(&log);
    (worker, log, s)
}

#[test]
fn building_an_adopted_update_whose_worktree_was_reset_is_refused() {
    let (mut worker, log, s) = adopted_unbuilt_then_reset("e2e-adopt-reset-build");
    let builds = s.count("nix build");

    worker.build(Trigger::Manual);

    assert!(take(&log).contains(&Seen::Error(
        "Update no longer applies".into(),
        "The checked lock file is gone from the worktree; run Check for updates again.".into()
    )));
    assert_eq!(s.count("nix build"), builds);
}

#[test]
fn an_unbuilt_adopted_update_whose_worktree_was_reset_is_discarded_on_restore() {
    let (worker, _log, _s) = adopted_unbuilt_then_reset("e2e-adopt-reset-restore");
    let (mut worker, _log) = restart(&worker);

    worker.restore();

    assert!(matches!(worker.state, State::Idle));
    assert!(!worker.cfg.state_file().exists());
}

// A partial apply that got past the merge (#31).

/// What a failed apply shows: the banner, the failure, the update kept.
fn apply_failed() -> Vec<Seen> {
    vec![
        Seen::ClearPending,
        Seen::State("Applying"),
        Seen::Status("Applying updates".into()),
        Seen::ClearStatus,
        Seen::HasError(true),
        Seen::Failure("Apply failed".into()),
        Seen::State("UpdatesAvailable"),
    ]
}

/// A worker whose `mode` apply switched the system and merged the lock,
/// then failed in home activation. The knob is gone again, so the next
/// activation succeeds.
fn half_applied(name: &str, mode: ApplyMode) -> (Worker, Log, StandIns) {
    let (mut worker, log, s) = built(name);
    let lock = pending_of(&worker).lock_hash;
    s.knob("activate.fail", "error: activation failed\n");

    worker.apply(mode);

    assert_eq!(take(&log), apply_failed());
    // The output went to a file, not a pipe the daemon's death would break,
    // and the failure quotes it.
    let report = worker.last_error.as_ref().unwrap();
    assert!(
        report.message.contains("error: activation failed"),
        "{}",
        report.message
    );
    assert_eq!(main_lock(&worker), lock, "the merge precedes activation");
    assert_eq!(s.home_profile(), s.store.join("home-old"));
    assert!(worker.cfg.state_file().exists());
    std::fs::remove_file(s.dir.join("activate.fail")).unwrap();
    (worker, log, s)
}

#[test]
fn a_home_activation_that_fails_after_the_merge_is_resumed_by_a_retry() {
    let (mut worker, log, s) = half_applied("e2e-partial-retry", ApplyMode::Full);

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.count("helper"), 1, "the switch is not repeated");
    assert_eq!(s.count("systemd-run"), 2);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert_eq!(main_lock(&worker), updated_lock_hash(&worker));
    assert!(!worker.cfg.state_file().exists());
}

/// `boot` leaves the running system alone, so the OS half is recognised by
/// the profile alone.
#[test]
fn a_home_and_boot_apply_whose_home_failed_is_resumed_by_a_retry() {
    let (mut worker, log, s) = half_applied("e2e-partial-boot", ApplyMode::HomeAndBoot);

    worker.apply(ApplyMode::HomeAndBoot);

    assert_eq!(
        take(&log),
        applied(Seen::Info(
            "Update applied".into(),
            format!("{SUMMARY}. The system generation takes effect on the next boot."),
        ))
    );
    assert_eq!(s.count("helper"), 1, "the boot entry is not set again");
    assert_eq!(s.home_profile(), s.store.join("home-new"));
}

#[test]
fn a_home_activation_that_fails_after_the_merge_is_resumed_after_a_restart() {
    let (worker, _log, s) = half_applied("e2e-partial-restart", ApplyMode::Full);
    let before = pending_of(&worker);
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    assert_eq!(pending_of(&worker).system_path, before.system_path);
    assert!(pending_of(&worker).built());

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.count("helper"), 1, "the switch is not repeated");
    assert_eq!(s.home_profile(), s.store.join("home-new"));
    assert!(!worker.cfg.state_file().exists());
}

/// After the merge `main`'s own lock is the update's, so a check finds
/// nothing to bump. That is not "up to date" while home is still pending:
/// the half-applied update stays, built, and the retry finishes it.
#[test]
fn a_check_after_a_partial_apply_keeps_the_update() {
    let (mut worker, log, s) = half_applied("e2e-partial-check", ApplyMode::Full);
    let before = pending_of(&worker);

    worker.check(Trigger::Scheduled);

    assert_eq!(
        take(&log),
        vec![
            Seen::State("Checking"),
            Seen::ClearStatus,
            Seen::ClearFailure,
            Seen::HasError(false),
            Seen::State("UpdatesAvailable"),
        ]
    );
    let after = pending_of(&worker);
    assert!(after.built());
    assert_eq!(after.main_rev, before.main_rev);
    assert_eq!(after.lock_hash, before.lock_hash);
    assert!(worker.cfg.result_system().exists());

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.home_profile(), s.store.join("home-new"));
}

/// The merge is the one move of `main` a retry forgives. A commit on top of
/// it is still a stale update, refused before anything runs.
#[test]
fn main_moving_past_a_partial_merge_is_still_stale() {
    let (mut worker, log, s) = half_applied("e2e-partial-moved", ApplyMode::Full);
    std::fs::write(worker.cfg.flake.join("other.txt"), "moved\n").unwrap();
    commit_all(&worker.cfg.flake, "main moves on");

    worker.apply(ApplyMode::Full);

    assert!(take(&log).contains(&Seen::Error(
        "Update no longer applies".into(),
        "main moved since the last check; run Check for updates again.".into()
    )));
    assert_eq!(s.count("systemd-run"), 1);
    assert_eq!(s.home_profile(), s.store.join("home-old"));
    assert!(!worker.cfg.state_file().exists());
}

#[test]
fn main_moving_past_a_partial_merge_is_discarded_on_restore() {
    let (worker, _log, _s) = half_applied("e2e-partial-moved-restore", ApplyMode::Full);
    std::fs::write(worker.cfg.flake.join("other.txt"), "moved\n").unwrap();
    commit_all(&worker.cfg.flake, "main moves on");
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), Vec::<Seen>::new());
    assert!(matches!(worker.state, State::Idle));
    assert!(!worker.cfg.state_file().exists());
}

/// For an adopted update the merge fast-forwards `main` to the adopted
/// commit, which is just as much the update's own.
#[test]
fn an_adopted_update_whose_home_failed_is_resumed_after_a_restart() {
    let (mut worker, log, _repo) = fake_worker("e2e-partial-adopted");
    let s = StandIns::new(&worker);
    let origin = add_origin(&worker);
    s.knob("update.lock", UPDATED_LOCK);
    let adopted = push_from_another_host(&origin, "flake.lock", UPDATED_LOCK);
    worker.check(Trigger::Manual);
    worker.build(Trigger::Manual);
    assert_eq!(
        pending_of(&worker).adopted.as_deref(),
        Some(adopted.as_str())
    );
    s.knob("activate.fail", "error: activation failed\n");
    take(&log);

    worker.apply(ApplyMode::Full);

    assert_eq!(take(&log), apply_failed());
    assert_eq!(main_rev(&worker), adopted);
    std::fs::remove_file(s.dir.join("activate.fail")).unwrap();
    let (mut worker, log) = restart(&worker);
    worker.restore();
    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
    assert_eq!(s.count("helper"), 1);
    assert_eq!(s.home_profile(), s.store.join("home-new"));
}

// Restart needed (#14).

/// Booted on `system-old`'s kernel, with `system-new` on `new_kernel`, and
/// the update checked and built.
fn built_with_kernels(name: &str, new_kernel: &str) -> (Worker, Log, StandIns) {
    let (mut worker, log, _repo) = fake_worker(name);
    let s = StandIns::new(&worker);
    s.kernel("system-old", "6.12.4");
    s.kernel("system-new", new_kernel);
    s.knob("update.lock", UPDATED_LOCK);
    worker.restore();
    worker.check(Trigger::Manual);
    worker.build(Trigger::Manual);
    assert!(pending_of(&worker).built());
    take(&log);
    (worker, log, s)
}

#[test]
fn a_build_on_the_same_kernel_needs_no_restart() {
    let (mut worker, log, _s) = built_with_kernels("e2e-same-kernel", "6.12.4");
    let pending = pending_of(&worker);
    assert!(!pending.restart_needed);
    assert_eq!(pending.default_mode(), ApplyMode::Full);
    assert!(!pending.status_line().contains("restart"));
    assert_eq!(
        pending.review_request("h").modes,
        ApplyMode::MENU_ORDER.to_vec()
    );

    worker.apply(ApplyMode::Full);

    assert_eq!(
        take(&log),
        applied(Seen::Info("Update applied".into(), SUMMARY.into()))
    );
}

/// The kernel changes: the build says so, persists it, and the default
/// moves to the next boot; applying that leaves a restart pending, which
/// the outcome and the frontend both carry.
#[test]
fn a_build_that_changes_the_kernel_needs_a_restart() {
    let (mut worker, log, s) = built_with_kernels("e2e-new-kernel", "6.12.9");
    let pending = pending_of(&worker);
    assert!(pending.restart_needed);
    assert_eq!(
        state::load_pending(&worker.cfg.state_file()),
        Some(pending.clone())
    );
    let request = pending.review_request("h");
    assert!(request.restart_needed);
    assert_eq!(request.modes[0], ApplyMode::HomeAndBoot);
    assert!(pending.status_line().ends_with("\u{00b7} needs restart"));

    worker.apply(pending.default_mode());

    let mut expected = applied(Seen::Info(
        "Update applied".into(),
        format!(
            "{SUMMARY}. The system generation takes effect on the next boot. \
             Restart to finish: the kernel changed."
        ),
    ));
    // Recomputed on the outcome, ahead of what it says.
    expected.insert(4, Seen::RestartPending(true));
    assert_eq!(take(&log), expected);
    assert_eq!(s.link("system-profile"), s.store.join("system-new"));
    assert_eq!(s.link("current-system"), s.store.join("system-old"));
}

/// A full switch on a new kernel is applied as asked; the restart is still
/// what finishes it.
#[test]
fn a_full_switch_to_a_new_kernel_says_to_restart() {
    let (mut worker, log, _s) = built_with_kernels("e2e-new-kernel-full", "6.12.9");

    worker.apply(ApplyMode::Full);

    let mut expected = applied(Seen::Info(
        "Update applied".into(),
        format!("{SUMMARY}. Restart to finish: the kernel changed."),
    ));
    expected.insert(4, Seen::RestartPending(true));
    assert_eq!(take(&log), expected);
}

/// Restart pending is computed, not stored: a daemon started on a profile
/// that boots another kernel says so, and the boot into it clears it at
/// the next check.
#[test]
fn a_pending_restart_is_noticed_at_startup_and_cleared_by_the_boot() {
    let (mut worker, log, _repo) = fake_worker("e2e-restart-pending");
    let s = StandIns::new(&worker);
    s.kernel("system-old", "6.12.4");
    s.kernel("system-new", "6.12.9");
    s.point("system-profile", "system-new");
    s.point("current-system", "system-new");

    worker.restore();
    assert_eq!(take(&log), vec![Seen::RestartPending(true)]);
    // Only a change is pushed.
    worker.restore();
    assert_eq!(take(&log), vec![]);

    s.point("booted-system", "system-new");
    worker.check(Trigger::Manual);
    let seen = take(&log);
    assert!(seen.contains(&Seen::RestartPending(false)), "{seen:?}");
    assert!(matches!(worker.state, State::UpToDate { .. }));
}

/// The daemon the home activation restarted reports the apply -- and, the
/// kernel having changed, the restart that finishes it.
#[test]
fn an_update_applied_before_a_restart_says_to_restart_when_the_kernel_changed() {
    let (worker, _log, s) = built_with_kernels("e2e-restore-new-kernel", "6.12.9");
    s.point("current-system", "system-new");
    s.point("system-profile", "system-new");
    s.point("state/nix/profiles/home-manager", "home-new");
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(
        take(&log),
        vec![
            Seen::RestartPending(true),
            Seen::Info(
                "Update applied".into(),
                format!("{SUMMARY}. Restart to finish: the kernel changed.")
            ),
        ]
    );
}

/// A state.json from before #14 has no `restart_needed`; it still loads,
/// and the built update it describes is judged against the booted kernel
/// on the way in.
#[test]
fn a_state_file_from_before_restart_needed_still_restores() {
    let (worker, _log, _s) = built_with_kernels("e2e-restore-old-state", "6.12.9");
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(worker.cfg.state_file()).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("restart_needed");
    std::fs::write(worker.cfg.state_file(), json.to_string()).unwrap();
    let (mut worker, log) = restart(&worker);

    worker.restore();

    assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    assert!(pending_of(&worker).restart_needed);
}

/// A reboot onto the new kernel while the update waits (booting a
/// generation staged by hand, say) is noticed by the next re-check.
#[test]
fn a_re_check_judges_the_restart_again() {
    let (mut worker, log, s) = built_with_kernels("e2e-recheck-kernel", "6.12.9");
    assert!(pending_of(&worker).restart_needed);
    s.point("booted-system", "system-new");

    worker.check(Trigger::Scheduled);

    assert!(matches!(worker.state, State::UpdatesAvailable(_)));
    assert!(!pending_of(&worker).restart_needed);
    take(&log);
}

/// A system the apply unit can name. The stand-in store's leaves cannot be
/// named (they are not in /nix/store), so these call the system half
/// directly; how its outcome then reads to the user is the run0 tests'.
const UNIT_SYSTEM: &str =
    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-test-host-26.05";
const UNIT_START: &str = "systemctl start nixos-update-apply@switch:0123456789abcdfghijklmnpqrsvwxyz-nixos-system-test-host-26.05.service";

/// Without the NixOS module the template is missing, and the system half
/// goes through run0 exactly as it did before there was a unit.
#[test]
fn without_the_unit_the_system_half_goes_through_run0() {
    let (worker, _log, _repo) = fake_worker("unit-absent");
    let s = StandIns::new(&worker);

    let outcome = worker.run_system_helper("switch", UNIT_SYSTEM).unwrap();

    assert_eq!(outcome, HelperOutcome::Done { warning: None });
    assert_eq!(
        s.calls(),
        vec![
            "systemctl cat --no-pager nixos-update-apply@.service".to_string(),
            format!(
                "run0 --pipe {} switch {UNIT_SYSTEM}",
                s.dir.join("bin/helper").display()
            ),
            format!("helper switch {UNIT_SYSTEM}"),
        ]
    );
}

/// A masked template exits 0 from `systemctl cat` too, printing only that it
/// is masked. It is not installed: the apply goes through run0.
#[test]
fn a_masked_unit_falls_back_to_run0() {
    let (worker, _log, _repo) = fake_worker("unit-masked");
    let s = StandIns::new(&worker);
    s.knob("unit.masked", "");

    let outcome = worker.run_system_helper("switch", UNIT_SYSTEM).unwrap();

    assert_eq!(outcome, HelperOutcome::Done { warning: None });
    assert_eq!(s.count("systemctl start"), 0);
    assert_eq!(s.count("run0"), 1);
}

/// With the module the unit is started instead, by a name that carries the
/// action and the store path, and run0 is never involved.
#[test]
fn with_the_unit_the_system_half_starts_it_instead_of_run0() {
    let (worker, _log, _repo) = fake_worker("unit-switch");
    let s = StandIns::new(&worker);
    s.knob("unit.installed", "");

    let outcome = worker.run_system_helper("switch", UNIT_SYSTEM).unwrap();

    assert_eq!(outcome, HelperOutcome::Done { warning: None });
    assert_eq!(
        s.calls(),
        vec![
            "systemctl cat --no-pager nixos-update-apply@.service",
            UNIT_START,
            "systemctl list-units --state=failed --plain --no-legend --no-pager --full",
        ]
    );
}

/// The unit counts the switch's status 4 as success, so the failed units
/// are asked for afterwards -- and become the same caveat as through run0,
/// leaving out the apply unit's own instances.
#[test]
fn failed_units_after_a_unit_switch_are_the_status_4_caveat() {
    let (worker, _log, _repo) = fake_worker("unit-units-failed");
    let s = StandIns::new(&worker);
    s.knob("unit.installed", "");
    s.knob(
        "failed-units",
        "fwupd-refresh.service loaded failed failed Refresh fwupd metadata\n\
         nixos-update-apply@boot:x-nixos-system-y.service loaded failed failed Apply\n\
         polkit.service loaded failed failed Authorization Manager\n",
    );

    let outcome = worker.run_system_helper("switch", UNIT_SYSTEM).unwrap();

    let HelperOutcome::Done {
        warning: Some(warning),
    } = outcome
    else {
        panic!("expected a finished switch with a warning, got {outcome:?}");
    };
    assert!(
        warning.contains("fwupd-refresh.service, polkit.service."),
        "{warning}"
    );
    assert!(!warning.contains("nixos-update-apply@"), "{warning}");
}

/// `boot` activates nothing, so it has no failed units to report and they
/// are not asked for.
#[test]
fn a_unit_boot_does_not_ask_for_failed_units() {
    let (worker, _log, _repo) = fake_worker("unit-boot");
    let s = StandIns::new(&worker);
    s.knob("unit.installed", "");
    s.knob(
        "failed-units",
        "fwupd-refresh.service loaded failed failed x\n",
    );

    let outcome = worker.run_system_helper("boot", UNIT_SYSTEM).unwrap();

    assert_eq!(outcome, HelperOutcome::Done { warning: None });
    assert_eq!(s.count("systemctl list-units"), 0);
    assert_eq!(s.count("systemctl start nixos-update-apply@boot:"), 1);
}

/// A dismissed prompt exits 4 from systemctl too. It is a declined apply,
/// never mistaken for the switch's own status 4.
#[test]
fn a_declined_unit_prompt_is_declined_not_a_finished_switch() {
    let (worker, _log, _repo) = fake_worker("unit-declined");
    let s = StandIns::new(&worker);
    s.knob("unit.installed", "");
    s.knob("systemctl.declined", "");

    let outcome = worker.run_system_helper("switch", UNIT_SYSTEM).unwrap();

    assert_eq!(outcome, HelperOutcome::Declined);
    assert_eq!(s.count("systemctl list-units"), 0);
    assert_eq!(s.count("run0"), 0);
}

/// A failed job is a failed apply, quoting systemctl, which names the unit
/// and where its log is.
#[test]
fn a_failed_unit_is_a_failed_system_half() {
    let (worker, _log, _repo) = fake_worker("unit-fail");
    let s = StandIns::new(&worker);
    s.knob("unit.installed", "");
    s.knob(
        "systemctl.fail",
        "Job for nixos-update-apply@switch:x.service failed because the control process \
         exited with error code.\nSee \"journalctl -xeu nixos-update-apply@switch:x.service\" \
         for details.\n",
    );

    let err = worker
        .run_system_helper("switch", UNIT_SYSTEM)
        .unwrap_err()
        .to_string();

    assert!(err.starts_with("system switch failed:"), "{err}");
    assert!(err.contains("journalctl -xeu"), "{err}");
    assert_eq!(s.count("run0"), 0);
}

/// A path the unit cannot name is refused before anything is started, and
/// not quietly handed to run0 instead.
#[test]
fn a_path_the_unit_cannot_name_starts_nothing() {
    let (worker, _log, _repo) = fake_worker("unit-refused");
    let s = StandIns::new(&worker);
    s.knob("unit.installed", "");

    let err = worker
        .run_system_helper("switch", "/nix/store/abc-nixos-system-x/../../tmp/y")
        .unwrap_err()
        .to_string();

    assert!(err.contains("refusing"), "{err}");
    assert_eq!(s.count("systemctl start"), 0);
    assert_eq!(s.count("run0"), 0);
    assert_eq!(s.count("helper"), 0);
}
