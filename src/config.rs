use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;

/// With no subcommand this is the daemon; `status`, `check` and `build` are
/// clients of a running one, over its control interface (`client.rs`). The
/// daemon's flags are accepted before a subcommand and ignored by it, so
/// `--flake` -- required for the daemon -- is not required there.
#[derive(Parser, Debug)]
#[command(
    name = "nixos-update-manager",
    version,
    about,
    subcommand_negates_reqs = true
)]
pub struct Args {
    #[command(subcommand)]
    pub request: Option<crate::client::Request>,

    /// Git checkout of the flake to update and merge back into
    #[arg(long, env = "NIXOS_UPDATE_FLAKE", required = true)]
    flake: Option<PathBuf>,

    /// Flake attribute name of this machine (defaults to the hostname)
    #[arg(long, env = "NIXOS_UPDATE_HOST")]
    host: Option<String>,

    /// User name of the homeConfigurations attribute (defaults to $USER)
    #[arg(long, env = "NIXOS_UPDATE_USER")]
    user: Option<String>,

    /// Branch the update check builds on
    #[arg(long, env = "NIXOS_UPDATE_BRANCH", default_value = "nixos-update")]
    branch: String,

    /// The checkout's own branch: what a check builds from and what a
    /// successful apply fast-forwards to the update
    #[arg(long, env = "NIXOS_UPDATE_MAIN_BRANCH", default_value = "main")]
    main_branch: String,

    /// Directory for the worktree, build out-links and persisted state
    #[arg(long, env = "NIXOS_UPDATE_CACHE_DIR")]
    cache_dir: Option<PathBuf>,

    /// Icon-theme root holding the rendered status icons. Set by the wrapper;
    /// without it the tray falls back to the ambient icon theme's names.
    #[arg(long, env = "NIXOS_UPDATE_ICON_DIR")]
    icon_dir: Option<PathBuf>,

    /// Terminal emulator the troubleshooting entries open in (defaults to
    /// $TERMINAL). Without one, those entries are not offered at all.
    #[arg(long, env = "NIXOS_UPDATE_TERMINAL")]
    terminal: Option<String>,

    /// Argument that makes the terminal run a command, repeatable. Passing any
    /// replaces the default, so a terminal taking the command positionally is
    /// spelled `--terminal-arg ""`. Values here are almost always flags, hence
    /// allow_hyphen_values -- without it clap reads `-e` as an option of ours.
    /// The environment variable is comma-separated, like the quiet inputs; the
    /// flag splits on commas too, so an argument cannot contain one.
    #[arg(
        long,
        env = "NIXOS_UPDATE_TERMINAL_ARG",
        default_value = "-e",
        allow_hyphen_values = true,
        value_delimiter = ','
    )]
    terminal_arg: Vec<String>,

    /// Editor the failure report opens in (defaults to $EDITOR, then nvim)
    #[arg(long, env = "NIXOS_UPDATE_EDITOR")]
    editor: Option<String>,

    /// Claude Code executable used by the troubleshooting session
    #[arg(long, env = "NIXOS_UPDATE_CLAUDE", default_value = "claude")]
    claude: String,

    /// The review dialog binary. Defaults to `nixos-update-review` sitting
    /// next to this executable, which is where the crate's second [[bin]]
    /// lands -- so the daemon and the dialog can never come from different
    /// generations. Without one, the Review entry is not offered.
    #[arg(long, env = "NIXOS_UPDATE_REVIEW_DIALOG")]
    review_dialog: Option<PathBuf>,

    /// Check for updates on this interval without being asked ("6h", "30m",
    /// "1h30m"). A check evaluates only; it downloads and builds nothing
    /// unless --auto-build is also given. Off when absent.
    #[arg(long, env = "NIXOS_UPDATE_CHECK_INTERVAL", value_parser = parse_span)]
    check_interval: Option<Duration>,

    /// Build an update as soon as a scheduled check finds one. Applying is
    /// never automatic.
    #[arg(long, env = "NIXOS_UPDATE_AUTO_BUILD")]
    auto_build: bool,

    /// Git remote a check fetches the main branch from first. When the
    /// remote's main branch is ahead and fast-forwards from the local one,
    /// that is the update, and no `nix flake update` runs. An empty name
    /// turns fetching off; a remote the checkout does not have, or one that
    /// cannot be reached, leaves the check local.
    #[arg(long, env = "NIXOS_UPDATE_REMOTE", default_value = "origin")]
    remote: String,

    /// After a successful apply has merged the update, push the main branch
    /// to --remote, fast-forward only. A failed push is a caveat on the
    /// "Update applied" notification.
    #[arg(long, env = "NIXOS_UPDATE_AUTO_PUSH")]
    auto_push: bool,

    /// Flake input whose movement alone is not worth a notification,
    /// repeatable: one you develop yourself and commit to all day. It is
    /// still updated, checked and (with --auto-build) built, and the tray
    /// still shows the update; a scheduled check just stays silent when
    /// nothing else moved. Covers the input's own inputs too ("NAME/...").
    /// A check from the tray always reports.
    #[arg(
        long = "quiet-input",
        value_name = "NAME",
        env = "NIXOS_UPDATE_QUIET_INPUTS",
        value_delimiter = ','
    )]
    quiet_input: Vec<String>,

    /// Where the daemon shows itself: a StatusNotifierItem in the tray, or a
    /// tile in Strata's overlay. The Strata tile falls back to the tray item
    /// when it is denied or Strata is not running.
    #[arg(
        long,
        env = "NIXOS_UPDATE_FRONTEND",
        value_enum,
        default_value_t = Frontend::Tray
    )]
    frontend: Frontend,
}

