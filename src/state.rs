use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

// Summary lives in the shared library because the review dialog renders it
// too; it is re-exported here so the daemon's own modules can keep using
// `state::Summary`.
pub use nixos_update_manager::Summary;

use nixos_update_manager::{
    human_bytes, ApplyMode, BuildPlan, InputChange, PackageChange, ReviewRequest, Scope,
    PROTOCOL_VERSION,
};

/// What committed `main` builds at its own, un-bumped lock: the update minus
/// the lock bump. Comparing it with what is running says whether applying the
/// update is *only* the bump, or also carries -- or reverts -- other changes:
/// a rollback, a commit that was never switched to, or a system built from
/// uncommitted work.
///
/// Daemon-only. It is persisted with the update but never crosses the pipe to
/// the review dialog, whose wire format it does not touch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    /// The system toplevel's out path.
    pub system: String,
    /// The home `activationPackage`'s out path.
    pub home: String,
    /// The halves the running system did not match when last compared. Empty
    /// when the update is exactly the lock bump.
    #[serde(default)]
    pub differs: Vec<Scope>,
}

/// Everything known about a checked update, persisted to state.json so the
/// "updates available" state survives a daemon or session restart.
///
/// It exists in two shapes. Fresh from a check it is *unbuilt*: the lock has
/// moved in the worktree, `roots`, `inputs` and `plan` say what that means,
/// and the out-link paths are `None`. Once built, both paths are `Some` and
/// `packages`/`summary` carry the closure diff. [`PendingUpdate::built`] is
/// derived from the paths rather than stored, so it cannot disagree with them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    pub summary: Summary,
    pub system_path: Option<String>,
    pub home_path: Option<String>,
    /// Commit `main` pointed at when the check ran; build and apply refuse if
    /// it moved.
    pub main_rev: String,
    /// `git hash-object` of the updated `flake.lock` in the worktree. It is
    /// what identifies an unbuilt update: the same `main_rev` with the same
    /// lock is the same update, and a re-check must not disturb it.
    ///
    /// `#[serde(default)]` is load-bearing on every field added since the
    /// first release, not tidiness: `load_pending` swallows any deserialize
    /// error and returns None, so without a default a state.json written
    /// before the field existed would be silently discarded on upgrade --
    /// which the user sees as the tray forgetting a pending update.
    #[serde(default)]
    pub lock_hash: String,
    /// Per-package closure detail for the review dialog; empty until built.
    #[serde(default)]
    pub packages: Vec<PackageChange>,
    #[serde(default)]
    pub inputs: Vec<InputChange>,
    /// Changes to the directly installed packages, known from evaluation.
    #[serde(default)]
    pub roots: Vec<PackageChange>,
    /// What the build will fetch and build, from the dry run at check time.
    #[serde(default)]
    pub plan: Option<BuildPlan>,
    /// What `main` builds without the bump, from evaluation at check time.
    /// `None` when that evaluation failed, or the update was recorded by a
    /// daemon that did not compare: unknown, which an apply from a dirty
    /// checkout treats as differing.
    #[serde(default)]
    pub baseline: Option<Baseline>,
    /// The remote commit this update *is*, when the check adopted the
    /// remote's main branch instead of running `nix flake update` (#8): the
    /// worktree's branch sits on it with its lock committed, and an apply
    /// fast-forwards `main` to it. `None` for an update the check made
    /// itself, whose lock is uncommitted on top of `main_rev`.
    #[serde(default)]
    pub adopted: Option<String>,
    /// The built system's `kernel`, `initrd` or `kernel-modules` differ from
    /// what `/run/booted-system` booted, so its system half only finishes
    /// after a restart (#14). Compared once, when the build finishes; always
    /// false for an unbuilt update, which has no system to compare yet.
    #[serde(default)]
    pub restart_needed: bool,
}

impl PendingUpdate {
    pub fn built(&self) -> bool {
        self.system_path.is_some() && self.home_path.is_some()
    }

    /// The snapshot handed to the review dialog.
    ///
    /// It is only a snapshot: the daemon re-validates the rev and the
    /// out-links at build and apply time, so a request that goes stale while
    /// the window is open produces a request the daemon refuses.
    pub fn review_request(&self, host: &str) -> ReviewRequest {
        ReviewRequest {
            version: PROTOCOL_VERSION,
            host: host.to_string(),
            summary: self.summary.clone(),
            packages: self.packages.clone(),
            inputs: self.inputs.clone(),
            modes: self.apply_modes(&ApplyMode::MENU_ORDER),
            built: self.built(),
            plan: self.plan,
            roots: self.roots.clone(),
            restart_needed: self.needs_restart(),
        }
    }

