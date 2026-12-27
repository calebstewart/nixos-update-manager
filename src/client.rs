//! The CLI over the control interface (#16): `status`, `check` and `build`.
//!
//! These are clients of the running daemon on the session bus, not a second
//! daemon: with no subcommand the binary is the daemon, exactly as before. The
//! exit codes are a stable, documented contract (docs/content/control.md), so
//! a script or a desktop action can act on them.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use dbus::arg::PropMap;
use dbus::blocking::Connection;
use dbus::message::MatchRule;
use serde::Serialize;

use crate::control::{self, busy, Properties, BUS_NAME, INTERFACE, PATH};

/// Up to date, nothing pending; or the request was queued, or done.
pub const EXIT_OK: i32 = 0;
/// The check failed, the build failed or did not finish, a failure is
/// recorded, or an apply is blocked by local changes.
pub const EXIT_FAILED: i32 = 2;
/// Nothing owns the daemon's bus name, or there is no session bus.
pub const EXIT_NOT_RUNNING: i32 = 3;
/// The daemon refused the request: it is busy, or there is nothing to build.
/// `status` returns it while a check, build or apply is running.
pub const EXIT_REFUSED: i32 = 4;
/// An update is available.
pub const EXIT_UPDATE_AVAILABLE: i32 = 10;

const EXIT_CODES: &str = "Exit codes: 0 up to date (or done), 10 an update is available, \
2 failed or blocked, 3 the daemon is not running, 4 busy or refused.";

#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Print the running daemon's state
    #[command(after_help = EXIT_CODES)]
    Status {
        /// Print the properties as one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Ask the running daemon to check for updates, as the tray's entry does
    #[command(after_help = EXIT_CODES)]
    Check {
        /// Wait for the check to end and exit with its outcome
        #[arg(long)]
        wait: bool,
    },
    /// Ask the running daemon to download and build the pending update
    #[command(after_help = EXIT_CODES)]
    Build {
        /// Wait for the build to end; exits 0 once the update is built
        #[arg(long)]
        wait: bool,
    },
}

/// `status --json`. The property names in snake_case; `progress` is null
/// when not building. Pinned by a test: scripts parse it.
#[derive(Serialize)]
struct Json<'a> {
    state: &'a str,
    summary: &'a str,
    built: bool,
    progress: Option<f64>,
    restart_pending: bool,
    has_error: bool,
}

pub fn json(p: &Properties) -> String {
    serde_json::to_string(&Json {
        state: &p.state,
        summary: &p.summary,
        built: p.built,
        progress: (p.state == "building").then_some(p.progress),
        restart_pending: p.restart_pending,
        has_error: p.has_error,
    })
    .expect("plain data serializes")
}

/// The human line: the summary, said to be an update when it is one.
pub fn human(p: &Properties) -> String {
    if p.state == "updates-available" {
        format!("Updates available: {}", p.summary)
    } else {
        p.summary.clone()
    }
}

/// The exit code for a state, as `status` and `check --wait` report it.
pub fn status_code(p: &Properties) -> i32 {
    if busy(&p.state) {
        EXIT_REFUSED
    } else if p.has_error || matches!(p.state.as_str(), "error" | "blocked") {
        EXIT_FAILED
    } else if p.state == "updates-available" {
        EXIT_UPDATE_AVAILABLE
    } else {
        EXIT_OK
    }
}

/// The exit code `build --wait` ends with: done only when the update is built.
pub fn build_code(p: &Properties) -> i32 {
    if !p.has_error && p.state == "updates-available" && p.built {
        EXIT_OK
    } else {
        EXIT_FAILED
    }
}

/// The exit code for an error a method call or a read came back with.
pub fn error_code(name: Option<&str>) -> i32 {
    match name {
        Some(control::ERROR_BUSY | control::ERROR_NOTHING_TO_BUILD) => EXIT_REFUSED,
        Some(
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner",
        ) => EXIT_NOT_RUNNING,
        _ => EXIT_FAILED,
    }
}

/// How long the daemon has to take a queued request up before `--wait` gives
/// up on it: the worker drops a command that raced a state change.
const START_GRACE: Duration = Duration::from_secs(60);

const TIMEOUT: Duration = Duration::from_secs(25);

const NOT_RUNNING: &str = "nixos-update-manager is not running";

pub fn run(request: Request) -> i32 {
    match Client::connect() {
        Ok(client) => client.run(request),
        Err(code) => code,
    }
}

enum Event {
    Changed(PropMap),
    Gone,
}

struct Client {
    conn: Connection,
}

