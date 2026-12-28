//! The control interface (#16): the daemon's state and two of its actions on
//! the session bus, for scripts, desktop actions and the VM test.
//!
//! `art.calebstew.NixOSUpdateManager1` at [`PATH`], served under the bus name
//! the Strata frontend already owns, [`BUS_NAME`] -- on both frontends. A name
//! belongs to one connection, and Strata checks that the connection
//! registering a tile owns its app id, so on the Strata frontend the interface
//! is served from the tile's own connection (`strata.rs`); on the tray it gets
//! a connection of its own ([`spawn`]). A second daemon that cannot have the
//! name runs without the interface.
//!
//! - **Methods**: `Check()` and `Build()`, which queue the same [`Command`]s
//!   the tray sends and return at once. Never Apply: that is the one action
//!   that changes the running system and asks for a password, so it stays
//!   behind a deliberate click. Like the tray, the interface carries no
//!   authority; the worker re-checks every command.
//! - **Properties**: what the worker last said, as [`Properties`], with
//!   `PropertiesChanged` for every one but `Version`.
//!
//! The worker needs nothing new: [`ControlUi`] is one more [`Ui`], fanned out
//! beside the active frontend. It records each change in order and the bus
//! thread emits one signal per change, so a client waiting for a check to end
//! sees `checking` even when the next change follows within the same poll.

use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::channel::{MatchingReceiver, Sender as _};
use dbus::message::{MatchRule, MessageType};
use dbus::Message;

use crate::state::{Progress, State};
use crate::ui::Ui;
use crate::Command;

/// The daemon's well-known name; the same name the Strata tile's app id is.
pub const BUS_NAME: &str = crate::strata::APP_ID;
pub const PATH: &str = "/art/calebstew/NixOSUpdateManager";
pub const INTERFACE: &str = "art.calebstew.NixOSUpdateManager1";
/// `Version`. Adding a state or a property is allowed without a bump;
/// renaming or removing one is not.
pub const VERSION: u32 = 1;

pub const ERROR_BUSY: &str = "art.calebstew.NixOSUpdateManager1.Error.Busy";
pub const ERROR_NOTHING_TO_BUILD: &str = "art.calebstew.NixOSUpdateManager1.Error.NothingToBuild";

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

/// How long one poll of the bus may block: the latency of a change reaching
/// the bus. Matches the Strata thread's.
const POLL: Duration = Duration::from_millis(50);

/// `State`'s fixed vocabulary, the same eight as the icons.
#[cfg(test)]
pub const STATES: [&str; 8] = [
    "idle",
    "checking",
    "up-to-date",
    "updates-available",
    "building",
    "applying",
    "error",
    "blocked",
];

pub fn state_name(state: &State) -> &'static str {
    match state {
        State::Idle => "idle",
        State::Checking => "checking",
        State::UpToDate { .. } => "up-to-date",
        State::UpdatesAvailable(_) => "updates-available",
        State::Building(_) => "building",
        State::Applying => "applying",
        State::Error { .. } => "error",
        State::Blocked { .. } => "blocked",
    }
}

/// The states in which the worker is running something, so a command would
/// only sit in the queue -- the rule that greys the tray's entries.
pub fn busy(state: &str) -> bool {
    matches!(state, "checking" | "building" | "applying")
}

/// The interface's properties, `Version` aside. The daemon derives them from
/// what the worker said; the CLI reads them back off the bus.
#[derive(Debug, Clone, PartialEq)]
pub struct Properties {
    pub state: String,
    /// The tray's status line, verbatim. For people, not for parsing.
    pub summary: String,
    pub built: bool,
    /// The build's fraction, 0-1; -1 when not building.
    pub progress: f64,
    pub restart_pending: bool,
    pub has_error: bool,
}

/// Property names, in the order introspection lists them. `Version` is last
/// and is the one that never changes.
const NAMES: [&str; 7] = [
    "State",
    "Summary",
    "Built",
    "Progress",
    "RestartPending",
    "HasError",
    "Version",
];

