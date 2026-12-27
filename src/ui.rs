//! What the worker pushes to a frontend.
//!
//! The worker never talks to the tray directly: it holds a `Box<dyn Ui>`, and
//! the daemon ships two implementations, chosen by `--frontend`: `tray.rs`'s
//! `ksni::Handle<UpdateTray>`, and `strata.rs`'s `StrataUi`, an overlay tile
//! that brings the tray item up itself when the tile cannot be shown. The
//! seam also lets the state machine run without a desktop -- the tests drive
//! `Worker` against a recording fake.
//!
//! Every method is fire-and-forget and must not block: the worker calls these
//! from the middle of a build, between reads of nix's log pipe. Throttling is
//! the worker's job (see `Reporter` in `updater/mod.rs`), not the frontend's.

use crate::state::{Progress, State};

pub trait Ui {
    /// The worker's state changed. Called on every transition, including
    /// the first `State::Building` of a build.
    fn set_state(&self, state: State);

    /// The running build moved on. Already throttled by the worker to a
    /// whole-percent change, at most once a second, plus the boundaries.
    /// Does not change the worker's own state, which stays `Building`.
    fn progress(&self, progress: &Progress);

    /// Whether the worker holds a failure report. The report itself stays
    /// with the worker; a frontend only needs to know one exists.
    fn set_has_error(&self, has_error: bool);

    /// Whether the system profile boots a different kernel than the one
    /// running (#14): an applied update waits on a restart. A property beside
    /// the state rather than a state of its own, since it can hold alongside
    /// any of them; a frontend shows it on `UpToDate` and `Idle`, and lets a
    /// pending update's own text win otherwise. Called only on a change.
    fn set_restart_pending(&self, restart_pending: bool);

    /// The daemon is quitting. Called last, after every notification the
    /// worker owned has been taken down.
    fn shutdown(&self);
}