impl Client {
    fn connect() -> Result<Self, i32> {
        let conn = Connection::new_session().map_err(|err| {
            eprintln!("{NOT_RUNNING}: no session bus ({err})");
            EXIT_NOT_RUNNING
        })?;
        let (owned,): (bool,) = conn
            .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", TIMEOUT)
            .method_call("org.freedesktop.DBus", "NameHasOwner", (BUS_NAME,))
            .map_err(|err| {
                eprintln!("asking the bus for {BUS_NAME} failed: {err}");
                EXIT_FAILED
            })?;
        if !owned {
            eprintln!("{NOT_RUNNING}");
            return Err(EXIT_NOT_RUNNING);
        }
        Ok(Self { conn })
    }

    fn run(&self, request: Request) -> i32 {
        match request {
            Request::Status { json: as_json } => match self.properties() {
                Ok(p) => {
                    if as_json {
                        println!("{}", json(&p));
                    } else {
                        self.print(&p);
                    }
                    status_code(&p)
                }
                Err(code) => code,
            },
            Request::Check { wait } => self.call("Check", wait, status_code),
            Request::Build { wait } => self.call("Build", wait, build_code),
        }
    }

    fn print(&self, p: &Properties) {
        println!("{}", human(p));
        if p.has_error && p.state != "error" {
            eprintln!("The last operation failed; the daemon holds a failure report.");
        }
    }

    fn properties(&self) -> Result<Properties, i32> {
        let (map,): (PropMap,) = self
            .conn
            .with_proxy(BUS_NAME, PATH, TIMEOUT)
            .method_call("org.freedesktop.DBus.Properties", "GetAll", (INTERFACE,))
            .map_err(|err| {
                let code = error_code(err.name());
                if code == EXIT_NOT_RUNNING {
                    eprintln!("{NOT_RUNNING}");
                } else {
                    eprintln!("reading the daemon's state failed: {err}");
                }
                code
            })?;
        Properties::from_map(&map).ok_or_else(|| {
            eprintln!(
                "the running daemon does not serve {INTERFACE}; it may predate it, \
                 so restart it"
            );
            EXIT_FAILED
        })
    }