impl Properties {
    pub fn of(state: &State, has_error: bool, restart_pending: bool) -> Self {
        Self {
            state: state_name(state).to_string(),
            summary: crate::tray::status_line(state, restart_pending),
            built: matches!(state, State::UpdatesAvailable(p) if p.built()),
            progress: match state {
                State::Building(progress) => f64::from(progress.fraction()),
                _ => -1.0,
            },
            restart_pending,
            has_error,
        }
    }

    /// The names of the properties that differ between `self` and `new`.
    pub fn changed(&self, new: &Properties) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.state != new.state {
            names.push("State");
        }
        if self.summary != new.summary {
            names.push("Summary");
        }
        if self.built != new.built {
            names.push("Built");
        }
        if self.progress != new.progress {
            names.push("Progress");
        }
        if self.restart_pending != new.restart_pending {
            names.push("RestartPending");
        }
        if self.has_error != new.has_error {
            names.push("HasError");
        }
        names
    }

    fn value(&self, name: &str) -> Option<Box<dyn RefArg>> {
        Some(match name {
            "State" => Box::new(self.state.clone()),
            "Summary" => Box::new(self.summary.clone()),
            "Built" => Box::new(self.built),
            "Progress" => Box::new(self.progress),
            "RestartPending" => Box::new(self.restart_pending),
            "HasError" => Box::new(self.has_error),
            "Version" => Box::new(VERSION),
            _ => return None,
        })
    }

    /// The named properties as `a{sv}`; unknown names are skipped.
    pub fn to_map(&self, names: &[&str]) -> PropMap {
        names
            .iter()
            .filter_map(|name| Some((name.to_string(), Variant(self.value(name)?))))
            .collect()
    }

    /// `GetAll`'s answer, read back. None when a property is missing or has
    /// the wrong type -- not this interface, or not this version of it.
    pub fn from_map(map: &PropMap) -> Option<Self> {
        let mut props = Self {
            state: String::new(),
            summary: String::new(),
            built: false,
            progress: -1.0,
            restart_pending: false,
            has_error: false,
        };
        props.state = dbus::arg::prop_cast::<String>(map, "State")?.clone();
        props.summary = dbus::arg::prop_cast::<String>(map, "Summary")?.clone();
        props.built = *dbus::arg::prop_cast::<bool>(map, "Built")?;
        props.progress = *dbus::arg::prop_cast::<f64>(map, "Progress")?;
        props.restart_pending = *dbus::arg::prop_cast::<bool>(map, "RestartPending")?;
        props.has_error = *dbus::arg::prop_cast::<bool>(map, "HasError")?;
        Some(props)
    }

    /// Fold in a `PropertiesChanged`; what it does not carry is kept.
    pub fn apply(&mut self, map: &PropMap) {
        if let Some(v) = dbus::arg::prop_cast::<String>(map, "State") {
            self.state = v.clone();
        }
        if let Some(v) = dbus::arg::prop_cast::<String>(map, "Summary") {
            self.summary = v.clone();
        }
        if let Some(v) = dbus::arg::prop_cast::<bool>(map, "Built") {
            self.built = *v;
        }
        if let Some(v) = dbus::arg::prop_cast::<f64>(map, "Progress") {
            self.progress = *v;
        }
        if let Some(v) = dbus::arg::prop_cast::<bool>(map, "RestartPending") {
            self.restart_pending = *v;
        }
        if let Some(v) = dbus::arg::prop_cast::<bool>(map, "HasError") {
            self.has_error = *v;
        }
    }
}

/// Why a method was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Busy,
    NothingToBuild,
}

impl Refusal {
    pub fn error_name(self) -> &'static str {
        match self {
            Refusal::Busy => ERROR_BUSY,
            Refusal::NothingToBuild => ERROR_NOTHING_TO_BUILD,
        }
    }

    fn message(self, state: &str) -> String {
        match self {
            Refusal::Busy => format!("the daemon is busy ({state})"),
            Refusal::NothingToBuild => "no unbuilt update is pending".to_string(),
        }
    }
}

