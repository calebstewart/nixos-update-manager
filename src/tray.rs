use std::sync::mpsc::Sender;
use std::sync::Arc;

use crate::cancel::{CancelReason, Canceller};
use crate::icons::{Icon, Icons, MenuIcon};
use crate::state::{Progress, State};
use crate::troubleshoot::Action;
use crate::{ApplyMode, Command};

pub struct UpdateTray {
    state: State,
    tx: Sender<Command>,
    icons: Arc<Icons>,
    /// Cancelling is the one request that does not go through `tx`: the
    /// worker is blocked in the build it would be cancelling, so the menu
    /// signals the build's process directly.
    canceller: Canceller,
    /// Whether the worker is holding a failure worth reporting on. The report
    /// itself stays with the worker; the menu only needs to know it exists.
    has_error: bool,
    /// False when no terminal is configured, in which case the troubleshooting
    /// entries have nothing to open and are never shown.
    troubleshoot_available: bool,
    /// False when no review dialog was found, in which case the Review entry
    /// has nothing to open and is never shown.
    review_available: bool,
    /// Whether the system profile waits on a restart (#14). Decorates the
    /// settled states; a pending update's own text wins over it.
    restart_pending: bool,
}

/// The tray's own order for the Apply submenu, before the update's default
/// is moved to the top.
const APPLY_ORDER: [ApplyMode; 4] = [
    ApplyMode::Full,
    ApplyMode::HomeOnly,
    ApplyMode::HomeAndBoot,
    ApplyMode::SystemOnly,
];

/// The tooltip's sentence for a built update that changes the kernel.
const KERNEL_CHANGES: &str = "The kernel changes: the system half finishes after a restart.";

/// The tooltip's sentence while a restart is pending.
const RESTART_PENDING: &str =
    "Restart pending: the installed system boots a different kernel than the running one.";

impl UpdateTray {
    pub fn new(
        tx: Sender<Command>,
        icons: Arc<Icons>,
        canceller: Canceller,
        troubleshoot_available: bool,
        review_available: bool,
    ) -> Self {
        Self {
            state: State::Idle,
            tx,
            icons,
            canceller,
            has_error: false,
            troubleshoot_available,
            review_available,
            restart_pending: false,
        }
    }

    fn icon(&self) -> Icon {
        match &self.state {
            State::Idle => Icon::Idle,
            State::Checking => Icon::Checking,
            State::UpToDate { .. } => Icon::UpToDate,
            State::UpdatesAvailable(_) => Icon::UpdatesAvailable,
            State::Building(progress) => Icon::building(progress.fraction()),
            State::Applying => Icon::Applying,
            State::Error { .. } => Icon::Error,
            State::Blocked { .. } => Icon::Blocked,
        }
    }

    pub fn set_state(&mut self, state: State) {
        self.state = state;
    }

    pub fn set_has_error(&mut self, has_error: bool) {
        self.has_error = has_error;
    }

    pub fn set_restart_pending(&mut self, restart_pending: bool) {
        self.restart_pending = restart_pending;
    }

    /// A recorded failure takes the menu over from a pending update: the two
    /// blocks are mutually exclusive, and the failure is the thing to deal
    /// with first.
    fn troubleshootable(&self) -> bool {
        self.has_error && self.troubleshoot_available
    }

    fn status_line(&self) -> String {
        status_line(&self.state, self.restart_pending)
    }

    fn tool_tip_text(&self) -> String {
        match &self.state {
            State::UpdatesAvailable(p) => {
                let mut lines = vec![p.summary.breakdown()];
                if !p.built() {
                    lines.push(
                        p.plan
                            .map(|plan| plan.describe())
                            .unwrap_or_else(|| "Build plan unavailable".to_string()),
                    );
                }
                lines.extend(p.baseline_note());
                if p.needs_restart() {
                    lines.push(KERNEL_CHANGES.to_string());
                }
                // The update's text won the status line; the tooltip carries
                // the earlier restart as well.
                if self.restart_pending {
                    lines.push(RESTART_PENDING.to_string());
                }
                lines.join("\n")
            }
            State::Building(progress) => progress.detail(),
            State::Error { message } => message.clone(),
            State::Blocked { reason } => {
                format!("{reason}\nThe tray clears itself once that is done.")
            }
            State::UpToDate { checked_at } if self.restart_pending => {
                format!("Up to date (checked {checked_at})\n{RESTART_PENDING}")
            }
            State::Idle if self.restart_pending => RESTART_PENDING.to_string(),
            _ => self.status_line(),
        }
    }

    /// The Apply submenu's modes, the update's default first.
    fn apply_modes(pending: &crate::state::PendingUpdate) -> Vec<ApplyMode> {
        pending.apply_modes(&APPLY_ORDER)
    }

    /// The worker runs everything on one thread, so while any of these is in
    /// progress a click would sit in the queue until it finished.
    fn busy(&self) -> bool {
        matches!(
            self.state,
            State::Checking | State::Building(_) | State::Applying
        )
    }
}

