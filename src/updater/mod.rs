mod boot;
mod diff;
mod git;
mod inputs;
mod message;
mod nix;
mod plan;
mod progress;
mod roots;
mod system_unit;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use nixos_update_manager::{BuildPlan, InputChange, PackageChange, Scope};

use crate::cancel::{CancelReason, Canceller};
use crate::config::Config;
use crate::icons::Icon;
use crate::notify::{Notify, ProgressDisplay};
use crate::review::Reviewer;
use crate::state::{self, Baseline, PendingUpdate, Progress, State, Summary};
use crate::troubleshoot::{self, Action, ErrorReport, Operation};
use crate::ui::Ui;
use crate::ApplyMode;

/// Strip SGR escapes from one line of nix output. Nix colours its diffs and
/// its lock-file log, and both parsers want the text underneath.
///
/// Nix omits colour when stderr is not a tty, which it is not under
/// `Command::output()`, but a future nix could change its mind and the cost of
/// being wrong is a parser that silently matches nothing.
pub(super) fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&n) = chars.peek() {
                    chars.next();
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

// Both outcome enums carry a whole `PendingUpdate` in one variant and next to
// nothing in the others. Each is built once per operation and matched straight
// away, so the size difference costs nothing worth boxing for.
#[allow(clippy::large_enum_variant)]
enum CheckOutcome {
    UpToDate,
    /// The lock moved, but to exactly where the pending update already is.
    /// The pending update -- built or not -- is left alone.
    Unchanged,
    Updates(PendingUpdate),
}

#[allow(clippy::large_enum_variant)]
enum BuildOutcome {
    Built(PendingUpdate),
    Cancelled(CancelReason),
    /// The pending update no longer matches reality; a fresh check is needed.
    Stale {
        message: String,
    },
}

/// What the privileged helper should do to the OS, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemAction {
    None,
    Switch,
    Boot,
}

/// `ApplyMode` now lives in the shared library (the dialog needs it too), and
/// an inherent impl has to be in the defining crate -- so what is private to
/// the updater hangs off an extension trait instead. `describe()` moved to the
/// library with the type.
trait ApplyModeExt {
    fn system_action(self) -> SystemAction;
    fn includes_home(self) -> bool;
}

impl ApplyModeExt for ApplyMode {
    fn system_action(self) -> SystemAction {
        match self {
            ApplyMode::Full | ApplyMode::SystemOnly => SystemAction::Switch,
            ApplyMode::HomeAndBoot => SystemAction::Boot,
            ApplyMode::HomeOnly => SystemAction::None,
        }
    }

    fn includes_home(self) -> bool {
        !matches!(self, ApplyMode::SystemOnly)
    }
}

/// Turn one parsed diff into the wire rows the dialog renders.
fn flatten(
    diffs: &BTreeMap<String, diff::PackageDiff>,
    scope: Scope,
) -> impl Iterator<Item = PackageChange> + '_ {
    diffs.iter().map(move |(name, d)| PackageChange {
        name: name.clone(),
        change: d.change,
        before: d.before.clone(),
        after: d.after.clone(),
        size: d.size.clone(),
        scope,
    })
}

/// What a `state.json` left by a previous daemon means on startup.
enum Persisted {
    /// Still pending; restore it.
    Pending,
    /// Both parts are what the system runs: the previous daemon finished the
    /// apply but was stopped before it could report it.
    Applied,
    /// Does not match reality any more; discard it.
    Stale,
}

enum ApplyOutcome {
    Applied {
        os_done: bool,
        home_done: bool,
        /// Things that went wrong without undoing the apply: a switch that
        /// finished with failed units, a lock bump that could not be merged.
        caveats: Vec<String>,
    },
    /// The authentication dialog was declined; nothing changed.
    Cancelled,
    /// The pending update no longer matches reality; a fresh check is needed.
    Stale { message: String },
}

/// Pushes a build's progress to the frontend and the progress notification,
/// throttled to a change of a whole percent and at most once a second.
///
/// The throttle is not cosmetic: a five-path build emits close to seven
/// thousand log records, and every `tray.update` makes ksni re-hash every
/// pixmap it serves. It stays here rather than in the frontend so that every
/// [`Ui`] gets it for free. Boundaries (the start, between the two builds,
/// the end) are reported unconditionally so the display never lags at a
/// milestone.
struct Reporter<'a> {
    ui: &'a dyn Ui,
    notification: Option<Box<dyn ProgressDisplay>>,
    last: Instant,
    last_pct: Option<u8>,
}

impl<'a> Reporter<'a> {
    fn new(ui: &'a dyn Ui, notifier: &dyn Notify, first: &Progress, quiet: bool) -> Self {
        ui.progress(first);
        Self {
            ui,
            notification: if quiet {
                None
            } else {
                notifier.progress(first)
            },
            last: Instant::now(),
            last_pct: Some(first.percent()),
        }
    }

    fn report(&mut self, progress: &Progress, force: bool) {
        let pct = progress.percent();
        if !force && (self.last_pct == Some(pct) || self.last.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.ui.progress(progress);
        if let Some(notification) = &mut self.notification {
            notification.update(progress);
        }
        self.last = Instant::now();
        self.last_pct = Some(pct);
    }

    /// Take the progress notification down. Whatever follows -- ready to
    /// apply, cancelled, failed -- is its own notification.
    fn finish(self) {
        if let Some(notification) = self.notification {
            notification.close();
        }
    }
}

/// What asked for an operation. A scheduled one is quiet: it reports what is
/// new, never that it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Manual,
    Scheduled,
}

/// GitHub's unauthenticated budget is counted per hour, so a rate-limited
/// check is retried no later than this.
const RATE_LIMIT_RETRY: Duration = Duration::from_secs(3600);
/// Consecutive rate-limited scheduled checks retried without a word. The next
/// one is reported as an ordinary failure: a flake that is over the budget at
/// every check would otherwise never say that it has stopped checking.
const QUIET_RATE_LIMITS: u32 = 3;
/// The failure notification's body for a rate limit, in place of the tail of
/// nix's error, which is a JSON blob.
const RATE_LIMIT_BODY: &str = "GitHub's API rate limit was reached while updating flake \
    inputs. A GitHub token in nix's access-tokens setting raises it.";

/// The worker loop's timers: the periodic check, if one is configured, and
/// the re-poll of a refused apply so the tray clears itself once the checkout
/// is fixed. Plain arithmetic over `Instant`s, so it can be tested.
///
/// Kept in the daemon rather than in a systemd timer on purpose. The schedule
/// has to know the daemon's state -- never during a build or apply, not while
/// blocked, and reset by a manual check -- and the daemon has no control
/// socket a timer could poke; its lifetime already is the session.
#[derive(Debug, Clone)]
struct Schedule {
    interval: Option<Duration>,
    next_check: Option<Instant>,
    blocked_poll: Option<Instant>,
}

impl Schedule {
    const BLOCKED_POLL: Duration = Duration::from_secs(30);
    /// The longest the loop sleeps with nothing due. Bounded because
    /// `Instant + Duration::MAX` panics, and a spurious wake-up costs nothing.
    const IDLE: Duration = Duration::from_secs(3600);

    fn new(interval: Option<Duration>, now: Instant) -> Self {
        let mut schedule = Self {
            interval,
            next_check: None,
            blocked_poll: None,
        };
        schedule.arm_check(now);
        schedule
    }

    /// Start the interval over, from now. Called after every check, whoever
    /// asked for it, so a manual check pushes the next scheduled one out.
    /// An interval too long to represent as an `Instant` never comes due,
    /// rather than panicking the way `now + interval` would.
    fn arm_check(&mut self, now: Instant) {
        self.next_check = self.interval.and_then(|interval| now.checked_add(interval));
    }

    /// Like `arm_check`, but no later than `RATE_LIMIT_RETRY` from now: the
    /// budget that refused this check is refilled within the hour.
    fn arm_retry(&mut self, now: Instant) {
        self.next_check = self
            .interval
            .map(|interval| interval.min(RATE_LIMIT_RETRY))
            .and_then(|delay| now.checked_add(delay));
    }

    fn check_due(&self, now: Instant) -> bool {
        self.next_check.is_some_and(|at| at <= now)
    }

    fn arm_blocked_poll(&mut self, now: Instant) {
        self.blocked_poll = Some(now + Self::BLOCKED_POLL);
    }

    fn clear_blocked_poll(&mut self) {
        self.blocked_poll = None;
    }

    fn blocked_poll_due(&self, now: Instant) -> bool {
        self.blocked_poll.is_some_and(|at| at <= now)
    }

    /// How long the loop may sleep before something is due.
    fn wakeup(&self, now: Instant) -> Duration {
        [self.next_check, self.blocked_poll]
            .into_iter()
            .flatten()
            .map(|at| at.saturating_duration_since(now))
            .min()
            .unwrap_or(Self::IDLE)
            .min(Self::IDLE)
    }
}

pub struct Worker {
    cfg: Config,
    notifier: Box<dyn Notify>,
    /// The tray, in the daemon; a recording fake in the tests.
    ui: Box<dyn Ui>,
    state: State,
    schedule: Schedule,
    /// The last failure, whichever operation it came from. Deliberately not
    /// persisted alongside `PendingUpdate`: the report quotes this boot's
    /// journal, which would not survive a restart to describe.
    last_error: Option<ErrorReport>,
    /// None when no dialog binary was found, in which case the tray also omits
    /// the Review entry.
    review: Option<Reviewer>,
    /// Shared with the tray, which is the only thing that can stop a build.
    canceller: Canceller,
    /// Consecutive scheduled checks that hit GitHub's rate limit and were
    /// retried quietly. Reset by any check that gets an answer.
    rate_limited_checks: u32,
    /// The system profile boots a kernel the running system did not (#14):
    /// an applied update -- or a switch by any other tool -- is waiting on a
    /// restart. Computed, never persisted: it is a few readlinks, and the
    /// next boot answers it by itself. What the frontend was last told.
    restart_pending: bool,
}

impl Worker {
    pub fn new(
        cfg: Config,
        notifier: Box<dyn Notify>,
        ui: Box<dyn Ui>,
        review: Option<Reviewer>,
        canceller: Canceller,
    ) -> Self {
        let schedule = Schedule::new(cfg.check_interval, Instant::now());
        Self {
            cfg,
            notifier,
            ui,
            state: State::Idle,
            schedule,
            last_error: None,
            review,
            canceller,
            rate_limited_checks: 0,
            restart_pending: false,
        }
    }

    /// The daemon is quitting. Every notification it holds open is either a
    /// stage that is no longer under way or a button wired to a channel with
    /// nobody left to read it, so none of them outlive the tray -- which is
    /// why they are closed first and the frontend is shut down after.
    pub fn shutdown(&self) {
        self.notifier.close_all();
        self.ui.shutdown();
    }

    /// How long the main loop may wait for a command before calling
    /// [`Worker::tick`].
    pub fn next_wakeup(&self) -> Duration {
        self.schedule.wakeup(Instant::now())
    }