    /// Whether the built update is known to need a restart. An unbuilt one
    /// cannot know yet.
    pub fn needs_restart(&self) -> bool {
        self.built() && self.restart_needed
    }

    /// The one-click apply: what the notification's button, and the first
    /// entry of every apply list, does. An update that changes the kernel
    /// defaults to staging the system for the next boot rather than
    /// activating one whose modules the running kernel cannot load.
    pub fn default_mode(&self) -> ApplyMode {
        if self.needs_restart() {
            ApplyMode::HomeAndBoot
        } else {
            ApplyMode::Full
        }
    }

    /// `order` -- a surface's own list of the modes -- with
    /// [`PendingUpdate::default_mode`] moved to the front and the rest left
    /// as they were, so the full switch stays one click away.
    pub fn apply_modes(&self, order: &[ApplyMode]) -> Vec<ApplyMode> {
        let default = self.default_mode();
        std::iter::once(default)
            .chain(order.iter().copied().filter(|m| *m != default))
            .collect()
    }

    /// The menu's one-line status.
    pub fn status_line(&self) -> String {
        let mut line = self.summary.short();
        if self.baseline_differs() {
            line.push_str(" \u{00b7} includes other changes");
        }
        if self.needs_restart() {
            line.push_str(" \u{00b7} needs restart");
        }
        if !self.built() {
            line.push_str(" \u{00b7} not built");
        }
        line
    }

    /// Whether the running system was found not to be what `main` builds, so
    /// that applying does more than the lock bump.
    pub fn baseline_differs(&self) -> bool {
        self.baseline
            .as_ref()
            .is_some_and(|b| !b.differs.is_empty())
    }

    /// The sentence the tooltip and the notification carry when the baseline
    /// differs; `None` when the update is exactly the lock bump, or unknown.
    pub fn baseline_note(&self) -> Option<String> {
        let differs = &self.baseline.as_ref()?.differs;
        let what = match (
            differs.contains(&Scope::System),
            differs.contains(&Scope::Home),
        ) {
            (true, true) => "The running system and home configuration were",
            (true, false) => "The running system was",
            (false, true) => "The running home configuration was",
            (false, false) => return None,
        };
        Some(format!(
            "{what} not built from the committed configuration: applying also carries \
             or reverts changes beyond the lock bump."
        ))
    }
}

/// Where a build is, as a small snapshot the tray and the notification can
/// render. The counters and the plan are the same units -- paths fetched and
/// derivations built -- so the fraction is exact and monotonic; bytes are
/// shown but never used to compute it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    pub plan: BuildPlan,
    pub paths_done: u64,
    pub drvs_done: u64,
    pub bytes_done: u64,
    /// The derivation currently being built locally, if any, and its phase.
    pub current: Option<String>,
    pub phase: Option<String>,
    pub failed: u64,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        let units = self.plan.units();
        if units == 0 {
            return 1.0;
        }
        ((self.paths_done + self.drvs_done) as f32 / units as f32).clamp(0.0, 1.0)
    }

    pub fn percent(&self) -> u8 {
        (self.fraction() * 100.0).round() as u8
    }

    /// "Building 43% · 120/386 paths · 3/7 built"
    pub fn line(&self) -> String {
        let mut parts = vec![format!("Building {}%", self.percent())];
        if self.plan.paths > 0 {
            let done = self.paths_done.min(u64::from(self.plan.paths));
            parts.push(format!("{done}/{} paths", self.plan.paths));
        }
        if self.plan.derivations > 0 {
            let done = self.drvs_done.min(u64::from(self.plan.derivations));
            parts.push(format!("{done}/{} built", self.plan.derivations));
        }
        parts.join(" \u{00b7} ")
    }

    /// The line plus what it is doing right now, for the tooltip and the
    /// notification body.
    pub fn detail(&self) -> String {
        let mut lines = vec![self.line()];
        if self.plan.download_bytes > 0 {
            let done = self.bytes_done.min(self.plan.download_bytes);
            lines.push(format!(
                "{} of {} downloaded",
                human_bytes(done),
                human_bytes(self.plan.download_bytes)
            ));
        }
        if let Some(current) = &self.current {
            lines.push(match &self.phase {
                Some(phase) => format!("{current} ({phase})"),
                None => current.clone(),
            });
        }
        lines.join("\n")
    }
}