/// The menu's one-line status. Also the control interface's `Summary`
/// (`control.rs`), which carries it verbatim.
pub fn status_line(state: &State, restart_pending: bool) -> String {
    match state {
        // Before the first check -- which is also where a daemon the
        // apply restarted comes up -- there is nothing to say "up to
        // date" about, but the restart still stands.
        State::Idle if restart_pending => "Restart pending".to_string(),
        State::Idle => "No check performed yet".to_string(),
        State::Checking => "Checking for updates\u{2026}".to_string(),
        State::UpToDate { .. } if restart_pending => {
            "Up to date \u{00b7} restart pending".to_string()
        }
        State::UpToDate { checked_at } => format!("Up to date (checked {checked_at})"),
        State::UpdatesAvailable(p) => p.status_line(),
        State::Building(progress) => progress.line(),
        State::Applying => "Applying updates\u{2026}".to_string(),
        State::Error { .. } => "Error \u{2014} see tooltip".to_string(),
        State::Blocked { .. } => "Apply blocked by local changes".to_string(),
    }
}

fn apply_label(mode: ApplyMode) -> &'static str {
    match mode {
        ApplyMode::Full => "System + home now",
        ApplyMode::HomeOnly => "Home only",
        ApplyMode::HomeAndBoot => "Home now, system on next boot",
        ApplyMode::SystemOnly => "System only",
    }
}

fn apply_item(mode: ApplyMode) -> ksni::MenuItem<UpdateTray> {
    ksni::menu::StandardItem {
        label: apply_label(mode).to_string(),
        activate: Box::new(move |tray: &mut UpdateTray| {
            let _ = tray.tx.send(Command::Apply(mode));
        }),
        ..Default::default()
    }
    .into()
}

fn troubleshoot_item(
    tray: &UpdateTray,
    label: &str,
    icon: MenuIcon,
    action: Action,
) -> ksni::MenuItem<UpdateTray> {
    ksni::menu::StandardItem {
        label: label.to_string(),
        icon_name: tray.icons.menu_name(icon),
        icon_data: tray.icons.menu_data(icon),
        enabled: !tray.busy(),
        activate: Box::new(move |tray: &mut UpdateTray| {
            let _ = tray.tx.send(Command::Troubleshoot(action));
        }),
        ..Default::default()
    }
    .into()
}

impl ksni::Tray for UpdateTray {
    fn id(&self) -> String {
        "nixos-update-manager".to_string()
    }

    fn title(&self) -> String {
        "NixOS Updates".to_string()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::SystemServices
    }