    /// The timers fired. A blocked checkout is re-inspected; a due scheduled
    /// check runs unless something else is going on, in which case it is
    /// simply pushed out by one interval.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.schedule.blocked_poll_due(now) {
            self.schedule.clear_blocked_poll();
            self.refresh_blocked();
        }
        if self.schedule.check_due(now) {
            if self.busy() || matches!(self.state, State::Blocked { .. }) {
                self.schedule.arm_check(now);
            } else {
                self.check(Trigger::Scheduled);
            }
        }
    }

    /// Why applying `p` would be refused, or `None` when it may go ahead.
    ///
    /// Check and build never ask: they read only committed `main`, through
    /// the worktree. Only an apply can do harm, by replacing live work with a
    /// system built from `main` -- see [`apply_refusal`].
    fn apply_refusal(&self, p: &PendingUpdate) -> Result<Option<String>> {
        let lock_dirty = git::path_dirty(&self.cfg.flake, "flake.lock")?;
        let porcelain = git::status_porcelain(&self.cfg.flake)?;
        Ok(apply_refusal(
            &self.cfg.flake,
            &self.cfg.main_branch,
            lock_dirty,
            git::changes_summary(&porcelain).as_deref(),
            self.drift(p),
        ))
    }

    /// How what is running now relates to `p`'s baseline. A half counts as
    /// matching when it runs the baseline, or the update's own build (that
    /// part of it is already applied), or -- home only -- when there is no
    /// home profile to compare with at all.
    fn drift(&self, p: &PendingUpdate) -> Drift {
        match &p.baseline {
            None => Drift::Unknown,
            Some(baseline) if self.baseline_differs(baseline, p).is_empty() => Drift::Matches,
            Some(_) => Drift::Differs,
        }
    }

    fn baseline_differs(&self, baseline: &Baseline, p: &PendingUpdate) -> Vec<Scope> {
        let runs = |running: Option<PathBuf>, base: &str, built: &Option<String>| {
            running.is_some_and(|running| {
                running == Path::new(base)
                    || built.as_deref().is_some_and(|b| running == Path::new(b))
            })
        };
        let mut differs = Vec::new();
        if !runs(
            std::fs::canonicalize(current_system()).ok(),
            &baseline.system,
            &p.system_path,
        ) {
            differs.push(Scope::System);
        }
        if let Some(profile) = self.cfg.home_profile() {
            if !runs(
                std::fs::canonicalize(profile).ok(),
                &baseline.home,
                &p.home_path,
            ) {
                differs.push(Scope::Home);
            }
        }
        differs
    }

    /// Compare `p`'s baseline with what is running now, which can change
    /// under an update without `main` moving: a rollback, or a switch by hand.
    fn compare_baseline(&self, mut p: PendingUpdate) -> PendingUpdate {
        if let Some(baseline) = &p.baseline {
            let differs = self.baseline_differs(baseline, &p);
            if let Some(baseline) = &mut p.baseline {
                baseline.differs = differs;
            }
        }
        p
    }

    /// Whether `p`'s built system boots another kernel than the running one
    /// did, judged again: what was booted changes under a pending update with
    /// a reboot, and a state.json from before #14 never recorded it.
    fn judge_restart(&self, mut p: PendingUpdate) -> PendingUpdate {
        if let Some(system) = &p.system_path {
            p.restart_needed = boot::needs_restart(&self.cfg.booted_system, Path::new(system));
        }
        p
    }

    /// Notified on the transition only: the timer re-polls without nagging.
    fn enter_blocked(&mut self, reason: String) {
        let already = matches!(self.state, State::Blocked { .. });
        if !already {
            self.notifier.blocked(&reason);
        }
        self.set_state(State::Blocked { reason });
        self.schedule.arm_blocked_poll(Instant::now());
    }

    /// Leave the blocked state through [`Worker::restore`], which puts the
    /// persisted pending update back if it is still valid.
    fn leave_blocked(&mut self) {
        self.schedule.clear_blocked_poll();
        self.set_state(State::Idle);
        self.restore();
    }

    /// Re-inspect a refused apply. True when it is still refused, in which
    /// case the state has been set and the caller has nothing more to do;
    /// false when the daemon is not, or no longer, blocked.
    fn refresh_blocked(&mut self) -> bool {
        if !matches!(self.state, State::Blocked { .. }) {
            return false;
        }
        // Blocked holds no update of its own; the persisted one is what the
        // refused apply was for.
        let refusal = match state::load_pending(&self.cfg.state_file()) {
            Some(p) => self.apply_refusal(&p),
            None => Ok(None),
        };
        match refusal {
            Ok(Some(reason)) => {
                self.enter_blocked(reason);
                true
            }
            Ok(None) => {
                self.leave_blocked();
                false
            }
            Err(err) => {
                // Not blocked for want of an answer; whatever is wrong with
                // git will surface from the operation itself.
                log::warn!("could not inspect the checkout: {err:#}");
                self.leave_blocked();
                false
            }
        }
    }

    /// Open the review window on the pending update.
    ///
    /// Read-only: the dialog's answer comes back as a `Command::Build` or
    /// `Command::Apply` like any other and goes through the same guards as a
    /// tray click.
    pub fn review(&self) {
        let State::UpdatesAvailable(pending) = &self.state else {
            log::info!("review requested but no update is pending");
            return;
        };
        let Some(reviewer) = &self.review else {
            log::info!("review requested but no dialog is configured");
            return;
        };
        if let Err(err) = reviewer.open(&pending.review_request(&self.cfg.host)) {
            log::error!("review dialog failed: {err:#}");
            // Plain error(), like troubleshoot(): offering to troubleshoot the
            // review window is not a useful thing to do here.
            self.notifier
                .error("Could not open the review window", &format!("{err:#}"));
        }
    }

    fn set_state(&mut self, state: State) {
        self.state = state.clone();
        self.ui.set_state(state);
    }

    /// Compare what was booted with what the system profile boots next, and
    /// tell the frontend when that answer changed. The profile rather than
    /// `/run/current-system`, so a `HomeAndBoot` apply -- which moves only the
    /// profile -- counts as pending too.
    fn refresh_restart_pending(&mut self) {
        let pending = boot::needs_restart(&self.cfg.booted_system, &system_profile());
        if pending != self.restart_pending {
            log::info!(
                "restart pending: {pending} ({} against {})",
                self.cfg.booted_system.display(),
                system_profile().display()
            );
            self.restart_pending = pending;
            self.ui.set_restart_pending(pending);
        }
    }

    /// The body of "Update applied": what was applied, and -- when the
    /// system it leaves behind boots another kernel -- that a restart is what
    /// finishes it. Call after [`Worker::refresh_restart_pending`].
    fn applied_body(&self, body: String) -> String {
        if !self.restart_pending {
            return body;
        }
        let stop = if body.ends_with('.') { "" } else { "." };
        format!("{body}{stop} {RESTART_TO_FINISH}")
    }

    /// Record (or clear) the failure the troubleshooting entries work from. The
    /// tray is only told whether one exists; the report stays here.
    fn set_last_error(&mut self, report: Option<ErrorReport>) {
        let has_error = report.is_some();
        // The failure notification's two buttons open the report this clears,
        // so it goes with it -- `Worker::troubleshoot` would log and return,
        // and the tray has already dropped the same two entries. A *new*
        // failure needs no close here: `Notifier::failure` shows into the same
        // slot, which takes the old one down on its own.
        if !has_error {
            self.notifier.clear_failure();
        }
        self.last_error = report;
        self.ui.set_has_error(has_error);
    }

    fn busy(&self) -> bool {
        matches!(
            self.state,
            State::Checking | State::Building(_) | State::Applying
        )
    }

    /// Restore "updates available" from state.json after a restart, but only
    /// if the recorded update still matches reality.
    ///
    /// A dirty checkout has no say here: validation looks only at `main`, the
    /// worktree and the out-links, none of which uncommitted work touches.
    pub fn restore(&mut self) {
        // At startup, which is also where a daemon restarted by the home
        // activation learns what the apply it was running left behind.
        self.refresh_restart_pending();
        let state_file = self.cfg.state_file();
        let Some(pending) = state::load_pending(&state_file) else {
            return;
        };
        let persisted = self.classify_persisted(&pending).unwrap_or_else(|err| {
            log::warn!("could not validate persisted state: {err:#}");
            Persisted::Stale
        });
        match persisted {
            Persisted::Pending => {
                log::info!("restored pending update from {}", state_file.display());
                let pending = self.judge_restart(self.compare_baseline(pending));
                self.set_state(State::UpdatesAvailable(pending));
            }
            // The apply finished, but the daemon running it was stopped by
            // the home activation (the new generation restarts this unit)
            // before it could say so. Say so now: without this the user
            // sees the tray go quiet and nothing else.
            Persisted::Applied => {
                log::info!("pending update was applied before this restart");
                state::clear_pending(&state_file);
                let body = self.applied_body(pending.summary.short());
                self.notifier.info("Update applied", &body);
            }
            Persisted::Stale => {
                log::info!("persisted state is stale, discarding");
                state::clear_pending(&state_file);
            }
        }
    }

    fn classify_persisted(&self, p: &PendingUpdate) -> Result<Persisted> {
        // Applied is checked before `main_rev`: a finished apply has merged
        // the lock bump, so `main` has moved on purpose.
        if let (Some(system_path), Some(home_path)) = (&p.system_path, &p.home_path) {
            if self.os_done(Path::new(system_path)) && self.home_done(Path::new(home_path)) {
                return Ok(Persisted::Applied);
            }
        }
        // So has a partial one that got past the merge (home activation
        // failed, or restarted this daemon before it finished): still
        // pending, and the guards below hold for it as they do before.
        if main_at(&self.cfg.flake, &self.cfg.main_branch, p)? == MainAt::Moved {
            return Ok(Persisted::Stale);
        }
        let pending = match (&p.system_path, &p.home_path) {
            (Some(system_path), Some(home_path)) => {
                let system_ok = std::fs::canonicalize(self.cfg.result_system())
                    .map(|path| path == Path::new(system_path))
                    .unwrap_or(false);
                let home_ok = std::fs::canonicalize(self.cfg.result_home())
                    .map(|path| path == Path::new(home_path))
                    .unwrap_or(false);
                // The out-links prove what was built, not that its lock
                // survived: a check that failed after resetting the worktree
                // leaves the links but not the lock, and applying that would
                // switch the system with nothing to merge into `main`. The
                // honest answer is a fresh check, as for the unbuilt case.
                system_ok && home_ok && self.worktree_has_update_lock(p)?
            }
            // Unbuilt: the updated lock exists only in the worktree. If it is
            // gone, the honest answer is a fresh check -- not another `flake
            // update`, which could lock newer revisions than the ones the
            // user reviewed.
            _ => {
                let worktree = self.cfg.worktree();
                worktree.join("flake.lock").is_file()
                    && git::hash_object(&worktree, "flake.lock")? == p.lock_hash
                    && worktree_on_adopted(&worktree, p)?
            }
        };
        Ok(if pending {
            Persisted::Pending
        } else {
            Persisted::Stale
        })
    }

    pub fn check(&mut self, trigger: Trigger) {
        if self.busy() {
            return;
        }
        // A check never blocks. One asked for while an apply is refused
        // starts from the update that apply was for.
        if matches!(self.state, State::Blocked { .. }) {
            self.leave_blocked();
        }
        let manual = trigger == Trigger::Manual;
        let previous = match &self.state {
            State::UpdatesAvailable(pending) => Some(pending.clone()),
            _ => None,
        };
        let failing_already = self.last_error.is_some();
        let prior = self.state.clone();
        // The worktree reset at the top of `do_check` discards the pending
        // update's lock; kept so a quiet retry can put it back.
        let saved_lock = previous
            .as_ref()
            .and_then(|_| std::fs::read(self.cfg.worktree().join("flake.lock")).ok());
        self.set_state(State::Checking);
        if manual {
            self.notifier.status(
                Icon::Checking,
                "Checking for updates",
                "Updating flake inputs and evaluating the new configuration.",
            );
        }

        let outcome = self.do_check(previous.as_ref());
        // Ahead of every arm below: the check is over whichever way it went,
        // and what follows is the outcome's own notification.
        self.notifier.clear_status();
        // A check is also when a switch made by hand, or a reboot that
        // finished one, is noticed.
        self.refresh_restart_pending();
        if outcome.is_ok() {
            self.rate_limited_checks = 0;
        }

        match outcome {
            Ok(CheckOutcome::UpToDate) => {
                let checked_at = chrono::Local::now().format("%H:%M").to_string();
                self.set_last_error(None);
                self.set_state(State::UpToDate { checked_at });
                if manual {
                    self.notifier
                        .info("Up to date", "All flake inputs are current.");
                }
            }
            Ok(CheckOutcome::Unchanged) => {
                self.set_last_error(None);
                match previous {
                    Some(pending) => {
                        // The same update, but what is running may have
                        // moved under it since.
                        let pending = self.judge_restart(self.compare_baseline(pending));
                        if manual {
                            self.notifier.info(
                                "No new changes",
                                &format!(
                                    "The pending update is still current: {}",
                                    pending.status_line()
                                ),
                            );
                        }
                        self.set_state(State::UpdatesAvailable(pending));
                    }
                    None => self.set_state(State::Idle),
                }
            }
            Ok(CheckOutcome::Updates(pending)) => {
                if let Err(err) = state::save_pending(&self.cfg.state_file(), &pending) {
                    log::warn!("failed to persist state: {err:#}");
                }
                self.set_last_error(None);
                let auto = !manual && self.cfg.auto_build;
                // #9: a scheduled check that moved only quiet inputs (on top of
                // what the pending update already announced) updates the tray
                // and says nothing; a manual one always reports.
                // Under autoBuild nothing is announced at check time, only when
                // the build finishes; an unbuilt previous update (failed,
                // quit or killed build) was therefore never offered, so it
                // vouches for nothing.
                let announced = previous
                    .as_ref()
                    .filter(|p| !self.cfg.auto_build || p.built());
                let quiet =
                    !manual && quiet_update(&self.cfg.quiet_inputs, &pending.inputs, announced);
                // New by construction -- `Unchanged` caught the same update --
                // so a scheduled check notifies too, quiet updates aside. Not
                // under `autoBuild`, though: its one action is Build, and the
                // build starts below, so the offer would be answered before it
                // was made. The progress notification is what the user sees
                // instead.
                if quiet {
                    log::info!("scheduled check moved only quiet inputs; not notifying");
                    // The superseded update's "Apply now" would act on an
                    // unbuilt one. Under autoBuild, `build` withdraws it itself.
                    if !auto && previous.as_ref().is_some_and(|p| p.built()) {
                        self.notifier.clear_pending();
                    }
                } else if !auto {
                    self.notifier.updates_available(&pending, !manual);
                }
                self.set_state(State::UpdatesAvailable(pending));
                if auto {
                    self.run_build(Trigger::Scheduled, !quiet);
                }
            }
            Err(err) => {
                let message = format!("{err:#}");
                if quiet_retry(trigger, &message, self.rate_limited_checks) {
                    self.rate_limited_checks += 1;
                    log::warn!(
                        "scheduled check hit GitHub's API rate limit ({}/{QUIET_RATE_LIMITS}); \
                         retrying quietly: {message}",
                        self.rate_limited_checks
                    );
                    self.resume_after_quiet_failure(prior, saved_lock);
                    // Not `arm_check`, which the end of this function would
                    // otherwise apply over the earlier retry.
                    self.schedule.arm_retry(Instant::now());
                    return;
                }
                log::error!("check failed: {message}");
                let limited = rate_limited(&message);
                if !limited {
                    self.rate_limited_checks = 0;
                }
                self.set_last_error(Some(ErrorReport::new(Operation::Check, message.clone())));
                // A scheduled check that keeps failing the same way goes to
                // the journal, not to the desktop every interval.
                if manual || !failing_already {
                    let body = if limited {
                        RATE_LIMIT_BODY.to_string()
                    } else {
                        tail(&message, 3)
                    };
                    self.notifier
                        .failure("Update check failed".to_string(), body);
                }
                self.set_state(State::Error {
                    message: truncate(&message, 4000),
                });
            }
        }
        self.schedule.arm_check(Instant::now());
    }

    /// Put the daemon back where it was before a check that got no answer. A
    /// pending update is only resumed if its lock can be put back in the
    /// worktree exactly; otherwise it no longer describes anything buildable.
    fn resume_after_quiet_failure(&mut self, prior: State, saved_lock: Option<Vec<u8>>) {
        match prior {
            State::UpdatesAvailable(pending) => {
                let restored = match saved_lock {
                    Some(lock) => self.restore_worktree_lock(&pending, &lock),
                    None => Ok(false),
                };
                match restored {
                    Ok(true) => self.set_state(State::UpdatesAvailable(pending)),
                    other => {
                        if let Err(err) = other {
                            log::warn!("could not restore the pending lock: {err:#}");
                        }
                        log::info!("pending update no longer matches the worktree, discarding");
                        state::clear_pending(&self.cfg.state_file());
                        self.set_state(State::Idle);
                    }
                }
            }
            other => self.set_state(other),
        }
    }

    /// Write a pending update's lock back into the worktree after `do_check`
    /// reset it onto `main`. True only when the worktree is again exactly what
    /// the update was checked as: `main` at `main_rev`, the worktree there too
    /// (or, for an adopted update, back on the adopted commit), and
    /// `flake.lock` hashing to `lock_hash`.
    fn restore_worktree_lock(&self, pending: &PendingUpdate, lock: &[u8]) -> Result<bool> {
        let worktree = self.cfg.worktree();
        let flake = &self.cfg.flake;
        let main = &self.cfg.main_branch;
        let expected = match main_at(flake, main, pending)? {
            MainAt::Checked => {
                if let Some(rev) = &pending.adopted {
                    git::reset_worktree(&worktree, rev)?;
                }
                pending
                    .adopted
                    .as_ref()
                    .unwrap_or(&pending.main_rev)
                    .clone()
            }
            // Partially applied: the merge is `main` itself, which is what
            // the reset put the worktree on.
            MainAt::Merged => git::rev_parse(flake, &git::branch_ref(main))?,
            MainAt::Moved => return Ok(false),
        };
        if git::rev_parse(&worktree, "HEAD")? != expected {
            return Ok(false);
        }
        std::fs::write(worktree.join("flake.lock"), lock).context("restoring flake.lock")?;
        Ok(git::hash_object(&worktree, "flake.lock")? == pending.lock_hash)
    }

    /// Does the worktree still hold the update's lock? Every check starts by
    /// resetting the worktree onto `main`, so a check that failed after that left
    /// a pending update -- built or not -- with nothing to merge.
    fn worktree_has_update_lock(&self, p: &PendingUpdate) -> Result<bool> {
        worktree_has_update_lock(&self.cfg.flake, &self.cfg.worktree(), p)
    }

    /// Evaluation only: nothing is downloaded or built. Cheap enough to run
    /// on a schedule, and it yields the numbers -- installed packages that
    /// change, paths to fetch, derivations to build -- the decision to build
    /// is made on.
    ///
    /// The remote comes first (#8): when its main branch fast-forwards from
    /// ours, that commit is the update, lock and all, and no `nix flake
    /// update` runs. Only when it has nothing new does the check bump the
    /// lock itself -- so several hosts on one repository adopt one lock
    /// instead of each committing its own and diverging.
    fn do_check(&self, previous: Option<&PendingUpdate>) -> Result<CheckOutcome> {
        let flake = &self.cfg.flake;
        let worktree = self.cfg.worktree();

        let main_rev = git::rev_parse(flake, &git::branch_ref(&self.cfg.main_branch))?;
        let adopted = self.remote_update(&main_rev);
        git::ensure_worktree(flake, &worktree, &self.cfg.branch, &self.cfg.main_branch)?;

        // An adopted update is identified by its commit, which is known
        // before anything is evaluated.
        if let Some(rev) = &adopted {
            let lock_hash = git::blob_at(flake, rev, "flake.lock")?;
            if previous.is_some_and(|p| same_update(p, &main_rev, &lock_hash, Some(rev))) {
                git::reset_worktree(&worktree, rev)?;
                return Ok(CheckOutcome::Unchanged);
            }
        }

        // The old side first, while the worktree still sits at main.
        let old_system = nix::eval_roots(&self.cfg.system_roots_installable())?;
        let old_home = nix::eval_roots(&self.cfg.home_roots_installable())?;

        let (lock_hash, inputs, baseline) = match &adopted {
            Some(rev) => {
                // The worktree is `main` at its own lock right now, which is
                // exactly what the baseline is; no lock to set aside.
                let baseline = self.eval_main_baseline();
                git::reset_worktree(&worktree, rev)?;
                // No `nix flake update`, so no log of the inputs it moved:
                // the list is decoration, and empty is what a format change
                // would give too.
                (
                    git::hash_object(&worktree, "flake.lock")?,
                    Vec::new(),
                    baseline,
                )
            }
            None => {
                let update_log = nix::flake_update(&worktree)?;
                if !git::lock_changed(&worktree)? {
                    // Nothing newer than what `main` holds -- which, after a
                    // partial apply, is the pending update's own merge. That
                    // update is not up to date until its other half lands.
                    return Ok(match previous {
                        Some(p) if is_update_merge(flake, &main_rev, p)? => CheckOutcome::Unchanged,
                        _ => CheckOutcome::UpToDate,
                    });
                }

                // The same main with the same lock is the same update. Leaving it
                // alone is what keeps a re-check from throwing away a finished build,
                // and what lets a scheduled check stay silent.
                let lock_hash = git::hash_object(&worktree, "flake.lock")?;
                if previous.is_some_and(|p| same_update(p, &main_rev, &lock_hash, None)) {
                    return Ok(CheckOutcome::Unchanged);
                }

                // Parsed only past the up-to-date return, so the no-op path stays free.
                // `ensure_worktree` hard-resets onto main every check, so this log is
                // always the complete main→new diff even on a re-check.
                let inputs = inputs::parse(&update_log);

                // Also past it, for the same reason: two more toplevel evaluations
                // are not worth spending on a check that found nothing.
                let baseline = self.eval_baseline(&worktree, &lock_hash)?;
                (lock_hash, inputs, baseline)
            }
        };

        let new_system = nix::eval_roots(&self.cfg.system_roots_installable())?;
        let new_home = nix::eval_roots(&self.cfg.home_roots_installable())?;
        let system_roots = roots::diff(&old_system, &new_system, Scope::System);
        let home_roots = roots::diff(&old_home, &new_home, Scope::Home);
        let mut all_roots = system_roots.clone();
        all_roots.extend(home_roots.clone());
        let summary = Summary {
            total: roots::total(&all_roots),
            system: roots::counts(&system_roots),
            home: roots::counts(&home_roots),
        };

        // Fatal rather than decorative: the dry run evaluates both toplevels,
        // so a configuration that will not build fails here, at check time.
        let plan = nix::dry_run(&[&self.cfg.system_installable(), &self.cfg.home_installable()])?;

        // A new update supersedes whatever was built before; those out-links
        // would otherwise keep a closure nobody will apply alive.
        for link in [self.cfg.result_system(), self.cfg.result_home()] {
            match std::fs::remove_file(&link) {
                Ok(()) => log::info!("removed superseded out-link {}", link.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => log::warn!("could not remove {}: {err}", link.display()),
            }
        }

        Ok(CheckOutcome::Updates(self.compare_baseline(
            PendingUpdate {
                summary,
                system_path: None,
                home_path: None,
                main_rev,
                lock_hash,
                packages: Vec::new(),
                inputs,
                roots: all_roots,
                plan: Some(plan),
                baseline,
                adopted,
                // Nothing is built yet to compare.
                restart_needed: false,
            },
        )))
    }

    /// The remote commit to adopt as the update, if there is one: the
    /// remote's main branch, when it is ahead of ours and fast-forwards from
    /// it. Never an error -- a remote that is missing, unreachable or
    /// diverged leaves the check local, with a line in the journal.
    ///
    /// A failed fetch still consults the remote-tracking ref from the last
    /// one that worked: those commits are already here, and adopting them is
    /// still adopting what the remote had rather than minting a second lock.
    fn remote_update(&self, main_rev: &str) -> Option<String> {
        let remote = self.cfg.remote.as_deref()?;
        let flake = &self.cfg.flake;
        let main = &self.cfg.main_branch;
        match git::has_remote(flake, remote) {
            Ok(true) => {}
            Ok(false) => {
                log::info!("the checkout has no remote '{remote}'; checking locally");
                return None;
            }
            Err(err) => {
                log::warn!("could not list the checkout's remotes; checking locally: {err:#}");
                return None;
            }
        }
        if let Err(err) = git::fetch_branch(flake, remote, main) {
            log::warn!(
                "could not fetch {main} from {remote}; going by what was last fetched: {err:#}"
            );
        }
        let Ok(remote_rev) = git::rev_parse(flake, &git::remote_branch_ref(remote, main)) else {
            log::info!("{remote} has no {main} that was ever fetched; checking locally");
            return None;
        };
        let relation = git::is_ancestor(flake, main_rev, &remote_rev)
            .and_then(|behind| Ok((behind, git::is_ancestor(flake, &remote_rev, main_rev)?)));
        match relation {
            // Equal, or ours is ahead: nothing new over there.
            Ok((_, true)) => None,
            Ok((true, false)) => {
                log::info!("{remote}/{main} is ahead at {remote_rev}; adopting it as the update");
                Some(remote_rev)
            }
            Ok((false, false)) => {
                log::warn!(
                    "{main} and {remote}/{main} have diverged; checking locally. Reconcile \
                     them by hand to share one lock again."
                );
                None
            }
            Err(err) => {
                log::warn!(
                    "could not compare {main} with {remote}/{main}; checking locally: {err:#}"
                );
                None
            }
        }
    }

    /// What `main` builds, evaluated from the worktree as it stands. `None`
    /// (logged) when it does not evaluate.
    fn eval_main_baseline(&self) -> Option<Baseline> {
        let baseline = nix::eval_out_path(&self.cfg.system_installable()).and_then(|system| {
            Ok(Baseline {
                system,
                home: nix::eval_out_path(&self.cfg.home_installable())?,
                differs: Vec::new(),
            })
        });
        match baseline {
            Ok(baseline) => Some(baseline),
            Err(err) => {
                log::warn!("could not evaluate the baseline: {err:#}");
                None
            }
        }
    }

    /// Evaluate what `main` builds at its own lock, with the bumped lock put
    /// aside for the duration and then restored byte for byte.
    ///
    /// Decoration as far as the check is concerned: a baseline that will not
    /// evaluate is logged and recorded as unknown, which only matters to an
    /// apply from a dirty checkout. Failing to put the bumped lock back is an
    /// error, though -- the worktree would no longer hold the update.
    fn eval_baseline(&self, worktree: &Path, lock_hash: &str) -> Result<Option<Baseline>> {
        let lock = worktree.join("flake.lock");
        let bumped = std::fs::read(&lock).context("reading the updated flake.lock")?;
        git::git(worktree, &["checkout", "--", "flake.lock"])?;
        let baseline = self.eval_main_baseline();
        std::fs::write(&lock, bumped).context("restoring the updated flake.lock")?;
        if git::hash_object(worktree, "flake.lock")? != lock_hash {
            bail!("the updated flake.lock did not survive the baseline evaluation");
        }
        Ok(baseline)
    }

    /// Build the pending update: download and build both closures, with
    /// progress, then diff them against what is running.
    pub fn build(&mut self, trigger: Trigger) {
        self.run_build(trigger, true);
    }

    /// `announce` false is a quiet update's unattended build (#9): the built
    /// update is not offered by notification, only by the tray. Failures
    /// still notify.
    fn run_build(&mut self, trigger: Trigger, announce: bool) {
        // Never blocked: the build reads only committed `main`, through the
        // worktree, whatever state the checkout is in.
        if self.busy() {
            return;
        }
        let pending = match &self.state {
            State::UpdatesAvailable(pending) if !pending.built() => pending.clone(),
            State::UpdatesAvailable(_) => {
                log::info!("build requested but the update is already built");
                return;
            }
            _ => {
                log::info!("build requested but no update is pending");
                return;
            }
        };
        // Its "Build" button is what may have brought us here, and either way
        // the offer is now being carried out; the progress notification takes
        // its place.
        self.notifier.clear_pending();
        self.canceller.reset();
        let plan = pending.plan.unwrap_or_default();
        self.set_state(State::Building(Progress {
            plan,
            ..Progress::default()
        }));

        // An unattended build shows no progress notification; the tray
        // carries the bar, and the result notifies as usual.
        match self.do_build(&pending, trigger == Trigger::Scheduled) {
            Ok(BuildOutcome::Built(built)) => {
                if let Err(err) = state::save_pending(&self.cfg.state_file(), &built) {
                    log::warn!("failed to persist state: {err:#}");
                }
                self.set_last_error(None);
                if announce {
                    self.notifier
                        .updates_available(&built, trigger == Trigger::Scheduled);
                }
                self.set_state(State::UpdatesAvailable(built));
            }
            Ok(BuildOutcome::Cancelled(CancelReason::User)) => {
                self.notifier.info(
                    "Build cancelled",
                    "The update is still pending; build it again when convenient.",
                );
                self.set_state(State::UpdatesAvailable(pending));
            }
            Ok(BuildOutcome::Cancelled(CancelReason::Quit)) => {
                self.set_state(State::UpdatesAvailable(pending));
            }
            Ok(BuildOutcome::Stale { message }) => {
                state::clear_pending(&self.cfg.state_file());
                self.notifier.error("Update no longer applies", &message);
                self.set_state(State::Idle);
            }
            Err(err) => {
                // The update stays pending and unbuilt; the failure block hides
                // Build until the next successful check, as with a failed apply.
                let message = format!("{err:#}");
                log::error!("build failed: {message}");
                self.set_last_error(Some(ErrorReport::new(Operation::Build, message.clone())));
                self.notifier
                    .failure("Build failed".to_string(), tail(&message, 3));
                self.set_state(State::UpdatesAvailable(pending));
            }
        }
    }

    fn do_build(&self, p: &PendingUpdate, quiet: bool) -> Result<BuildOutcome> {
        let flake = &self.cfg.flake;
        let worktree = self.cfg.worktree();

        if git::rev_parse(flake, &git::branch_ref(&self.cfg.main_branch))? != p.main_rev {
            return Ok(BuildOutcome::Stale {
                message: format!(
                    "{} moved since the last check; run Check for updates again.",
                    self.cfg.main_branch
                ),
            });
        }
        if !worktree.join("flake.lock").is_file()
            || git::hash_object(&worktree, "flake.lock")? != p.lock_hash
            || !worktree_on_adopted(&worktree, p)?
        {
            return Ok(BuildOutcome::Stale {
                message:
                    "The checked lock file is gone from the worktree; run Check for updates again."
                        .to_string(),
            });
        }

        let system = self.cfg.system_installable();
        let home = self.cfg.home_installable();
        // Fresh denominators: the store may have gained or lost paths since
        // the check, and the fraction should end at exactly 100 %.
        let plan: BuildPlan = nix::dry_run(&[&system, &home])?;

        let mut tracker = progress::Tracker::new();
        let mut reporter =
            Reporter::new(&*self.ui, &*self.notifier, &tracker.snapshot(&plan), quiet);

        let system_path = match nix::build_streaming(
            &system,
            &self.cfg.result_system(),
            &self.canceller,
            &mut tracker,
            |t| reporter.report(&t.snapshot(&plan), false),
        ) {
            Ok(nix::BuildOutcome::Built(path)) => path,
            Ok(nix::BuildOutcome::Cancelled(reason)) => {
                reporter.finish();
                return Ok(BuildOutcome::Cancelled(reason));
            }
            Err(err) => {
                reporter.finish();
                return Err(err);
            }
        };
        tracker.finish_build();
        reporter.report(&tracker.snapshot(&plan), true);

        let home_path = match nix::build_streaming(
            &home,
            &self.cfg.result_home(),
            &self.canceller,
            &mut tracker,
            |t| reporter.report(&t.snapshot(&plan), false),
        ) {
            Ok(nix::BuildOutcome::Built(path)) => path,
            Ok(nix::BuildOutcome::Cancelled(reason)) => {
                reporter.finish();
                return Ok(BuildOutcome::Cancelled(reason));
            }
            Err(err) => {
                reporter.finish();
                return Err(err);
            }
        };
        tracker.finish_build();
        reporter.report(&tracker.snapshot(&plan), true);
        reporter.finish();

        let system_diff = diff::parse(&nix::diff_closures(&current_system(), &system_path)?);
        let home_diff = match self.cfg.home_profile() {
            Some(profile) => diff::parse(&nix::diff_closures(&profile, &home_path)?),
            None => {
                log::warn!("no home-manager profile found; skipping home diff");
                BTreeMap::new()
            }
        };

        let summary = Summary {
            total: diff::counts(&diff::merge(&system_diff, &home_diff)),
            system: diff::counts(&system_diff),
            home: diff::counts(&home_diff),
        };

        // Flattened here rather than merged: the dialog groups by scope, so a
        // package touched by both closures is legitimately two rows.
        let packages = flatten(&system_diff, Scope::System)
            .chain(flatten(&home_diff, Scope::Home))
            .collect();

        Ok(BuildOutcome::Built(self.compare_baseline(PendingUpdate {
            summary,
            system_path: Some(system_path.display().to_string()),
            home_path: Some(home_path.display().to_string()),
            main_rev: p.main_rev.clone(),
            lock_hash: p.lock_hash.clone(),
            packages,
            inputs: p.inputs.clone(),
            roots: p.roots.clone(),
            plan: Some(plan),
            baseline: p.baseline.clone(),
            adopted: p.adopted.clone(),
            restart_needed: boot::needs_restart(&self.cfg.booted_system, &system_path),
        })))
    }

    pub fn apply(&mut self, mode: ApplyMode) {
        // A stale "Apply now" can arrive while an earlier apply is refused;
        // it goes ahead only if the refusal no longer holds.
        if self.busy() || self.refresh_blocked() {
            return;
        }
        let pending = match &self.state {
            State::UpdatesAvailable(p) if p.built() => p.clone(),
            State::UpdatesAvailable(_) => {
                log::info!("apply requested but the update has not been built");
                return;
            }
            _ => {
                log::info!("apply requested but no update is pending");
                return;
            }
        };
        match self.apply_refusal(&pending) {
            Ok(Some(reason)) => {
                log::info!("apply refused: {reason}");
                self.enter_blocked(reason);
                return;
            }
            Ok(None) => {}
            // Not refused for want of an answer; whatever is wrong with git
            // will surface from the merge, which checks flake.lock again.
            Err(err) => log::warn!("could not inspect the checkout: {err:#}"),
        }
        // Same as `build`: the "Apply now" button is being acted on.
        self.notifier.clear_pending();
        self.set_state(State::Applying);
        self.notifier
            .status(Icon::Applying, "Applying updates", mode.describe());

        let outcome = self.do_apply(&pending, mode);
        // `run0` and the home activation can take minutes; the notification
        // stands for exactly that window and comes down here, whichever way it
        // went, so the outcome below is the only one left standing.
        self.notifier.clear_status();
        // On the outcome, not inside the helper: whatever ran the system
        // half, the profile it left is what a restart would boot.
        self.refresh_restart_pending();

        match outcome {
            Ok(ApplyOutcome::Applied {
                os_done,
                home_done,
                caveats,
            }) => {
                if os_done && home_done {
                    state::clear_pending(&self.cfg.state_file());
                    self.set_last_error(None);
                    let body = self.applied_body(if mode == ApplyMode::HomeAndBoot {
                        format!(
                            "{}. The system generation takes effect on the next boot.",
                            pending.summary.short()
                        )
                    } else {
                        pending.summary.short()
                    });
                    if caveats.is_empty() {
                        self.notifier.info("Update applied", &body);
                    } else {
                        let mut lines = caveats.clone();
                        if self.restart_pending {
                            lines.push(RESTART_TO_FINISH.to_string());
                        }
                        self.notifier
                            .error("Update applied with a caveat", &lines.join("\n\n"));
                    }
                    self.set_state(State::Idle);
                } else {
                    // Partially applied: keep the pending update around so the
                    // remaining part can be applied later (completed parts are
                    // skipped by the idempotence guards).
                    let body = if home_done {
                        "Home was updated. The system update is still pending."
                    } else {
                        "The system was updated. The home update is still pending."
                    };
                    if caveats.is_empty() {
                        self.notifier.info("Update partially applied", body);
                    } else {
                        let body = format!("{body}\n\n{}", caveats.join("\n\n"));
                        self.notifier.error("Update partially applied", &body);
                    }
                    self.set_state(State::UpdatesAvailable(pending));
                }
            }
            Ok(ApplyOutcome::Cancelled) => {
                self.notifier.info(
                    "Apply cancelled",
                    "Authentication was declined; nothing was changed.",
                );
                self.set_state(State::UpdatesAvailable(pending));
            }
            Ok(ApplyOutcome::Stale { message }) => {
                state::clear_pending(&self.cfg.state_file());
                self.notifier.error("Update no longer applies", &message);
                self.set_state(State::Idle);
            }
            Err(err) => {
                // Retryable: the idempotence guards skip whatever already
                // succeeded on the next attempt.
                let message = format!("{err:#}");
                log::error!("apply failed: {message}");
                self.set_last_error(Some(ErrorReport::new(
                    Operation::Apply(mode),
                    message.clone(),
                )));
                self.notifier
                    .failure("Apply failed".to_string(), tail(&message, 3));
                self.set_state(State::UpdatesAvailable(pending));
            }
        }
    }

    /// Write a report about the last failure and open it. Both entry points --
    /// the tray menu and the error notification's buttons -- land here, so the
    /// report has exactly one writer.
    pub fn troubleshoot(&mut self, action: Action) {
        let Some(report) = &self.last_error else {
            log::info!("troubleshoot requested but no failure is recorded");
            return;
        };

        let result = troubleshoot::write(&self.cfg, report)
            .and_then(|path| troubleshoot::open(&self.cfg, action, report, &path));
        if let Err(err) = result {
            log::error!("troubleshoot failed: {err:#}");
            // Plain error(): offering to troubleshoot the troubleshooter is
            // not a useful thing to do here.
            self.notifier
                .error("Could not open the failure report", &format!("{err:#}"));
        }
    }

    fn do_apply(&self, p: &PendingUpdate, mode: ApplyMode) -> Result<ApplyOutcome> {
        // `main` legitimately moves under an update that an earlier apply
        // merged and then stopped short of finishing; resuming that is what
        // the idempotence guards below are for.
        if main_at(&self.cfg.flake, &self.cfg.main_branch, p)? == MainAt::Moved {
            return Ok(ApplyOutcome::Stale {
                message: format!(
                    "{} moved since the last check; run Check for updates again.",
                    self.cfg.main_branch
                ),
            });
        }

        let (Some(system_str), Some(home_str)) = (&p.system_path, &p.home_path) else {
            return Ok(ApplyOutcome::Stale {
                message: "The update has not been built; build it first.".to_string(),
            });
        };
        let system_path = PathBuf::from(system_str);
        let home_path = PathBuf::from(home_str);
        let results_ok = std::fs::canonicalize(self.cfg.result_system())
            .map(|path| path == system_path)
            .unwrap_or(false)
            && std::fs::canonicalize(self.cfg.result_home())
                .map(|path| path == home_path)
                .unwrap_or(false);
        if !results_ok {
            return Ok(ApplyOutcome::Stale {
                message: "The built update is gone; run Check for updates again.".to_string(),
            });
        }

        // The out-links say what was built, not that its lock is still there to
        // merge: a check that failed after resetting the worktree leaves the
        // first without the second, and the system would be switched with
        // nothing to fast-forward into main.
        if !self.worktree_has_update_lock(p)? {
            return Ok(ApplyOutcome::Stale {
                message:
                    "The checked lock file is gone from the worktree; run Check for updates again."
                        .to_string(),
            });
        }

        let mut os_done = self.os_done(&system_path);
        let mut home_done = self.home_done(&home_path);
        let mut caveats = Vec::new();

        // The OS part first: run0 (or the NixOS module's apply unit)
        // escalates through polkit, so the
        // authentication dialog comes from the session's agent and no setuid
        // binary is involved. `switch` activates now; `boot` only sets the
        // profile and boot entry. Both are skipped when already done.
        let helper_action = match mode.system_action() {
            SystemAction::Switch
                if std::fs::canonicalize(current_system())
                    .with_context(|| format!("resolving {}", current_system().display()))?
                    != system_path =>
            {
                Some("switch")
            }
            SystemAction::Boot if !os_done => Some("boot"),
            SystemAction::None => None,
            _ => {
                log::info!("system part already applied, skipping");
                None
            }
        };
        if let Some(action) = helper_action {
            match self.run_system_helper(action, system_str)? {
                HelperOutcome::Done { warning } => {
                    os_done = true;
                    caveats.extend(warning);
                }
                HelperOutcome::Declined => return Ok(ApplyOutcome::Cancelled),
            }
        }

        // Merge the lock bump back into main as soon as both parts are done
        // or about to be — and *before* home activation, because the new home
        // generation contains a new daemon binary, so activating it can
        // restart this very service, and the merge must not be lost.
        //
        // The push goes with the merge, ahead of home activation for the same
        // reason. An adopted update came from the remote, so there is nothing
        // of ours to push.
        if os_done && (home_done || mode.includes_home()) {
            if let Err(err) = self.merge_back(p) {
                caveats.push(format!(
                    "The update was applied, but flake.lock could not be fast-forwarded into \
                     {} ({err:#}). Merge branch '{}' manually.",
                    self.cfg.main_branch, self.cfg.branch
                ));
            } else if let Some(remote) = self.cfg.remote.as_deref().filter(|_| self.cfg.auto_push) {
                if p.adopted.is_none() {
                    if let Err(err) =
                        git::push_branch(&self.cfg.flake, remote, &self.cfg.main_branch)
                    {
                        log::warn!("push failed: {err:#}");
                        caveats.push(format!(
                            "The update was applied and merged, but {main} could not be pushed \
                             to {remote} ({err:#}). Push it by hand; other hosts will not see \
                             this lock until then.",
                            main = self.cfg.main_branch
                        ));
                    }
                }
            }
        }

        // The home part, unprivileged, skipped if the profile already points
        // at the new generation.
        if mode.includes_home() && !home_done {
            log::info!("activating home generation: {home_str}");
            self.run_home_activation(&home_path)?;
            home_done = true;
        }

        Ok(ApplyOutcome::Applied {
            os_done,
            home_done,
            caveats,
        })
    }

    /// Run the new home generation's `activate` script.
    ///
    /// It runs as a transient user unit, not as a child of this process. The
    /// generation being activated usually carries a changed
    /// `app-art.calebstew.NixOSUpdateManager.service` (a new daemon binary at
    /// the least), and sd-switch stops every changed unit before it starts
    /// any. Stopping this unit kills its whole cgroup, and with the script in
    /// it the activation died between those two phases: the shell, the polkit
    /// agent and the daemon itself were stopped and nothing started them again.
    ///
    /// In its own unit the script outlives the daemon. This process may still
    /// be stopped before it returns, in which case the outcome is lost here
    /// and reported by `restore()` when the new daemon comes up.
    ///
    /// Its output goes to a file, not back to this process (`--pipe`). The
    /// `systemd-run` client holding the read end of a pipe is a child of
    /// this daemon, in this unit's cgroup, so it is killed along with the
    /// daemon. sd-switch's next write after the stop then failed with EPIPE.
    /// sd-switch panicked on it, and the restart it was about to do never
    /// happened. The VM test (#15) caught this: the daemon stayed stopped.
    /// The file outlives both processes, and a failure quotes its tail.
    ///
    /// `systemd-run` is resolved from PATH, not the wrapper, for the same
    /// reason `run0` is: it has to match the running systemd. The unit gets
    /// the user manager's environment, which on NixOS carries the profile
    /// PATH the script needs for `nix-env`, `nix` and `systemctl`.
    fn run_home_activation(&self, home_path: &Path) -> Result<()> {
        let log = self.cfg.home_activation_log();
        // `%` starts a unit specifier; anything else in the path is literal.
        let target = log.display().to_string().replace('%', "%%");
        // A file left by an earlier activation must not be quoted as this
        // one's output when `systemd-run` fails before the unit starts.
        let _ = std::fs::remove_file(&log);
        let output = Command::new(systemd_run())
            .args([
                "--user",
                "--wait",
                "--collect",
                "--quiet",
                "--unit=nixos-update-manager-activate",
                "--description=nixos-update-manager home activation",
            ])
            .arg(format!("--property=StandardOutput=truncate:{target}"))
            .arg("--property=StandardError=inherit")
            .arg(home_path.join("activate"))
            .stdin(Stdio::null())
            // Only the client's own errors (a unit that could not be
            // started) arrive here; the unit's output is in the file.
            .output()
            .context("failed to run home activation")?;
        if !output.status.success() {
            let activation = std::fs::read_to_string(&log).unwrap_or_default();
            bail!(
                "home activation failed (retry an apply that includes home; completed \
                 parts are skipped). {}The last lines of {}:\n{}",
                match String::from_utf8_lossy(&output.stderr).trim() {
                    "" => String::new(),
                    client => format!("systemd-run: {client}\n"),
                },
                log.display(),
                tail(activation.trim(), 40)
            );
        }
        Ok(())
    }

    /// Has the OS part been applied? True when the system profile (which both
    /// `switch` and `boot` set) or the running system points at the new
    /// generation.
    fn os_done(&self, system_path: &Path) -> bool {
        let profile = std::fs::canonicalize(system_profile())
            .map(|path| path == system_path)
            .unwrap_or(false);
        let running = std::fs::canonicalize(current_system())
            .map(|path| path == system_path)
            .unwrap_or(false);
        profile || running
    }

    fn home_done(&self, home_path: &Path) -> bool {
        self.cfg
            .home_profile()
            .and_then(|profile| std::fs::canonicalize(profile).ok())
            .as_deref()
            == Some(home_path)
    }

    /// Run the privileged helper: through the NixOS module's
    /// `nixos-update-apply@.service` when it is installed, so the polkit
    /// prompt names the unit and the store path (see [`system_unit`]), and
    /// via run0 otherwise.
    ///
    /// The helper `exec`s `switch-to-configuration`, so its exit status is
    /// that program's. Status 4 is not a failed switch: the profile, the
    /// boot entry and the activation are all done, and it only means some
    /// unit was in the `failed` state afterwards -- any unit on the system,
    /// whether or not the switch touched it. Treating that as a failure
    /// would leave the lock unmerged and home stale while the new system is
    /// already running, which is exactly what the retry guards would then
    /// skip. So it counts as done, with the warning carried as a caveat.
    fn run_system_helper(&self, action: &str, system_path: &str) -> Result<HelperOutcome> {
        if system_unit::installed() {
            return system_unit::run(action, system_path);
        }
        let helper = apply_helper()?;
        log::info!("running system {action} via run0: {system_path}");
        let output = Command::new(run0())
            .arg("--pipe")
            .arg(helper)
            .arg(action)
            .arg(system_path)
            .output()
            .context("failed to run run0")?;
        if output.status.success() {
            return Ok(HelperOutcome::Done { warning: None });
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(SWITCH_UNITS_FAILED) {
            let warning = units_failed_warning(&stderr);
            log::warn!("system {action} finished with failed units: {warning}");
            return Ok(HelperOutcome::Done {
                warning: Some(warning),
            });
        }
        if auth_declined(&stderr) {
            log::warn!("run0 authentication declined: {}", stderr.trim());
            return Ok(HelperOutcome::Declined);
        }
        bail!("system {action} failed:\n{}", stderr.trim());
    }

    fn merge_back(&self, p: &PendingUpdate) -> Result<()> {
        merge_lock(
            &self.cfg.flake,
            &self.cfg.worktree(),
            &self.cfg.branch,
            &self.cfg.main_branch,
            &self.cfg.host,
            p,
        )
    }
}

/// Does `worktree` hold the lock of update `p`? See
/// [`Worker::worktree_has_update_lock`].
fn worktree_has_update_lock(flake: &Path, worktree: &Path, p: &PendingUpdate) -> Result<bool> {
    if !worktree.join("flake.lock").is_file() || !worktree_on_adopted(worktree, p)? {
        return Ok(false);
    }
    let actual = git::hash_object(worktree, "flake.lock")?;
    is_update_lock(&actual, &p.lock_hash, || {
        git::blob_at(flake, &p.main_rev, "flake.lock")
    })
}

/// Is the worktree's branch still on `p`'s adopted commit? Trivially true for
/// an update the check made itself. The lock alone cannot say: a remote
/// commit that changed only the configuration carries `main`'s own lock, so
/// a worktree reset onto `main` would pass for it.
fn worktree_on_adopted(worktree: &Path, p: &PendingUpdate) -> Result<bool> {
    match &p.adopted {
        Some(rev) => Ok(git::rev_parse(worktree, "HEAD")? == *rev),
        None => Ok(true),
    }
}

/// Is `p` the update a check just found -- the same `main`, the same lock and
/// the same adopted commit, if any?
fn same_update(p: &PendingUpdate, main_rev: &str, lock_hash: &str, adopted: Option<&str>) -> bool {
    p.main_rev == main_rev && p.lock_hash == lock_hash && p.adopted.as_deref() == adopted
}

/// How what is running relates to an update's [`Baseline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drift {
    /// It runs what `main` builds: the update is exactly the lock bump.
    Matches,
    /// It does not: a rollback, an unswitched commit, or a build from
    /// uncommitted work. The update carries or reverts more than the bump.
    Differs,
    /// The baseline could not be evaluated, or predates this check.
    Unknown,
}

