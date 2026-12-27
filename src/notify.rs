use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use notify_rust::{ActionResponse, Hint, Notification, NotificationHandle, Timeout, Urgency};

use crate::icons::{Icon, Icons};
use crate::state::{PendingUpdate, Progress};
use crate::troubleshoot::Action;
use crate::{ApplyMode, Command};

const APP_NAME: &str = "NixOS Updates";

/// The id of the desktop entry the home module installs, and of the Strata
/// tile. Servers match their per-app rules (and Strata its name and grouping)
/// on it, so every notification names it.
const DESKTOP_ENTRY: &str = "art.calebstew.NixOSUpdateManager";

/// Strata draws the tile for these two, and does not draw the `value` hint, so
/// on it the banner is noise and the progress bar is a toast stuck at its
/// first frame. The "Applying updates" banner stays: it says why the run0
/// prompt appeared.
fn shown_on_strata(icon: Icon) -> bool {
    icon != Icon::Checking
}

/// The urgency of the offer (`Build` / `Apply now`). A scheduled find on
/// Strata goes to the notification centre already read: no toast, no sound,
/// at whatever hour the interval lands. A manual check has someone waiting for
/// the answer, so it keeps the default.
fn offer_urgency(strata: bool, scheduled: bool) -> Option<Urgency> {
    (strata && scheduled).then_some(Urgency::Low)
}

/// How long a terminal outcome nobody takes down stays up.
const INFO_TIMEOUT: u32 = 5000;

/// Longer than [`INFO_TIMEOUT`]: the blocked notice is the only place the
/// reason is spelled out, and it is shown once per transition, so it is worth
/// a moment more to read than an outcome the tray also carries.
const BLOCKED_TIMEOUT: u32 = 8000;

/// How often the bus is asked whether a notification server has appeared.
const SERVER_POLL: Duration = Duration::from_millis(500);

/// How long notifications are held back waiting for one. Bounded so that a
/// session with no notification server at all still gets every notification
/// attempted (and logged as failed) rather than queued forever.
const SERVER_WAIT: Duration = Duration::from_secs(60);

type Job = Box<dyn FnOnce() + Send>;

/// Holds notifications back until a notification server owns
/// `org.freedesktop.Notifications`, then delivers them in the order they were
/// asked for.
///
/// The daemon starts after `graphical-session.target`, which says nothing about
/// the notification server, so at login it can be asked to notify before there
/// is anyone to tell. The blocked notice in particular is sent once, on the
/// transition, so a failed send is a notification lost for good. The caller is
/// never blocked: while waiting, [`Gate::run`] only queues, and once a server
/// has answered it runs the job inline, exactly as if there were no gate.
#[derive(Clone)]
struct Gate(Arc<Mutex<GateState>>);

enum GateState {
    /// No server seen yet; jobs queue here in submission order.
    Waiting(Vec<Job>),
    /// A server answered (or `SERVER_WAIT` ran out): jobs run inline.
    Open,
}

impl Gate {
    /// Same poison policy as [`Slot::lock`].
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Start waiting: `probe` is asked every `poll` until it says a server is
    /// there or `limit` has passed, and either way the queue is then delivered
    /// and the gate opens. Does not block the caller.
    fn start(
        mut probe: impl FnMut() -> bool + Send + 'static,
        poll: Duration,
        limit: Duration,
    ) -> Self {
        let gate = Gate(Arc::new(Mutex::new(GateState::Waiting(Vec::new()))));
        let waiter = gate.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            loop {
                if probe() {
                    break;
                }
                if started.elapsed() >= limit {
                    log::warn!(
                        "no notification server on the session bus after {}s; \
                         notifications will be attempted anyway",
                        limit.as_secs()
                    );
                    break;
                }
                std::thread::sleep(poll);
            }
            waiter.drain();
        });
        gate
    }

    /// Deliver the queue, then open. A job queued while an earlier batch is
    /// being delivered must still run after it and must not be overtaken by an
    /// inline call, so the state stays `Waiting` until the queue is seen empty
    /// under the lock. Jobs run outside it: they make D-Bus round trips, and a
    /// job may itself call [`Gate::run`].
    fn drain(&self) {
        loop {
            let jobs = {
                let mut state = self.lock();
                match &mut *state {
                    GateState::Waiting(jobs) if !jobs.is_empty() => std::mem::take(jobs),
                    _ => {
                        *state = GateState::Open;
                        return;
                    }
                }
            };
            for job in jobs {
                // A panicking job must not leave the gate `Waiting` forever,
                // which would swallow every later notification.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                    log::warn!("a held-back notification panicked");
                }
            }
        }
    }

    /// Run `job` now if a server is there, otherwise queue it for when one is.
    fn run(&self, job: impl FnOnce() + Send + 'static) {
        let mut state = self.lock();
        match &mut *state {
            GateState::Waiting(jobs) => jobs.push(Box::new(job)),
            GateState::Open => {
                drop(state);
                job();
            }
        }
    }

    fn is_open(&self) -> bool {
        matches!(*self.lock(), GateState::Open)
    }

    /// How many jobs are held back.
    #[cfg(test)]
    fn queued(&self) -> usize {
        match &*self.lock() {
            GateState::Waiting(jobs) => jobs.len(),
            GateState::Open => 0,
        }
    }
}

