//! The daemon's commands in Strata's palette (#42).
//!
//! Strata's palette takes rows from two places, and the daemon uses both:
//!
//! - **A desktop action** on the hidden desktop entry the home module writes:
//!   "Check for updates", `Exec=nixos-update-manager check`. It is static and
//!   needs no approval, and Check is the one command that always means
//!   something, so it lives there (`nix/hm-module.nix`), not here.
//! - **App commands** over `art.calebstew.Strata.Commands1` (Strata's
//!   `docs/external-commands.md`), for everything whose use depends on the
//!   daemon's state. This module keeps that set in step: it is the tile's
//!   rows ([`strata::rows`]) without Check, with the apply modes folded into
//!   one "Apply update…" that opens a palette view, where each mode asks for
//!   a second Enter.
//!
//! Strata does not merge a desktop action and a command with the same label,
//! so the two layers must never offer the same thing: no `check` here.
//!
//! The split mirrors `strata.rs` and `control.rs`:
//!
//! - [`commands`] and [`apply_items`] are pure.
//! - [`Controller`] is the lifecycle: send the set on every new owner of
//!   Strata's commands name, believe signals from that owner only, send only
//!   on a change and at most every [`UPDATE_GAP`], and map a pick back to a
//!   [`Command`]. It talks through [`CommandsBus`], which the tests fake.
//! - [`PaletteUi`] is one more [`Ui`] in the worker's fan-out, and [`Server`]
//!   runs on whichever thread holds the connection owning [`APP_ID`] -- the
//!   tile's on Strata, the control interface's on the tray -- because Strata
//!   checks the app id against the calling connection, and an app id has one
//!   connection. With no Strata running, nothing is ever sent.
//!
//! Apply stays deliberate. A pick in the palette is the user's own, delivered
//! as a unicast signal believed only from Strata, the same channel as a tile
//! row; the control bus still has no Apply. Because the palette ranks rows by
//! habit, an apply mode is never a one-Enter command: it is an item of a view
//! with `confirm`.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use nixos_update_manager::{human_bytes, ApplyMode, BuildPlan};

use crate::cancel::{CancelReason, Canceller};
use crate::state::{Progress, State};
use crate::strata::{self, Row, Target, View, APP_ID};
use crate::ui::Ui;
use crate::Command;

pub const NAME: &str = "art.calebstew.Strata.Commands";
const PATH: &str = "/art/calebstew/Strata/Commands";
const INTERFACE: &str = "art.calebstew.Strata.Commands1";

/// Strata's limits, in characters.
pub const LABEL_MAX: usize = 48;
pub const HINT_MAX: usize = 32;
#[cfg(test)]
const COMMANDS_MAX: usize = 16;
pub const ITEM_LABEL_MAX: usize = 64;
pub const ITEM_META_MAX: usize = 32;
#[cfg(test)]
const TAG_MAX: usize = 10;

const KEYWORDS: &str = "nixos update upgrade flake";
const APPLY_ID: &str = "apply";
const APPLY_TITLE: &str = "Apply update";
const APPLY_EMPTY: &str = "Nothing to apply now";
const DEFAULT_TAG: &str = "default";

/// Strata publishes at most ten changes a second.
const UPDATE_GAP: Duration = Duration::from_millis(100);
/// How long a failed `SetCommands` waits before it is tried again.
const RETRY_GAP: Duration = Duration::from_secs(5);
/// Every call to Strata blocks the thread that also drives the tile and the
/// control interface; keep a hung strata-core from stalling them for long.
const CALL_TIMEOUT: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// What the palette shows
// ---------------------------------------------------------------------------

/// One command as Strata receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteCommand {
    pub id: &'static str,
    pub label: String,
    pub hint: String,
    /// Picking it opens a view of ours: only "Apply update…".
    pub opens: bool,
}

/// The commands for the state as it is now: the tile's rows without Check
/// (the desktop action's), and the apply rows as one command that opens a
/// view. A row that cannot act is left out, as on the tile.
pub fn commands(view: &View) -> Vec<PaletteCommand> {
    let mut out = Vec::new();
    for row in strata::rows(view) {
        let (id, label, hint, opens) = match row {
            Row::Check => continue,
            Row::Apply(_) if out.iter().any(|c: &PaletteCommand| c.id == APPLY_ID) => continue,
            Row::Apply(_) => (APPLY_ID, APPLY_TITLE, apply_hint(view), true),
            // "…" in the palette means a view; Review opens a window.
            Row::Review => (row.id(), "Review changes", review_hint(view), false),
            Row::Build => (row.id(), "Build update", build_hint(view), false),
            Row::Cancel => (row.id(), "Cancel build", "building".to_string(), false),
            Row::Report => (row.id(), "Open failure report", String::new(), false),
            Row::Troubleshoot => (row.id(), "Troubleshoot with Claude", String::new(), false),
        };
        out.push(PaletteCommand {
            id,
            label: strata::clip(label, LABEL_MAX),
            hint: strata::clip(&hint, HINT_MAX),
            opens,
        });
    }
    out
}

