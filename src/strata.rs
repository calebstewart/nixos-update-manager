//! The Strata frontend: the daemon as one overlay tile (#10).
//!
//! Strata's external tile API (`art.calebstew.Strata.Tiles1`, its
//! `docs/external-tiles.md`) draws a tile from a small dictionary and sends
//! clicks back as signals. This module owns the bus name [`APP_ID`], registers
//! one `menu` tile, [`TILE_ID`], and keeps it in step with the worker's state.
//!
//! It is split in three so the interesting parts test without a bus:
//!
//! - [`render`] turns what the worker told us ([`View`]) into the tile's text,
//!   its stroke-only glyph and its rows -- pure.
//! - [`Controller`] is the lifecycle: register on every new owner of the
//!   Strata name, believe signals from that owner only, coalesce updates to
//!   Strata's ten a second, map a row to a [`Command`], and decide when the
//!   tray item has to stand in. It talks to Strata through [`TileBus`], which
//!   the tests fake.
//! - [`spawn`] is the thread holding the real D-Bus connection.
//!
//! **The tray stands in** whenever the tile cannot be the daemon's UI: the
//! tile was denied, `Register` failed, or nobody has owned the Strata name for
//! [`ABSENT_GRACE`] (counted from startup too, so a session without Strata
//! gets a tray item after that long). A tile that is approved later -- Strata
//! started late, or the user allowed it from the palette -- takes over again
//! and the tray item is withdrawn. A `pending` tile does not bring the tray
//! up: the overlay's "wants a tile" row is itself visible UI.

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use nixos_update_manager::{human_bytes, ApplyMode, BuildPlan};

use crate::cancel::{CancelReason, Canceller};
use crate::control;
use crate::palette;
use crate::state::{PendingUpdate, Progress, State};
use crate::tray::UpdateTray;
use crate::ui::Ui;
use crate::Command;

/// The well-known name the daemon owns, and so the first half of the tile's
/// identity: `external:art.calebstew.NixOSUpdateManager/updates` in Nix.
pub const APP_ID: &str = "art.calebstew.NixOSUpdateManager";
pub const TILE_ID: &str = "updates";

const NAME: &str = "art.calebstew.Strata.Tiles";
const PATH: &str = "/art/calebstew/Strata/Tiles";
const INTERFACE: &str = "art.calebstew.Strata.Tiles1";

/// Strata's limits, in characters. It cuts longer text itself; cutting here
/// too keeps the cut at a place we chose and the tests honest.
const LABEL: &str = "Updates";
const ITEMS_TITLE: &str = "NixOS updates";
pub const VALUE_MAX: usize = 32;
pub const DETAIL_MAX: usize = 64;
pub const ITEM_LABEL_MAX: usize = 48;
pub const ITEM_META_MAX: usize = 24;
#[cfg(test)]
const ITEMS_MAX: usize = 12;
#[cfg(test)]
const PATH_MAX: usize = 1024;

/// Strata draws at most ten updates a second, so we send at most that many.
const UPDATE_GAP: Duration = Duration::from_millis(100);

/// How long the Strata name may have no owner before the tray stands in. Long
/// enough for strata-core to restart (its tiles stay dimmed for 10 s, so a
/// quick restart should not flash a tray item), and for it to come up at
/// login after the daemon.
pub const ABSENT_GRACE: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// What the tile shows
// ---------------------------------------------------------------------------

/// Everything the tile is drawn from: what the worker pushed through [`Ui`],
/// plus what the frontend can offer at all.
#[derive(Debug, Clone)]
pub struct View {
    pub state: State,
    pub has_error: bool,
    /// False when no terminal is configured: no "Open failure report" row, as
    /// in the tray. "Troubleshoot with Claude" does not need one here -- it
    /// starts a hosted agent, and with no terminal to fall back to a failed
    /// spawn is reported in a notification.
    pub report_available: bool,
    /// False when no review dialog was found: no Review row, as in the tray.
    pub review_available: bool,
    /// False when "Troubleshoot with Claude" has nowhere to open: no hosted
    /// agent (not the Strata frontend) and no terminal. Always true for the
    /// tile; the palette, which also runs on the tray frontend, can be false.
    pub claude_available: bool,
    /// The last `UpToDate`'s time, remembered so Checking and the Check row
    /// can still say when the last check was.
    pub last_checked: Option<String>,
    /// The system profile waits on a restart (#14). Shown on the settled
    /// states; a pending update's own text wins over it.
    pub restart_pending: bool,
}

impl View {
    pub fn new(report_available: bool, review_available: bool) -> Self {
        Self {
            state: State::Idle,
            has_error: false,
            report_available,
            review_available,
            claude_available: true,
            last_checked: None,
            restart_pending: false,
        }
    }

    pub fn set_state(&mut self, state: State) {
        if let State::UpToDate { checked_at } = &state {
            self.last_checked = Some(checked_at.clone());
        }
        self.state = state;
    }

    /// A recorded failure takes over from a pending update, as in the tray.
    /// Unlike the tray, it does not wait for a terminal: see `report_available`.
    fn troubleshootable(&self) -> bool {
        self.has_error
    }
}

/// One row of the tile's list. Each is exactly one thing the tray menu does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Review,
    Build,
    Apply(ApplyMode),
    Report,
    Troubleshoot,
    Cancel,
    Check,
}

/// What a row does when picked. Cancel is not a [`Command`] for the same
/// reason as in the tray: it would queue behind the build it means to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Command(Command),
    Cancel,
}

/// The tile's own order for the apply rows, before the update's default is
/// moved to the top.
const APPLY_ORDER: [ApplyMode; 4] = [
    ApplyMode::Full,
    ApplyMode::HomeAndBoot,
    ApplyMode::HomeOnly,
    ApplyMode::SystemOnly,
];

impl Row {
    pub fn id(self) -> &'static str {
        match self {
            Row::Review => "review",
            Row::Build => "build",
            Row::Apply(ApplyMode::Full) => "apply-full",
            Row::Apply(ApplyMode::HomeAndBoot) => "apply-home-boot",
            Row::Apply(ApplyMode::HomeOnly) => "apply-home",
            Row::Apply(ApplyMode::SystemOnly) => "apply-system",
            Row::Report => "report",
            Row::Troubleshoot => "troubleshoot",
            Row::Cancel => "cancel",
            Row::Check => "check",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Row::Review => "Review changes\u{2026}",
            Row::Build => "Build update",
            Row::Apply(ApplyMode::Full) => "Apply: system + home now",
            Row::Apply(ApplyMode::HomeAndBoot) => "Apply: home now, system on next boot",
            Row::Apply(ApplyMode::HomeOnly) => "Apply: home only",
            Row::Apply(ApplyMode::SystemOnly) => "Apply: system only",
            Row::Report => "Open failure report",
            Row::Troubleshoot => "Troubleshoot with Claude",
            Row::Cancel => "Cancel build",
            Row::Check => "Check for updates",
        }
    }

    pub fn target(self) -> Target {
        use crate::troubleshoot::Action;
        Target::Command(match self {
            Row::Review => Command::ReviewChanges,
            Row::Build => Command::Build,
            Row::Apply(mode) => Command::Apply(mode),
            Row::Report => Command::Troubleshoot(Action::Report),
            Row::Troubleshoot => Command::Troubleshoot(Action::Claude),
            Row::Check => Command::Check,
            Row::Cancel => return Target::Cancel,
        })
    }
}