/// The daemon's UI. Notifications are the same on both; what differs is the
/// persistent surface the user acts from.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frontend {
    /// A StatusNotifierItem with a contextual menu (`tray.rs`).
    Tray,
    /// One tile in Strata's overlay (`strata.rs`).
    Strata,
}

impl Frontend {
    /// For code that words things differently on Strata -- a notification
    /// pointing at the tile rather than the tray, say.
    pub fn is_strata(self) -> bool {
        self == Frontend::Strata
    }
}

/// The quiet-input names as given, cleaned: surrounding whitespace and a
/// trailing `/` dropped, empties (`--quiet-input ""`, a stray comma) removed.
pub fn quiet_inputs(raw: Vec<String>) -> Vec<String> {
    raw.into_iter()
        .map(|name| name.trim().trim_end_matches('/').to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

/// "6h", "30m", "90s", "1h30m", "2d": a run of `<number><unit>` pairs. Rejects
/// zero, so an interval is always a real one.
pub fn parse_span(text: &str) -> Result<Duration, String> {
    let mut total = Duration::ZERO;
    let mut number = String::new();
    let mut any = false;
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let value: u64 = number
            .parse()
            .map_err(|_| format!("expected a number before '{c}' in {text:?}"))?;
        number.clear();
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            other => {
                return Err(format!(
                    "unknown unit '{other}' in {text:?}; use s, m, h or d"
                ))
            }
        };
        total = value
            .checked_mul(unit)
            .and_then(|secs| total.checked_add(Duration::from_secs(secs)))
            .ok_or_else(|| format!("{text:?} is too long a time span"))?;
        any = true;
    }
    if !number.is_empty() {
        return Err(format!("{text:?} ends without a unit; use s, m, h or d"));
    }
    if !any || total.is_zero() {
        return Err(format!("{text:?} is not a positive time span"));
    }
    Ok(total)
}

#[derive(Debug, Clone)]
pub struct Config {
    pub flake: PathBuf,
    pub host: String,
    pub user: String,
    pub branch: String,
    /// The branch updates are checked against and merged into.
    pub main_branch: String,
    pub cache_dir: PathBuf,
    pub icon_dir: Option<PathBuf>,
    /// None disables the troubleshooting entries: there is nothing to open
    /// them in.
    pub terminal: Option<String>,
    pub terminal_args: Vec<String>,
    pub editor: String,
    pub claude: String,
    /// None disables the Review entry: there is no dialog to open.
    pub review_dialog: Option<PathBuf>,
    /// None means checks happen only when asked from the tray.
    pub check_interval: Option<Duration>,
    pub auto_build: bool,
    /// Inputs whose movement alone a scheduled check does not announce.
    pub quiet_inputs: Vec<String>,
    /// The remote a check fetches from and an apply pushes to; None checks
    /// locally only.
    pub remote: Option<String>,
    /// Push the main branch to `remote` after an apply merges the update.
    pub auto_push: bool,
    pub frontend: Frontend,
    /// What the machine booted, which a kernel change is judged against
    /// (#14). Always `/run/booted-system` in the daemon; a field rather than
    /// a constant only so the tests can point it at a link tree of their own
    /// without holding the environment lock. Not a flag: there is nothing
    /// else it could sensibly be on a running system.
    pub booted_system: PathBuf,
}