// `UpdatesAvailable` carries a whole `PendingUpdate` and the rest next to
// nothing. A state is set a handful of times per operation, so the size
// difference costs nothing worth boxing for -- the same call as the worker's
// outcome enums.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum State {
    Idle,
    Checking,
    UpToDate {
        checked_at: String,
    },
    UpdatesAvailable(PendingUpdate),
    Building(Progress),
    Applying,
    Error {
        message: String,
    },
    /// An apply was refused: `flake.lock` is modified, or the checkout has
    /// uncommitted changes and the running system is not what `main` builds,
    /// so the changes may be live. Check and build never block. Not an error:
    /// nothing failed, and it clears itself once the changes are committed or
    /// discarded.
    Blocked {
        reason: String,
    },
}

pub fn save_pending(path: &Path, pending: &PendingUpdate) -> Result<()> {
    let json = serde_json::to_string_pretty(pending)?;
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))
}

pub fn load_pending(path: &Path) -> Option<PendingUpdate> {
    let data = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&data) {
        Ok(p) => Some(p),
        Err(err) => {
            log::warn!("ignoring unreadable {}: {err}", path.display());
            None
        }
    }
}

pub fn clear_pending(path: &Path) {
    if path.exists() {
        if let Err(err) = std::fs::remove_file(path) {
            log::warn!("failed to remove {}: {err}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixos_update_manager::Counts;

    const SUMMARY: &str = r#""summary": {
        "total": {"upgraded": 1, "added": 0, "removed": 0},
        "system": {"upgraded": 1, "added": 0, "removed": 0},
        "home": {"upgraded": 0, "added": 0, "removed": 0}
    }"#;

    /// The detail fields were added after the first release, so a state.json
    /// without them must still load. If this regresses, the first run after an
    /// upgrade silently drops the pending update.
    #[test]
    fn loads_a_state_file_written_before_the_detail_fields_existed() {
        let old = format!(
            r#"{{ {SUMMARY},
            "system_path": "/nix/store/aaa-nixos-system-host",
            "home_path": "/nix/store/bbb-home-manager-generation",
            "main_rev": "deadbeef"
        }}"#
        );
        let pending: PendingUpdate = serde_json::from_str(&old).unwrap();
        assert_eq!(pending.main_rev, "deadbeef");
        assert!(pending.packages.is_empty());
        assert!(pending.inputs.is_empty());
        // Paths written as plain strings by a v1 daemon load as built.
        assert!(pending.built());
        assert_eq!(pending.lock_hash, "");
        assert!(pending.plan.is_none());
        assert!(pending.baseline.is_none());
        assert!(pending.adopted.is_none());
        assert!(!pending.restart_needed);
    }

    fn with_baseline(differs: Vec<Scope>) -> PendingUpdate {
        PendingUpdate {
            summary: Summary {
                total: Counts::default(),
                system: Counts::default(),
                home: Counts::default(),
            },
            system_path: None,
            home_path: None,
            main_rev: "deadbeef".into(),
            lock_hash: "cafe".into(),
            packages: Vec::new(),
            inputs: Vec::new(),
            roots: Vec::new(),
            plan: None,
            baseline: Some(Baseline {
                system: "/nix/store/aaa".into(),
                home: "/nix/store/bbb".into(),
                differs,
            }),
            adopted: None,
            restart_needed: false,
        }
    }

    #[test]
    fn a_matching_baseline_says_nothing() {
        let pending = with_baseline(Vec::new());
        assert_eq!(
            pending.status_line(),
            "Lock updated, no package changes \u{00b7} not built"
        );
        assert_eq!(pending.baseline_note(), None);
    }

    #[test]
    fn a_differing_baseline_shows_in_the_status_and_names_the_half() {
        let pending = with_baseline(vec![Scope::System, Scope::Home]);
        assert_eq!(
            pending.status_line(),
            "Lock updated, no package changes \u{00b7} includes other changes \u{00b7} not built"
        );
        assert!(pending
            .baseline_note()
            .unwrap()
            .starts_with("The running system and home configuration were not built"));
        assert!(with_baseline(vec![Scope::Home])
            .baseline_note()
            .unwrap()
            .starts_with("The running home configuration was"));
    }

    #[test]
    fn an_unbuilt_update_has_no_paths() {
        let json = format!(
            r#"{{ {SUMMARY},
            "system_path": null, "home_path": null,
            "main_rev": "deadbeef", "lock_hash": "cafe",
            "plan": {{"paths": 3, "derivations": 0, "download_bytes": 10, "unpacked_bytes": 20}}
        }}"#
        );
        let pending: PendingUpdate = serde_json::from_str(&json).unwrap();
        assert!(!pending.built());
        assert_eq!(pending.plan.unwrap().paths, 3);
        assert!(pending.status_line().ends_with("not built"));
        assert!(!pending.review_request("h").built);
    }

    #[test]
    fn review_request_offers_every_mode() {
        let pending = PendingUpdate {
            summary: Summary {
                total: Counts::default(),
                system: Counts::default(),
                home: Counts::default(),
            },
            system_path: Some("/nix/store/aaa".into()),
            home_path: Some("/nix/store/bbb".into()),
            main_rev: "deadbeef".into(),
            lock_hash: String::new(),
            packages: Vec::new(),
            inputs: Vec::new(),
            roots: Vec::new(),
            plan: None,
            baseline: None,
            adopted: None,
            restart_needed: false,
        };
        let request = pending.review_request("host");
        assert_eq!(request.version, PROTOCOL_VERSION);
        assert_eq!(request.modes, ApplyMode::MENU_ORDER.to_vec());
        assert!(request.built);
        assert!(!request.restart_needed);
    }

    /// The kernel changes: every surface's first apply entry, the dialog's
    /// default included, becomes `HomeAndBoot`, and the status says why.
    #[test]
    fn an_update_that_needs_a_restart_defaults_to_the_next_boot() {
        let mut pending = with_baseline(vec![Scope::System]);
        pending.system_path = Some("/nix/store/aaa".into());
        pending.home_path = Some("/nix/store/bbb".into());
        pending.restart_needed = true;

        let request = pending.review_request("host");
        assert!(request.restart_needed);
        assert_eq!(
            request.modes,
            vec![
                ApplyMode::HomeAndBoot,
                ApplyMode::Full,
                ApplyMode::SystemOnly,
                ApplyMode::HomeOnly,
            ]
        );
        assert_eq!(pending.default_mode(), ApplyMode::HomeAndBoot);
        assert_eq!(
            pending.status_line(),
            "Lock updated, no package changes \u{00b7} includes other changes \u{00b7} needs restart"
        );

        // Same kernel: nothing moves and nothing is said.
        pending.restart_needed = false;
        assert_eq!(pending.default_mode(), ApplyMode::Full);
        assert_eq!(
            pending.apply_modes(&ApplyMode::MENU_ORDER),
            ApplyMode::MENU_ORDER.to_vec()
        );
        assert!(!pending.status_line().contains("restart"));
    }

    /// An unbuilt update cannot know yet, whatever a stale field says.
    #[test]
    fn an_unbuilt_update_never_claims_a_restart() {
        let mut pending = with_baseline(Vec::new());
        pending.restart_needed = true;
        assert!(!pending.needs_restart());
        assert_eq!(pending.default_mode(), ApplyMode::Full);
        assert!(!pending.status_line().contains("restart"));
    }

    fn progress(paths_done: u64, drvs_done: u64) -> Progress {
        Progress {
            plan: BuildPlan {
                paths: 386,
                derivations: 7,
                download_bytes: 466_616_320,
                unpacked_bytes: 0,
            },
            paths_done,
            drvs_done,
            bytes_done: 53_687_091,
            current: Some("firefox".into()),
            phase: Some("buildPhase".into()),
            failed: 0,
        }
    }

    #[test]
    fn progress_renders_counts_bytes_and_the_current_build() {
        let p = progress(120, 3);
        assert_eq!(p.percent(), 31);
        assert_eq!(
            p.line(),
            "Building 31% \u{00b7} 120/386 paths \u{00b7} 3/7 built"
        );
        assert_eq!(
            p.detail(),
            "Building 31% \u{00b7} 120/386 paths \u{00b7} 3/7 built\n51.2 MiB of 445.0 MiB downloaded\nfirefox (buildPhase)"
        );
        // Overshoot (nix counted something the plan did not) is clamped.
        assert_eq!(progress(400, 9).percent(), 100);
        assert!(progress(400, 9).line().contains("386/386 paths"));
    }

    #[test]
    fn progress_omits_what_the_plan_has_none_of() {
        let mut p = progress(0, 0);
        p.plan.derivations = 0;
        p.plan.download_bytes = 0;
        p.current = None;
        assert_eq!(p.line(), "Building 0% \u{00b7} 0/386 paths");
        assert_eq!(p.detail(), p.line());
    }
}