/// A row as Strata receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: &'static str,
    pub label: String,
    pub meta: String,
}

/// The tile's changing keys. `label`, `kind` and `items-title` never change
/// and go out with `Register` only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub value: String,
    pub detail: String,
    pub glyph_path: String,
    pub items: Vec<Item>,
    /// The rows behind `items`, for mapping a `select` back.
    pub rows: Vec<Row>,
}

/// The rows the tray's contextual block would offer, flattened, with Check
/// last. A row that cannot act right now is left out rather than shown dead:
/// a tile row has no `enabled`, so it would be a click that does nothing.
pub fn rows(view: &View) -> Vec<Row> {
    let mut rows = Vec::new();
    match &view.state {
        // The worker is busy: everything would queue behind it.
        State::Checking | State::Applying => return rows,
        // Check is the manual re-poll.
        State::Blocked { .. } => {}
        State::Building(_) => return vec![Row::Cancel],
        _ if view.troubleshootable() => {
            if view.report_available {
                rows.push(Row::Report);
            }
            if view.claude_available {
                rows.push(Row::Troubleshoot);
            }
        }
        State::UpdatesAvailable(pending) => {
            if view.review_available {
                rows.push(Row::Review);
            }
            if pending.built() {
                rows.extend(
                    pending
                        .apply_modes(&APPLY_ORDER)
                        .into_iter()
                        .map(Row::Apply),
                );
            } else {
                rows.push(Row::Build);
            }
        }
        _ => {}
    }
    rows.push(Row::Check);
    rows
}

/// What a row reads as.
fn item(view: &View, row: Row) -> Item {
    let meta = match row {
        Row::Apply(ApplyMode::Full) => "switch".to_string(),
        Row::Apply(ApplyMode::HomeAndBoot) => "boot".to_string(),
        Row::Check => view.last_checked.clone().unwrap_or_default(),
        _ => String::new(),
    };
    Item {
        id: row.id(),
        label: clip(row.label(), ITEM_LABEL_MAX),
        meta: clip(&meta, ITEM_META_MAX),
    }
}

pub fn render(view: &View) -> Tile {
    let (value, detail) = text(view);
    let rows = rows(view);
    Tile {
        value: clip(&value, VALUE_MAX),
        detail: clip(&detail, DETAIL_MAX),
        glyph_path: glyph(&view.state),
        items: rows.iter().map(|r| item(view, *r)).collect(),
        rows,
    }
}

/// The large line and the one under it.
fn text(view: &View) -> (String, String) {
    match &view.state {
        // The value is the large line, so that is where the restart goes.
        State::Idle if view.restart_pending => {
            ("Restart pending".into(), "Open to check for updates".into())
        }
        State::Idle => ("Not checked yet".into(), "Open to check for updates".into()),
        State::Checking => (
            "Checking\u{2026}".into(),
            view.last_checked
                .as_ref()
                .map(|t| format!("Last checked {t}"))
                .unwrap_or_default(),
        ),
        State::UpToDate { checked_at } if view.restart_pending => (
            "Restart pending".into(),
            format!("Up to date \u{00b7} checked {checked_at}"),
        ),
        State::UpToDate { checked_at } => ("Up to date".into(), format!("Checked {checked_at}")),
        State::UpdatesAvailable(p) => (packages(p), pending_detail(view, p)),
        State::Building(progress) => (
            format!("Building {}%", progress.percent()),
            building_detail(progress),
        ),
        // The worker does not say which mode; State::Applying carries none.
        State::Applying => ("Applying\u{2026}".into(), "Switching to the update".into()),
        State::Error { message } => (
            "Failed".into(),
            message
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or_default()
                .to_string(),
        ),
        State::Blocked { reason } => ("Apply blocked".into(), blocked_detail(reason)),
    }
}

pub(crate) fn packages(p: &PendingUpdate) -> String {
    let t = p.summary.total;
    match t.upgraded + t.added + t.removed {
        0 => "No package changes".into(),
        1 => "1 package".into(),
        n => format!("{n} packages"),
    }
}

fn pending_detail(view: &View, p: &PendingUpdate) -> String {
    let mut detail = if view.has_error {
        // A failed build or apply leaves the update pending; the rows have
        // already traded Build/Apply for the report, so say why.
        "The last build or apply failed".to_string()
    } else if p.needs_restart() {
        "Built \u{00b7} needs a restart".to_string()
    } else if p.built() {
        "Built \u{00b7} ready to apply".to_string()
    } else {
        p.plan
            .map(|plan| plan_short(&plan))
            .unwrap_or_else(|| "Build plan unavailable".to_string())
    };
    if p.baseline_differs() {
        detail.push_str(" \u{00b7} other changes");
    }
    detail
}

/// `BuildPlan::describe` is a sentence for the tooltip; this is its tile
/// size: "38 paths (412.0 MiB) · 3 to build".
fn plan_short(plan: &BuildPlan) -> String {
    let fetch = match plan.paths {
        0 => None,
        1 => Some(format!("1 path ({})", human_bytes(plan.download_bytes))),
        n => Some(format!("{n} paths ({})", human_bytes(plan.download_bytes))),
    };
    let build = (plan.derivations > 0).then(|| format!("{} to build", plan.derivations));
    match (fetch, build) {
        (None, None) => "Nothing to fetch or build".into(),
        (Some(f), None) => f,
        (None, Some(b)) => b,
        (Some(f), Some(b)) => format!("{f} \u{00b7} {b}"),
    }
}

/// `Progress::line` without its leading "Building N%", which the value has.
fn building_detail(progress: &Progress) -> String {
    let line = progress.line();
    let lead = format!("Building {}%", progress.percent());
    line.strip_prefix(&lead)
        .map(|rest| rest.trim_start_matches(" \u{00b7} "))
        .unwrap_or(&line)
        .to_string()
}

/// The worker's refusal is a paragraph; the tile has room for its gist.
fn blocked_detail(reason: &str) -> String {
    if reason.starts_with("flake.lock") {
        "flake.lock has local changes".into()
    } else {
        "Uncommitted changes may be live".into()
    }
}

/// Cut to `max` characters the way Strata does: one fewer, trimmed, "…".
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.truncate(out.trim_end().len());
    out.push('\u{2026}');
    out
}

// ---------------------------------------------------------------------------
// The glyph
// ---------------------------------------------------------------------------
//
// `icons/*.svg` rewritten for Strata, which strokes `glyph-path` in its own
// colour with round caps and joins (its Glyph.qml) -- no fill, no dash array,
// no per-state hue, and so no tile. It gets the white glyph from inside the
// tray's tile, scaled x1.4 about the centre to fill the 24-unit grid like
// other apps' glyphs: same proportions as the application mark, and one
// baseline y (20.5) across every state here. Only the channels that survive
// stroking are kept: the arrowhead (a stroked chevron when settled; where the
// tray's is solid, the same triangle closed, which under a round join has the
// filled head's footprint) and the baseline, every variant of which is plain
// segments. The SVGs stay the source of truth for the tray; these follow them
// by hand.