/// Find the review dialog next to our own executable.
///
/// This works under makeWrapper too: the wrapper leaves the real binary as
/// `$out/bin/.nixos-update-manager-wrapped`, i.e. the same directory -- unlike
/// the privileged apply helper, which has to climb out to libexec.
fn sibling_dialog() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join("nixos-update-review");
    candidate.exists().then_some(candidate)
}

/// Refuse a value that is not the name of a local branch. The name reaches
/// `rev-parse`, `worktree add` and a `fetch .` refspec, which accept any
/// revision: `HEAD` or `origin/trunk` would check fine and then make the
/// apply create a stray local branch of that name while the user's real
/// branch never got the lock.
fn check_branch_name(flag: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("{flag} must not be empty");
    }
    if name == "HEAD" || name.starts_with("refs/") || name.starts_with('-') {
        bail!("{flag} '{name}' is not a local branch name");
    }
    let out = std::process::Command::new("git")
        .args(["check-ref-format", "--branch", name])
        .output()
        .context("failed to run git check-ref-format")?;
    // `--branch` also expands `@{-1}` and friends; the name must be literal.
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != name {
        bail!("{flag} '{name}' is not a valid branch name");
    }
    Ok(())
}

impl Args {
    pub fn resolve(self) -> Result<Config> {
        check_branch_name("--main-branch", &self.main_branch)?;
        if self.main_branch == self.branch {
            bail!(
                "--main-branch and --branch are both '{}'; the update branch must be \
                 a different branch from the one it is merged into",
                self.branch
            );
        }

        let remote = Some(self.remote.trim().to_string()).filter(|r| !r.is_empty());
        if let Some(remote) = &remote {
            // It reaches `git fetch` and `git push` as an argument.
            if remote.starts_with('-') {
                bail!("--remote '{remote}' is not a remote name");
            }
        } else if self.auto_push {
            bail!("--auto-push needs a --remote to push to");
        }

        let home = std::env::var("HOME").context("HOME is not set")?;

        // Required by clap whenever there is no subcommand, which is the
        // only time the daemon resolves its arguments.
        let flake = self.flake.context("--flake is required")?;

        let host = match self.host {
            Some(h) => h,
            None => std::fs::read_to_string("/proc/sys/kernel/hostname")
                .context("failed to read hostname")?
                .trim()
                .to_string(),
        };

        let user = match self.user {
            Some(u) => u,
            None => std::env::var("USER").context("USER is not set")?,
        };

        let cache_dir = self.cache_dir.unwrap_or_else(|| {
            std::env::var("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(&home).join(".cache"))
                .join("nixos-update-manager")
        });

        let terminal = self.terminal.or_else(|| std::env::var("TERMINAL").ok());
        let editor = self
            .editor
            .or_else(|| std::env::var("EDITOR").ok())
            .unwrap_or_else(|| "nvim".to_string());

        Ok(Config {
            flake,
            host,
            user,
            branch: self.branch,
            main_branch: self.main_branch,
            cache_dir,
            icon_dir: self.icon_dir,
            terminal,
            // An empty argument is how a terminal that takes its command
            // positionally is spelled; drop it rather than passing "" on.
            terminal_args: self
                .terminal_arg
                .into_iter()
                .filter(|a| !a.is_empty())
                .collect(),
            editor,
            claude: self.claude,
            review_dialog: self.review_dialog.or_else(sibling_dialog),
            check_interval: self.check_interval,
            auto_build: self.auto_build,
            quiet_inputs: quiet_inputs(self.quiet_input),
            remote,
            auto_push: self.auto_push,
            frontend: self.frontend,
            booted_system: PathBuf::from("/run/booted-system"),
        })
    }
}

#[cfg(test)]
mod span_tests {
    use super::*;