/// Whether a notification server answers. `GetServerInformation` rather than
/// `NameHasOwner`: a server that is D-Bus *activatable* has no owner until the
/// first call starts it, and this call is what starts it, so such a session
/// opens the gate on the first probe instead of waiting out `SERVER_WAIT`.
/// Failures are expected at login and logged at debug only.
fn server_present() -> bool {
    match notify_rust::get_server_information() {
        Ok(_) => true,
        Err(err) => {
            log::debug!("no notification server yet: {err}");
            false
        }
    }
}

fn show_once(n: &Notification) {
    if let Err(err) = n.show() {
        log::warn!("notification failed: {err}");
    }
}

pub struct Notifier {
    tx: Sender<Command>,
    icons: Arc<Icons>,
    /// The stage in flight: checking, applying. Replaced by the next stage
    /// and closed when the stage ends.
    status: Slot,
    /// The pending update, with its `Build` / `Apply now` button. Closed when
    /// that button stops meaning anything -- the build or apply it offers has
    /// started, or the daemon is going away.
    pending: Slot,
    /// The last failure, with its report buttons. Closed when a later success
    /// clears the failure the buttons would open.
    failure: Slot,
    /// Notifications asked for before a notification server is on the bus wait
    /// here; see [`Gate`].
    server: Gate,
    /// Running under `--frontend strata`; see [`shown_on_strata`].
    strata: bool,
    /// How many times `progress` got as far as asking the server. Without a
    /// bus a refused show and a skipped one both return `None`, so the tests
    /// need this to tell them apart.
    #[cfg(test)]
    progress_shows: std::sync::atomic::AtomicUsize,
}

/// One live notification the daemon takes back down itself.
///
/// Everything shown with [`Timeout::Never`] is the desktop's forever, so each
/// one is owned by a slot and closed by the transition that makes it obsolete
/// rather than left to pile up. A slot holds at most one notification: showing
/// into a full slot closes what was there, so a stage can never stack two of
/// its own.
#[derive(Clone, Default)]
struct Slot(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    handle: Option<NotificationHandle>,
    /// Bumped by every close. See [`Slot::show`].
    epoch: u64,
    /// How many times `show` got past the epoch guard and asked the server.
    /// Without a bus a refused show and a suppressed one both return `None`,
    /// so the tests need this to tell them apart.
    #[cfg(test)]
    attempts: u32,
}