/// The settled arrow: idle and up-to-date.
const ARROW: &str = "M12 3v11M6.5 10l5.5 5.5 5.5-5.5";
/// The arrow with the tray's solid arrowhead, as an outline.
const ARROW_SOLID: &str = "M12 3v7M6.5 10h11L12 15.5Z";
const BASELINE: &str = "M4.5 20.5h15";
/// checking.svg's three dashes. Strata strokes them with round caps, so they
/// span the solid baseline's own 4.5-19.5 and the gaps are wide enough to
/// survive the caps.
const BASELINE_DASHED: &str = "M4.5 20.5h3m3 0h3m3 0h3";
/// The gap under the tip: the arrow cannot land.
const BASELINE_GAPPED: &str = "M4.5 20.5h4M15.5 20.5h4";
/// error.svg: an exclamation landing on the baseline in place of the arrow.
/// The dot is a segment of 0.01, not zero: a canvas prunes zero-length
/// subpaths before stroking, which is why Strata's own glyphs spell their
/// dots `h.01`.
const ERROR: &str = "M12 3.5v8M12 16h.01M4.5 20.5h15";

pub fn glyph(state: &State) -> String {
    match state {
        State::Idle | State::UpToDate { .. } => format!("{ARROW}{BASELINE}"),
        State::Checking => format!("{ARROW}{BASELINE_DASHED}"),
        State::UpdatesAvailable(_) => format!("{ARROW_SOLID}{BASELINE}"),
        State::Building(progress) => building_glyph(progress.percent()),
        State::Applying => format!("{ARROW_SOLID}{BASELINE_DASHED}"),
        State::Blocked { .. } => format!("{ARROW_SOLID}{BASELINE_GAPPED}"),
        State::Error { .. } => ERROR.to_string(),
    }
}

/// building.svg's bar, drawn as only its filled part: the first `15·p/100`
/// units of the baseline, in hundredths (exact for every whole percent). 0 %
/// draws no bar at all -- with round caps a zero-length one would be a dot.
pub fn building_glyph(percent: u8) -> String {
    let hundredths = u32::from(percent.min(100)) * 15;
    if hundredths == 0 {
        return ARROW_SOLID.to_string();
    }
    let (whole, frac) = (hundredths / 100, hundredths % 100);
    let length = match (frac, frac % 10) {
        (0, _) => format!("{whole}"),
        (_, 0) => format!("{whole}.{}", frac / 10),
        _ => format!("{whole}.{frac:02}"),
    };
    format!("{ARROW_SOLID}M4.5 20.5h{length}")
}

// ---------------------------------------------------------------------------
// The lifecycle
// ---------------------------------------------------------------------------

/// Where the tile stands with Strata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// Not registered with the current owner (or there is none).
    Unknown,
    Pending,
    Approved,
    Denied,
    /// `Register` returned an error: the name is not ours, the tile was
    /// refused, or the call itself failed.
    Failed,
}

impl Approval {
    fn parse(text: &str) -> Self {
        match text {
            "approved" => Approval::Approved,
            "pending" => Approval::Pending,
            "denied" => Approval::Denied,
            other => {
                log::warn!("strata: unknown approval {other:?}");
                Approval::Failed
            }
        }
    }

    /// Whether Strata is showing (or offering) the tile, so updates matter.
    fn live(self) -> bool {
        matches!(self, Approval::Approved | Approval::Pending)
    }
}

/// The keys of an `Update`; `None` is "unchanged".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub value: Option<String>,
    pub detail: Option<String>,
    pub glyph_path: Option<String>,
    pub items: Option<Vec<Item>>,
}

impl Changes {
    pub fn between(old: &Tile, new: &Tile) -> Self {
        fn changed<T: PartialEq + Clone>(a: &T, b: &T) -> Option<T> {
            (a != b).then(|| b.clone())
        }
        Changes {
            value: changed(&old.value, &new.value),
            detail: changed(&old.detail, &new.detail),
            glyph_path: changed(&old.glyph_path, &new.glyph_path),
            items: changed(&old.items, &new.items),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Changes::default()
    }
}

/// Strata's three methods, as the controller needs them. Errors are the
/// D-Bus error text, for the log.
pub trait TileBus {
    fn register(&mut self, tile: &Tile) -> Result<String, String>;
    fn update(&mut self, changes: &Changes) -> Result<(), String>;
    fn remove(&mut self);
}

/// A signal from the bus, already decoded. `sender` is the unique name of
/// the connection that sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    Action {
        tile: String,
        action: String,
        /// The value when it is a string (`select`'s row id); None otherwise.
        value: Option<String>,
    },
    Approval {
        tile: String,
        approval: String,
    },
}

/// Any peer on the bus can send us a signal with Strata's interface and path;
/// only the current owner of the Strata name is Strata.
pub fn believe(sender: Option<&str>, owner: Option<&str>) -> bool {
    matches!((sender, owner), (Some(s), Some(o)) if s == o)
}

pub struct Controller<B> {
    pub bus: B,
    pub view: View,
    tx: Sender<Command>,
    canceller: Canceller,
    /// Unique name of the Strata name's current owner.
    owner: Option<String>,
    approval: Approval,
    /// Since when nobody has owned the Strata name; None while someone does.
    absent_since: Option<Instant>,
    /// What Strata was last sent; None when not registered with this owner.
    sent: Option<Tile>,
    last_sent: Option<Instant>,
}

impl<B: TileBus> Controller<B> {
    /// `owner` is `GetNameOwner`'s answer at startup.
    pub fn new(
        bus: B,
        view: View,
        tx: Sender<Command>,
        canceller: Canceller,
        owner: Option<String>,
        now: Instant,
    ) -> Self {
        let mut controller = Self {
            bus,
            view,
            tx,
            canceller,
            owner: None,
            approval: Approval::Unknown,
            absent_since: Some(now),
            sent: None,
            last_sent: None,
        };
        controller.owner_changed(owner, now);
        controller
    }

    #[cfg(test)]
    fn approval(&self) -> Approval {
        self.approval
    }

    /// `NameOwnerChanged` for the Strata name. A new owner is a new
    /// strata-core with none of our tiles: register again, with the state as
    /// it is now.
    pub fn owner_changed(&mut self, owner: Option<String>, now: Instant) {
        self.owner = owner.filter(|o| !o.is_empty());
        self.sent = None;
        self.approval = Approval::Unknown;
        if self.owner.is_some() {
            self.absent_since = None;
            self.register(now);
        } else {
            self.absent_since.get_or_insert(now);
        }
    }

    fn register(&mut self, now: Instant) {
        let tile = render(&self.view);
        match self.bus.register(&tile) {
            Ok(approval) => {
                self.approval = Approval::parse(&approval);
                log::info!("strata: tile {APP_ID}/{TILE_ID} registered, {approval}");
                self.sent = Some(tile);
                self.last_sent = Some(now);
            }
            Err(err) => {
                log::warn!("strata: registering the tile failed: {err}");
                self.approval = Approval::Failed;
            }
        }
    }