/// What a method call asks the worker to do, judged against the current
/// properties. None for a member the interface does not have.
///
/// `Check` is a manual check, exactly the tray's: it notifies and resets the
/// scheduler. `Build` is refused unless an unbuilt update is pending; the
/// worker re-checks both anyway, so a race only costs a dropped command.
pub fn request(member: &str, props: &Properties) -> Option<Result<Command, Refusal>> {
    let command = match member {
        "Check" => Command::Check,
        "Build" => Command::Build,
        _ => return None,
    };
    Some(if busy(&props.state) {
        Err(Refusal::Busy)
    } else if command == Command::Build && !(props.state == "updates-available" && !props.built) {
        Err(Refusal::NothingToBuild)
    } else {
        Ok(command)
    })
}

const INTROSPECTION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="art.calebstew.NixOSUpdateManager1">
    <method name="Check"/>
    <method name="Build"/>
    <property name="State" type="s" access="read"/>
    <property name="Summary" type="s" access="read"/>
    <property name="Built" type="b" access="read"/>
    <property name="Progress" type="d" access="read"/>
    <property name="RestartPending" type="b" access="read"/>
    <property name="HasError" type="b" access="read"/>
    <property name="Version" type="u" access="read">
      <annotation name="org.freedesktop.DBus.Property.EmitsChangedSignal" value="const"/>
    </property>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="property_name" type="s" direction="in"/>
      <arg name="value" type="v" direction="out"/>
    </method>
    <method name="GetAll">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="props" type="a{sv}" direction="out"/>
    </method>
    <method name="Set">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="property_name" type="s" direction="in"/>
      <arg name="value" type="v" direction="in"/>
    </method>
    <signal name="PropertiesChanged">
      <arg name="interface_name" type="s"/>
      <arg name="changed_properties" type="a{sv}"/>
      <arg name="invalidated_properties" type="as"/>
    </signal>
  </interface>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect">
      <arg name="xml_data" type="s" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.DBus.Peer">
    <method name="Ping"/>
    <method name="GetMachineId">
      <arg name="machine_uuid" type="s" direction="out"/>
    </method>
  </interface>
</node>
"#;

/// The introspection of one of [`PATH`]'s ancestors: just the next node, so
/// `busctl tree` can walk down to the object.
fn ancestor_introspection(path: &str) -> Option<String> {
    let rest = PATH.strip_prefix(path)?;
    let rest = if path == "/" {
        rest
    } else {
        rest.strip_prefix('/')?
    };
    let child = rest.split('/').next().filter(|c| !c.is_empty())?;
    Some(format!(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\"\n \
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n\
         <node>\n  <node name=\"{child}\"/>\n</node>\n"
    ))
}

fn error(msg: &Message, name: &str, text: &str) -> Message {
    let text = CString::new(text.replace('\0', "")).unwrap_or_default();
    msg.error(&name.into(), &text)
}

/// What the worker last said, and the changes not yet on the bus.
struct Inner {
    state: State,
    has_error: bool,
    restart_pending: bool,
    props: Properties,
    /// One entry per change, in order: which properties moved, and their
    /// values as of that change. Only filled once a bus thread drains it.
    queue: VecDeque<(Vec<&'static str>, Properties)>,
    serving: bool,
}

impl Inner {
    fn update(&mut self, change: impl FnOnce(&mut Inner)) {
        change(self);
        let props = Properties::of(&self.state, self.has_error, self.restart_pending);
        let names = self.props.changed(&props);
        if !names.is_empty() && self.serving {
            self.queue.push_back((names, props.clone()));
        }
        self.props = props;
    }
}

type Shared = Arc<Mutex<Inner>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Inner> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// The worker's side: one more [`Ui`].
pub struct ControlUi {
    shared: Shared,
}

/// The bus side: answers method calls and emits the queued changes, on
/// whichever thread owns the connection that owns [`BUS_NAME`].
#[derive(Clone)]
pub struct Server {
    shared: Shared,
    tx: Sender<Command>,
}

pub fn new(tx: Sender<Command>) -> (ControlUi, Server) {
    let state = State::Idle;
    let props = Properties::of(&state, false, false);
    let shared = Arc::new(Mutex::new(Inner {
        state,
        has_error: false,
        restart_pending: false,
        props,
        queue: VecDeque::new(),
        serving: false,
    }));
    (
        ControlUi {
            shared: shared.clone(),
        },
        Server { shared, tx },
    )
}

impl Ui for ControlUi {
    fn set_state(&self, state: State) {
        lock(&self.shared).update(|inner| inner.state = state);
    }