/// Why an apply must be refused, or `None` when it may go ahead.
///
/// Uncommitted work is only a hazard when it may be what is running. If the
/// system runs exactly what `main` builds, the dirty files are not live, and
/// the update -- `main` plus the bump -- leaves them where they are. If it does
/// not, the running system may well have been built from them, and applying
/// would silently replace that live work with committed `main`. A modified
/// `flake.lock` is refused either way: the merge back fast-forwards over it.
/// An unknown baseline is treated as differing; refusing is the safe side.
fn apply_refusal(
    flake: &Path,
    main: &str,
    lock_dirty: bool,
    changes: Option<&str>,
    drift: Drift,
) -> Option<String> {
    let flake = flake.display();
    if lock_dirty {
        return Some(format!(
            "flake.lock has uncommitted changes in {flake}, and applying would merge the \
             checked lock over them. Commit or discard them first."
        ));
    }
    let changes = changes?;
    let running = match drift {
        Drift::Matches => return None,
        Drift::Differs => format!("The running system was not built from committed {main}"),
        Drift::Unknown => {
            format!("The running system could not be compared with committed {main}")
        }
    };
    Some(format!(
        "{running}, and {flake} has uncommitted changes ({changes}). Applying would replace \
         whatever is running with {main} plus the update. Commit or discard the changes first."
    ))
}