    /// Send what changed since the last update, at most every
    /// [`UPDATE_GAP`]. Called after every event and on every poll, so a
    /// change held back by the gap goes out on the next one.
    pub fn flush(&mut self, now: Instant) {
        if !self.approval.live() {
            return;
        }
        let Some(sent) = &self.sent else { return };
        if self.last_sent.is_some_and(|at| now - at < UPDATE_GAP) {
            return;
        }
        let tile = render(&self.view);
        let changes = Changes::between(sent, &tile);
        if changes.is_empty() {
            return;
        }
        if let Err(err) = self.bus.update(&changes) {
            // Not retried: the next change sends a fresh diff against this.
            log::warn!("strata: updating the tile failed: {err}");
        }
        self.sent = Some(tile);
        self.last_sent = Some(now);
    }

    pub fn signal(&mut self, sender: Option<&str>, signal: Signal) {
        if !believe(sender, self.owner.as_deref()) {
            log::debug!("strata: ignoring {signal:?} from {sender:?}");
            return;
        }
        match signal {
            Signal::Action {
                tile,
                action,
                value,
            } if tile == TILE_ID && action == "select" => {
                let Some(id) = value else { return };
                self.select(&id);
            }
            Signal::Approval { tile, approval } if tile == TILE_ID => {
                log::info!("strata: tile {approval}");
                self.approval = Approval::parse(&approval);
            }
            _ => {}
        }
    }

    /// A row was picked. One that is not in the current list raced a state
    /// change and is dropped; the worker re-checks everything anyway.
    fn select(&self, id: &str) {
        let Some(row) = rows(&self.view).into_iter().find(|r| r.id() == id) else {
            log::info!("strata: dropping select of {id:?}, not a row now");
            return;
        };
        match row.target() {
            Target::Command(command) => {
                let _ = self.tx.send(command);
            }
            Target::Cancel => self.canceller.cancel(CancelReason::User),
        }
    }

    /// Whether the tray item has to stand in for the tile right now.
    pub fn wants_tray(&self, now: Instant) -> bool {
        match self.approval {
            Approval::Denied | Approval::Failed => true,
            Approval::Approved | Approval::Pending => false,
            Approval::Unknown => self
                .absent_since
                .is_some_and(|since| now - since >= ABSENT_GRACE),
        }
    }

    pub fn shutdown(&mut self) {
        if self.sent.take().is_some() {
            self.bus.remove();
        }
    }
}

// ---------------------------------------------------------------------------
// The frontend and its thread
// ---------------------------------------------------------------------------

// Same call as `State` itself: a handful of events per operation.
#[allow(clippy::large_enum_variant)]
enum Event {
    State(State),
    HasError(bool),
    RestartPending(bool),
    Owner(Option<String>),
    Signal(Option<String>, Signal),
    Shutdown(Sender<()>),
}

/// The worker's frontend when `--frontend strata`. Every call is a send to
/// the tile thread, so none of them blocks the worker -- except
/// [`Ui::shutdown`], which waits briefly so the tile is removed before the
/// process exits.
pub struct StrataUi {
    tx: Sender<Event>,
}

impl Ui for StrataUi {
    fn set_state(&self, state: State) {
        let _ = self.tx.send(Event::State(state));
    }

    fn progress(&self, progress: &Progress) {
        let _ = self
            .tx
            .send(Event::State(State::Building(progress.clone())));
    }

    fn set_has_error(&self, has_error: bool) {
        let _ = self.tx.send(Event::HasError(has_error));
    }

    fn set_restart_pending(&self, restart_pending: bool) {
        let _ = self.tx.send(Event::RestartPending(restart_pending));
    }

    fn shutdown(&self) {
        let (done, wait) = mpsc::channel();
        if self.tx.send(Event::Shutdown(done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(2));
        }
    }
}

/// Starts the tray item the tile falls back to.
pub type TrayFactory = Box<dyn FnMut() -> ksni::Handle<UpdateTray> + Send>;

pub fn spawn(
    tx: Sender<Command>,
    canceller: Canceller,
    view: View,
    tray: TrayFactory,
    control: control::Server,
    palette: palette::Server,
) -> StrataUi {
    let (events, rx) = mpsc::channel();
    let forward = events.clone();
    std::thread::Builder::new()
        .name("strata-tile".into())
        .spawn(move || run(rx, forward, tx, canceller, view, tray, (control, palette)))
        .expect("spawning the strata tile thread");
    StrataUi { tx: events }
}

/// How long one poll of the bus may block. Also the latency of a worker
/// event reaching Strata, and well under [`UPDATE_GAP`].
const POLL: Duration = Duration::from_millis(50);

/// The tray item, started and withdrawn as the tile's standing demands.
struct Fallback {
    factory: TrayFactory,
    handle: Option<ksni::Handle<UpdateTray>>,
}

impl Fallback {
    fn reconcile(&mut self, wanted: bool, view: &View) {
        match (wanted, &self.handle) {
            (true, None) => {
                log::info!("strata: no tile; showing the tray item instead");
                let handle = (self.factory)();
                handle.set_state(view.state.clone());
                handle.set_has_error(view.has_error);
                handle.set_restart_pending(view.restart_pending);
                self.handle = Some(handle);
            }
            (false, Some(handle)) => {
                log::info!("strata: the tile is back; withdrawing the tray item");
                Ui::shutdown(handle);
                self.handle = None;
            }
            _ => {}
        }
    }
}

fn run(
    rx: Receiver<Event>,
    events: Sender<Event>,
    tx: Sender<Command>,
    canceller: Canceller,
    view: View,
    factory: TrayFactory,
    // What else the connection owning the name serves.
    (control, mut palette): (control::Server, palette::Server),
) {
    let mut fallback = Fallback {
        factory,
        handle: None,
    };
    let (bus, owner, owns_name) = match DbusTiles::connect(events) {
        Ok(connected) => connected,
        Err(err) => {
            log::warn!("strata: no session bus ({err}); using the tray item");
            fallback.reconcile(true, &view);
            return tray_only(rx, view, fallback);
        }
    };
    // The control interface and the palette commands have to share this
    // connection: it is the one that owns the name, and a name belongs to one
    // connection.
    if owns_name {
        control.attach(&bus.conn);
        palette.attach(&bus.conn);
    }
    let mut controller = Controller::new(bus, view, tx, canceller, owner, Instant::now());
    loop {
        if let Err(err) = controller.bus.conn.process(POLL) {
            log::warn!("strata: reading the bus failed: {err}");
        }
        if owns_name {
            control.flush(&controller.bus.conn);
            palette.flush(&controller.bus.conn);
        }
        let now = Instant::now();
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::State(state) => {
                    controller.view.set_state(state.clone());
                    if let Some(tray) = &fallback.handle {
                        tray.set_state(state);
                    }
                }
                Event::HasError(has_error) => {
                    controller.view.has_error = has_error;
                    if let Some(tray) = &fallback.handle {
                        tray.set_has_error(has_error);
                    }
                }
                Event::RestartPending(restart_pending) => {
                    controller.view.restart_pending = restart_pending;
                    if let Some(tray) = &fallback.handle {
                        tray.set_restart_pending(restart_pending);
                    }
                }
                Event::Owner(owner) => controller.owner_changed(owner, now),
                Event::Signal(sender, signal) => controller.signal(sender.as_deref(), signal),
                Event::Shutdown(done) => {
                    controller.shutdown();
                    fallback.reconcile(false, &controller.view);
                    let _ = done.send(());
                    return;
                }
            }
        }
        controller.flush(now);
        fallback.reconcile(controller.wants_tray(now), &controller.view);
    }
}