impl Slot {
    /// A panic while closing one notification is no reason to stop closing the
    /// rest of them, so the poison is stepped over rather than propagated.
    fn lock(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// Show `n`, taking down whatever this slot was already holding. `None`
    /// when there is nothing to hold: the server refused the notification, or
    /// the `epoch` guard below declined to show it at all.
    ///
    /// That guard is against a close that overtakes the show. The actionable
    /// notifications reach the bus from their own thread, so a `clear` on the
    /// worker thread can legitimately land first -- and a notification whose
    /// withdrawal has already happened must then never appear, rather than
    /// appear un-withdrawable. Every show carries the epoch read when it was
    /// asked for, because the actionable ones are shown from their own thread
    /// and any of them may be held back by the [`Gate`] until a server appears.
    fn show(&self, epoch: u64, n: &Notification) -> Option<u32> {
        let mut slot = self.lock();
        if epoch != slot.epoch {
            return None;
        }
        #[cfg(test)]
        {
            slot.attempts += 1;
        }
        // Tests count attempts but never reach the developer's real session.
        if cfg!(test) {
            return None;
        }
        let handle = match n.show() {
            Ok(handle) => handle,
            Err(err) => {
                log::warn!("notification failed: {err}");
                return None;
            }
        };
        let id = handle.id();
        let previous = slot.handle.replace(handle);
        // The old handle is closed outside the guard: `close` is a blocking
        // D-Bus round trip, and no other slot user should wait on it.
        drop(slot);
        if let Some(previous) = previous {
            previous.close();
        }
        Some(id)
    }

    fn close(&self) {
        let handle = {
            let mut slot = self.lock();
            slot.epoch += 1;
            slot.handle.take()
        };
        if let Some(handle) = handle {
            handle.close();
        }
    }

    /// Take the notification down if it is still the one this slot holds. Used
    /// where an action wait has ended: closing an id the server has already
    /// forgotten is a no-op, so this covers both endings -- a button pressed,
    /// and a dismissal we were only told about -- while a newer notification
    /// that has since replaced it is left alone.
    fn done(&self, id: u32) {
        let handle = {
            let mut slot = self.lock();
            match slot.handle.as_ref() {
                Some(handle) if handle.id() == id => slot.handle.take(),
                _ => None,
            }
        };
        if let Some(handle) = handle {
            handle.close();
        }
    }
}

/// Whether the server draws action buttons at all. A server without them still
/// gets the notification, just without the shortcut; the tray carries the same
/// entries either way.
fn actions_supported() -> bool {
    if cfg!(test) {
        return false;
    }
    notify_rust::get_capabilities()
        .map(|caps| caps.iter().any(|c| c == "actions"))
        .unwrap_or(false)
}

/// Show an actionable notification into `slot` and block this thread until the
/// user presses one of its buttons or it goes away.
///
/// The handle stays *in the slot* rather than being consumed by the wait, which
/// is the whole point: `NotificationHandle::wait_for_action` takes it by value,
/// and then nothing could take the notification down when it went stale.
/// `notify_rust::handle_action` waits on the id instead, over its own
/// connection, and returns on either `ActionInvoked` or `NotificationClosed` --
/// so a close from the worker thread ends this wait too.
///
/// `epoch` is the slot's, read on the worker thread before this one was
/// spawned; a close since then means the offer is already off the table and
/// nothing is shown at all.
fn watch(slot: &Slot, epoch: u64, n: &Notification, actions: bool, on_action: impl FnOnce(&str)) {
    let Some(id) = slot.show(epoch, n) else {
        return;
    };
    if !actions {
        // Nothing to wait for, but the slot keeps the handle: a notification
        // with no buttons still has to be closable when it stops being true.
        return;
    }
    if let Err(err) = notify_rust::handle_action(id, |response| {
        if let ActionResponse::Custom(action) = response {
            on_action(action);
        }
    }) {
        log::warn!("waiting on notification actions failed: {err}");
    }
    slot.done(id);
}

/// The one notification that changes in place: the build's progress bar. The
/// handle is what lets it be replaced rather than stacked, and closed when the
/// build ends so the "ready to apply" (or failure) notification that follows
/// is the only one left standing.
///
/// The `value` hint is the freedesktop convention for a progress bar (0-100),
/// which some notification daemons draw as a ring around the icon; the body
/// text carries the same numbers for a server that ignores it.
pub struct ProgressNotification {
    handle: NotificationHandle,
    icons: Arc<Icons>,
}

impl ProgressNotification {
    fn fill(n: &mut Notification, icons: &Icons, progress: &Progress) {
        n.body(&progress.detail())
            .icon(&icons.notify_icon(Icon::building(progress.fraction())))
            .hint(Hint::CustomInt(
                "value".to_string(),
                i32::from(progress.percent()),
            ));
    }

    pub fn update(&mut self, progress: &Progress) {
        Self::fill(&mut self.handle, &self.icons, progress);
        if let Err(err) = self.handle.update() {
            log::warn!("progress notification update failed: {err}");
        }
    }

    pub fn close(self) {
        self.handle.close();
    }
}

impl Notifier {
    pub fn new(tx: Sender<Command>, icons: Arc<Icons>, strata: bool) -> Self {
        Self::with_gate(
            tx,
            icons,
            Gate::start(server_present, SERVER_POLL, SERVER_WAIT),
            strata,
        )
    }

    fn with_gate(tx: Sender<Command>, icons: Arc<Icons>, server: Gate, strata: bool) -> Self {
        Self {
            tx,
            icons,
            status: Slot::default(),
            pending: Slot::default(),
            failure: Slot::default(),
            server,
            strata,
            #[cfg(test)]
            progress_shows: Default::default(),
        }
    }

    /// Notifications draw the same art as the tray, so the two agree about what
    /// state the daemon is in. `Icons` hands back an absolute path when it has
    /// our own PNG and a theme name otherwise.
    fn base(icons: &Icons, icon: Icon, summary: &str, body: &str) -> Notification {
        let mut n = Notification::new();
        n.appname(APP_NAME)
            .summary(summary)
            .body(body)
            .icon(&icons.notify_icon(icon))
            .hint(Hint::DesktopEntry(DESKTOP_ENTRY.into()));
        n
    }