/// Commit the update's lock on `branch`, saying what it changes on `host`
/// ([`message::lock_commit`]), and fast-forward `main` to it. An
/// adopted update's lock is already committed: `main` is fast-forwarded to
/// the adopted commit.
fn merge_lock(
    flake: &Path,
    worktree: &Path,
    branch: &str,
    main: &str,
    host: &str,
    p: &PendingUpdate,
) -> Result<()> {
    // An adopted update is a commit, not a lock: the branch must still be on
    // it, or what would land on main is something else.
    if let Some(rev) = &p.adopted {
        if git::rev_parse(flake, branch)? != *rev {
            bail!(
                "branch '{branch}' is no longer on the adopted commit {rev} (the worktree was \
                 reset by a later check); nothing was merged"
            );
        }
    }
    if git::lock_changed(worktree)? {
        git::commit_lock(worktree, &message::lock_commit(&p.inputs, &p.roots, host))?;
    }
    // Whatever is about to land on main -- or already has -- must be the
    // update's lock. A worktree reset by a later check leaves the branch
    // sitting on main with main's own lock, which would otherwise read as
    // "already merged" below.
    let branch_lock = git::blob_at(flake, branch, "flake.lock")?;
    if !is_update_lock(&branch_lock, &p.lock_hash, || {
        git::blob_at(flake, &p.main_rev, "flake.lock")
    })? {
        bail!(
            "branch '{branch}' does not carry the checked flake.lock (the worktree was reset \
             by a later check); nothing was merged"
        );
    }
    // Already merged by an earlier, partially completed apply.
    let head = git::rev_parse(flake, &git::branch_ref(main))?;
    if head == git::rev_parse(flake, branch)? || is_update_merge(flake, &head, p)? {
        return Ok(());
    }
    if git::path_dirty(flake, "flake.lock")? {
        bail!("flake.lock was modified locally during the apply");
    }
    if head != p.main_rev {
        bail!("{main} moved during the apply");
    }
    git::merge_back(flake, branch, main)
}