/// No bus for the tile at all: the tray item is the frontend, for good.
fn tray_only(rx: Receiver<Event>, mut view: View, mut fallback: Fallback) {
    for event in rx {
        let Some(tray) = &fallback.handle else { return };
        match event {
            Event::State(state) => {
                view.set_state(state.clone());
                tray.set_state(state);
            }
            Event::HasError(has_error) => tray.set_has_error(has_error),
            Event::RestartPending(restart_pending) => tray.set_restart_pending(restart_pending),
            Event::Shutdown(done) => {
                fallback.reconcile(false, &view);
                let _ = done.send(());
                return;
            }
            Event::Owner(_) | Event::Signal(..) => {}
        }
    }
}

/// [`TileBus`] over a real session-bus connection.
struct DbusTiles {
    conn: dbus::blocking::Connection,
}

impl DbusTiles {
    /// Own [`APP_ID`], subscribe to the Strata name's owner and to its
    /// signals, then ask who owns it now -- in that order, so no change in
    /// between is missed.
    ///
    /// The third value is whether the name is ours, which is also whether
    /// this connection serves the control interface.
    fn connect(events: Sender<Event>) -> Result<(Self, Option<String>, bool), dbus::Error> {
        use dbus::arg::{RefArg, Variant};
        use dbus::blocking::stdintf::org_freedesktop_dbus::RequestNameReply;
        use dbus::channel::MatchingReceiver;
        use dbus::message::MatchRule;

        let conn = dbus::blocking::Connection::new_session()?;
        // Strata checks the app id against the names this connection owns.
        // Without it, Register fails with UnknownApp and the tray stands in.
        let owns_name = match conn.request_name(APP_ID, false, false, true) {
            Ok(reply @ (RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner)) => {
                log::debug!("strata: {APP_ID}: {reply:?}");
                true
            }
            Ok(reply) => {
                log::warn!(
                    "strata: {APP_ID} is taken ({reply:?}), another daemon is running; \
                     no control interface"
                );
                false
            }
            Err(err) => {
                log::warn!("strata: could not own {APP_ID}: {err}; no control interface");
                false
            }
        };

        conn.add_match_no_cb(&format!(
            "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
             member='NameOwnerChanged',arg0='{NAME}'"
        ))?;
        // Strict: any peer can unicast us a look-alike NameOwnerChanged, and
        // believing one would let it name itself Strata's owner. The bus
        // driver's own signals carry its well-known name as the sender.
        let tx = events.clone();
        conn.start_receive(
            MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged")
                .with_strict_sender("org.freedesktop.DBus"),
            Box::new(move |msg, _| {
                if let (Some(name), _, Some(new)) = msg.get3::<String, String, String>() {
                    if name == NAME {
                        return tx.send(Event::Owner(Some(new))).is_ok();
                    }
                }
                true
            }),
        );

        let tx = events.clone();
        conn.add_match(
            MatchRule::new_signal(INTERFACE, "Action").with_path(PATH),
            move |(tile, action, value): (String, String, Variant<Box<dyn RefArg>>),
                  _: &dbus::blocking::Connection,
                  msg: &dbus::Message| {
                let sender = msg.sender().map(|s| s.to_string());
                let value = value.0.as_str().map(str::to_owned);
                tx.send(Event::Signal(
                    sender,
                    Signal::Action {
                        tile,
                        action,
                        value,
                    },
                ))
                .is_ok()
            },
        )?;
        let tx = events;
        conn.add_match(
            MatchRule::new_signal(INTERFACE, "Approval").with_path(PATH),
            move |(tile, approval): (String, String),
                  _: &dbus::blocking::Connection,
                  msg: &dbus::Message| {
                let sender = msg.sender().map(|s| s.to_string());
                tx.send(Event::Signal(sender, Signal::Approval { tile, approval }))
                    .is_ok()
            },
        )?;

        let owner = conn
            .with_proxy(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                Duration::from_secs(5),
            )
            .method_call("org.freedesktop.DBus", "GetNameOwner", (NAME,))
            .map(|(owner,): (String,)| owner)
            .ok();
        Ok((Self { conn }, owner, owns_name))
    }

    fn call<R: dbus::arg::ReadAll, A: dbus::arg::AppendAll>(
        &self,
        member: &str,
        args: A,
    ) -> Result<R, String> {
        self.conn
            .with_proxy(NAME, PATH, Duration::from_secs(5))
            .method_call(INTERFACE, member, args)
            .map_err(|e| {
                let name = e.name().unwrap_or_default();
                let short = name.rsplit('.').next().unwrap_or(name);
                format!("{short}: {}", e.message().unwrap_or_default())
            })
    }
}

type PropMap = dbus::arg::PropMap;

fn put(map: &mut PropMap, key: &str, value: impl dbus::arg::RefArg + 'static) {
    map.insert(key.to_string(), dbus::arg::Variant(Box::new(value)));
}

/// `items` as `aa{sv}`. Every key we send is a string.
fn items(items: &[Item]) -> Vec<std::collections::HashMap<String, dbus::arg::Variant<String>>> {
    use dbus::arg::Variant;
    items
        .iter()
        .map(|i| {
            let mut row = std::collections::HashMap::new();
            row.insert("id".to_string(), Variant(i.id.to_string()));
            row.insert("label".to_string(), Variant(i.label.clone()));
            if !i.meta.is_empty() {
                row.insert("meta".to_string(), Variant(i.meta.clone()));
            }
            row
        })
        .collect()
}

/// `Register`'s dictionary: the fixed keys and the whole tile.
fn register_props(tile: &Tile) -> PropMap {
    let mut map = PropMap::new();
    put(&mut map, "kind", "menu".to_string());
    put(&mut map, "label", LABEL.to_string());
    put(&mut map, "items-title", ITEMS_TITLE.to_string());
    put(&mut map, "value", tile.value.clone());
    put(&mut map, "detail", tile.detail.clone());
    put(&mut map, "glyph-path", tile.glyph_path.clone());
    put(&mut map, "items", items(&tile.items));
    map
}

/// `Update`'s dictionary: only the keys that changed.
fn update_props(changes: &Changes) -> PropMap {
    let mut map = PropMap::new();
    if let Some(v) = &changes.value {
        put(&mut map, "value", v.clone());
    }
    if let Some(v) = &changes.detail {
        put(&mut map, "detail", v.clone());
    }
    if let Some(v) = &changes.glyph_path {
        put(&mut map, "glyph-path", v.clone());
    }
    if let Some(v) = &changes.items {
        put(&mut map, "items", items(v));
    }
    map
}