    /// Transient informational notification: an outcome, said once. Nobody
    /// takes these down, so they expire on their own.
    pub fn info(&self, summary: &str, body: &str) {
        let mut n = Self::base(&self.icons, Icon::UpToDate, summary, body);
        n.timeout(Timeout::Milliseconds(INFO_TIMEOUT));
        self.server.run(move || show_once(&n));
    }

    /// A stage that is under way: checking, applying. Deliberately *not* on a
    /// timeout -- it says "still working", so any timeout either lies about the
    /// stage ending or outlives it -- and taken down by
    /// [`Notifier::clear_status`] the moment it does. `Transient` because a
    /// stage that is over has no business in the notification centre either:
    /// closing it should leave nothing behind.
    pub fn status(&self, icon: Icon, summary: &str, body: &str) {
        if self.strata && !shown_on_strata(icon) {
            // Nothing shown, so the slot stays empty and `clear_status` has
            // nothing to close.
            return;
        }
        let mut n = Self::base(&self.icons, icon, summary, body);
        n.timeout(Timeout::Never).hint(Hint::Transient(true));
        let slot = self.status.clone();
        // Read now, on the worker thread: a banner still held back when its
        // stage ends must never appear, or nothing would ever close it.
        let epoch = slot.epoch();
        self.server.run(move || {
            let _ = slot.show(epoch, &n);
        });
    }

    /// The stage ended. Whatever follows -- the outcome, a failure -- is its
    /// own notification.
    pub fn clear_status(&self) {
        self.status.close();
    }

    /// An apply was refused: the checkout's local changes may be what is
    /// running. Nobody takes this one down: the tray keeps saying so for as
    /// long as it is true, and it is only shown on the transition, so it
    /// expires like `info` under its own icon.
    pub fn blocked(&self, reason: &str) {
        let mut n = Self::base(&self.icons, Icon::Blocked, "Apply blocked", reason);
        n.timeout(Timeout::Milliseconds(BLOCKED_TIMEOUT));
        self.server.run(move || show_once(&n));
    }

    /// Persistent error notification, for the errors nothing can be done about
    /// from here. A failure the worker recorded a report for goes through
    /// [`Notifier::failure`] instead.
    ///
    /// No timeout, and none would be honoured: `Critical` is the one urgency
    /// the major servers refuse to expire on their own. Nor is there a stage
    /// whose end withdraws these -- they report something that already
    /// happened, so they stand until the user dismisses them.
    pub fn error(&self, summary: &str, body: &str) {
        let mut n = Self::base(&self.icons, Icon::Error, summary, body);
        n.urgency(Urgency::Critical).timeout(Timeout::Never);
        self.server.run(move || show_once(&n));
    }

    /// The build's progress. Shown once; the returned handle is updated in
    /// place from then on. `None` when the server refused it, in which case
    /// the tray is the only progress display. That is also the answer while no
    /// server is on the bus yet: the handle is returned synchronously, so this
    /// cannot be held back by the [`Gate`].
    pub fn progress(&self, progress: &Progress) -> Option<ProgressNotification> {
        if self.strata {
            log::info!("build progress is shown in the Strata tile only");
            return None;
        }
        if !self.server.is_open() {
            log::info!("no notification server yet; build progress is shown in the tray only");
            return None;
        }
        let mut n = Self::base(
            &self.icons,
            Icon::building(progress.fraction()),
            "Building update",
            "",
        );
        // Same bargain as `status`: never expires, always closed by us, and
        // never kept in the notification centre once it is.
        n.timeout(Timeout::Never).hint(Hint::Transient(true));
        ProgressNotification::fill(&mut n, &self.icons, progress);
        #[cfg(test)]
        self.progress_shows
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Tests count the ask but never reach the developer's real session.
        if cfg!(test) {
            return None;
        }
        match n.show() {
            Ok(handle) => Some(ProgressNotification {
                handle,
                icons: self.icons.clone(),
            }),
            Err(err) => {
                log::warn!("progress notification failed: {err}");
                None
            }
        }
    }