/// Where the main branch stands relative to update `p`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainAt {
    /// Still at `main_rev`, where the check found it.
    Checked,
    /// Moved by this update's own merge: an earlier apply got past
    /// [`merge_lock`] and then stopped short of home, so the update is
    /// partially applied, not superseded.
    Merged,
    /// Moved for any other reason. The update no longer applies.
    Moved,
}

fn main_at(flake: &Path, main: &str, p: &PendingUpdate) -> Result<MainAt> {
    let head = git::rev_parse(flake, &git::branch_ref(main))?;
    Ok(if head == p.main_rev {
        MainAt::Checked
    } else if is_update_merge(flake, &head, p)? {
        MainAt::Merged
    } else {
        MainAt::Moved
    })
}

/// Is `head` exactly what [`merge_lock`] makes of `p` on top of `main_rev`?
///
/// For an adopted update that is the adopted commit. Otherwise it is one
/// commit whose parent is `main_rev` and which changes `flake.lock`, to the
/// update's lock, and nothing else -- anything more and `main` moved for
/// some other reason as well.
fn is_update_merge(flake: &Path, head: &str, p: &PendingUpdate) -> Result<bool> {
    if let Some(rev) = &p.adopted {
        return Ok(head == rev);
    }
    // A root commit has no parent, and is no merge of anything.
    let Ok(parent) = git::rev_parse(flake, &format!("{head}^")) else {
        return Ok(false);
    };
    if parent != p.main_rev
        || git::git(flake, &["diff", "--name-only", &p.main_rev, head, "--"])? != "flake.lock"
    {
        return Ok(false);
    }
    is_update_lock(
        &git::blob_at(flake, head, "flake.lock")?,
        &p.lock_hash,
        || git::blob_at(flake, &p.main_rev, "flake.lock"),
    )
}