impl TileBus for DbusTiles {
    fn register(&mut self, tile: &Tile) -> Result<String, String> {
        self.call::<(String,), _>("Register", (APP_ID, TILE_ID, register_props(tile)))
            .map(|(approval,)| approval)
    }

    fn update(&mut self, changes: &Changes) -> Result<(), String> {
        self.call::<(), _>("Update", (TILE_ID, update_props(changes)))
    }

    fn remove(&mut self) {
        if let Err(err) = self.call::<(), _>("Remove", (TILE_ID,)) {
            log::debug!("strata: removing the tile: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixos_update_manager::{Counts, Summary};

    fn pending(built: bool) -> PendingUpdate {
        let counts = Counts {
            upgraded: 10,
            added: 1,
            removed: 1,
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
                derivations: 3,
                download_bytes: 412 * 1024 * 1024,
                ..Default::default()
            }),
            baseline: None,
            adopted: None,
            restart_needed: false,
        }
    }

    fn progress(paths_done: u64, drvs_done: u64) -> Progress {
        Progress {
            plan: BuildPlan {
                paths: 38,
                derivations: 3,
                ..Default::default()
            },
            paths_done,
            drvs_done,
            ..Default::default()
        }
    }

    fn view(state: State) -> View {
        let mut v = View::new(true, true);
        v.set_state(state);
        v
    }

    fn every_state() -> Vec<State> {
        vec![
            State::Idle,
            State::Checking,
            State::UpToDate {
                checked_at: "14:02".into(),
            },
            State::UpdatesAvailable(pending(false)),
            State::UpdatesAvailable(pending(true)),
            State::Building(progress(16, 1)),
            State::Building(progress(0, 0)),
            State::Building(progress(38, 3)),
            State::Applying,
            State::Error {
                message: "x".repeat(500),
            },
            State::Blocked {
                reason: "flake.lock has uncommitted changes in /f".into(),
            },
        ]
    }

    fn ids(v: &View) -> Vec<&'static str> {
        rows(v).into_iter().map(Row::id).collect()
    }

    #[test]
    fn each_state_reads_as_designed() {
        let cases = [
            (State::Idle, "Not checked yet", "Open to check for updates"),
            (
                State::UpToDate {
                    checked_at: "14:02".into(),
                },
                "Up to date",
                "Checked 14:02",
            ),
            (
                State::UpdatesAvailable(pending(false)),
                "12 packages",
                "38 paths (412.0 MiB) \u{00b7} 3 to build",
            ),
            (
                State::UpdatesAvailable(pending(true)),
                "12 packages",
                "Built \u{00b7} ready to apply",
            ),
            (
                State::Building(progress(16, 1)),
                "Building 41%",
                "16/38 paths \u{00b7} 1/3 built",
            ),
            (
                State::Blocked {
                    reason: "flake.lock has uncommitted changes in /f".into(),
                },
                "Apply blocked",
                "flake.lock has local changes",
            ),
            (
                State::Blocked {
                    reason: "The running system was not built from committed main".into(),
                },
                "Apply blocked",
                "Uncommitted changes may be live",
            ),
            (
                State::Error {
                    message: "\nnix build failed\nmore detail".into(),
                },
                "Failed",
                "nix build failed",
            ),
        ];
        for (state, value, detail) in cases {
            let tile = render(&view(state));
            assert_eq!((tile.value.as_str(), tile.detail.as_str()), (value, detail));
        }
    }

    #[test]
    fn checking_remembers_the_last_check() {
        let mut v = view(State::Checking);
        assert_eq!(render(&v).detail, "");
        v.set_state(State::UpToDate {
            checked_at: "09:15".into(),
        });
        v.set_state(State::Checking);
        assert_eq!(render(&v).detail, "Last checked 09:15");
        assert_eq!(render(&v).value, "Checking\u{2026}");
    }

    #[test]
    fn a_differing_baseline_and_a_failure_show_in_the_detail() {
        let mut p = pending(true);
        p.baseline = Some(crate::state::Baseline {
            system: "s".into(),
            home: "h".into(),
            differs: vec![nixos_update_manager::Scope::System],
        });
        let mut v = view(State::UpdatesAvailable(p));
        assert_eq!(
            render(&v).detail,
            "Built \u{00b7} ready to apply \u{00b7} other changes"
        );
        v.has_error = true;
        assert!(render(&v)
            .detail
            .starts_with("The last build or apply failed"));
    }

    #[test]
    fn a_kernel_change_reads_as_a_restart_and_defaults_to_the_next_boot() {
        let mut p = pending(true);
        p.restart_needed = true;
        let v = view(State::UpdatesAvailable(p));
        assert_eq!(render(&v).detail, "Built \u{00b7} needs a restart");
        assert_eq!(
            ids(&v),
            [
                "review",
                "apply-home-boot",
                "apply-full",
                "apply-home",
                "apply-system",
                "check"
            ]
        );
    }

    #[test]
    fn a_pending_restart_takes_the_value_of_a_settled_tile() {
        let mut v = view(State::UpToDate {
            checked_at: "14:02".into(),
        });
        v.restart_pending = true;
        let tile = render(&v);
        assert_eq!(
            (tile.value.as_str(), tile.detail.as_str()),
            ("Restart pending", "Up to date \u{00b7} checked 14:02")
        );
        v.set_state(State::Idle);
        assert_eq!(render(&v).value, "Restart pending");

        // A pending update's own text wins.
        v.set_state(State::UpdatesAvailable(pending(true)));
        assert_eq!(render(&v).value, "12 packages");
        assert_eq!(render(&v).detail, "Built \u{00b7} ready to apply");
    }