    /// A failed check, build or apply: a persistent error notification plus the
    /// two entries the tray menu grows, so the report is one click away without
    /// going to the tray. Persistent because it is a question -- which is also
    /// why it has to be withdrawn when the answer stops mattering; see
    /// [`Notifier::clear_failure`]. The action wait blocks, so this lives on
    /// its own thread. Held back by the [`Gate`] until a server is on the bus.
    pub fn failure(&self, summary: String, body: String) {
        let tx = self.tx.clone();
        let icons = self.icons.clone();
        let slot = self.failure.clone();
        let epoch = slot.epoch();
        self.server.run(move || {
            std::thread::spawn(move || {
                let actions = actions_supported();

                let mut n = Self::base(&icons, Icon::Error, &summary, &body);
                n.urgency(Urgency::Critical).timeout(Timeout::Never);
                if actions {
                    n.action("report", "Open report");
                    n.action("claude", "Troubleshoot");
                }

                watch(&slot, epoch, &n, actions, |action| {
                    let action = match action {
                        "report" => Some(Action::Report),
                        "claude" => Some(Action::Claude),
                        _ => None,
                    };
                    if let Some(action) = action {
                        let _ = tx.send(Command::Troubleshoot(action));
                    }
                });
            });
        });
    }

    /// The recorded failure is gone -- a later check, build or apply
    /// succeeded -- so both buttons now point at nothing: `Worker::troubleshoot`
    /// would log and return, and the tray has already dropped the same two
    /// entries.
    pub fn clear_failure(&self) {
        self.failure.close();
    }

    /// The persistent "there is an update" notification, in the shape the
    /// update is in: unbuilt, with the plan and a "Build" action; or built,
    /// with the closure summary and an "Apply now" action -- "Apply: system on
    /// next boot" for an update that changes the kernel. Either action is
    /// exactly what the tray's first entry for that stage sends. The action wait
    /// blocks, so the whole notification lives on its own short-lived thread.
    ///
    /// One update, one notification: showing the built shape closes the unbuilt
    /// one it supersedes, because both live in the same slot. Held back by the
    /// [`Gate`] until a server is on the bus.
    pub fn updates_available(&self, pending: &PendingUpdate, scheduled: bool) {
        let (summary, body, action_label, command) = offer(pending);

        let tx = self.tx.clone();
        let icons = self.icons.clone();
        let slot = self.pending.clone();
        let epoch = slot.epoch();
        let urgency = offer_urgency(self.strata, scheduled);
        self.server.run(move || {
            std::thread::spawn(move || {
                let actions = actions_supported();

                let mut n = Self::base(&icons, Icon::UpdatesAvailable, summary, &body);
                n.timeout(Timeout::Never);
                if let Some(urgency) = urgency {
                    n.urgency(urgency);
                }
                if actions {
                    n.action("go", action_label);
                }

                watch(&slot, epoch, &n, actions, |action| {
                    if action == "go" {
                        let _ = tx.send(command);
                    }
                });
            });
        });
    }

    /// The offer on the pending notification has been taken up (or overtaken):
    /// the build or apply it proposes is starting, so its button would only
    /// queue a command the worker refuses. Under `autoBuild` this lands before
    /// the notification is even on screen, and the epoch guard in [`Slot::show`]
    /// means it is not shown at all -- which is right, since the daemon is
    /// already doing the one thing it would have offered.
    pub fn clear_pending(&self) {
        self.pending.close();
    }

    /// The daemon is going away. Every notification it holds open has a button
    /// wired to a channel nobody is left to read, so none of them outlive it.
    pub fn close_all(&self) {
        self.status.close();
        self.pending.close();
        self.failure.close();
    }
}

/// The pending notification's summary, body, button label and the command
/// that button sends, in the shape the update is in. The built shape's button
/// applies [`PendingUpdate::default_mode`]: a full switch, or -- for an
/// update that changes the kernel (#14) -- home now and the system on the
/// next boot, which is then what its label says.
fn offer(pending: &PendingUpdate) -> (&'static str, String, &'static str, Command) {
    let (summary, mut body, label, command) = if pending.built() {
        let mode = pending.default_mode();
        let label = match mode {
            ApplyMode::HomeAndBoot => "Apply: system on next boot",
            _ => "Apply now",
        };
        (
            "Update ready to apply",
            format!(
                "{}\n{}",
                pending.summary.short(),
                pending.summary.breakdown()
            ),
            label,
            Command::Apply(mode),
        )
    } else {
        let plan = pending
            .plan
            .map(|plan| plan.describe())
            .unwrap_or_else(|| "Build plan unavailable".to_string());
        (
            "Updates available",
            format!("{}\n{plan}", pending.summary.short()),
            "Build",
            Command::Build,
        )
    };
    if pending.needs_restart() {
        body.push_str("\nChanges the kernel: finishes after a restart.");
    }
    if let Some(note) = pending.baseline_note() {
        body = format!("{body}\n{note}");
    }
    (summary, body, label, command)
}

/// What the worker asks of the desktop's notifications. [`Notifier`] is the
/// one implementation the daemon ships; the seam lets the worker's tests
/// record what would have been shown instead of talking to a bus. Each method
/// is documented on the [`Notifier`] method of the same name, which is the
/// contract: ownership, timeouts and withdrawal live there, not here.
pub trait Notify {
    fn info(&self, summary: &str, body: &str);
    fn status(&self, icon: Icon, summary: &str, body: &str);
    fn clear_status(&self);
    fn blocked(&self, reason: &str);
    fn error(&self, summary: &str, body: &str);
    /// `None` when nothing will be shown; the tray is then the only display.
    fn progress(&self, progress: &Progress) -> Option<Box<dyn ProgressDisplay>>;
    fn failure(&self, summary: String, body: String);
    fn clear_failure(&self);
    fn updates_available(&self, pending: &PendingUpdate, scheduled: bool);
    fn clear_pending(&self);
    fn close_all(&self);
}

/// A shown build-progress notification, updated in place and closed when the
/// build ends.
pub trait ProgressDisplay {
    fn update(&mut self, progress: &Progress);
    fn close(self: Box<Self>);
}

impl ProgressDisplay for ProgressNotification {
    fn update(&mut self, progress: &Progress) {
        ProgressNotification::update(self, progress);
    }