    /// Call `member`; with `wait`, follow the properties until what it
    /// started has ended, and exit with `outcome` of the state it ended in.
    fn call(&self, member: &str, wait: bool, outcome: fn(&Properties) -> i32) -> i32 {
        // Subscribed before the call, so nothing it starts is missed.
        let events = match wait.then(|| self.subscribe()).transpose() {
            Ok(events) => events,
            Err(err) => {
                eprintln!("subscribing to the daemon's changes failed: {err}");
                return EXIT_FAILED;
            }
        };
        let mut props = match self.properties() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let called: Result<(), _> =
            self.conn
                .with_proxy(BUS_NAME, PATH, TIMEOUT)
                .method_call(INTERFACE, member, ());
        if let Err(err) = called {
            let code = error_code(err.name());
            eprintln!(
                "{member} refused: {}",
                err.message().unwrap_or_else(|| err.name().unwrap_or("?"))
            );
            return code;
        }
        let Some(events) = events else {
            println!("{member} requested.");
            return EXIT_OK;
        };

        let asked = Instant::now();
        let mut started = false;
        let mut shown = String::new();
        loop {
            if let Err(err) = self.conn.process(Duration::from_millis(500)) {
                eprintln!("reading the bus failed: {err}");
                return EXIT_FAILED;
            }
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::Gone => {
                        eprintln!("nixos-update-manager exited");
                        return EXIT_NOT_RUNNING;
                    }
                    Event::Changed(map) => props.apply(&map),
                }
                if busy(&props.state) {
                    started = true;
                }
                let line = human(&props);
                if started && line != shown {
                    println!("{line}");
                    shown = line;
                }
                if started && !busy(&props.state) {
                    if props.has_error && props.state != "error" {
                        eprintln!("The last operation failed; the daemon holds a failure report.");
                    }
                    return outcome(&props);
                }
            }
            if !started && asked.elapsed() > START_GRACE {
                eprintln!("the daemon did not start the {}", member.to_lowercase());
                return EXIT_FAILED;
            }
        }
    }

    fn subscribe(&self) -> Result<mpsc::Receiver<Event>, dbus::Error> {
        let (tx, rx) = mpsc::channel();
        let changed = tx.clone();
        self.conn.add_match(
            MatchRule::new_signal("org.freedesktop.DBus.Properties", "PropertiesChanged")
                .with_sender(BUS_NAME)
                .with_path(PATH),
            move |(interface, map): (String, PropMap), _: &Connection, _: &dbus::Message| {
                if interface == INTERFACE {
                    let _ = changed.send(Event::Changed(map));
                }
                true
            },
        )?;
        self.conn.add_match(
            MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged")
                .with_strict_sender("org.freedesktop.DBus"),
            move |(name, _, new): (String, String, String), _: &Connection, _: &dbus::Message| {
                if name == BUS_NAME && new.is_empty() {
                    let _ = tx.send(Event::Gone);
                }
                true
            },
        )?;
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(state: &str) -> Properties {
        Properties {
            state: state.to_string(),
            summary: "s".to_string(),
            built: false,
            progress: -1.0,
            restart_pending: false,
            has_error: false,
        }
    }

    /// The spelling scripts parse: pinned like lib.rs's wire types.
    #[test]
    fn the_json_spelling_is_pinned() {
        let mut p = props("updates-available");
        p.summary = "12 updated, 0 new, 0 removed \u{00b7} not built".to_string();
        assert_eq!(
            json(&p),
            r#"{"state":"updates-available","summary":"12 updated, 0 new, 0 removed · not built","built":false,"progress":null,"restart_pending":false,"has_error":false}"#
        );
        let mut p = props("building");
        p.progress = 0.5;
        p.has_error = true;
        p.restart_pending = true;
        assert_eq!(
            json(&p),
            r#"{"state":"building","summary":"s","built":false,"progress":0.5,"restart_pending":true,"has_error":true}"#
        );
    }

    #[test]
    fn the_exit_codes_are_stable() {
        assert_eq!(
            (
                EXIT_OK,
                EXIT_FAILED,
                EXIT_NOT_RUNNING,
                EXIT_REFUSED,
                EXIT_UPDATE_AVAILABLE
            ),
            (0, 2, 3, 4, 10)
        );
        assert_eq!(status_code(&props("idle")), 0);
        assert_eq!(status_code(&props("up-to-date")), 0);
        assert_eq!(status_code(&props("updates-available")), 10);
        assert_eq!(status_code(&props("error")), 2);
        assert_eq!(status_code(&props("blocked")), 2);
        for state in ["checking", "building", "applying"] {
            assert_eq!(status_code(&props(state)), 4, "{state}");
        }
        // A failed build or apply leaves the update pending, behind the
        // failure: the failure is what the code reports.
        let mut failed = props("updates-available");
        failed.has_error = true;
        assert_eq!(status_code(&failed), 2);
    }

    #[test]
    fn a_build_is_done_only_once_built() {
        let mut p = props("updates-available");
        assert_eq!(build_code(&p), 2, "cancelled: still unbuilt");
        p.built = true;
        assert_eq!(build_code(&p), 0);
        p.has_error = true;
        assert_eq!(build_code(&p), 2);
        assert_eq!(build_code(&props("idle")), 2, "the update went stale");
    }

    #[test]
    fn refusals_and_a_missing_daemon_have_their_own_codes() {
        assert_eq!(error_code(Some(control::ERROR_BUSY)), 4);
        assert_eq!(error_code(Some(control::ERROR_NOTHING_TO_BUILD)), 4);
        assert_eq!(
            error_code(Some("org.freedesktop.DBus.Error.ServiceUnknown")),
            3
        );
        assert_eq!(
            error_code(Some("org.freedesktop.DBus.Error.UnknownMethod")),
            2
        );
        assert_eq!(error_code(None), 2);
    }

    #[test]
    fn the_human_line_is_the_summary() {
        let mut p = props("updates-available");
        p.summary = "12 updated, 0 new, 0 removed".to_string();
        assert_eq!(human(&p), "Updates available: 12 updated, 0 new, 0 removed");
        let mut p = props("up-to-date");
        p.summary = "Up to date (checked 14:02)".to_string();
        assert_eq!(human(&p), "Up to date (checked 14:02)");
    }

    /// With no subcommand the binary is the daemon, and `--flake` is
    /// required for it alone.
    #[test]
    fn subcommands_need_no_flake() {
        use clap::Parser;
        let _guard = crate::test_support::env_lock();
        let parse = |argv: &[&str]| crate::config::Args::try_parse_from(argv);
        assert!(parse(&["nixos-update-manager"]).is_err());
        let args = parse(&["nixos-update-manager", "status", "--json"]).unwrap();
        assert_eq!(args.request, Some(Request::Status { json: true }));
        let args = parse(&["nixos-update-manager", "check", "--wait"]).unwrap();
        assert_eq!(args.request, Some(Request::Check { wait: true }));
        let args = parse(&["nixos-update-manager", "build"]).unwrap();
        assert_eq!(args.request, Some(Request::Build { wait: false }));
        let args = parse(&["nixos-update-manager", "--flake", "/x"]).unwrap();
        assert_eq!(args.request, None);
    }
}