    // Our own art goes out as a pixmap so the glyph does not depend on the
    // host's icon theme; the name is left empty in that case, because a host
    // that can resolve IconName will prefer it over IconPixmap.
    fn icon_name(&self) -> String {
        self.icons.name(self.icon())
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.pixmaps(self.icon())
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "NixOS Updates".to_string(),
            description: self.tool_tip_text(),
            ..Default::default()
        }
    }

    /// Contextual: between "Check for updates" and "Quit" there is at most one
    /// block, and only when there is something to act on. In order of
    /// precedence: a blocked checkout says so and offers nothing else (Check
    /// stays, as the manual re-poll); a running build offers only its cancel;
    /// a recorded failure wins over a pending update, so a failed build or
    /// apply trades its entries for the troubleshooting ones until the next
    /// successful check; and a pending update offers Review plus either Build
    /// or Apply, depending on whether it has been built.
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;

        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            StandardItem {
                label: self.status_line(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Check for updates".to_string(),
                icon_name: self.icons.menu_name(MenuIcon::Search),
                icon_data: self.icons.menu_data(MenuIcon::Search),
                enabled: !self.busy(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send(Command::Check);
                }),
                ..Default::default()
            }
            .into(),
        ];

        if let State::Blocked { reason } = &self.state {
            items.push(
                StandardItem {
                    label: reason.clone(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        } else if matches!(self.state, State::Building(_)) {
            items.push(
                StandardItem {
                    label: "Cancel build".to_string(),
                    icon_name: self.icons.menu_name(MenuIcon::Cancel),
                    icon_data: self.icons.menu_data(MenuIcon::Cancel),
                    activate: Box::new(|tray: &mut Self| {
                        tray.canceller.cancel(CancelReason::User);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        } else if self.troubleshootable() {
            items.push(troubleshoot_item(
                self,
                "Open failure report",
                MenuIcon::Report,
                Action::Report,
            ));
            items.push(troubleshoot_item(
                self,
                "Troubleshoot with Claude",
                MenuIcon::Troubleshoot,
                Action::Claude,
            ));
        } else if let State::UpdatesAvailable(pending) = &self.state {
            // Review first, then the one action that applies to this stage of
            // the update: the order matches the workflow -- look, then act.
            if self.review_available {
                items.push(
                    StandardItem {
                        label: "Review changes\u{2026}".to_string(),
                        icon_name: self.icons.menu_name(MenuIcon::Review),
                        icon_data: self.icons.menu_data(MenuIcon::Review),
                        enabled: !self.busy(),
                        activate: Box::new(|tray: &mut Self| {
                            let _ = tray.tx.send(Command::ReviewChanges);
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            if pending.built() {
                items.push(
                    SubMenu {
                        label: "Apply".to_string(),
                        icon_name: self.icons.menu_name(MenuIcon::Apply),
                        icon_data: self.icons.menu_data(MenuIcon::Apply),
                        submenu: Self::apply_modes(pending)
                            .into_iter()
                            .map(apply_item)
                            .collect(),
                        ..Default::default()
                    }
                    .into(),
                );
            } else {
                items.push(
                    StandardItem {
                        label: "Build update".to_string(),
                        icon_name: self.icons.menu_name(MenuIcon::Build),
                        icon_data: self.icons.menu_data(MenuIcon::Build),
                        enabled: !self.busy(),
                        activate: Box::new(|tray: &mut Self| {
                            let _ = tray.tx.send(Command::Build);
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
        }

        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit".to_string(),
                icon_name: self.icons.menu_name(MenuIcon::Quit),
                icon_data: self.icons.menu_data(MenuIcon::Quit),
                activate: Box::new(|tray: &mut Self| {
                    // A build in progress would otherwise hold the worker
                    // until it finished; stop it first, silently.
                    tray.canceller.cancel(CancelReason::Quit);
                    let _ = tray.tx.send(Command::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// The tray is the worker's frontend. Every call goes through
/// `Handle::update`, which makes ksni re-read the properties and re-hash
/// every pixmap -- which is why build progress reaches here pre-throttled.
impl crate::ui::Ui for ksni::Handle<UpdateTray> {
    fn set_state(&self, state: State) {
        self.update(move |tray| tray.set_state(state.clone()));
    }

    fn progress(&self, progress: &Progress) {
        let state = State::Building(progress.clone());
        self.update(move |tray| tray.set_state(state.clone()));
    }

    fn set_has_error(&self, has_error: bool) {
        self.update(move |tray| tray.set_has_error(has_error));
    }

    fn set_restart_pending(&self, restart_pending: bool) {
        self.update(move |tray| tray.set_restart_pending(restart_pending));
    }

    fn shutdown(&self) {
        ksni::Handle::shutdown(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{PendingUpdate, Summary};
    use nixos_update_manager::Counts;

    fn tray(state: State, restart_pending: bool) -> UpdateTray {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut tray = UpdateTray::new(
            tx,
            Arc::new(Icons::load(None)),
            Canceller::default(),
            false,
            true,
        );
        tray.set_state(state);
        tray.set_restart_pending(restart_pending);
        tray
    }

    fn built(restart_needed: bool) -> PendingUpdate {
        PendingUpdate {
            summary: Summary {
                total: Counts {
                    upgraded: 12,
                    added: 0,
                    removed: 1,
                },
                system: Counts::default(),
                home: Counts::default(),
            },
            system_path: Some("/nix/store/aaa".into()),
            home_path: Some("/nix/store/bbb".into()),
            main_rev: "deadbeef".into(),
            lock_hash: "cafe".into(),
            packages: Vec::new(),
            inputs: Vec::new(),
            roots: Vec::new(),
            plan: None,
            baseline: None,
            adopted: None,
            restart_needed,
        }
    }

    #[test]
    fn a_kernel_change_moves_the_next_boot_to_the_top_of_apply() {
        assert_eq!(
            UpdateTray::apply_modes(&built(true)),
            vec![
                ApplyMode::HomeAndBoot,
                ApplyMode::Full,
                ApplyMode::HomeOnly,
                ApplyMode::SystemOnly,
            ]
        );
        assert_eq!(UpdateTray::apply_modes(&built(false)), APPLY_ORDER.to_vec());

        let t = tray(State::UpdatesAvailable(built(true)), false);
        assert!(t.status_line().ends_with("\u{00b7} needs restart"));
        assert!(t.tool_tip_text().ends_with(KERNEL_CHANGES));
        let t = tray(State::UpdatesAvailable(built(false)), false);
        assert!(!t.tool_tip_text().contains("restart"));
    }

    #[test]
    fn a_pending_restart_decorates_the_settled_states() {
        let up = State::UpToDate {
            checked_at: "14:02".into(),
        };
        assert_eq!(
            tray(up.clone(), true).status_line(),
            "Up to date \u{00b7} restart pending"
        );
        assert_eq!(
            tray(up.clone(), true).tool_tip_text(),
            format!("Up to date (checked 14:02)\n{RESTART_PENDING}")
        );
        assert_eq!(tray(up, false).status_line(), "Up to date (checked 14:02)");
        assert_eq!(tray(State::Idle, true).status_line(), "Restart pending");
        assert_eq!(
            tray(State::Idle, false).status_line(),
            "No check performed yet"
        );
    }

    /// A pending update's text wins the status line; the tooltip has both.
    #[test]
    fn a_pending_update_wins_over_a_pending_restart() {
        let t = tray(State::UpdatesAvailable(built(true)), true);
        assert!(!t.status_line().contains("restart pending"));
        let tip = t.tool_tip_text();
        assert!(tip.contains(KERNEL_CHANGES));
        assert!(tip.ends_with(RESTART_PENDING));
    }
}