    fn progress(&self, progress: &Progress) {
        let state = State::Building(progress.clone());
        lock(&self.shared).update(|inner| inner.state = state);
    }

    fn set_has_error(&self, has_error: bool) {
        lock(&self.shared).update(|inner| inner.has_error = has_error);
    }

    fn set_restart_pending(&self, restart_pending: bool) {
        lock(&self.shared).update(|inner| inner.restart_pending = restart_pending);
    }

    /// Nothing to take down: the name goes with the process.
    fn shutdown(&self) {}
}

impl Server {
    /// Serve the interface on `conn`, which must own [`BUS_NAME`]. The
    /// caller's loop then calls [`Server::flush`] after every poll.
    pub fn attach(&self, conn: &Connection) {
        {
            let mut inner = lock(&self.shared);
            inner.serving = true;
            inner.queue.clear();
        }
        let server = self.clone();
        conn.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, conn| {
                let reply = server
                    .reply(&msg)
                    .or_else(|| dbus::channel::default_reply(&msg));
                if let Some(reply) = reply {
                    if !msg.get_no_reply() {
                        let _ = conn.send(reply);
                    }
                }
                true
            }),
        );
        log::info!("control interface {INTERFACE} on {BUS_NAME}{PATH}");
    }

    /// Emit a `PropertiesChanged` for every change since the last flush.
    pub fn flush(&self, conn: &Connection) {
        let queued: Vec<_> = lock(&self.shared).queue.drain(..).collect();
        for (names, props) in queued {
            if conn.send(changed_signal(&names, &props)).is_err() {
                log::warn!("control: sending PropertiesChanged failed");
            }
        }
    }

    /// The reply to a method call, or None to leave it to
    /// [`dbus::channel::default_reply`] (Peer, and "no such method").
    fn reply(&self, msg: &Message) -> Option<Message> {
        if msg.msg_type() != MessageType::MethodCall {
            return None;
        }
        let path = msg.path()?;
        let interface = msg.interface();
        let interface = interface.as_deref();
        let member = msg.member()?;
        if &*path != PATH {
            return match (interface, &*member) {
                (Some(INTROSPECTABLE) | None, "Introspect") => {
                    Some(msg.method_return().append1(ancestor_introspection(&path)?))
                }
                _ => None,
            };
        }
        match (interface, &*member) {
            (Some(INTROSPECTABLE) | None, "Introspect") => {
                Some(msg.method_return().append1(INTROSPECTION))
            }
            (Some(PROPERTIES), "Get") => Some(self.get(msg)),
            (Some(PROPERTIES), "GetAll") => Some(self.get_all(msg)),
            (Some(PROPERTIES), "Set") => Some(error(
                msg,
                "org.freedesktop.DBus.Error.PropertyReadOnly",
                "every property of this interface is read-only",
            )),
            (Some(INTERFACE) | None, member) => {
                let props = lock(&self.shared).props.clone();
                match request(member, &props)? {
                    Ok(command) => {
                        log::info!("control: {member} requested over the bus");
                        let _ = self.tx.send(command);
                        Some(msg.method_return())
                    }
                    Err(refusal) => Some(error(
                        msg,
                        refusal.error_name(),
                        &refusal.message(&props.state),
                    )),
                }
            }
            _ => None,
        }
    }

    fn get(&self, msg: &Message) -> Message {
        let Ok((interface, name)) = msg.read2::<&str, &str>() else {
            return error(
                msg,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "expected (ss)",
            );
        };
        if interface != INTERFACE {
            return error(
                msg,
                "org.freedesktop.DBus.Error.UnknownInterface",
                &format!("no interface {interface}"),
            );
        }
        match lock(&self.shared).props.value(name) {
            Some(value) => msg.method_return().append1(Variant(value)),
            None => error(
                msg,
                "org.freedesktop.DBus.Error.UnknownProperty",
                &format!("no property {name}"),
            ),
        }
    }

    fn get_all(&self, msg: &Message) -> Message {
        let Ok(interface) = msg.read1::<&str>() else {
            return error(
                msg,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "expected (s)",
            );
        };
        if interface != INTERFACE {
            // The spec's answer for an interface the object lacks.
            return msg.method_return().append1(PropMap::new());
        }
        let map = lock(&self.shared).props.to_map(&NAMES);
        msg.method_return().append1(map)
    }
}