    fn close(self: Box<Self>) {
        ProgressNotification::close(*self);
    }
}

/// Pure delegation to the inherent methods above, which keep the bodies and
/// the doc comments. Inherent methods win method resolution, so none of these
/// calls itself.
impl Notify for Notifier {
    fn info(&self, summary: &str, body: &str) {
        Notifier::info(self, summary, body);
    }

    fn status(&self, icon: Icon, summary: &str, body: &str) {
        Notifier::status(self, icon, summary, body);
    }

    fn clear_status(&self) {
        Notifier::clear_status(self);
    }

    fn blocked(&self, reason: &str) {
        Notifier::blocked(self, reason);
    }

    fn error(&self, summary: &str, body: &str) {
        Notifier::error(self, summary, body);
    }

    fn progress(&self, progress: &Progress) -> Option<Box<dyn ProgressDisplay>> {
        Notifier::progress(self, progress).map(|n| Box::new(n) as Box<dyn ProgressDisplay>)
    }

    fn failure(&self, summary: String, body: String) {
        Notifier::failure(self, summary, body);
    }

    fn clear_failure(&self) {
        Notifier::clear_failure(self);
    }

    fn updates_available(&self, pending: &PendingUpdate, scheduled: bool) {
        Notifier::updates_available(self, pending, scheduled);
    }

    fn clear_pending(&self) {
        Notifier::clear_pending(self);
    }

    fn close_all(&self) {
        Notifier::close_all(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    const POLL: Duration = Duration::from_millis(5);
    const FOREVER: Duration = Duration::from_secs(60);

    type Log = Arc<Mutex<Vec<u32>>>;

    fn push(log: &Log, n: u32) -> impl FnOnce() + Send + 'static {
        let log = log.clone();
        move || log.lock().unwrap().push(n)
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            std::thread::sleep(POLL);
        }
    }

    fn flag_gate(flag: &Arc<AtomicBool>) -> Gate {
        let flag = flag.clone();
        Gate::start(move || flag.load(Ordering::SeqCst), POLL, FOREVER)
    }

    #[test]
    fn held_back_notifications_are_delivered_in_order_once_a_server_appears() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let log = Log::default();
        for n in 1..=3 {
            gate.run(push(&log, n));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(log.lock().unwrap().is_empty());
        assert!(!gate.is_open());

        up.store(true, Ordering::SeqCst);
        wait_until(|| gate.is_open());
        assert_eq!(*log.lock().unwrap(), [1, 2, 3]);
        assert!(gate.is_open());
    }

    #[test]
    fn run_never_blocks_the_caller_while_waiting() {
        let gate = Gate::start(|| false, POLL, FOREVER);
        let log = Log::default();
        let started = Instant::now();
        gate.run(push(&log, 1));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn an_open_gate_runs_inline_on_the_calling_thread() {
        let gate = Gate::start(|| true, POLL, FOREVER);
        wait_until(|| gate.is_open());
        assert!(gate.is_open());
        let ran_on = Arc::new(Mutex::new(None));
        let slot = ran_on.clone();
        gate.run(move || *slot.lock().unwrap() = Some(std::thread::current().id()));
        assert_eq!(*ran_on.lock().unwrap(), Some(std::thread::current().id()));
    }

    #[test]
    fn a_job_queued_during_delivery_still_runs_after_the_earlier_ones() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let log = Log::default();
        {
            let inner = gate.clone();
            let log = log.clone();
            gate.run(move || {
                inner.run(push(&log, 3));
                log.lock().unwrap().push(1);
            });
        }
        gate.run(push(&log, 2));
        up.store(true, Ordering::SeqCst);
        wait_until(|| log.lock().unwrap().len() == 3);
        assert_eq!(*log.lock().unwrap(), [1, 2, 3]);
    }