/// Is `actual` (a `flake.lock` blob id) the lock of the update identified by
/// `lock_hash`?
///
/// A state.json written before `lock_hash` existed has it empty (it is
/// `#[serde(default)]`). That update cannot be identified exactly, so the
/// best available answer is whether `actual` is *a* lock bump at all: it must
/// differ from the lock committed at the update's `main_rev`, which `base`
/// yields. `base` is only called in that case, so the ordinary path costs no
/// extra git call.
fn is_update_lock(
    actual: &str,
    lock_hash: &str,
    base: impl FnOnce() -> Result<String>,
) -> Result<bool> {
    if lock_hash.is_empty() {
        Ok(actual != base()?)
    } else {
        Ok(actual == lock_hash)
    }
}

/// What the privileged helper came back with.
#[derive(Debug, PartialEq, Eq)]
enum HelperOutcome {
    /// The profile and boot entry are set and, for `switch`, the activation
    /// ran. `warning` is set when it exited with [`SWITCH_UNITS_FAILED`].
    Done { warning: Option<String> },
    /// The authentication dialog was declined; nothing changed.
    Declined,
}

/// `switch-to-configuration`'s exit status when the activation completed but
/// some units are in the `failed` state afterwards.
const SWITCH_UNITS_FAILED: i32 = 4;

/// The user-facing caveat for a switch that exited [`SWITCH_UNITS_FAILED`].
/// Quotes switch-to-configuration's own list of failed units when it can be
/// found in `stderr`, and the last few lines otherwise.
fn units_failed_warning(stderr: &str) -> String {
    const PREFIX: &str = "warning: the following units failed: ";
    let units = stderr
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(PREFIX))
        .map(str::trim)
        .filter(|units| !units.is_empty());
    match units {
        Some(units) => format!(
            "The system was activated, but these units failed during the switch: {units}. \
             Check them with `systemctl --failed`."
        ),
        None => format!(
            "The system was activated, but some units failed during the switch. Check them \
             with `systemctl --failed`.\n{}",
            tail(stderr.trim(), 3)
        ),
    }
}

/// Did run0 (or `systemctl start` on the apply unit) fail because
/// authorization was declined or the dialog dismissed, rather than because
/// the switch itself failed?
fn auth_declined(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("access denied") || s.contains("authentication") || s.contains("not authorized")
}

/// Did nix fail because GitHub's API rate limit refused to resolve an input?
/// GitHub answers the primary limit with 403 or 429 and a body saying "API
/// rate limit exceeded", and a secondary limit with "secondary rate limit";
/// nix quotes both the status and the body in its error.
fn rate_limited(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("rate limit") && (m.contains("http error 403") || m.contains("http error 429"))
}

/// Is this failed check one to retry quietly? Only an unattended check: a
/// manual one is someone waiting for an answer.
fn quiet_retry(trigger: Trigger, message: &str, streak: u32) -> bool {
    trigger == Trigger::Scheduled && rate_limited(message) && streak < QUIET_RATE_LIMITS
}