    #[test]
    fn parses_spans() {
        assert_eq!(parse_span("6h"), Ok(Duration::from_secs(6 * 3600)));
        assert_eq!(parse_span("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(parse_span("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_span("1h30m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_span(" 2d "), Ok(Duration::from_secs(2 * 86_400)));
    }

    /// A rejected flag makes the daemon exit 2 in a restart loop, which the
    /// user sees as the tray icon vanishing -- so be precise about why.
    #[test]
    fn rejects_what_is_not_a_positive_span() {
        assert!(parse_span("").is_err());
        assert!(parse_span("0h").is_err());
        assert!(parse_span("15").is_err());
        assert!(parse_span("h").is_err());
        assert!(parse_span("6 hours").is_err());
        assert!(parse_span("1w").unwrap_err().contains("unknown unit"));
        // Overflow is a rejected flag, not a panic.
        assert!(parse_span("99999999999999999999d").is_err());
        assert!(parse_span("999999999999999999d")
            .unwrap_err()
            .contains("too long"));
    }
}

impl Config {
    pub fn worktree(&self) -> PathBuf {
        self.cache_dir.join("worktree")
    }

    pub fn result_system(&self) -> PathBuf {
        self.cache_dir.join("result-system")
    }

    pub fn result_home(&self) -> PathBuf {
        self.cache_dir.join("result-home")
    }

    pub fn state_file(&self) -> PathBuf {
        self.cache_dir.join("state.json")
    }

    /// Where the failure report is written. One stable path, overwritten on
    /// every troubleshooting request, so it survives a daemon restart and can
    /// be reopened by hand.
    pub fn troubleshoot_file(&self) -> PathBuf {
        self.cache_dir.join("troubleshoot.md")
    }

    /// Where the home activation's output goes. Overwritten by every
    /// activation, and quoted when one fails.
    pub fn home_activation_log(&self) -> PathBuf {
        self.cache_dir.join("home-activation.log")
    }

    pub fn system_installable(&self) -> String {
        format!(
            "{}#nixosConfigurations.{}.config.system.build.toplevel",
            self.worktree().display(),
            self.host
        )
    }

    pub fn home_installable(&self) -> String {
        format!(
            "{}#homeConfigurations.\"{}@{}\".activationPackage",
            self.worktree().display(),
            self.user,
            self.host
        )
    }

    /// The package lists a check compares by evaluation alone, before anything
    /// is built.
    pub fn system_roots_installable(&self) -> String {
        format!(
            "{}#nixosConfigurations.{}.config.environment.systemPackages",
            self.worktree().display(),
            self.host
        )
    }

    pub fn home_roots_installable(&self) -> String {
        format!(
            "{}#homeConfigurations.\"{}@{}\".config.home.packages",
            self.worktree().display(),
            self.user,
            self.host
        )
    }

    /// The current home-manager profile, if one exists. Standalone
    /// home-manager has moved this over time, so probe both locations.
    pub fn home_profile(&self) -> Option<PathBuf> {
        let state_home = std::env::var("XDG_STATE_HOME")
            .map(PathBuf::from)
            .ok()
            .or_else(|| {
                std::env::var("HOME")
                    .map(|h| PathBuf::from(h).join(".local/state"))
                    .ok()
            })?;

        let candidates = [
            state_home.join("nix/profiles/home-manager"),
            PathBuf::from("/nix/var/nix/profiles/per-user")
                .join(&self.user)
                .join("home-manager"),
        ];
        candidates.into_iter().find(|p| p.exists())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_inputs_are_repeatable_and_comma_separated() {
        let _guard = crate::test_support::env_lock();
        let args = Args::parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--quiet-input",
            "a",
            "--quiet-input",
            "b,c",
        ]);
        assert_eq!(args.quiet_input, ["a", "b", "c"]);
        let none = Args::parse_from(["nixos-update-manager", "--flake", "/x"]);
        assert!(none.quiet_input.is_empty());
    }

    #[test]
    fn quiet_input_names_are_cleaned() {
        let raw = vec![" a ".into(), "b/".into(), "".into()];
        assert_eq!(quiet_inputs(raw), ["a", "b"]);
    }

    /// `-e` is a *value*, not a flag of ours. Without `allow_hyphen_values`
    /// clap rejects the very default it is given, and the daemon exits 2 in a
    /// restart loop -- which looks from the outside like the tray icon simply
    /// disappearing. Nothing else checks that the default and the parser agree.
    #[test]
    fn terminal_args_may_start_with_a_hyphen() {
        let _guard = crate::test_support::env_lock();
        let args = Args::parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--terminal-arg",
            "-e",
        ]);
        assert_eq!(args.terminal_arg, vec!["-e".to_string()]);

        let defaulted = Args::parse_from(["nixos-update-manager", "--flake", "/x"]);
        assert_eq!(defaulted.terminal_arg, vec!["-e".to_string()]);
    }