fn changed_signal(names: &[&str], props: &Properties) -> Message {
    Message::new_signal(PATH, PROPERTIES, "PropertiesChanged")
        .expect("constant names are valid")
        .append3(INTERFACE, props.to_map(names), Vec::<String>::new())
}

/// On the tray frontend: a connection of its own, owning [`BUS_NAME`], which
/// also carries the palette commands. A daemon that cannot have the name runs
/// on without either.
pub fn spawn(server: Server, mut palette: crate::palette::Server) {
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            use dbus::blocking::stdintf::org_freedesktop_dbus::RequestNameReply;

            let conn = match Connection::new_session() {
                Ok(conn) => conn,
                Err(err) => {
                    log::warn!("control: no session bus ({err}); no control interface");
                    return;
                }
            };
            match conn.request_name(BUS_NAME, false, false, true) {
                Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
                Ok(reply) => {
                    log::warn!(
                        "control: {BUS_NAME} is taken ({reply:?}), another daemon is \
                         running; no control interface"
                    );
                    return;
                }
                Err(err) => {
                    log::warn!("control: could not own {BUS_NAME}: {err}; no control interface");
                    return;
                }
            }
            server.attach(&conn);
            palette.attach(&conn);
            loop {
                if let Err(err) = conn.process(POLL) {
                    log::warn!("control: reading the bus failed: {err}");
                    std::thread::sleep(POLL);
                }
                server.flush(&conn);
                palette.flush(&conn);
            }
        })
        .expect("spawning the control thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PendingUpdate;
    use nixos_update_manager::{BuildPlan, Counts, Summary};

    fn pending(built: bool) -> PendingUpdate {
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
            system_path: built.then(|| "/nix/store/a-system".to_string()),
            home_path: built.then(|| "/nix/store/b-home".to_string()),
            main_rev: "deadbeef".to_string(),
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

    fn progress(paths_done: u64) -> Progress {
        Progress {
            plan: BuildPlan {
                paths: 4,
                ..BuildPlan::default()
            },
            paths_done,
            ..Progress::default()
        }
    }

    fn props(state: &State) -> Properties {
        Properties::of(state, false, false)
    }

    /// The vocabulary is documented as fixed (docs/content/control.md):
    /// every state maps to its name, and there are exactly these eight.
    #[test]
    fn each_state_has_its_documented_name() {
        let states = [
            (State::Idle, "idle"),
            (State::Checking, "checking"),
            (
                State::UpToDate {
                    checked_at: "14:02".into(),
                },
                "up-to-date",
            ),
            (State::UpdatesAvailable(pending(false)), "updates-available"),
            (State::Building(progress(1)), "building"),
            (State::Applying, "applying"),
            (
                State::Error {
                    message: "x".into(),
                },
                "error",
            ),
            (State::Blocked { reason: "x".into() }, "blocked"),
        ];
        let names: Vec<_> = states.iter().map(|(s, _)| state_name(s)).collect();
        assert_eq!(names, STATES);
        for (state, name) in &states {
            assert_eq!(props(state).state, *name);
        }
    }

    #[test]
    fn the_properties_follow_the_state() {
        let up = State::UpToDate {
            checked_at: "14:02".into(),
        };
        let p = props(&up);
        assert_eq!(p.summary, "Up to date (checked 14:02)");
        assert!(!p.built && !p.has_error && !p.restart_pending);
        assert_eq!(p.progress, -1.0);

        let p = props(&State::UpdatesAvailable(pending(false)));
        assert!(!p.built);
        assert_eq!(p.summary, "12 updated, 0 new, 0 removed \u{00b7} not built");
        assert!(props(&State::UpdatesAvailable(pending(true))).built);

        let p = props(&State::Building(progress(1)));
        assert_eq!(p.progress, 0.25);
        assert_eq!(p.summary, "Building 25% \u{00b7} 1/4 paths");

        // The flags are carried, and the summary is the tray's own line.
        let p = Properties::of(&up, true, true);
        assert!(p.has_error && p.restart_pending);
        assert_eq!(p.summary, "Up to date \u{00b7} restart pending");
    }

    #[test]
    fn check_and_build_map_to_the_trays_commands() {
        let idle = props(&State::Idle);
        assert_eq!(request("Check", &idle), Some(Ok(Command::Check)));
        assert_eq!(request("Build", &idle), Some(Err(Refusal::NothingToBuild)));
        let unbuilt = props(&State::UpdatesAvailable(pending(false)));
        assert_eq!(request("Check", &unbuilt), Some(Ok(Command::Check)));
        assert_eq!(request("Build", &unbuilt), Some(Ok(Command::Build)));
        let built = props(&State::UpdatesAvailable(pending(true)));
        assert_eq!(request("Build", &built), Some(Err(Refusal::NothingToBuild)));
        // A check never blocks, and is how a refused apply is retried.
        let blocked = props(&State::Blocked { reason: "x".into() });
        assert_eq!(request("Check", &blocked), Some(Ok(Command::Check)));

        for state in [
            State::Checking,
            State::Building(progress(1)),
            State::Applying,
        ] {
            let p = props(&state);
            assert_eq!(request("Check", &p), Some(Err(Refusal::Busy)), "{state:?}");
            assert_eq!(request("Build", &p), Some(Err(Refusal::Busy)), "{state:?}");
        }

        // Apply is not on the bus, under any spelling.
        assert_eq!(request("Apply", &built), None);
        assert_eq!(request("Quit", &built), None);
    }

    #[test]
    fn the_error_names_are_the_documented_ones() {
        assert_eq!(
            Refusal::Busy.error_name(),
            "art.calebstew.NixOSUpdateManager1.Error.Busy"
        );
        assert_eq!(
            Refusal::NothingToBuild.error_name(),
            "art.calebstew.NixOSUpdateManager1.Error.NothingToBuild"
        );
    }

    #[test]
    fn properties_survive_the_dictionary() {
        let p = Properties::of(&State::Building(progress(3)), true, false);
        let map = p.to_map(&NAMES);
        assert_eq!(map.len(), 7);
        assert_eq!(dbus::arg::prop_cast::<u32>(&map, "Version"), Some(&VERSION));
        assert_eq!(Properties::from_map(&map), Some(p.clone()));

        let mut q = props(&State::Idle);
        q.apply(&p.to_map(&["State", "Progress"]));
        assert_eq!(q.state, "building");
        assert_eq!(q.progress, 0.75);
        assert_eq!(q.summary, "No check performed yet");

        let mut short = p.to_map(&NAMES);
        short.remove("HasError");
        assert_eq!(Properties::from_map(&short), None);
    }

    /// One signal per change, in order, and only what moved -- so a
    /// `check --wait` sees `checking` even when the outcome follows at once.
    #[test]
    fn every_change_is_queued_in_order_once_serving() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let (ui, server) = new(tx);
        ui.set_state(State::Checking);
        assert!(
            lock(&server.shared).queue.is_empty(),
            "nobody drains it yet"
        );

        lock(&server.shared).serving = true;
        ui.set_state(State::Checking);
        ui.set_has_error(true);
        ui.set_state(State::Error {
            message: "x".into(),
        });
        ui.set_restart_pending(false);
        let queue: Vec<_> = lock(&server.shared).queue.drain(..).collect();
        let names: Vec<_> = queue.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, [vec!["HasError"], vec!["State", "Summary"]]);
        assert_eq!(queue[1].1.state, "error");
        assert!(queue[1].1.has_error);
    }

    fn call(interface: &str, member: &str) -> Message {
        let mut msg = Message::new_method_call(BUS_NAME, PATH, interface, member).unwrap();
        msg.set_serial(1);
        msg
    }

    fn error_name(reply: &Message) -> Option<String> {
        assert_eq!(reply.msg_type(), MessageType::Error);
        let mut reply = reply.duplicate().unwrap();
        reply
            .as_result()
            .err()
            .and_then(|e| e.name().map(str::to_owned))
    }

    #[test]
    fn method_calls_queue_commands_or_are_refused() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ui, server) = new(tx);

        let reply = server.reply(&call(INTERFACE, "Check")).unwrap();
        assert_eq!(reply.msg_type(), MessageType::MethodReturn);
        assert_eq!(rx.try_recv(), Ok(Command::Check));

        let reply = server.reply(&call(INTERFACE, "Build")).unwrap();
        assert_eq!(error_name(&reply).as_deref(), Some(ERROR_NOTHING_TO_BUILD));

        ui.set_state(State::Checking);
        let reply = server.reply(&call(INTERFACE, "Check")).unwrap();
        assert_eq!(error_name(&reply).as_deref(), Some(ERROR_BUSY));
        assert!(rx.try_recv().is_err());

        // Unknown members go to the default reply.
        assert!(server.reply(&call(INTERFACE, "Apply")).is_none());

        let get_all = call(PROPERTIES, "GetAll").append1(INTERFACE);
        let reply = server.reply(&get_all).unwrap();
        let (map,): (PropMap,) = reply.read_all().unwrap();
        assert_eq!(Properties::from_map(&map).unwrap().state, "checking");

        let get = call(PROPERTIES, "Get").append2(INTERFACE, "Version");
        let reply = server.reply(&get).unwrap();
        let value: Variant<u32> = reply.read1().unwrap();
        assert_eq!(value.0, VERSION);

        let set = call(PROPERTIES, "Set").append3(INTERFACE, "State", Variant("idle"));
        let reply = server.reply(&set).unwrap();
        assert_eq!(
            error_name(&reply).as_deref(),
            Some("org.freedesktop.DBus.Error.PropertyReadOnly")
        );

        let reply = server.reply(&call(INTROSPECTABLE, "Introspect")).unwrap();
        let xml: String = reply.read1().unwrap();
        assert!(xml.contains(r#"<method name="Check"/>"#));
        assert!(!xml.contains("Apply"));
    }

    #[test]
    fn introspection_lists_every_property_and_the_ancestors_lead_to_it() {
        for name in NAMES {
            assert!(
                INTROSPECTION.contains(&format!("<property name=\"{name}\"")),
                "{name}"
            );
        }
        assert!(ancestor_introspection("/")
            .unwrap()
            .contains("<node name=\"art\"/>"));
        assert!(ancestor_introspection("/art/calebstew")
            .unwrap()
            .contains("<node name=\"NixOSUpdateManager\"/>"));
        assert_eq!(ancestor_introspection("/elsewhere"), None);
        assert_eq!(ancestor_introspection("/ar"), None);
    }
}