    #[test]
    fn every_state_stays_within_strata_limits() {
        for state in every_state() {
            for (has_error, restart) in [(false, false), (true, false), (false, true), (true, true)]
            {
                let mut v = view(state.clone());
                v.has_error = has_error;
                v.restart_pending = restart;
                if let State::UpdatesAvailable(p) = &mut v.state {
                    p.restart_needed = restart;
                }
                let tile = render(&v);
                assert!(tile.value.chars().count() <= VALUE_MAX, "{tile:?}");
                assert!(tile.detail.chars().count() <= DETAIL_MAX, "{tile:?}");
                assert!(tile.items.len() <= ITEMS_MAX);
                for item in &tile.items {
                    assert!(item.label.chars().count() <= ITEM_LABEL_MAX);
                    assert!(item.meta.chars().count() <= ITEM_META_MAX);
                    assert!(item
                        .id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
                }
            }
        }
        assert!(LABEL.chars().count() <= 24);
        assert!(ITEMS_TITLE.chars().count() <= 40);
        assert!(TILE_ID.len() <= 32);
    }

    #[test]
    fn a_long_error_is_cut_like_strata_cuts() {
        let tile = render(&view(State::Error {
            message: "x".repeat(500),
        }));
        assert_eq!(tile.detail.chars().count(), DETAIL_MAX);
        assert!(tile.detail.ends_with('\u{2026}'));
    }

    #[test]
    fn rows_follow_the_tray_precedence_with_check_last() {
        assert_eq!(ids(&view(State::Idle)), ["check"]);
        assert!(ids(&view(State::Checking)).is_empty());
        assert!(ids(&view(State::Applying)).is_empty());
        assert_eq!(ids(&view(State::Building(progress(1, 0)))), ["cancel"]);
        assert_eq!(
            ids(&view(State::UpdatesAvailable(pending(false)))),
            ["review", "build", "check"]
        );
        assert_eq!(
            ids(&view(State::UpdatesAvailable(pending(true)))),
            [
                "review",
                "apply-full",
                "apply-home-boot",
                "apply-home",
                "apply-system",
                "check"
            ]
        );

        // A recorded failure beats the pending update, and Blocked and
        // Building beat the failure.
        let mut failed = view(State::UpdatesAvailable(pending(true)));
        failed.has_error = true;
        assert_eq!(ids(&failed), ["report", "troubleshoot", "check"]);
        failed.set_state(State::Blocked { reason: "r".into() });
        assert_eq!(ids(&failed), ["check"]);
        failed.set_state(State::Building(progress(1, 0)));
        assert_eq!(ids(&failed), ["cancel"]);

        // What the daemon cannot offer is not a row.
        let mut bare = View::new(false, false);
        bare.set_state(State::UpdatesAvailable(pending(false)));
        assert_eq!(ids(&bare), ["build", "check"]);

        // No terminal drops the report row only: the Claude row starts a
        // hosted agent and does not need one.
        bare.has_error = true;
        assert_eq!(ids(&bare), ["troubleshoot", "check"]);
    }

    #[test]
    fn the_check_row_carries_the_last_check_time() {
        let tile = render(&view(State::UpToDate {
            checked_at: "14:02".into(),
        }));
        assert_eq!(tile.items.last().unwrap().meta, "14:02");
    }

    #[test]
    fn every_row_maps_to_the_trays_command() {
        use crate::troubleshoot::Action;
        let cases = [
            (Row::Check, Target::Command(Command::Check)),
            (Row::Build, Target::Command(Command::Build)),
            (Row::Review, Target::Command(Command::ReviewChanges)),
            (
                Row::Report,
                Target::Command(Command::Troubleshoot(Action::Report)),
            ),
            (
                Row::Troubleshoot,
                Target::Command(Command::Troubleshoot(Action::Claude)),
            ),
            (Row::Cancel, Target::Cancel),
        ];
        for (row, target) in cases {
            assert_eq!(row.target(), target);
        }
        for mode in APPLY_ORDER {
            assert_eq!(
                Row::Apply(mode).target(),
                Target::Command(Command::Apply(mode))
            );
        }
    }

    #[test]
    fn glyphs_are_small_path_data_and_differ_by_state() {
        let mut seen = std::collections::HashSet::new();
        let mut paths: Vec<String> = every_state().iter().map(glyph).collect();
        paths.extend((0..=100).map(building_glyph));
        for path in &paths {
            assert!(!path.is_empty());
            assert!(path.len() <= PATH_MAX, "{path}");
            assert!(
                path.bytes().all(|b| b.is_ascii_digit()
                    || b" \t\n,.-+eE".contains(&b)
                    || b"MmLlHhVvCcSsQqTtAaZz".contains(&b)),
                "{path}"
            );
            seen.insert(path.clone());
        }
        // Idle and up-to-date share a mark on purpose, like the PNGs.
        assert_eq!(
            glyph(&State::Idle),
            glyph(&State::UpToDate {
                checked_at: "".into()
            })
        );
        for (a, b) in [
            (State::Idle, State::Checking),
            (State::Checking, State::Applying),
            (State::UpdatesAvailable(pending(false)), State::Applying),
            (
                State::UpdatesAvailable(pending(false)),
                State::Blocked { reason: "".into() },
            ),
        ] {
            assert_ne!(glyph(&a), glyph(&b));
        }
    }

    #[test]
    fn the_building_bar_grows_with_the_fraction() {
        assert_eq!(building_glyph(0), ARROW_SOLID);
        assert_eq!(building_glyph(1), format!("{ARROW_SOLID}M4.5 20.5h0.15"));
        assert_eq!(building_glyph(42), format!("{ARROW_SOLID}M4.5 20.5h6.3"));
        assert_eq!(building_glyph(50), format!("{ARROW_SOLID}M4.5 20.5h7.5"));
        assert_eq!(building_glyph(60), format!("{ARROW_SOLID}M4.5 20.5h9"));
        assert_eq!(building_glyph(100), format!("{ARROW_SOLID}M4.5 20.5h15"));
        assert_eq!(building_glyph(100), building_glyph(255));
    }

    // -- the controller, against a fake bus --------------------------------

    #[derive(Default)]
    struct FakeBus {
        answer: Option<Result<String, String>>,
        registered: Vec<Tile>,
        updates: Vec<Changes>,
        removed: usize,
    }

    impl TileBus for FakeBus {
        fn register(&mut self, tile: &Tile) -> Result<String, String> {
            self.registered.push(tile.clone());
            self.answer
                .clone()
                .unwrap_or_else(|| Ok("approved".to_string()))
        }
        fn update(&mut self, changes: &Changes) -> Result<(), String> {
            self.updates.push(changes.clone());
            Ok(())
        }
        fn remove(&mut self) {
            self.removed += 1;
        }
    }

    const STRATA: &str = ":1.10";

    fn controller(
        owner: Option<&str>,
        now: Instant,
    ) -> (Controller<FakeBus>, Receiver<Command>, Canceller) {
        let (tx, rx) = mpsc::channel();
        let canceller = Canceller::default();
        let c = Controller::new(
            FakeBus::default(),
            View::new(true, true),
            tx,
            canceller.clone(),
            owner.map(str::to_string),
            now,
        );
        (c, rx, canceller)
    }

    fn select(id: &str) -> Signal {
        Signal::Action {
            tile: TILE_ID.into(),
            action: "select".into(),
            value: Some(id.into()),
        }
    }

    #[test]
    fn only_the_strata_owner_is_believed() {
        assert!(believe(Some(":1.10"), Some(":1.10")));
        assert!(!believe(Some(":1.11"), Some(":1.10")));
        assert!(!believe(None, Some(":1.10")));
        assert!(!believe(Some(":1.10"), None));

        let now = Instant::now();
        let (mut c, rx, _) = controller(Some(STRATA), now);
        c.signal(Some(":1.99"), select("check"));
        assert!(rx.try_recv().is_err());
        c.signal(
            Some(":1.99"),
            Signal::Approval {
                tile: TILE_ID.into(),
                approval: "denied".into(),
            },
        );
        assert_eq!(c.approval(), Approval::Approved);
        c.signal(Some(STRATA), select("check"));
        assert_eq!(rx.try_recv(), Ok(Command::Check));
    }

    #[test]
    fn a_select_reaches_the_worker_only_for_a_current_row() {
        let now = Instant::now();
        let (mut c, rx, canceller) = controller(Some(STRATA), now);
        c.view.set_state(State::UpdatesAvailable(pending(true)));
        c.signal(Some(STRATA), select("apply-home-boot"));
        assert_eq!(rx.try_recv(), Ok(Command::Apply(ApplyMode::HomeAndBoot)));
        // Raced a state change: Build is not a row of a built update.
        c.signal(Some(STRATA), select("build"));
        assert!(rx.try_recv().is_err());

        c.view.set_state(State::Building(progress(1, 0)));
        c.signal(Some(STRATA), select("cancel"));
        assert!(rx.try_recv().is_err());
        assert_eq!(canceller.reason(), Some(CancelReason::User));
    }

    #[test]
    fn a_new_strata_owner_gets_the_tile_again_with_the_current_state() {
        let now = Instant::now();
        let (mut c, _, _) = controller(Some(STRATA), now);
        assert_eq!(c.bus.registered.len(), 1);
        c.view.set_state(State::Applying);
        c.owner_changed(None, now);
        c.owner_changed(Some(":1.20".into()), now);
        assert_eq!(c.bus.registered.len(), 2);
        assert_eq!(c.bus.registered[1].value, "Applying\u{2026}");
        // Signals from the old strata-core are no longer believed.
        c.view.set_state(State::Idle);
        let (tx, rx) = mpsc::channel();
        c.tx = tx;
        c.signal(Some(STRATA), select("check"));
        assert!(rx.try_recv().is_err());
        c.signal(Some(":1.20"), select("check"));
        assert_eq!(rx.try_recv(), Ok(Command::Check));
    }

    #[test]
    fn updates_send_only_what_changed_and_at_most_ten_a_second() {
        let start = Instant::now();
        let (mut c, _, _) = controller(Some(STRATA), start);
        c.flush(start + UPDATE_GAP);
        assert!(c.bus.updates.is_empty(), "nothing changed");

        c.view.set_state(State::Checking);
        c.flush(start + Duration::from_millis(10));
        assert!(c.bus.updates.is_empty(), "held back by the gap");
        c.view.set_state(State::UpToDate {
            checked_at: "14:02".into(),
        });
        c.flush(start + UPDATE_GAP);
        assert_eq!(c.bus.updates.len(), 1, "coalesced into one");
        let sent = &c.bus.updates[0];
        assert_eq!(sent.value.as_deref(), Some("Up to date"));
        assert_eq!(sent.glyph_path, None, "idle and up-to-date share a glyph");
        assert!(sent.items.is_some(), "the check row gained its time");
    }

    #[test]
    fn the_tray_stands_in_when_the_tile_is_denied_or_strata_is_absent() {
        let start = Instant::now();

        let (c, _, _) = controller(None, start);
        assert!(!c.wants_tray(start + Duration::from_secs(1)));
        assert!(c.wants_tray(start + ABSENT_GRACE));

        let (mut c, _, _) = controller(Some(STRATA), start);
        assert!(!c.wants_tray(start + ABSENT_GRACE * 2));
        // strata-core restarting: no tray flash inside the grace period.
        c.owner_changed(None, start);
        assert!(!c.wants_tray(start + Duration::from_secs(2)));
        assert!(c.wants_tray(start + ABSENT_GRACE));
        c.owner_changed(Some(STRATA.into()), start + ABSENT_GRACE);
        assert!(!c.wants_tray(start + ABSENT_GRACE));

        // Denied by the user, later allowed again: the tile takes over.
        c.signal(
            Some(STRATA),
            Signal::Approval {
                tile: TILE_ID.into(),
                approval: "denied".into(),
            },
        );
        assert!(c.wants_tray(start));
        c.signal(
            Some(STRATA),
            Signal::Approval {
                tile: TILE_ID.into(),
                approval: "approved".into(),
            },
        );
        assert!(!c.wants_tray(start));

        // A pending tile is being asked about in the overlay: no tray.
        let (tx, _rx) = mpsc::channel();
        let bus = FakeBus {
            answer: Some(Ok("pending".into())),
            ..Default::default()
        };
        let c = Controller::new(
            bus,
            View::new(true, true),
            tx,
            Canceller::default(),
            Some(STRATA.into()),
            start,
        );
        assert!(!c.wants_tray(start + ABSENT_GRACE));

        // Register refused (the name is not ours, say): the tray, at once.
        let (tx, _rx) = mpsc::channel();
        let bus = FakeBus {
            answer: Some(Err("UnknownApp: no".into())),
            ..Default::default()
        };
        let c = Controller::new(
            bus,
            View::new(true, true),
            tx,
            Canceller::default(),
            Some(STRATA.into()),
            start,
        );
        assert!(c.wants_tray(start));
    }

    #[test]
    fn a_denied_tile_is_not_updated_and_shutdown_removes_a_registered_one() {
        let start = Instant::now();
        let (mut c, _, _) = controller(Some(STRATA), start);
        c.signal(
            Some(STRATA),
            Signal::Approval {
                tile: TILE_ID.into(),
                approval: "denied".into(),
            },
        );
        c.view.set_state(State::Checking);
        c.flush(start + UPDATE_GAP);
        assert!(c.bus.updates.is_empty());
        c.shutdown();
        c.shutdown();
        assert_eq!(c.bus.removed, 1);

        let (mut c, _, _) = controller(None, start);
        c.shutdown();
        assert_eq!(c.bus.removed, 0, "never registered, nothing to remove");
    }

    /// The wire types Strata checks: a known key with the wrong type fails
    /// the whole call. Built as a message, so no bus is needed.
    #[test]
    fn the_dictionaries_have_the_types_strata_expects() {
        use dbus::arg::RefArg;
        let tile = render(&view(State::UpdatesAvailable(pending(true))));
        let msg = dbus::Message::new_method_call(NAME, PATH, INTERFACE, "Register")
            .unwrap()
            .append3(APP_ID, TILE_ID, register_props(&tile));
        let (_, _, props): (String, String, PropMap) = msg.read3().unwrap();
        for key in [
            "kind",
            "label",
            "items-title",
            "value",
            "detail",
            "glyph-path",
        ] {
            assert_eq!(&*props[key].0.signature(), "s", "{key}");
        }
        assert_eq!(props["kind"].0.as_str(), Some("menu"));
        assert_eq!(&*props["items"].0.signature(), "aa{sv}");
        let rows: Vec<_> = props["items"].0.as_iter().unwrap().collect();
        assert_eq!(rows.len(), tile.items.len());

        let changes = Changes {
            value: Some("Up to date".into()),
            items: Some(vec![]),
            ..Default::default()
        };
        let msg = dbus::Message::new_method_call(NAME, PATH, INTERFACE, "Update")
            .unwrap()
            .append2(TILE_ID, update_props(&changes));
        let (_, props): (String, PropMap) = msg.read2().unwrap();
        let mut keys: Vec<_> = props.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["items", "value"]);
        assert_eq!(&*props["items"].0.signature(), "aa{sv}");
    }
}