    /// The default is what every existing install already uses, and the flag
    /// has to reach the field.
    #[test]
    fn main_branch_defaults_to_main() {
        let _guard = crate::test_support::env_lock();
        let args = Args::parse_from(["nixos-update-manager", "--flake", "/x"]);
        assert_eq!(args.main_branch, "main");
        let args = Args::parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--main-branch",
            "trunk",
        ]);
        assert_eq!(args.main_branch, "trunk");
    }

    /// With both names equal the worktree would `worktree add -B` and later
    /// `reset --hard` the user's own branch: the one misconfiguration that
    /// destroys work, so it is refused before anything touches git.
    #[test]
    fn the_main_branch_and_the_update_branch_must_differ() {
        let _guard = crate::test_support::env_lock();
        let args = Args::parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--host",
            "h",
            "--user",
            "u",
            "--cache-dir",
            "/tmp/x",
            "--main-branch",
            "nixos-update",
        ]);
        let err = args.resolve().unwrap_err();
        assert!(format!("{err:#}").contains("--main-branch"), "{err:#}");
    }

    /// Names that git would accept as a revision but that are not a local
    /// branch must be refused: the apply would otherwise create a stray
    /// branch of that name and report success with the lock unmerged.
    #[test]
    fn a_main_branch_that_is_not_a_branch_name_is_refused() {
        let _guard = crate::test_support::env_lock();
        for bad in ["HEAD", "refs/heads/trunk", "-x", "a..b", "@{-1}", "x y"] {
            let args = Args::parse_from([
                "nixos-update-manager",
                "--flake",
                "/x",
                "--host",
                "h",
                "--user",
                "u",
                "--cache-dir",
                "/tmp/x",
                &format!("--main-branch={bad}"),
            ]);
            let err = args.resolve().unwrap_err();
            assert!(
                format!("{err:#}").contains("--main-branch"),
                "{bad}: {err:#}"
            );
        }
    }

    /// Every flag has an environment equivalent (CLAUDE.md's first
    /// convention). The three that lacked one are set here the way the unit
    /// would set them, and the flag still wins over the variable.
    #[test]
    fn branch_cache_dir_and_terminal_arg_read_the_environment() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var("NIXOS_UPDATE_BRANCH", "bump");
        std::env::set_var("NIXOS_UPDATE_CACHE_DIR", "/tmp/cache-from-env");
        std::env::set_var("NIXOS_UPDATE_TERMINAL_ARG", "--title=x,-e");
        let from_env = Args::parse_from(["nixos-update-manager", "--flake", "/x"]);
        let flagged = Args::parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--branch",
            "other",
            "--cache-dir",
            "/tmp/cache-from-flag",
            "--terminal-arg",
            "-x",
        ]);
        std::env::remove_var("NIXOS_UPDATE_BRANCH");
        std::env::remove_var("NIXOS_UPDATE_CACHE_DIR");
        std::env::remove_var("NIXOS_UPDATE_TERMINAL_ARG");

        assert_eq!(from_env.branch, "bump");
        assert_eq!(
            from_env.cache_dir,
            Some(PathBuf::from("/tmp/cache-from-env"))
        );
        assert_eq!(from_env.terminal_arg, ["--title=x", "-e"]);
        assert_eq!(flagged.branch, "other");
        assert_eq!(
            flagged.cache_dir,
            Some(PathBuf::from("/tmp/cache-from-flag"))
        );
        assert_eq!(flagged.terminal_arg, ["-x"]);
    }

    /// `resolve()` is the only thing between the flag and the worker's
    /// `Config`; every worker test builds that by hand.
    #[test]
    fn resolve_carries_the_main_branch_into_the_config() {
        let _guard = crate::test_support::env_lock();
        let args = Args::parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--host",
            "h",
            "--user",
            "u",
            "--cache-dir",
            "/tmp/x",
            "--main-branch",
            "trunk",
        ]);
        if std::env::var_os("HOME").is_none() {
            std::env::set_var("HOME", "/tmp");
        }
        assert_eq!(args.resolve().unwrap().main_branch, "trunk");
    }

    fn resolved(extra: &[&str]) -> Result<Config> {
        let mut argv = vec![
            "nixos-update-manager",
            "--flake",
            "/x",
            "--host",
            "h",
            "--user",
            "u",
            "--cache-dir",
            "/tmp/x",
        ];
        argv.extend_from_slice(extra);
        if std::env::var_os("HOME").is_none() {
            std::env::set_var("HOME", "/tmp");
        }
        Args::parse_from(argv).resolve()
    }

    /// Fetching is on by default, from `origin`; an empty name turns it off.
    #[test]
    fn the_remote_defaults_to_origin_and_an_empty_one_is_none() {
        let _guard = crate::test_support::env_lock();
        let cfg = resolved(&[]).unwrap();
        assert_eq!(cfg.remote.as_deref(), Some("origin"));
        assert!(!cfg.auto_push);
        assert_eq!(
            resolved(&["--remote", "upstream"])
                .unwrap()
                .remote
                .as_deref(),
            Some("upstream")
        );
        assert_eq!(resolved(&["--remote", ""]).unwrap().remote, None);
        assert!(resolved(&["--auto-push"]).unwrap().auto_push);
    }

    /// Pushing with nowhere to push to is a configuration error, not a
    /// caveat on every apply; and a name that git would read as an option is
    /// refused before it reaches `git fetch`.
    #[test]
    fn auto_push_needs_a_remote_and_the_remote_must_be_a_name() {
        let _guard = crate::test_support::env_lock();
        let err = resolved(&["--remote", "", "--auto-push"]).unwrap_err();
        assert!(format!("{err:#}").contains("--auto-push"), "{err:#}");
        let err = resolved(&["--remote=--upload-pack=x"]).unwrap_err();
        assert!(format!("{err:#}").contains("--remote"), "{err:#}");
    }

    /// Both have an environment equivalent, like every other flag.
    #[test]
    fn remote_and_auto_push_read_the_environment() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var("NIXOS_UPDATE_REMOTE", "upstream");
        std::env::set_var("NIXOS_UPDATE_AUTO_PUSH", "true");
        let cfg = resolved(&[]);
        std::env::remove_var("NIXOS_UPDATE_REMOTE");
        std::env::remove_var("NIXOS_UPDATE_AUTO_PUSH");
        let cfg = cfg.unwrap();
        assert_eq!(cfg.remote.as_deref(), Some("upstream"));
        assert!(cfg.auto_push);
    }

    /// The tray stays the default; the Strata tile is asked for by flag or
    /// by the unit's environment.
    #[test]
    fn the_frontend_defaults_to_the_tray_and_reads_the_environment() {
        let _guard = crate::test_support::env_lock();
        assert_eq!(resolved(&[]).unwrap().frontend, Frontend::Tray);
        let cfg = resolved(&["--frontend", "strata"]).unwrap();
        assert!(cfg.frontend.is_strata());
        assert!(Args::try_parse_from([
            "nixos-update-manager",
            "--flake",
            "/x",
            "--frontend",
            "qt"
        ])
        .is_err());
        std::env::set_var("NIXOS_UPDATE_FRONTEND", "strata");
        let from_env = resolved(&[]);
        std::env::remove_var("NIXOS_UPDATE_FRONTEND");
        assert_eq!(from_env.unwrap().frontend, Frontend::Strata);
    }

    /// There is no sensible default for the checkout, so the daemon refuses
    /// to start without one rather than guess at a path.
    #[test]
    fn flake_is_required() {
        let _guard = crate::test_support::env_lock();
        assert!(Args::try_parse_from(["nixos-update-manager"]).is_err());
    }
}