/// Is the input at attr path `name` the quiet input `quiet`, or one of its
/// own inputs? On whole path segments: `my-dev` covers `my-dev/nixpkgs`
/// but not `my-devtools`.
fn under_quiet(name: &str, quiet: &str) -> bool {
    name == quiet
        || name
            .strip_prefix(quiet)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Does a scheduled check's new update go unannounced (#9)? Only when a quiet
/// input actually moved -- so an empty parse, or no quiet inputs at all,
/// notifies exactly as before -- and every other entry is one the previous
/// pending update already carried, identically. The list is always the whole
/// main->new diff, so without that comparison an unapplied nixpkgs update
/// would be announced again on every commit to a quiet input.
fn quiet_update(
    quiet: &[String],
    inputs: &[InputChange],
    previous: Option<&PendingUpdate>,
) -> bool {
    let is_quiet = |c: &InputChange| quiet.iter().any(|q| under_quiet(&c.name, q));
    if !inputs.iter().any(is_quiet) {
        return false;
    }
    let announced = previous.map_or(&[][..], |p| p.inputs.as_slice());
    inputs
        .iter()
        .filter(|c| !is_quiet(c))
        .all(|c| announced.contains(c))
}

/// What "Update applied" adds when the system it left boots another kernel.
const RESTART_TO_FINISH: &str = "Restart to finish: the kernel changed.";

/// A program or path outside the checkout that the build, apply and restore
/// paths reach for, overridable from the environment the way nix itself is
/// (`NIXOS_UPDATE_NIX`, in `nix.rs`). The overrides exist so the tests can
/// run the pipeline end to end against stand-ins; a real session sets none of
/// them, and the defaults are what the daemon has always used.
fn seam(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

/// The running system. `NIXOS_UPDATE_CURRENT_SYSTEM` in the tests.
fn current_system() -> PathBuf {
    seam("NIXOS_UPDATE_CURRENT_SYSTEM", "/run/current-system")
}

/// The system profile, which both `switch` and `boot` set.
/// `NIXOS_UPDATE_SYSTEM_PROFILE` in the tests.
fn system_profile() -> PathBuf {
    seam(
        "NIXOS_UPDATE_SYSTEM_PROFILE",
        "/nix/var/nix/profiles/system",
    )
}

/// Resolved from PATH, never the wrapper: see [`Worker::run_system_helper`].
/// `NIXOS_UPDATE_RUN0` in the tests.
fn run0() -> PathBuf {
    seam("NIXOS_UPDATE_RUN0", "run0")
}

/// Resolved from PATH, never the wrapper: see [`Worker::run_home_activation`].
/// `NIXOS_UPDATE_SYSTEMD_RUN` in the tests.
fn systemd_run() -> PathBuf {
    seam("NIXOS_UPDATE_SYSTEMD_RUN", "systemd-run")
}

fn apply_helper() -> Result<PathBuf> {
    if let Ok(helper) = std::env::var("NIXOS_UPDATE_APPLY_HELPER") {
        return Ok(PathBuf::from(helper));
    }
    let exe = std::env::current_exe().context("resolving own executable path")?;
    exe.parent()
        .and_then(Path::parent)
        .map(|prefix| prefix.join("libexec/nixos-update-apply-system"))
        .filter(|helper| helper.exists())
        .ok_or_else(|| {
            anyhow!("nixos-update-apply-system helper not found; set NIXOS_UPDATE_APPLY_HELPER for dev runs")
        })
}

/// Last `lines` lines of a message, for notification bodies.
fn tail(message: &str, lines: usize) -> String {
    let all: Vec<&str> = message.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}

fn truncate(message: &str, max: usize) -> String {
    if message.len() <= max {
        message.to_string()
    } else {
        let mut end = max;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\u{2026}", &message[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The restart case of #23: a check that fails after `ensure_worktree`
    /// leaves the out-links but resets the worktree lock to main's.
    #[test]
    fn a_built_update_whose_lock_was_reset_is_not_restored() {
        let r = is_update_lock("main-lock", "checked-lock", || Ok("main-lock".into()));
        assert!(!r.unwrap());
    }

    #[test]
    fn the_checked_lock_is_the_update_lock() {
        let r = is_update_lock("checked", "checked", || {
            panic!("base must not be read when lock_hash is known")
        });
        assert!(r.unwrap());
    }

    #[test]
    fn a_lock_from_another_check_is_not_the_update_lock() {
        let r = is_update_lock("other", "checked", || {
            panic!("base must not be read when lock_hash is known")
        });
        assert!(!r.unwrap());
    }

    /// `lock_hash` is `#[serde(default)]`; a state.json from before it existed
    /// must still restore.
    #[test]
    fn a_state_file_without_lock_hash_accepts_any_lock_bump() {
        assert!(is_update_lock("bumped", "", || Ok("base".into())).unwrap());
    }

    #[test]
    fn a_state_file_without_lock_hash_still_refuses_main_s_own_lock() {
        assert!(!is_update_lock("base", "", || Ok("base".into())).unwrap());
    }

    #[test]
    fn a_failure_to_read_the_base_lock_is_an_error_not_an_answer() {
        assert!(is_update_lock("x", "", || Err(anyhow!("boom"))).is_err());
    }

    #[test]
    fn the_failed_units_warning_quotes_switch_to_configurations_list() {
        let stderr = "activating the configuration...\n\
                      starting the following units: polkit.service\n\
                      warning: the following units failed: fwupd-refresh.service\n\
                      \u{d7} fwupd-refresh.service - Refresh fwupd metadata and update motd\n";
        let warning = units_failed_warning(stderr);
        assert!(warning.starts_with("The system was activated, but these units failed"));
        assert!(warning.contains("fwupd-refresh.service."));
        assert!(!warning.contains("Refresh fwupd metadata"));
    }

    #[test]
    fn the_failed_units_warning_falls_back_to_the_tail() {
        let warning = units_failed_warning("one\ntwo\nthree\nfour\n");
        assert!(warning.starts_with("The system was activated, but some units failed"));
        assert!(warning.ends_with("two\nthree\nfour"));
    }

    #[test]
    fn no_interval_means_no_scheduled_check() {
        let now = Instant::now();
        let schedule = Schedule::new(None, now);
        assert!(!schedule.check_due(now + Duration::from_secs(86_400 * 365)));
        assert_eq!(schedule.wakeup(now), Schedule::IDLE);
    }

    #[test]
    fn an_unrepresentable_interval_never_comes_due() {
        let now = Instant::now();
        let schedule = Schedule::new(Some(Duration::from_secs(u64::MAX)), now);
        assert!(!schedule.check_due(now));
        assert_eq!(schedule.wakeup(now), Schedule::IDLE);
    }

    const RATE_LIMIT_STDERR: &str = "error:
       … while updating the lock file of flake 'git+file:///tmp/i17/ghe-403?ref=refs/heads/main&rev=328c574b1b140c376728b5bf53e48e7e509bd5fe'

       … while updating the flake input 'baz'

       … while fetching the input 'github:foo/baz?host=localhost'

       error: unable to download 'https://localhost/api/v3/repos/foo/baz/commits/HEAD': HTTP error 403

       response body:

       {\"message\": \"API rate limit exceeded for 203.0.113.7. (But here's the good news: Authenticated requests get a higher rate limit. Check out the documentation for more details.)\", \"documentation_url\": \"https://docs.github.com/rest/overview/resources-in-the-rest-api#rate-limiting\"}
";

    fn rate_limit_message() -> String {
        format!("nix flake update --flake /w failed:\n{RATE_LIMIT_STDERR}")
    }

    #[test]
    fn a_github_rate_limit_is_recognised() {
        assert!(rate_limited(&rate_limit_message()));
        let as_429 = rate_limit_message().replace("HTTP error 403", "HTTP error 429");
        assert!(rate_limited(&as_429));
    }

    #[test]
    fn other_http_failures_are_not_a_rate_limit() {
        assert!(!rate_limited(
            "unable to download '.../commits/HEAD': HTTP error 404\n\nresponse body:\n\n{\"message\":\"Not Found\"}"
        ));
        assert!(!rate_limited(
            "unable to download '.../commits/HEAD': HTTP error 403\n\nresponse body:\n\n{\"message\":\"Bad credentials\"}"
        ));
        assert!(!rate_limited(
            "error: attribute 'rate limit' missing, no HTTP involved"
        ));
    }

    fn change(name: &str, after: &str) -> InputChange {
        InputChange {
            name: name.into(),
            kind: nixos_update_manager::InputKind::Updated,
            before: Some("old".into()),
            after: Some(after.into()),
        }
    }

    fn announced(inputs: Vec<InputChange>) -> PendingUpdate {
        PendingUpdate {
            summary: Summary {
                total: nixos_update_manager::Counts::default(),
                system: nixos_update_manager::Counts::default(),
                home: nixos_update_manager::Counts::default(),
            },
            system_path: None,
            home_path: None,
            main_rev: String::new(),
            lock_hash: String::new(),
            packages: Vec::new(),
            inputs,
            roots: Vec::new(),
            plan: None,
            baseline: None,
            adopted: None,
            restart_needed: false,
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn nothing_is_quiet_without_quiet_inputs_or_a_parse() {
        assert!(!quiet_update(&[], &[change("my-dev", "b")], None));
        assert!(!quiet_update(&names(&["my-dev"]), &[], None));
    }

    #[test]
    fn an_update_moving_only_quiet_inputs_is_quiet() {
        let inputs = [change("my-dev", "b"), change("my-dev/nixpkgs", "c")];
        assert!(quiet_update(&names(&["my-dev"]), &inputs, None));
    }

    #[test]
    fn a_mixed_update_is_not_quiet() {
        let inputs = [change("nixpkgs", "b"), change("my-dev", "x")];
        assert!(!quiet_update(&names(&["my-dev"]), &inputs, None));
    }

    #[test]
    fn a_quiet_name_matches_whole_path_segments() {
        assert!(!quiet_update(
            &names(&["my"]),
            &[change("my-dev", "b")],
            None
        ));
        assert!(!quiet_update(
            &names(&["my-dev"]),
            &[change("my-devtools", "b")],
            None
        ));
    }

    #[test]
    fn quiet_movement_on_top_of_an_announced_update_is_quiet() {
        let previous = announced(vec![change("nixpkgs", "b")]);
        let quiet = names(&["my-dev"]);
        let same = [change("nixpkgs", "b"), change("my-dev", "x")];
        assert!(quiet_update(&quiet, &same, Some(&previous)));
        let moved = [change("nixpkgs", "c"), change("my-dev", "x")];
        assert!(!quiet_update(&quiet, &moved, Some(&previous)));
    }

    #[test]
    fn only_a_scheduled_check_retries_quietly() {
        let msg = rate_limit_message();
        assert!(!quiet_retry(Trigger::Manual, &msg, 0));
        assert!(quiet_retry(Trigger::Scheduled, &msg, 0));
        assert!(!quiet_retry(Trigger::Scheduled, "HTTP error 404", 0));
    }

    #[test]
    fn quiet_retries_give_up_after_the_limit() {
        let msg = rate_limit_message();
        assert!(quiet_retry(Trigger::Scheduled, &msg, QUIET_RATE_LIMITS - 1));
        assert!(!quiet_retry(Trigger::Scheduled, &msg, QUIET_RATE_LIMITS));
    }

    #[test]
    fn a_rate_limit_retry_comes_no_later_than_an_hour() {
        let now = Instant::now();
        let mut schedule = Schedule::new(Some(Duration::from_secs(6 * 3600)), now);
        schedule.arm_retry(now);
        assert!(!schedule.check_due(now + Duration::from_secs(3599)));
        assert!(schedule.check_due(now + Duration::from_secs(3600)));

        let mut short = Schedule::new(Some(Duration::from_secs(600)), now);
        short.arm_retry(now);
        assert!(!short.check_due(now + Duration::from_secs(599)));
        assert!(short.check_due(now + Duration::from_secs(600)));
    }

    #[test]
    fn a_rate_limit_retry_without_an_interval_never_comes_due() {
        let now = Instant::now();
        let mut schedule = Schedule::new(None, now);
        schedule.arm_retry(now);
        assert!(!schedule.check_due(now + Duration::from_secs(1_000_000)));
        assert_eq!(schedule.wakeup(now), Schedule::IDLE);

        let mut huge = Schedule::new(Some(Duration::from_secs(u64::MAX)), now);
        huge.arm_retry(now);
        assert!(huge.check_due(now + Duration::from_secs(3600)));
    }

    #[test]
    fn a_check_comes_due_one_interval_after_it_was_armed() {
        let now = Instant::now();
        let interval = Duration::from_secs(600);
        let mut schedule = Schedule::new(Some(interval), now);
        assert!(!schedule.check_due(now + Duration::from_secs(599)));
        assert!(schedule.check_due(now + interval));
        assert_eq!(
            schedule.wakeup(now + Duration::from_secs(100)),
            Duration::from_secs(500)
        );

        // Re-arming from later pushes it out: a manual check resets the clock.
        let later = now + Duration::from_secs(500);
        schedule.arm_check(later);
        assert!(!schedule.check_due(now + interval));
        assert!(schedule.check_due(later + interval));
    }

    #[test]
    fn the_blocked_poll_is_the_sooner_timer_and_clears() {
        let now = Instant::now();
        let mut schedule = Schedule::new(Some(Duration::from_secs(3600)), now);
        schedule.arm_blocked_poll(now);
        assert_eq!(schedule.wakeup(now), Schedule::BLOCKED_POLL);
        assert!(schedule.blocked_poll_due(now + Schedule::BLOCKED_POLL));
        schedule.clear_blocked_poll();
        assert!(!schedule.blocked_poll_due(now + Schedule::BLOCKED_POLL));
        assert_eq!(schedule.wakeup(now), Duration::from_secs(3600));
    }

    #[test]
    fn a_due_timer_wakes_immediately_and_the_idle_sleep_is_bounded() {
        let now = Instant::now();
        let schedule = Schedule::new(Some(Duration::from_secs(1)), now);
        assert_eq!(
            schedule.wakeup(now + Duration::from_secs(5)),
            Duration::ZERO
        );
        let idle = Schedule::new(Some(Duration::from_secs(86_400 * 30)), now);
        assert_eq!(idle.wakeup(now), Schedule::IDLE);
    }

    use crate::updater::git::tests::{commit_all, scratch_repo_on};
    use nixos_update_manager::Counts;

    /// A scratch repo with its update worktree, and the update a check would
    /// have recorded: `checked\n` written over main's `flake.lock`.
    fn checked_update(name: &str) -> (PathBuf, PathBuf, PendingUpdate) {
        checked_update_on(name, "main")
    }

    /// The same, on a main branch of another name.
    fn checked_update_on(name: &str, main: &str) -> (PathBuf, PathBuf, PendingUpdate) {
        let repo = scratch_repo_on(name, main);
        let wt = repo.parent().unwrap().join("worktree");
        // The worktree shares the repo's config, so this lets `commit_lock`
        // commit in a sandbox with no git identity.
        git::git(&repo, &["config", "user.name", "test"]).unwrap();
        git::git(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
        git::git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        git::ensure_worktree(&repo, &wt, "nixos-update", main).unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        let p = PendingUpdate {
            summary: Summary {
                total: Counts::default(),
                system: Counts::default(),
                home: Counts::default(),
            },
            system_path: Some("/nix/store/aaa".into()),
            home_path: Some("/nix/store/bbb".into()),
            main_rev: git::rev_parse(&repo, main).unwrap(),
            lock_hash: git::hash_object(&wt, "flake.lock").unwrap(),
            packages: Vec::new(),
            inputs: Vec::new(),
            roots: Vec::new(),
            plan: None,
            baseline: None,
            adopted: None,
            restart_needed: false,
        };
        (repo, wt, p)
    }

    #[test]
    fn the_worktree_holds_the_lock_a_check_left_in_it() {
        let (repo, wt, p) = checked_update("has-lock");
        assert!(worktree_has_update_lock(&repo, &wt, &p).unwrap());
    }

    /// The restart case of #23: a later check's `ensure_worktree` reset throws
    /// the lock away while the out-links survive.
    #[test]
    fn a_reset_worktree_no_longer_holds_the_update_lock() {
        let (repo, wt, p) = checked_update("reset-lock");
        git::ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        assert!(!worktree_has_update_lock(&repo, &wt, &p).unwrap());
    }

    #[test]
    fn a_worktree_without_a_lock_file_does_not_hold_the_update_lock() {
        let (repo, wt, p) = checked_update("no-lock");
        std::fs::remove_file(wt.join("flake.lock")).unwrap();
        assert!(!worktree_has_update_lock(&repo, &wt, &p).unwrap());
    }

    /// An old state.json has no `lock_hash`; any lock bump counts, main's own
    /// lock (what a reset leaves) does not.
    #[test]
    fn an_update_without_lock_hash_is_judged_against_main_s_lock() {
        let (repo, wt, mut p) = checked_update("v1-lock");
        p.lock_hash = String::new();
        assert!(worktree_has_update_lock(&repo, &wt, &p).unwrap());
        git::ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        assert!(!worktree_has_update_lock(&repo, &wt, &p).unwrap());
    }

    #[test]
    fn merging_the_checked_lock_fast_forwards_main_to_it() {
        let (repo, wt, p) = checked_update("merge-ok");
        merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).unwrap();
        assert_eq!(
            git::blob_at(&repo, "main", "flake.lock").unwrap(),
            p.lock_hash
        );
    }

    /// Guards the bug: the merge used to name `main` and fail on a checkout
    /// whose branch is called something else.
    #[test]
    fn merging_into_a_main_branch_of_another_name() {
        let (repo, wt, p) = checked_update_on("merge-trunk", "trunk");
        merge_lock(&repo, &wt, "nixos-update", "trunk", "test-host", &p).unwrap();
        assert_eq!(
            git::blob_at(&repo, "trunk", "flake.lock").unwrap(),
            p.lock_hash
        );
    }

    /// The bug itself: after a reset the branch sits on main, which used to
    /// read as "already merged" and report success with nothing merged.
    #[test]
    fn a_reset_worktree_is_not_reported_as_already_merged() {
        let (repo, wt, p) = checked_update("merge-reset");
        git::ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        let main_before = git::rev_parse(&repo, "main").unwrap();
        assert!(merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).is_err());
        assert_eq!(git::rev_parse(&repo, "main").unwrap(), main_before);
    }

    /// A repeat after a real merge is still the quiet success it was meant to be.
    #[test]
    fn merging_twice_is_not_an_error() {
        let (repo, wt, p) = checked_update("merge-twice");
        merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).unwrap();
        merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).unwrap();
        assert_eq!(
            git::blob_at(&repo, "main", "flake.lock").unwrap(),
            p.lock_hash
        );
        // One commit on top of the checked main, not one per attempt.
        assert_eq!(
            git::git(
                &repo,
                &["rev-list", "--count", &format!("{}..main", p.main_rev)]
            )
            .unwrap(),
            "1"
        );
    }

    #[test]
    fn a_branch_carrying_another_lock_is_not_merged() {
        let (repo, wt, p) = checked_update("merge-other");
        std::fs::write(wt.join("flake.lock"), "other\n").unwrap();
        commit_all(&wt, "someone else's bump");
        let main_before = git::rev_parse(&repo, "main").unwrap();
        assert!(merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).is_err());
        assert_eq!(git::rev_parse(&repo, "main").unwrap(), main_before);
    }

    /// #31: the merge an earlier apply made is the update's own, so `main`
    /// standing on it is "merged", not "moved".
    #[test]
    fn main_on_the_update_s_own_merge_is_merged() {
        let (repo, wt, p) = checked_update("main-at-merged");
        assert_eq!(main_at(&repo, "main", &p).unwrap(), MainAt::Checked);
        merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).unwrap();
        assert_eq!(main_at(&repo, "main", &p).unwrap(), MainAt::Merged);
    }

    /// A commit on top of `main_rev` that carries the update's lock and
    /// something else besides is not the update's merge.
    #[test]
    fn a_lock_commit_that_changes_more_is_not_the_update_s_merge() {
        let (repo, wt, p) = checked_update("main-at-more");
        std::fs::write(wt.join("other.txt"), "more\n").unwrap();
        commit_all(&wt, "the lock and more");
        git::merge_back(&repo, "nixos-update", "main").unwrap();
        assert_eq!(main_at(&repo, "main", &p).unwrap(), MainAt::Moved);
    }

    /// Nor is the merge with a further commit on top of it.
    #[test]
    fn main_moving_past_the_update_s_merge_is_moved() {
        let (repo, wt, p) = checked_update("main-at-past");
        merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).unwrap();
        std::fs::write(repo.join("other.txt"), "moved\n").unwrap();
        commit_all(&repo, "main moves on");
        assert_eq!(main_at(&repo, "main", &p).unwrap(), MainAt::Moved);
    }

    /// An update adopted from the remote (#8) whose commit changed only the
    /// configuration: the worktree's branch on that commit, with `main`'s
    /// own lock.
    fn adopted_config_change(name: &str) -> (PathBuf, PathBuf, PendingUpdate) {
        let (repo, wt, mut p) = checked_update(name);
        git::git(&wt, &["checkout", "--", "flake.lock"]).unwrap();
        std::fs::write(wt.join("configuration.nix"), "{ }\n").unwrap();
        commit_all(&wt, "configure on another host");
        p.lock_hash = git::hash_object(&wt, "flake.lock").unwrap();
        p.adopted = Some(git::rev_parse(&wt, "HEAD").unwrap());
        (repo, wt, p)
    }

    #[test]
    fn an_adopted_commit_is_merged_by_fast_forwarding_main_to_it() {
        let (repo, wt, p) = adopted_config_change("merge-adopted");
        assert!(worktree_has_update_lock(&repo, &wt, &p).unwrap());
        merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).unwrap();
        assert_eq!(
            git::rev_parse(&repo, "main").unwrap(),
            *p.adopted.as_ref().unwrap()
        );
    }

    /// The lock cannot tell a reset branch from that update -- both carry
    /// `main`'s lock -- so the adopted commit has to. Without it the reset
    /// branch read as holding the update, and the merge as already done.
    #[test]
    fn a_reset_branch_does_not_pass_for_an_adopted_update() {
        let (repo, wt, p) = adopted_config_change("merge-adopted-reset");
        git::ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        let main_before = git::rev_parse(&repo, "main").unwrap();
        assert!(!worktree_has_update_lock(&repo, &wt, &p).unwrap());
        assert!(merge_lock(&repo, &wt, "nixos-update", "main", "test-host", &p).is_err());
        assert_eq!(git::rev_parse(&repo, "main").unwrap(), main_before);
    }

    // --- The worker against recording fakes (#4). ---------------------------

    use std::sync::{Arc, Mutex};

    /// One call the worker made on its frontend or its notifier, in the order
    /// it made them. One log for both, so the interleaving is asserted too.
    #[derive(Debug, Clone, PartialEq)]
    enum Seen {
        State(&'static str),
        Progress(u8),
        HasError(bool),
        RestartPending(bool),
        UiShutdown,
        /// Summary and body: the body is what tells a boot-only apply, or a
        /// caveat, from a plain success.
        Info(String, String),
        Status(String),
        ClearStatus,
        Blocked(String),
        Error(String, String),
        ProgressShown(u8),
        ProgressUpdated(u8),
        ProgressClosed,
        Failure(String),
        ClearFailure,
        UpdatesAvailable {
            built: bool,
            scheduled: bool,
        },
        ClearPending,
        CloseAll,
    }

    type Log = Arc<Mutex<Vec<Seen>>>;

    fn state_name(state: &State) -> &'static str {
        match state {
            State::Idle => "Idle",
            State::Checking => "Checking",
            State::UpToDate { .. } => "UpToDate",
            State::UpdatesAvailable(_) => "UpdatesAvailable",
            State::Building(_) => "Building",
            State::Applying => "Applying",
            State::Error { .. } => "Error",
            State::Blocked { .. } => "Blocked",
        }
    }

    struct RecordingUi(Log);

    impl Ui for RecordingUi {
        fn set_state(&self, state: State) {
            self.0.lock().unwrap().push(Seen::State(state_name(&state)));
        }
        fn progress(&self, progress: &Progress) {
            self.0
                .lock()
                .unwrap()
                .push(Seen::Progress(progress.percent()));
        }
        fn set_has_error(&self, has_error: bool) {
            self.0.lock().unwrap().push(Seen::HasError(has_error));
        }
        fn set_restart_pending(&self, restart_pending: bool) {
            self.0
                .lock()
                .unwrap()
                .push(Seen::RestartPending(restart_pending));
        }
        fn shutdown(&self) {
            self.0.lock().unwrap().push(Seen::UiShutdown);
        }
    }

    struct RecordingNotify(Log);

    struct RecordingProgress(Log);

    impl ProgressDisplay for RecordingProgress {
        fn update(&mut self, progress: &Progress) {
            self.0
                .lock()
                .unwrap()
                .push(Seen::ProgressUpdated(progress.percent()));
        }
        fn close(self: Box<Self>) {
            self.0.lock().unwrap().push(Seen::ProgressClosed);
        }
    }

    impl Notify for RecordingNotify {
        fn info(&self, summary: &str, body: &str) {
            self.0
                .lock()
                .unwrap()
                .push(Seen::Info(summary.into(), body.into()));
        }
        fn status(&self, _icon: Icon, summary: &str, _body: &str) {
            self.0.lock().unwrap().push(Seen::Status(summary.into()));
        }
        fn clear_status(&self) {
            self.0.lock().unwrap().push(Seen::ClearStatus);
        }
        fn blocked(&self, reason: &str) {
            self.0.lock().unwrap().push(Seen::Blocked(reason.into()));
        }
        fn error(&self, summary: &str, body: &str) {
            self.0
                .lock()
                .unwrap()
                .push(Seen::Error(summary.into(), body.into()));
        }
        fn progress(&self, progress: &Progress) -> Option<Box<dyn ProgressDisplay>> {
            self.0
                .lock()
                .unwrap()
                .push(Seen::ProgressShown(progress.percent()));
            Some(Box::new(RecordingProgress(self.0.clone())))
        }
        fn failure(&self, summary: String, _body: String) {
            self.0.lock().unwrap().push(Seen::Failure(summary));
        }
        fn clear_failure(&self) {
            self.0.lock().unwrap().push(Seen::ClearFailure);
        }
        fn updates_available(&self, pending: &PendingUpdate, scheduled: bool) {
            self.0.lock().unwrap().push(Seen::UpdatesAvailable {
                built: pending.built(),
                scheduled,
            });
        }
        fn clear_pending(&self) {
            self.0.lock().unwrap().push(Seen::ClearPending);
        }
        fn close_all(&self) {
            self.0.lock().unwrap().push(Seen::CloseAll);
        }
    }

    fn take(log: &Log) -> Vec<Seen> {
        std::mem::take(&mut *log.lock().unwrap())
    }

    /// A worker on a scratch checkout, with its cache next to it (outside the
    /// repository, so the worktree it holds never makes `main` look dirty).
    fn fake_worker(name: &str) -> (Worker, Log, PathBuf) {
        fake_worker_on(name, "main")
    }

    /// The same, on a checkout whose main branch has another name.
    fn fake_worker_on(name: &str, main: &str) -> (Worker, Log, PathBuf) {
        let repo = scratch_repo_on(&format!("worker-{name}"), main);
        git::git(&repo, &["config", "user.name", "test"]).unwrap();
        git::git(&repo, &["config", "user.email", "test@example.invalid"]).unwrap();
        git::git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        let cfg = Config {
            flake: repo.clone(),
            host: "test-host".into(),
            user: "test".into(),
            branch: "nixos-update".into(),
            main_branch: main.into(),
            cache_dir: repo.parent().unwrap().join("cache"),
            icon_dir: None,
            terminal: None,
            terminal_args: Vec::new(),
            editor: "true".into(),
            claude: "true".into(),
            review_dialog: None,
            check_interval: None,
            auto_build: false,
            quiet_inputs: Vec::new(),
            remote: Some("origin".into()),
            auto_push: false,
            frontend: crate::config::Frontend::Tray,
            // Next to the stand-ins, which put a link there; a worker
            // without them has nothing booted to compare and never sees a
            // restart, whatever the machine running the tests booted.
            booted_system: repo.parent().unwrap().join("stand-ins/booted-system"),
        };
        std::fs::create_dir_all(&cfg.cache_dir).unwrap();
        let log = Log::default();
        let worker = Worker::new(
            cfg,
            Box::new(RecordingNotify(log.clone())),
            Box::new(RecordingUi(log.clone())),
            None,
            Canceller::default(),
        );
        (worker, log, repo)
    }

    /// An unbuilt update as a check would have left it: the bumped lock in
    /// the worktree and the record in state.json.
    fn leave_unbuilt_update(worker: &Worker) -> PendingUpdate {
        let wt = worker.cfg.worktree();
        git::ensure_worktree(
            &worker.cfg.flake,
            &wt,
            &worker.cfg.branch,
            &worker.cfg.main_branch,
        )
        .unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        let p = PendingUpdate {
            summary: Summary {
                total: Counts::default(),
                system: Counts::default(),
                home: Counts::default(),
            },
            system_path: None,
            home_path: None,
            main_rev: git::rev_parse(&worker.cfg.flake, &worker.cfg.main_branch).unwrap(),
            lock_hash: git::hash_object(&wt, "flake.lock").unwrap(),
            packages: Vec::new(),
            inputs: Vec::new(),
            roots: Vec::new(),
            plan: None,
            baseline: None,
            adopted: None,
            restart_needed: false,
        };
        state::save_pending(&worker.cfg.state_file(), &p).unwrap();
        p
    }

    fn building(paths: u32, done: u64) -> Progress {
        Progress {
            plan: BuildPlan {
                paths,
                ..BuildPlan::default()
            },
            paths_done: done,
            ..Progress::default()
        }
    }

    /// A dirty checkout used to hold a pending update back, blocked, at
    /// startup. Validation never looks at the checkout's working tree, so the
    /// update comes back as it was.
    #[test]
    fn a_dirty_checkout_does_not_block_a_restore() {
        let (mut worker, log, repo) = fake_worker("dirty-restore");
        leave_unbuilt_update(&worker);
        std::fs::write(repo.join("dirty.txt"), "x\n").unwrap();

        worker.restore();

        assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
    }

    fn refusal(lock_dirty: bool, changes: Option<&str>, drift: Drift) -> Option<String> {
        apply_refusal(Path::new("/f"), "trunk", lock_dirty, changes, drift)
    }

    #[test]
    fn a_clean_checkout_never_refuses() {
        for drift in [Drift::Matches, Drift::Differs, Drift::Unknown] {
            assert_eq!(refusal(false, None, drift), None);
        }
    }

    #[test]
    fn local_changes_refuse_only_when_the_baseline_is_not_what_runs() {
        assert_eq!(refusal(false, Some("a.nix"), Drift::Matches), None);
        assert_eq!(
            refusal(false, Some("a.nix"), Drift::Differs).as_deref(),
            Some(
                "The running system was not built from committed trunk, and /f has uncommitted \
                 changes (a.nix). Applying would replace whatever is running with trunk plus the \
                 update. Commit or discard the changes first."
            )
        );
        assert!(refusal(false, Some("a.nix"), Drift::Unknown)
            .unwrap()
            .starts_with("The running system could not be compared with committed trunk"));
    }

    #[test]
    fn a_modified_lock_always_refuses() {
        for drift in [Drift::Matches, Drift::Differs, Drift::Unknown] {
            assert!(refusal(true, Some("flake.lock"), drift)
                .unwrap()
                .starts_with("flake.lock has uncommitted changes in /f"));
        }
    }

    #[test]
    fn a_valid_pending_update_is_restored_to_the_frontend() {
        let (mut worker, log, _repo) = fake_worker("restore-pending");
        leave_unbuilt_update(&worker);

        worker.restore();

        assert_eq!(take(&log), vec![Seen::State("UpdatesAvailable")]);
        assert!(matches!(worker.state, State::UpdatesAvailable(_)));
    }

    #[test]
    fn a_stale_pending_update_is_discarded_silently() {
        let (mut worker, log, repo) = fake_worker("restore-stale");
        leave_unbuilt_update(&worker);
        std::fs::write(repo.join("other.txt"), "moved\n").unwrap();
        commit_all(&repo, "main moves on");

        worker.restore();

        assert_eq!(take(&log), Vec::<Seen>::new());
        assert!(!worker.cfg.state_file().exists());
    }

    /// A build of an update whose `main` moved is refused before nix is ever
    /// run, and the order of what the user sees is part of the contract: the
    /// offer is withdrawn before the build starts.
    #[test]
    fn building_a_stale_update_reports_it_and_goes_idle() {
        let (mut worker, log, repo) = fake_worker("build-stale");
        leave_unbuilt_update(&worker);
        worker.restore();
        take(&log);
        std::fs::write(repo.join("other.txt"), "moved\n").unwrap();
        commit_all(&repo, "main moves on");

        worker.build(Trigger::Manual);

        assert_eq!(
            take(&log),
            vec![
                Seen::ClearPending,
                Seen::State("Building"),
                Seen::Error(
                    "Update no longer applies".into(),
                    "main moved since the last check; run Check for updates again.".into()
                ),
                Seen::State("Idle"),
            ]
        );
        assert!(!worker.cfg.state_file().exists());
    }

    /// Guards the ordering `main.rs` used to get by calling `tray.shutdown()`
    /// itself: notifications go first, then the frontend.
    #[test]
    fn shutdown_closes_notifications_before_the_frontend() {
        let (worker, log, _repo) = fake_worker("shutdown");
        worker.shutdown();
        assert_eq!(take(&log), vec![Seen::CloseAll, Seen::UiShutdown]);
    }

    /// The throttle stays in the worker, so every frontend gets it.
    #[test]
    fn the_reporter_throttles_before_the_frontend_sees_anything() {
        let log = Log::default();
        let ui = RecordingUi(log.clone());
        let notify = RecordingNotify(log.clone());

        let mut reporter = Reporter::new(&ui, &notify, &building(100, 0), false);
        assert_eq!(take(&log), vec![Seen::Progress(0), Seen::ProgressShown(0)]);

        // Inside the second: dropped, however far it moved.
        reporter.report(&building(100, 50), false);
        assert_eq!(take(&log), Vec::<Seen>::new());

        // A boundary is reported regardless.
        reporter.report(&building(100, 50), true);
        assert_eq!(
            take(&log),
            vec![Seen::Progress(50), Seen::ProgressUpdated(50)]
        );

        // A second later but the same whole percent: still dropped.
        reporter.last = Instant::now() - Duration::from_secs(2);
        reporter.report(&building(1000, 504), false);
        assert_eq!(take(&log), Vec::<Seen>::new());

        // A second later and a new percent: reported.
        reporter.report(&building(100, 51), false);
        assert_eq!(
            take(&log),
            vec![Seen::Progress(51), Seen::ProgressUpdated(51)]
        );

        reporter.finish();
        assert_eq!(take(&log), vec![Seen::ProgressClosed]);
    }

    /// An unattended build never asks for a progress notification, so there
    /// is nothing to close at the end -- but the frontend still gets the bar.
    #[test]
    fn a_quiet_reporter_drives_the_frontend_only() {
        let log = Log::default();
        let ui = RecordingUi(log.clone());
        let notify = RecordingNotify(log.clone());

        let mut reporter = Reporter::new(&ui, &notify, &building(10, 0), true);
        reporter.report(&building(10, 10), true);
        reporter.finish();

        assert_eq!(take(&log), vec![Seen::Progress(0), Seen::Progress(100)]);
    }

    // The pipeline end to end, against stand-ins (#5): check, build, apply
    // and restore, driven through the recording fakes above.
    mod pipeline;
}
