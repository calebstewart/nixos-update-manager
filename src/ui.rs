//! What the worker pushes to a frontend.
//!
//! The worker never talks to the tray directly: it holds a `Box<dyn Ui>`, and
//! the daemon ships two implementations, chosen by `--frontend`: `tray.rs`'s
//! `ksni::Handle<UpdateTray>`, and `strata.rs`'s `StrataUi`, an overlay tile
//! that brings the tray item up itself when the tile cannot be shown. Beside
//! whichever it is, [`Fanout`] feeds `control.rs`'s `ControlUi`, the control
//! interface's properties on the bus. The seam also lets the state machine run without a desktop -- the tests drive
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

/// Several frontends at once: the active one, and the control interface
/// beside it (`control.rs`). Every call is forwarded to each, in order, so
/// the worker still holds one `Box<dyn Ui>` and knows nothing of either.
pub struct Fanout(pub Vec<Box<dyn Ui>>);

impl Ui for Fanout {
    fn set_state(&self, state: State) {
        for ui in &self.0 {
            ui.set_state(state.clone());
        }
    }

    fn progress(&self, progress: &Progress) {
        for ui in &self.0 {
            ui.progress(progress);
        }
    }

    fn set_has_error(&self, has_error: bool) {
        for ui in &self.0 {
            ui.set_has_error(has_error);
        }
    }

    fn set_restart_pending(&self, restart_pending: bool) {
        for ui in &self.0 {
            ui.set_restart_pending(restart_pending);
        }
    }

    fn shutdown(&self) {
        for ui in &self.0 {
            ui.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Record(Rc<RefCell<Vec<String>>>, &'static str);

    impl Ui for Record {
        fn set_state(&self, state: State) {
            self.0
                .borrow_mut()
                .push(format!("{} state {state:?}", self.1));
        }
        fn progress(&self, progress: &Progress) {
            let p = progress.percent();
            self.0.borrow_mut().push(format!("{} progress {p}", self.1));
        }
        fn set_has_error(&self, has_error: bool) {
            self.0
                .borrow_mut()
                .push(format!("{} error {has_error}", self.1));
        }
        fn set_restart_pending(&self, restart_pending: bool) {
            let r = restart_pending;
            self.0.borrow_mut().push(format!("{} restart {r}", self.1));
        }
        fn shutdown(&self) {
            self.0.borrow_mut().push(format!("{} shutdown", self.1));
        }
    }

    /// Nothing the worker says may reach one frontend and not the other.
    #[test]
    fn fanout_forwards_every_call_to_each_in_order() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let ui = Fanout(vec![
            Box::new(Record(log.clone(), "a")),
            Box::new(Record(log.clone(), "b")),
        ]);
        ui.set_state(State::Checking);
        ui.progress(&Progress::default());
        ui.set_has_error(true);
        ui.set_restart_pending(true);
        ui.shutdown();
        assert_eq!(
            *log.borrow(),
            [
                "a state Checking",
                "b state Checking",
                "a progress 100",
                "b progress 100",
                "a error true",
                "b error true",
                "a restart true",
                "b restart true",
                "a shutdown",
                "b shutdown",
            ]
        );
    }
}