fn review_hint(view: &View) -> String {
    match &view.state {
        State::UpdatesAvailable(p) => strata::packages(p),
        _ => String::new(),
    }
}

fn build_hint(view: &View) -> String {
    match &view.state {
        State::UpdatesAvailable(p) => p.plan.map(|plan| plan_hint(&plan)).unwrap_or_default(),
        _ => String::new(),
    }
}

/// The plan at hint size: "412.0 MiB · 3 to build".
fn plan_hint(plan: &BuildPlan) -> String {
    let fetch = (plan.paths > 0).then(|| human_bytes(plan.download_bytes));
    let build = (plan.derivations > 0).then(|| format!("{} to build", plan.derivations));
    match (fetch, build) {
        (None, None) => "nothing to fetch".into(),
        (Some(f), None) => f,
        (None, Some(b)) => b,
        (Some(f), Some(b)) => format!("{f} \u{00b7} {b}"),
    }
}

fn apply_hint(view: &View) -> String {
    match &view.state {
        State::UpdatesAvailable(p) if p.needs_restart() => "needs a restart".into(),
        _ => "built".into(),
    }
}

/// One apply mode in the "Apply update" view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyItem {
    pub mode: ApplyMode,
    pub id: &'static str,
    pub label: &'static str,
    pub meta: &'static str,
    /// The one-click apply of every other surface; first, and tagged.
    pub default: bool,
}