    #[test]
    fn the_gate_opens_anyway_when_no_server_ever_appears() {
        let gate = Gate::start(|| false, POLL, Duration::from_millis(30));
        let log = Log::default();
        gate.run(push(&log, 1));
        wait_until(|| gate.is_open());
        assert_eq!(*log.lock().unwrap(), [1]);
        assert!(gate.is_open());
    }

    #[test]
    fn a_panicking_held_back_job_does_not_stall_the_rest() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let log = Log::default();
        gate.run(|| panic!("a notification that cannot be built"));
        gate.run(push(&log, 1));
        up.store(true, Ordering::SeqCst);
        wait_until(|| gate.is_open());
        assert_eq!(*log.lock().unwrap(), [1]);
        assert!(gate.is_open());
    }

    #[test]
    fn a_show_whose_slot_was_closed_since_is_never_attempted() {
        let slot = Slot::default();
        let epoch = slot.epoch();
        slot.close();
        assert!(slot.show(epoch, &Notification::new()).is_none());
        assert_eq!(slot.lock().attempts, 0);

        // Control: the current epoch does reach the server, so the counter
        // above is measuring the guard and not a dead path.
        let _ = slot.show(slot.epoch(), &Notification::new());
        assert_eq!(slot.lock().attempts, 1);
    }

    fn notifier(gate: Gate) -> Notifier {
        let (tx, _rx) = std::sync::mpsc::channel();
        Notifier::with_gate(tx, Arc::new(Icons::load(None)), gate, false)
    }

    fn pending() -> PendingUpdate {
        use nixos_update_manager::{Counts, Summary};
        PendingUpdate {
            summary: Summary {
                total: Counts::default(),
                system: Counts::default(),
                home: Counts::default(),
            },
            system_path: None,
            home_path: None,
            main_rev: "deadbeef".into(),
            lock_hash: String::new(),
            packages: Vec::new(),
            inputs: Vec::new(),
            roots: Vec::new(),
            plan: None,
            baseline: None,
            adopted: None,
            restart_needed: false,
        }
    }

    /// One default everywhere (#14): a built update that changes the kernel
    /// offers the next boot, says so on the button, and says why in the body.
    #[test]
    fn the_ready_offer_follows_the_updates_default_mode() {
        let mut p = pending();
        let (_, body, label, command) = offer(&p);
        assert_eq!((label, command), ("Build", Command::Build));
        assert!(!body.contains("kernel"));

        // Unbuilt, a stale flag says nothing: there is no system to judge.
        p.restart_needed = true;
        assert!(!offer(&p).1.contains("kernel"));

        p.system_path = Some("/nix/store/aaa".into());
        p.home_path = Some("/nix/store/bbb".into());
        let (summary, body, label, command) = offer(&p);
        assert_eq!(summary, "Update ready to apply");
        assert_eq!(
            (label, command),
            (
                "Apply: system on next boot",
                Command::Apply(ApplyMode::HomeAndBoot)
            )
        );
        assert!(body.ends_with("\nChanges the kernel: finishes after a restart."));

        p.restart_needed = false;
        let (_, body, label, command) = offer(&p);
        assert_eq!(
            (label, command),
            ("Apply now", Command::Apply(ApplyMode::Full))
        );
        assert!(!body.contains("kernel"));
    }

    #[test]
    fn every_notification_is_held_back_until_a_server_is_there() {
        let gate = Gate::start(|| false, POLL, FOREVER);
        let notifier = notifier(gate.clone());
        let mut expected = 0;
        let mut queued = |what: &str| {
            expected += 1;
            assert_eq!(gate.queued(), expected, "{what} was not held back");
        };

        notifier.blocked("dirty");
        queued("blocked");
        notifier.info("a", "b");
        queued("info");
        notifier.error("a", "b");
        queued("error");
        notifier.status(Icon::Checking, "a", "b");
        queued("status");
        notifier.failure("a".into(), "b".into());
        queued("failure");
        notifier.updates_available(&pending(), false);
        queued("updates_available");

        assert!(
            notifier.progress(&Progress::default()).is_none(),
            "progress cannot be held back, so it must decline"
        );
        assert_eq!(
            notifier
                .progress_shows
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "progress asked a server that is not there"
        );
        assert_eq!(gate.queued(), expected);
    }