/// The view's items: the tile's apply rows, so the same state decides both,
/// the update's default first. Empty when nothing can be applied now.
pub fn apply_items(view: &View) -> Vec<ApplyItem> {
    strata::rows(view)
        .into_iter()
        .filter_map(|row| match row {
            Row::Apply(mode) => Some((row, mode)),
            _ => None,
        })
        .enumerate()
        .map(|(i, (row, mode))| ApplyItem {
            mode,
            id: row.id(),
            label: match mode {
                ApplyMode::Full => "System + home now",
                ApplyMode::HomeAndBoot => "Home now, system on next boot",
                ApplyMode::HomeOnly => "Home only",
                ApplyMode::SystemOnly => "System only",
            },
            meta: match mode {
                ApplyMode::Full => "switch",
                ApplyMode::HomeAndBoot => "boot",
                _ => "",
            },
            default: i == 0,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The lifecycle
// ---------------------------------------------------------------------------

/// What the app hears from Strata, already reduced to what we act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    Approval(String),
    Invoked {
        command: String,
        token: String,
    },
    Chosen {
        view: String,
        item: String,
        action: String,
    },
    Dismissed {
        view: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Approval {
    Unknown,
    Pending,
    Approved,
    Denied,
}

impl Approval {
    fn parse(text: &str) -> Self {
        match text {
            "approved" => Approval::Approved,
            "pending" => Approval::Pending,
            "denied" => Approval::Denied,
            _ => Approval::Unknown,
        }
    }
}

/// Strata's side of the conversation, faked in the tests.
pub trait CommandsBus {
    /// `SetCommands`; the approval it answers.
    fn set_commands(&mut self, commands: &[PaletteCommand]) -> Result<String, String>;
    /// `OpenView`; the view id.
    fn open_view(&mut self, token: &str, items: &[ApplyItem]) -> Result<String, String>;
    fn update_view(&mut self, view: &str, items: &[ApplyItem]) -> Result<(), String>;
    fn close_view(&mut self, view: &str);
}

pub struct Controller {
    pub view: View,
    tx: Sender<Command>,
    canceller: Canceller,
    /// Unique name of the Strata commands name's current owner.
    owner: Option<String>,
    approval: Approval,
    /// What this owner was last sent; None when it has nothing of ours.
    sent: Option<Vec<PaletteCommand>>,
    last_sent: Option<Instant>,
    /// After a failed `SetCommands`, nothing is sent before this.
    retry_at: Option<Instant>,
    /// The "Apply update" view while it is open, and the items it shows.
    open: Option<(String, Vec<ApplyItem>)>,
}

impl Controller {
    pub fn new(view: View, tx: Sender<Command>, canceller: Canceller) -> Self {
        Self {
            view,
            tx,
            canceller,
            owner: None,
            approval: Approval::Unknown,
            sent: None,
            last_sent: None,
            retry_at: None,
            open: None,
        }
    }

    /// A new owner is a strata-core with none of our commands.
    pub fn owner_changed(&mut self, owner: Option<String>) {
        self.owner = owner.filter(|o| !o.is_empty());
        self.approval = Approval::Unknown;
        self.sent = None;
        self.last_sent = None;
        self.retry_at = None;
        self.open = None;
    }

    /// Send the set if it changed, at most every [`UPDATE_GAP`], and keep an
    /// open apply view in step with the state.
    pub fn flush(&mut self, bus: &mut impl CommandsBus, now: Instant) {
        if self.owner.is_none() || self.approval == Approval::Denied {
            return;
        }
        if self.last_sent.is_some_and(|at| now - at < UPDATE_GAP)
            || self.retry_at.is_some_and(|at| now < at)
        {
            return;
        }
        self.retry_at = None;
        let commands = commands(&self.view);
        let changed = match &self.sent {
            Some(sent) => *sent != commands,
            // Nothing to take back, and an empty first set would only ask
            // for approval of nothing.
            None => !commands.is_empty(),
        };
        if changed {
            match bus.set_commands(&commands) {
                Ok(approval) => {
                    log::info!("palette: {} commands set, {approval}", commands.len());
                    self.approval = Approval::parse(&approval);
                }
                Err(err) => {
                    // Strata may not be serving yet right after it took the
                    // name: keep what it last had and try again later.
                    log::warn!("palette: setting the commands failed: {err}");
                    self.retry_at = Some(now + RETRY_GAP);
                    return;
                }
            }
            self.sent = Some(commands);
            self.last_sent = Some(now);
        }
        self.sync_view(bus);
    }

    /// The state moved under an open apply view: show what can be applied
    /// now, or close it when nothing can.
    fn sync_view(&mut self, bus: &mut impl CommandsBus) {
        let Some((id, shown)) = &self.open else {
            return;
        };
        let items = apply_items(&self.view);
        if items == *shown {
            return;
        }
        if items.is_empty() {
            bus.close_view(id);
            self.open = None;
            return;
        }
        if let Err(err) = bus.update_view(id, &items) {
            log::warn!("palette: updating the apply view failed: {err}");
        }
        self.open = Some((id.clone(), items));
    }

    pub fn signal(&mut self, bus: &mut impl CommandsBus, sender: Option<&str>, signal: Signal) {
        if !strata::believe(sender, self.owner.as_deref()) {
            log::debug!("palette: ignoring {signal:?} from {sender:?}");
            return;
        }
        match signal {
            Signal::Approval(approval) => {
                log::info!("palette: commands {approval}");
                let was = self.approval;
                self.approval = Approval::parse(&approval);
                // Forgotten after a denial: strata has none of ours.
                if was == Approval::Denied && self.approval != Approval::Denied {
                    self.sent = None;
                }
            }
            Signal::Invoked { command, token } => self.invoked(bus, &command, &token),
            Signal::Chosen { view, item, action } => self.chosen(&view, &item, &action),
            Signal::Dismissed { view } => {
                if self.open.as_ref().is_some_and(|(id, _)| *id == view) {
                    self.open = None;
                }
            }
        }
    }

    /// A command was picked. One not in the current set raced a state change
    /// and is dropped; the worker re-checks everything anyway.
    fn invoked(&mut self, bus: &mut impl CommandsBus, id: &str, token: &str) {
        if id == APPLY_ID {
            // Answered even when Apply has just gone, so the palette says so
            // rather than "did not answer".
            let items = apply_items(&self.view);
            match bus.open_view(token, &items) {
                Ok(view) => self.open = (!items.is_empty()).then_some((view, items)),
                Err(err) => log::warn!("palette: opening the apply view failed: {err}"),
            }
            return;
        }
        // Only what was registered: the tile's own ids for the apply modes
        // (`apply-full`, ...) must never apply without the view's confirm.
        let registered = commands(&self.view).iter().any(|c| c.id == id);
        let Some(row) = strata::rows(&self.view)
            .into_iter()
            .find(|r| registered && !matches!(r, Row::Check | Row::Apply(_)) && r.id() == id)
        else {
            log::info!("palette: dropping {id:?}, not a command now");
            return;
        };
        log::info!("palette: {id} picked");
        match row.target() {
            Target::Command(command) => {
                let _ = self.tx.send(command);
            }
            Target::Cancel => self.canceller.cancel(CancelReason::User),
        }
    }

    /// An apply mode was picked, after its second Enter. Only a mode the
    /// update offers right now counts.
    fn chosen(&mut self, view: &str, item: &str, action: &str) {
        if !self.open.as_ref().is_some_and(|(id, _)| id == view) {
            return;
        }
        // Picking ends the session either way.
        self.open = None;
        if !action.is_empty() {
            return;
        }
        match apply_items(&self.view).into_iter().find(|i| i.id == item) {
            Some(i) => {
                log::info!("palette: {} picked", i.id);
                let _ = self.tx.send(Command::Apply(i.mode));
            }
            None => log::info!("palette: dropping {item:?}, not an apply mode now"),
        }
    }
}

// ---------------------------------------------------------------------------
// The worker's side and the bus thread's
// ---------------------------------------------------------------------------

enum Event {
    Owner(Option<String>),
    Signal(Option<String>, Signal),
}

/// What the worker last said, and what the bus heard, until the bus thread
/// next drains them. Held only for copies, never across a D-Bus call, so the
/// worker cannot wait on Strata.
struct Inbox {
    view: View,
    events: VecDeque<Event>,
}

type Shared = Arc<Mutex<Inbox>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Inbox> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// The worker's side: one more [`Ui`].
pub struct PaletteUi {
    shared: Shared,
}

impl Ui for PaletteUi {
    fn set_state(&self, state: State) {
        lock(&self.shared).view.set_state(state);
    }

    fn progress(&self, progress: &Progress) {
        lock(&self.shared)
            .view
            .set_state(State::Building(progress.clone()));
    }

    fn set_has_error(&self, has_error: bool) {
        lock(&self.shared).view.has_error = has_error;
    }

    fn set_restart_pending(&self, restart_pending: bool) {
        lock(&self.shared).view.restart_pending = restart_pending;
    }

    /// Nothing to take down: the commands go with the connection.
    fn shutdown(&self) {}
}

/// The bus side, owned by the thread holding the connection that owns
/// [`APP_ID`].
pub struct Server {
    shared: Shared,
    controller: Controller,
}

pub fn new(tx: Sender<Command>, canceller: Canceller, view: View) -> (PaletteUi, Server) {
    let shared = Arc::new(Mutex::new(Inbox {
        view: view.clone(),
        events: VecDeque::new(),
    }));
    (
        PaletteUi {
            shared: shared.clone(),
        },
        Server {
            shared,
            controller: Controller::new(view, tx, canceller),
        },
    )
}

impl Server {
    /// Listen on `conn`, which must own [`APP_ID`]. The caller's loop then
    /// calls [`Server::flush`] after every poll.
    pub fn attach(&mut self, conn: &Connection) {
        use dbus::channel::MatchingReceiver;
        use dbus::message::MatchRule;

        // By default a signal goes to the first receiver that matches it
        // only, and the tile's NameOwnerChanged receiver would take Strata's
        // commands name's changes too. Every receiver on this connection
        // checks what it was given, so each may see every signal it matches.
        conn.set_signal_match_mode(true);

        let add = || -> Result<(), dbus::Error> {
            conn.add_match_no_cb(&format!(
                "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
                 member='NameOwnerChanged',arg0='{NAME}'"
            ))?;
            let shared = self.shared.clone();
            // Strict, as in strata.rs: any peer can unicast a look-alike.
            conn.start_receive(
                MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged")
                    .with_strict_sender("org.freedesktop.DBus"),
                Box::new(move |msg, _| {
                    if let (Some(name), _, Some(new)) = msg.get3::<String, String, String>() {
                        if name == NAME {
                            lock(&shared).events.push_back(Event::Owner(Some(new)));
                        }
                    }
                    true
                }),
            );
            for member in ["Approval", "Invoked", "Chosen", "Dismissed"] {
                let shared = self.shared.clone();
                conn.start_receive(
                    MatchRule::new_signal(INTERFACE, member).with_path(PATH),
                    Box::new(move |msg, _| {
                        if let Some(signal) = parse(&msg) {
                            let sender = msg.sender().map(|s| s.to_string());
                            lock(&shared)
                                .events
                                .push_back(Event::Signal(sender, signal));
                        }
                        true
                    }),
                );
            }
            Ok(())
        };
        if let Err(err) = add() {
            log::warn!("palette: subscribing to {NAME} failed: {err}; no palette commands");
            return;
        }
        let owner = conn
            .with_proxy(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                Duration::from_secs(5),
            )
            .method_call("org.freedesktop.DBus", "GetNameOwner", (NAME,))
            .map(|(owner,): (String,)| owner)
            .ok();
        lock(&self.shared).events.push_back(Event::Owner(owner));
        log::info!("palette commands for {APP_ID} via {NAME}");
    }

    /// Act on what was heard and what the worker said since the last call.
    pub fn flush(&mut self, conn: &Connection) {
        let (view, events): (View, Vec<Event>) = {
            let mut inbox = lock(&self.shared);
            (inbox.view.clone(), inbox.events.drain(..).collect())
        };
        self.controller.view = view;
        let mut bus = DbusCommands { conn };
        for event in events {
            match event {
                Event::Owner(owner) => self.controller.owner_changed(owner),
                Event::Signal(sender, signal) => {
                    self.controller.signal(&mut bus, sender.as_deref(), signal)
                }
            }
        }
        self.controller.flush(&mut bus, Instant::now());
    }
}

fn parse(msg: &dbus::Message) -> Option<Signal> {
    match &*msg.member()? {
        "Approval" => Some(Signal::Approval(msg.read1::<String>().ok()?)),
        "Invoked" => {
            let (command, token) = msg.read2::<String, String>().ok()?;
            Some(Signal::Invoked { command, token })
        }
        "Chosen" => {
            let (view, item, action, _token) =
                msg.read4::<String, String, String, String>().ok()?;
            Some(Signal::Chosen { view, item, action })
        }
        "Dismissed" => {
            let (view, _reason) = msg.read2::<String, String>().ok()?;
            Some(Signal::Dismissed { view })
        }
        _ => None,
    }
}

/// [`CommandsBus`] over a real connection.
struct DbusCommands<'a> {
    conn: &'a Connection,
}

impl DbusCommands<'_> {
    fn call<R: dbus::arg::ReadAll, A: dbus::arg::AppendAll>(
        &self,
        member: &str,
        args: A,
    ) -> Result<R, String> {
        self.conn
            .with_proxy(NAME, PATH, CALL_TIMEOUT)
            .method_call(INTERFACE, member, args)
            .map_err(|e| {
                let name = e.name().unwrap_or_default();
                let short = name.rsplit('.').next().unwrap_or(name);
                format!("{short}: {}", e.message().unwrap_or_default())
            })
    }
}

fn put(map: &mut PropMap, key: &str, value: impl RefArg + 'static) {
    map.insert(key.to_string(), Variant(Box::new(value)));
}

fn command_props(c: &PaletteCommand) -> PropMap {
    let mut map = PropMap::new();
    put(&mut map, "id", c.id.to_string());
    put(&mut map, "label", c.label.clone());
    put(&mut map, "keywords", KEYWORDS.to_string());
    if !c.hint.is_empty() {
        put(&mut map, "hint", c.hint.clone());
    }
    if c.opens {
        put(&mut map, "opens", true);
    }
    map
}

fn item_props(i: &ApplyItem) -> PropMap {
    let mut map = PropMap::new();
    put(&mut map, "id", i.id.to_string());
    put(&mut map, "label", strata::clip(i.label, ITEM_LABEL_MAX));
    if !i.meta.is_empty() {
        put(&mut map, "meta", strata::clip(i.meta, ITEM_META_MAX));
    }
    if i.default {
        put(&mut map, "tag", DEFAULT_TAG.to_string());
    }
    put(&mut map, "confirm", true);
    map
}

fn view_props(items: &[ApplyItem]) -> PropMap {
    let mut map = PropMap::new();
    put(&mut map, "title", APPLY_TITLE.to_string());
    put(&mut map, "empty", APPLY_EMPTY.to_string());
    put(
        &mut map,
        "items",
        items.iter().map(item_props).collect::<Vec<_>>(),
    );
    map
}

impl CommandsBus for DbusCommands<'_> {
    fn set_commands(&mut self, commands: &[PaletteCommand]) -> Result<String, String> {
        let set: Vec<PropMap> = commands.iter().map(command_props).collect();
        self.call::<(String,), _>("SetCommands", (APP_ID, set))
            .map(|(approval,)| approval)
    }

    fn open_view(&mut self, token: &str, items: &[ApplyItem]) -> Result<String, String> {
        self.call::<(String,), _>("OpenView", (token, view_props(items)))
            .map(|(view,)| view)
    }

    fn update_view(&mut self, view: &str, items: &[ApplyItem]) -> Result<(), String> {
        let mut map = PropMap::new();
        put(
            &mut map,
            "items",
            items.iter().map(item_props).collect::<Vec<_>>(),
        );
        self.call::<(), _>("UpdateView", (view, map))
    }

    fn close_view(&mut self, view: &str) {
        if let Err(err) = self.call::<(), _>("CloseView", (view,)) {
            log::debug!("palette: closing the apply view: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PendingUpdate;
    use nixos_update_manager::{Counts, Summary};
    use std::sync::mpsc::{self, Receiver};

    fn pending(built: bool, restart: bool) -> PendingUpdate {
        let counts = Counts {
            upgraded: 12,
            added: 0,
            removed: 0,
        };
        PendingUpdate {
            summary: Summary {
                total: counts,
                system: counts,
                home: Counts::default(),
            },
            system_path: built.then(|| "/nix/store/s".into()),
            home_path: built.then(|| "/nix/store/h".into()),
            main_rev: "abc".into(),
            lock_hash: "def".into(),
            packages: vec![],
            inputs: vec![],
            roots: vec![],
            plan: Some(BuildPlan {
                paths: 38,
                derivations: 2,
                download_bytes: 412 * 1024 * 1024,
                ..Default::default()
            }),
            baseline: None,
            adopted: None,
            restart_needed: restart,
        }
    }

    fn view(state: State) -> View {
        let mut v = View::new(true, true);
        v.set_state(state);
        v
    }

    fn every_view() -> Vec<View> {
        let mut failed = view(State::UpdatesAvailable(pending(true, false)));
        failed.has_error = true;
        vec![
            view(State::Idle),
            view(State::Checking),
            view(State::UpToDate {
                checked_at: "14:02".into(),
            }),
            view(State::UpdatesAvailable(pending(false, false))),
            view(State::UpdatesAvailable(pending(true, false))),
            view(State::UpdatesAvailable(pending(true, true))),
            view(State::Building(Progress::default())),
            view(State::Applying),
            view(State::Error {
                message: "x".into(),
            }),
            failed,
            view(State::Blocked {
                reason: "flake.lock".into(),
            }),
        ]
    }

    fn ids(v: &View) -> Vec<&'static str> {
        commands(v).into_iter().map(|c| c.id).collect()
    }

    #[test]
    fn the_set_follows_the_state() {
        assert!(ids(&view(State::Idle)).is_empty());
        assert!(ids(&view(State::Checking)).is_empty());
        assert!(ids(&view(State::Applying)).is_empty());
        assert_eq!(
            ids(&view(State::UpdatesAvailable(pending(false, false)))),
            ["review", "build"]
        );
        assert_eq!(
            ids(&view(State::UpdatesAvailable(pending(true, false)))),
            ["review", "apply"]
        );
        assert_eq!(ids(&view(State::Building(Progress::default()))), ["cancel"]);
        let mut failed = view(State::UpdatesAvailable(pending(true, false)));
        failed.has_error = true;
        assert_eq!(ids(&failed), ["report", "troubleshoot"]);
        failed.report_available = false;
        assert_eq!(ids(&failed), ["troubleshoot"]);
        // The tray frontend with no terminal: Claude has nowhere to open.
        failed.claude_available = false;
        assert!(ids(&failed).is_empty());
        let mut no_dialog = view(State::UpdatesAvailable(pending(false, false)));
        no_dialog.review_available = false;
        assert_eq!(ids(&no_dialog), ["build"]);
    }

    #[test]
    fn check_is_left_to_the_desktop_action() {
        for v in every_view() {
            assert!(!ids(&v).contains(&"check"), "{:?}", v.state);
        }
    }

    #[test]
    fn hints_read_as_designed() {
        let unbuilt = commands(&view(State::UpdatesAvailable(pending(false, false))));
        assert_eq!(unbuilt[0].label, "Review changes");
        assert_eq!(unbuilt[0].hint, "12 packages");
        assert_eq!(unbuilt[1].label, "Build update");
        assert_eq!(unbuilt[1].hint, "412.0 MiB \u{00b7} 2 to build");
        let built = commands(&view(State::UpdatesAvailable(pending(true, true))));
        assert_eq!(built[1].label, "Apply update");
        assert_eq!(built[1].hint, "needs a restart");
        assert!(built[1].opens);
        assert!(!built[0].opens);
    }

    #[test]
    fn every_command_stays_within_strata_limits() {
        for v in every_view() {
            let set = commands(&v);
            assert!(set.len() <= COMMANDS_MAX);
            for c in &set {
                assert!(
                    (1..=32).contains(&c.id.len())
                        && c.id
                            .chars()
                            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'),
                    "{}",
                    c.id
                );
                assert!(c.label.chars().count() <= LABEL_MAX);
                assert!(c.hint.chars().count() <= HINT_MAX);
            }
            for i in apply_items(&v) {
                assert!(i.id.len() <= 64);
                assert!(i.label.chars().count() <= ITEM_LABEL_MAX);
                assert!(i.meta.chars().count() <= ITEM_META_MAX);
                assert!(DEFAULT_TAG.len() <= TAG_MAX);
            }
        }
    }

    #[test]
    fn the_default_mode_comes_first_and_tagged() {
        let restart = apply_items(&view(State::UpdatesAvailable(pending(true, true))));
        assert_eq!(restart[0].mode, ApplyMode::HomeAndBoot);
        assert!(restart[0].default);
        assert!(restart[1..].iter().all(|i| !i.default));
        assert_eq!(restart.len(), 4);
        let plain = apply_items(&view(State::UpdatesAvailable(pending(true, false))));
        assert_eq!(plain[0].mode, ApplyMode::Full);
        assert_eq!(plain[0].id, "apply-full");
        assert!(apply_items(&view(State::UpdatesAvailable(pending(false, false)))).is_empty());
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        approval: String,
        fail: bool,
    }

    impl CommandsBus for Fake {
        fn set_commands(&mut self, commands: &[PaletteCommand]) -> Result<String, String> {
            let ids: Vec<_> = commands.iter().map(|c| c.id).collect();
            self.calls.push(format!("set {}", ids.join(",")));
            if self.fail {
                return Err("UnknownObject".into());
            }
            Ok(self.approval.clone())
        }
        fn open_view(&mut self, token: &str, items: &[ApplyItem]) -> Result<String, String> {
            self.calls.push(format!("open {token} {}", items.len()));
            Ok("v1".into())
        }
        fn update_view(&mut self, view: &str, items: &[ApplyItem]) -> Result<(), String> {
            self.calls.push(format!("update {view} {}", items.len()));
            Ok(())
        }
        fn close_view(&mut self, view: &str) {
            self.calls.push(format!("close {view}"));
        }
    }

    const STRATA: &str = ":1.5";

    fn controller(state: State) -> (Controller, Fake, Receiver<Command>, Instant) {
        let (tx, rx) = mpsc::channel();
        let mut c = Controller::new(view(state), tx, Canceller::default());
        c.owner_changed(Some(STRATA.into()));
        let fake = Fake {
            approval: "approved".into(),
            ..Default::default()
        };
        (c, fake, rx, Instant::now())
    }

    #[test]
    fn sends_only_on_a_change_and_not_an_empty_first_set() {
        let (mut c, mut bus, _rx, t) = controller(State::Idle);
        c.flush(&mut bus, t);
        assert!(bus.calls.is_empty(), "nothing to approve yet");
        c.view
            .set_state(State::UpdatesAvailable(pending(false, false)));
        c.flush(&mut bus, t);
        assert_eq!(bus.calls, ["set review,build"]);
        // Within the gap the change waits for the next flush.
        c.view.set_state(State::Building(Progress::default()));
        c.flush(&mut bus, t + Duration::from_millis(50));
        assert_eq!(bus.calls.len(), 1);
        c.flush(&mut bus, t + UPDATE_GAP * 2);
        assert_eq!(bus.calls[1], "set cancel");
        // Progress is not in the set: a moving build sends nothing.
        c.view.set_state(State::Building(Progress {
            paths_done: 5,
            ..Default::default()
        }));
        c.flush(&mut bus, t + UPDATE_GAP * 3);
        assert_eq!(bus.calls.len(), 2);
        // Back to nothing: the set is taken back.
        c.view.set_state(State::Applying);
        c.flush(&mut bus, t + UPDATE_GAP * 4);
        assert_eq!(bus.calls[2], "set ");
    }

    #[test]
    fn a_failed_set_is_tried_again_after_a_while() {
        let (mut c, mut bus, _rx, t) = controller(State::UpdatesAvailable(pending(false, false)));
        bus.fail = true;
        c.flush(&mut bus, t);
        bus.fail = false;
        c.flush(&mut bus, t + UPDATE_GAP);
        assert_eq!(bus.calls, ["set review,build"], "not before the retry gap");
        c.flush(&mut bus, t + RETRY_GAP);
        assert_eq!(bus.calls, ["set review,build", "set review,build"]);
    }

    #[test]
    fn the_tiles_apply_ids_never_apply_without_the_view() {
        let (mut c, mut bus, rx, _) = controller(State::UpdatesAvailable(pending(true, false)));
        for id in [
            "apply-full",
            "apply-home-boot",
            "apply-home",
            "apply-system",
            "check",
        ] {
            c.signal(
                &mut bus,
                Some(STRATA),
                Signal::Invoked {
                    command: id.into(),
                    token: String::new(),
                },
            );
        }
        assert!(rx.try_recv().is_err());
        assert!(bus.calls.iter().all(|c| !c.starts_with("open")));
    }

    #[test]
    fn a_new_owner_gets_the_set_again_and_no_owner_gets_nothing() {
        let (mut c, mut bus, _rx, t) = controller(State::UpdatesAvailable(pending(false, false)));
        c.flush(&mut bus, t);
        c.owner_changed(None);
        c.flush(&mut bus, t + UPDATE_GAP);
        assert_eq!(bus.calls.len(), 1);
        c.owner_changed(Some(":1.9".into()));
        c.flush(&mut bus, t + UPDATE_GAP);
        assert_eq!(bus.calls, ["set review,build", "set review,build"]);
    }

    #[test]
    fn denied_stops_sending_until_forgotten() {
        let (mut c, mut bus, _rx, t) = controller(State::UpdatesAvailable(pending(false, false)));
        bus.approval = "denied".into();
        c.flush(&mut bus, t);
        c.view.set_state(State::Building(Progress::default()));
        c.flush(&mut bus, t + UPDATE_GAP);
        assert_eq!(bus.calls.len(), 1);
        c.signal(&mut bus, Some(STRATA), Signal::Approval("pending".into()));
        bus.approval = "pending".into();
        c.flush(&mut bus, t + UPDATE_GAP * 2);
        assert_eq!(bus.calls[1], "set cancel");
    }

    #[test]
    fn picks_map_to_commands_and_stale_or_foreign_ones_are_dropped() {
        let (mut c, mut bus, rx, _) = controller(State::UpdatesAvailable(pending(false, false)));
        let invoked = |id: &str| Signal::Invoked {
            command: id.into(),
            token: String::new(),
        };
        c.signal(&mut bus, Some(":1.66"), invoked("build"));
        assert!(rx.try_recv().is_err(), "not Strata");
        c.signal(&mut bus, Some(STRATA), invoked("build"));
        assert_eq!(rx.try_recv(), Ok(Command::Build));
        c.signal(&mut bus, Some(STRATA), invoked("review"));
        assert_eq!(rx.try_recv(), Ok(Command::ReviewChanges));
        // Not a command now, and never a command of ours.
        c.signal(&mut bus, Some(STRATA), invoked("cancel"));
        c.signal(&mut bus, Some(STRATA), invoked("check"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn apply_goes_through_a_view_and_only_a_current_mode_applies() {
        let (mut c, mut bus, rx, t) = controller(State::UpdatesAvailable(pending(true, true)));
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Invoked {
                command: "apply".into(),
                token: "tok".into(),
            },
        );
        assert_eq!(bus.calls, ["open tok 4"]);
        assert!(rx.try_recv().is_err(), "opening the view applies nothing");
        let chosen = |item: &str| Signal::Chosen {
            view: "v1".into(),
            item: item.into(),
            action: String::new(),
        };
        c.signal(&mut bus, Some(STRATA), chosen("apply-home-boot"));
        assert_eq!(rx.try_recv(), Ok(Command::Apply(ApplyMode::HomeAndBoot)));
        // The session ended with the pick: a second Chosen is not ours.
        c.signal(&mut bus, Some(STRATA), chosen("apply-full"));
        assert!(rx.try_recv().is_err());

        // A view whose update stopped being applicable is closed.
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Invoked {
                command: "apply".into(),
                token: "tok2".into(),
            },
        );
        c.view.set_state(State::Applying);
        c.flush(&mut bus, t);
        assert!(bus.calls.contains(&"close v1".to_string()));
        c.signal(&mut bus, Some(STRATA), chosen("apply-full"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn apply_answers_with_an_empty_view_when_it_just_went() {
        let (mut c, mut bus, rx, _) = controller(State::Applying);
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Invoked {
                command: "apply".into(),
                token: "tok".into(),
            },
        );
        assert_eq!(bus.calls, ["open tok 0"]);
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Chosen {
                view: "v1".into(),
                item: "apply-full".into(),
                action: String::new(),
            },
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_dismissed_view_takes_no_pick() {
        let (mut c, mut bus, rx, _) = controller(State::UpdatesAvailable(pending(true, false)));
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Invoked {
                command: "apply".into(),
                token: "tok".into(),
            },
        );
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Dismissed { view: "v1".into() },
        );
        c.signal(
            &mut bus,
            Some(STRATA),
            Signal::Chosen {
                view: "v1".into(),
                item: "apply-full".into(),
                action: String::new(),
            },
        );
        assert!(rx.try_recv().is_err());
    }
}