    #[test]
    fn progress_asks_the_server_once_the_gate_is_open() {
        let gate = Gate::start(|| true, POLL, FOREVER);
        wait_until(|| gate.is_open());
        let notifier = notifier(gate);
        let _ = notifier.progress(&Progress::default());
        assert_eq!(
            notifier
                .progress_shows
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn a_banner_whose_stage_ended_while_held_back_is_never_shown() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let notifier = notifier(gate.clone());
        notifier.status(Icon::Checking, "Checking", "");
        notifier.clear_status();
        assert_eq!(gate.queued(), 1);

        up.store(true, Ordering::SeqCst);
        wait_until(|| gate.is_open());
        assert_eq!(notifier.status.lock().attempts, 0);
    }

    #[test]
    fn a_banner_still_current_when_the_server_appears_is_shown() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let notifier = notifier(gate.clone());
        notifier.status(Icon::Checking, "Checking", "");

        up.store(true, Ordering::SeqCst);
        wait_until(|| gate.is_open());
        assert_eq!(notifier.status.lock().attempts, 1);
    }

    /// Open the gate and give the thread an actionable notification spawns
    /// time to have reached its slot, if it is going to.
    fn open_and_settle(up: &AtomicBool, gate: &Gate) {
        up.store(true, Ordering::SeqCst);
        wait_until(|| gate.is_open());
        std::thread::sleep(Duration::from_millis(150));
    }

    #[test]
    fn a_failure_cleared_while_held_back_is_never_shown() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let notifier = notifier(gate.clone());
        notifier.failure("Failed".into(), "body".into());
        notifier.clear_failure();
        assert_eq!(gate.queued(), 1);

        open_and_settle(&up, &gate);
        assert_eq!(notifier.failure.lock().attempts, 0);
    }

    #[test]
    fn a_failure_still_current_when_the_server_appears_is_shown() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let notifier = notifier(gate.clone());
        notifier.failure("Failed".into(), "body".into());

        up.store(true, Ordering::SeqCst);
        wait_until(|| notifier.failure.lock().attempts == 1);
        assert_eq!(notifier.failure.lock().attempts, 1);
    }

    #[test]
    fn an_offer_taken_up_while_held_back_is_never_shown() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let notifier = notifier(gate.clone());
        notifier.updates_available(&pending(), false);
        notifier.clear_pending();
        assert_eq!(gate.queued(), 1);

        open_and_settle(&up, &gate);
        assert_eq!(notifier.pending.lock().attempts, 0);
    }

    #[test]
    fn an_offer_still_current_when_the_server_appears_is_shown() {
        let up = Arc::new(AtomicBool::new(false));
        let gate = flag_gate(&up);
        let notifier = notifier(gate.clone());
        notifier.updates_available(&pending(), false);

        up.store(true, Ordering::SeqCst);
        wait_until(|| notifier.pending.lock().attempts == 1);
        assert_eq!(notifier.pending.lock().attempts, 1);
    }

    #[test]
    fn strata_skips_the_checking_banner_and_keeps_the_others() {
        assert!(!shown_on_strata(Icon::Checking));
        assert!(shown_on_strata(Icon::Applying));
        assert!(shown_on_strata(Icon::UpdatesAvailable));
    }

    #[test]
    fn only_a_scheduled_find_on_strata_is_low_urgency() {
        assert_eq!(offer_urgency(true, true), Some(Urgency::Low));
        assert_eq!(offer_urgency(true, false), None);
        assert_eq!(offer_urgency(false, true), None);
        assert_eq!(offer_urgency(false, false), None);
    }

    #[test]
    fn every_notification_names_the_desktop_entry() {
        let n = Notifier::base(&Icons::load(None), Icon::Error, "a", "b");
        assert!(n.hints.contains(&Hint::DesktopEntry(
            "art.calebstew.NixOSUpdateManager".into()
        )));
    }

    #[test]
    fn on_strata_the_banner_and_progress_are_never_asked_of_a_server() {
        let gate = flag_gate(&Arc::new(AtomicBool::new(true)));
        let (tx, _rx) = std::sync::mpsc::channel();
        let notifier = Notifier::with_gate(tx, Arc::new(Icons::load(None)), gate, true);
        notifier.status(Icon::Checking, "a", "b");
        assert!(notifier.progress(&Progress::default()).is_none());
        assert_eq!(
            notifier
                .progress_shows
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}
