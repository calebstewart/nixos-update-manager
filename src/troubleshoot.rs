//! Turning a failure into something a person (or an agent) can work with.
//!
//! When a check, build or apply fails, the anyhow chain already carries the failing
//! command's stderr, but it only ever reached the journal and a truncated
//! tooltip. This module records the failure, renders it into one deterministic
//! Markdown report, and opens that report in the user's terminal -- either in
//! their editor, or as the opening prompt of a Claude Code session rooted in
//! the flake checkout.
//!
//! The report is written when the user asks for it, not when the failure
//! happened, so the environment it describes -- git state, the journal -- is
//! the state they are about to debug.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{anyhow, bail, Context, Result};

use crate::config::Config;
use crate::ApplyMode;

/// How many lines of our own journal to quote.
const LOG_LINES: &str = "150";

/// Ceilings for the two sections that quote something unbounded. A failing
/// `nix build` puts its whole log in both the error chain and the journal, and
/// a report nobody can read through is not worth writing.
const MAX_ERROR: usize = 32 * 1024;
const MAX_LOG: usize = 24 * 1024;

/// Which operation was running when the failure happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Check,
    Build,
    Apply(ApplyMode),
}

impl Operation {
    fn describe(self) -> String {
        match self {
            Operation::Check => "update check".to_string(),
            Operation::Build => "build".to_string(),
            Operation::Apply(mode) => format!("apply ({})", mode.describe()),
        }
    }

    /// The closing section of the report: what the daemon was doing, and the
    /// guards that shape what a fix is allowed to look like.
    fn guidance(self, main: &str) -> String {
        match self {
            Operation::Check => {
                format!(
                    "The check runs entirely in the worktree above and builds nothing: it \
                 resets the branch onto `{main}`, runs `nix flake update`, \
                 evaluates the old and new `environment.systemPackages` and \
                 `home.packages`, and dry-runs a build of the two installables listed \
                 above. Nothing was applied and `{main}` was not touched, so the failure \
                 is either in the git bookkeeping or in evaluating one of those -- try \
                 `nix eval` or `nix build --dry-run` on the one that failed by hand \
                 from the worktree."
                )
            }
            Operation::Build => {
                format!(
                    "The build runs in the worktree above, against the updated lock file, \
                 and writes its result to the two out-links under the cache directory. \
                 Nothing was applied and `{main}` was not touched. The error above ends \
                 with the last lines nix printed; try building the installable that \
                 failed by hand from the worktree, which also shows the full build log."
                )
            }
            Operation::Apply(_) => {
                format!(
                    "The apply is idempotent by design: the OS half is skipped when the \
                 system profile already points at the new generation, and the home \
                 half when the home-manager profile does, so retrying is safe and \
                 resumes rather than repeats. The OS half runs through `run0`, or through \
                 `nixos-update-apply@.service` when the NixOS module installed it (its \
                 failures are in `journalctl -u 'nixos-update-apply@*'`); both escalate \
                 via polkit, and the lock bump is fast-forwarded into \
                 `{main}` before home activation -- because activating home can restart \
                 this very daemon. Work out which of those three steps the error \
                 above came from before changing anything."
                )
            }
        }
    }
}

/// A recorded failure. Held in memory by the worker only: it quotes the current
/// boot's journal, so persisting it across a restart would describe a session
/// that no longer exists.
#[derive(Debug, Clone)]
pub struct ErrorReport {
    pub operation: Operation,
    /// When the failure happened, as opposed to when the report was written.
    pub when: String,
    /// The full anyhow chain, deliberately not truncated the way the tooltip's
    /// copy is.
    pub message: String,
}

impl ErrorReport {
    pub fn new(operation: Operation, message: String) -> Self {
        Self {
            operation,
            when: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            message,
        }
    }
}

/// What to open the report in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The user's editor.
    Report,
    /// A Claude Code session in the flake checkout.
    Claude,
}

/// Render the report and write it to [`Config::troubleshoot_file`].
pub fn write(cfg: &Config, report: &ErrorReport) -> Result<PathBuf> {
    let path = cfg.troubleshoot_file();
    std::fs::write(&path, render(cfg, report))
        .with_context(|| format!("writing {}", path.display()))?;
    log::info!("wrote failure report to {}", path.display());
    Ok(path)
}

/// The Strata CLI, resolved from PATH: it has to be the one that matches the
/// running Strata, so unlike Claude it is not pinned to a store path.
const STRATA: &str = "strata";

/// Open a written report. "Open failure report" always goes to the terminal.
/// "Troubleshoot with Claude" on the Strata frontend starts a hosted agent
/// first, and falls back to the terminal session if that cannot be done -- so
/// with no terminal either, the error that reaches the caller is the one that
/// becomes the notification.
pub fn open(cfg: &Config, action: Action, report: &ErrorReport, path: &Path) -> Result<()> {
    if action == Action::Claude && cfg.frontend.is_strata() {
        let spawn = || {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            spawn_agent(STRATA, cfg, report, &text)
        };
        return spawn_or_terminal(spawn, || launch(cfg, action, path));
    }
    launch(cfg, action, path)
}

/// The fallback order, apart from the processes: the agent first, the
/// terminal if it failed, and both failures in the error if that fails too.
fn spawn_or_terminal(
    spawn: impl FnOnce() -> Result<()>,
    terminal: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Err(spawn_err) = spawn() else {
        return Ok(());
    };
    log::warn!("could not start a Strata agent ({spawn_err:#}); trying the terminal");
    terminal().map_err(|err| err.context(format!("the Strata agent failed too: {spawn_err:#}")))
}

/// The word an operation goes by in an agent's title and branch name.
fn slug(op: Operation) -> &'static str {
    match op {
        Operation::Check => "check",
        Operation::Build => "build",
        Operation::Apply(_) => "apply",
    }
}

/// `strata agent spawn`'s arguments. `--name` is `troubleshoot-<operation>-MMDD`
/// (Strata adds `-2`, `-3` for a taken one), and the prompt follows `--` so a
/// report that starts with a dash is never read as a flag.
fn agent_argv(op: Operation, mmdd: &str, prompt: String) -> Vec<String> {
    let slug = slug(op);
    vec![
        "agent".to_string(),
        "spawn".to_string(),
        "--title".to_string(),
        format!("NixOS update failed: {slug}"),
        "--name".to_string(),
        format!("troubleshoot-{slug}-{mmdd}"),
        "--".to_string(),
        prompt,
    ]
}

/// The first prompt of the hosted agent. The report is inline: the agent has
/// no `--add-dir`, and reading the cache directory would wait on a permission
/// prompt.
fn agent_prompt(report_text: &str) -> String {
    format!(
        "A nixos-update-manager daemon build, apply or check of a flake update failed in \
         this NixOS configuration. The daemon's failure report is below: the error, \
         git status, the branch revs and the daemon's journal, as of when you were \
         asked.\n\nFind the cause and propose a fix. Don't apply the update or run \
         switch-to-configuration; the daemon does that.\n\n{report_text}"
    )
}

/// Run `<program> agent spawn` with the flake checkout as its working
/// directory -- Strata picks the repository, and so the project, from there.
fn spawn_agent(program: &str, cfg: &Config, report: &ErrorReport, text: &str) -> Result<()> {
    if !cfg.flake.is_dir() {
        bail!("flake checkout {} does not exist", cfg.flake.display());
    }
    let mmdd = chrono::Local::now().format("%m%d").to_string();
    let argv = agent_argv(report.operation, &mmdd, agent_prompt(text));
    log::info!(
        "starting a Strata agent: {program} {:?}",
        &argv[..argv.len() - 1]
    );
    let output = Command::new(program)
        .args(&argv)
        .current_dir(&cfg.flake)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} agent spawn failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Open a written report, in a terminal of its own.
fn launch(cfg: &Config, action: Action, report: &Path) -> Result<()> {
    let terminal = cfg
        .terminal
        .as_ref()
        .ok_or_else(|| anyhow!("no terminal is configured; pass --terminal"))?;

    // The terminal is spawned in the flake checkout, so a missing one fails
    // the spawn with an ENOENT that reads as if the terminal were missing.
    if !cfg.flake.is_dir() {
        bail!("flake checkout {} does not exist", cfg.flake.display());
    }

    let inner = inner_argv(cfg, action, report);

    log::info!("opening {terminal} for {inner:?}");
    let mut child = Command::new(terminal)
        .args(&cfg.terminal_args)
        .args(&inner)
        .current_dir(&cfg.flake)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to run {terminal}"))?;

    // Nothing waits on these otherwise, and a session's worth of closed
    // troubleshooting windows would pile up as zombies.
    std::thread::spawn(move || {
        if let Err(err) = child.wait() {
            log::warn!("terminal wait failed: {err}");
        }
    });
    Ok(())
}

/// What to run inside the terminal.
fn inner_argv(cfg: &Config, action: Action, report: &Path) -> Vec<String> {
    match action {
        Action::Report => vec![cfg.editor.clone(), report.display().to_string()],
        Action::Claude => vec![
            cfg.claude.clone(),
            // The report lives in the cache directory, outside the flake
            // checkout the session is rooted in.
            "--add-dir".to_string(),
            cfg.cache_dir.display().to_string(),
            // `--add-dir` takes *directories...*, so without this the prompt is
            // read as another directory and the session opens with nothing
            // submitted.
            "--".to_string(),
            prompt(report),
        ],
    }
}

/// The opening turn of the Claude session. A positional prompt starts an
/// interactive session with it already submitted; the report is named in prose
/// rather than with an `@` reference, which is a CLAUDE.md import syntax and
/// not a documented feature of the prompt itself.
fn prompt(report: &Path) -> String {
    format!(
        "The nixos-update-manager daemon just failed. Read the failure report at {} \
         -- it has the error, the configuration it ran with, the git state and the \
         daemon's own log -- then investigate this flake checkout and work out what \
         broke and how to fix it. Do not change anything until we agree on the cause.",
        report.display()
    )
}

fn render(cfg: &Config, report: &ErrorReport) -> String {
    let flake = cfg.flake.display().to_string();
    let worktree = cfg.worktree().display().to_string();

    let mut out = String::new();
    out.push_str("# nixos-update-manager failure\n\n");
    out.push_str(&format!(
        "Written {} by nixos-update-manager {}.\n\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        env!("CARGO_PKG_VERSION"),
    ));

    out.push_str("## Operation\n\n");
    out.push_str(&format!("- Operation: {}\n", report.operation.describe()));
    out.push_str(&format!("- Failed at: {}\n\n", report.when));

    out.push_str("## Error\n\n```text\n");
    out.push_str(&elide(report.message.trim_end(), MAX_ERROR));
    out.push_str("\n```\n\n");

    out.push_str("## Configuration\n\n");
    out.push_str("| Key | Value |\n| --- | --- |\n");
    let profile = match cfg.home_profile() {
        Some(path) => path.display().to_string(),
        None => "none found".to_string(),
    };
    let cache_dir = cfg.cache_dir.display().to_string();
    let system_installable = cfg.system_installable();
    let home_installable = cfg.home_installable();
    for (key, value) in [
        ("flake", flake.as_str()),
        ("worktree", worktree.as_str()),
        ("main branch", cfg.main_branch.as_str()),
        ("branch", cfg.branch.as_str()),
        ("host", cfg.host.as_str()),
        ("user", cfg.user.as_str()),
        ("cache dir", cache_dir.as_str()),
        ("system installable", system_installable.as_str()),
        ("home installable", home_installable.as_str()),
        ("home profile", profile.as_str()),
    ] {
        out.push_str(&format!("| {key} | `{value}` |\n"));
    }
    out.push('\n');

    out.push_str("## Repository\n\n```text\n");
    out.push_str(&capture(
        "git",
        &["-C", &flake, "status", "--short", "--branch"],
    ));
    out.push_str(&capture("git", &["-C", &flake, "log", "--oneline", "-5"]));
    out.push_str(&capture(
        "git",
        &["-C", &flake, "rev-parse", &cfg.main_branch, &cfg.branch],
    ));
    out.push_str(&capture(
        "git",
        &["-C", &worktree, "status", "--short", "--branch"],
    ));
    out.push_str("```\n\n");

    out.push_str("## Daemon log\n\n```text\n");
    out.push_str(&elide(&journal(), MAX_LOG));
    out.push_str("```\n\n");

    out.push_str("## What to investigate\n\n");
    out.push_str(&report.operation.guidance(&cfg.main_branch));
    out.push('\n');
    out
}

/// The daemon's own journal. Selecting on the invocation id gets exactly this
/// run of the unit; a bare `cargo run` has no invocation, so fall back to the
/// syslog identifier env_logger's stderr is tagged with.
fn journal() -> String {
    match std::env::var("INVOCATION_ID") {
        Ok(id) if !id.is_empty() => capture(
            "journalctl",
            &[
                "--user",
                &format!("_SYSTEMD_INVOCATION_ID={id}"),
                "-n",
                LOG_LINES,
                "--no-pager",
            ],
        ),
        _ => capture(
            "journalctl",
            &[
                "--user",
                "-t",
                "nixos-update-manager",
                "-n",
                LOG_LINES,
                "--no-pager",
            ],
        ),
    }
}

/// Bound a section, keeping both ends: the head is our own framing of what
/// failed, the tail is where a build log actually says why.
fn elide(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let head_end = floor_boundary(text, max / 4);
    let tail_start = ceil_boundary(text, text.len() - (max - max / 4));
    format!(
        "{}\n[\u{2026} {} bytes elided; the full text is in the journal \u{2026}]\n{}",
        &text[..head_end],
        tail_start - head_end,
        &text[tail_start..]
    )
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn ceil_boundary(text: &str, mut at: usize) -> usize {
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// Run a command and quote it whatever it does. Unlike the wrappers in
/// `updater::{git,nix}` this never fails: a report that dropped the output of
/// the command that went wrong would be missing the interesting part.
fn capture(prog: &str, args: &[&str]) -> String {
    let mut out = format!("$ {prog} {}\n", args.join(" "));
    match Command::new(prog).args(args).output() {
        Ok(output) => {
            if !output.status.success() {
                out.push_str(&format!("[{}]\n", output.status));
            }
            for stream in [&output.stdout, &output.stderr] {
                let text = String::from_utf8_lossy(stream);
                let text = text.trim_end();
                if !text.is_empty() {
                    out.push_str(text);
                    out.push('\n');
                }
            }
        }
        Err(err) => out.push_str(&format!("[could not run: {err}]\n")),
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            flake: PathBuf::from("/home/u/nixos"),
            host: "host".to_string(),
            user: "u".to_string(),
            branch: "nixos-update".to_string(),
            main_branch: "main".to_string(),
            cache_dir: PathBuf::from("/home/u/.cache/nixos-update-manager"),
            icon_dir: None,
            terminal: Some("alacritty".to_string()),
            terminal_args: vec!["-e".to_string()],
            editor: "nvim".to_string(),
            claude: "claude".to_string(),
            review_dialog: None,
            check_interval: None,
            auto_build: false,
            remote: None,
            auto_push: false,
            quiet_inputs: Vec::new(),
            frontend: crate::config::Frontend::Tray,
            booted_system: PathBuf::from("/run/booted-system"),
        }
    }

    /// `--add-dir` is variadic, so the prompt has to sit past a `--` or Claude
    /// reads it as another directory and opens an empty session -- which looks
    /// like the seeding simply not working.
    #[test]
    fn claude_prompt_is_separated_from_add_dir() {
        let argv = inner_argv(&cfg(), Action::Claude, Path::new("/tmp/report.md"));
        let separator = argv.iter().position(|a| a == "--").expect("no -- in argv");
        let prompt = argv.len() - 1;
        assert_eq!(separator, prompt - 1, "the prompt must follow -- directly");
        assert!(argv[prompt].contains("/tmp/report.md"));
    }

    #[test]
    fn agent_spawn_argv_names_the_operation_and_ends_with_the_prompt() {
        let argv = agent_argv(Operation::Build, "1227", "P".to_string());
        assert_eq!(
            argv,
            [
                "agent",
                "spawn",
                "--title",
                "NixOS update failed: build",
                "--name",
                "troubleshoot-build-1227",
                "--",
                "P"
            ]
        );
        let apply = agent_argv(Operation::Apply(ApplyMode::HomeOnly), "0101", String::new());
        assert_eq!(apply[5], "troubleshoot-apply-0101");
    }

    #[test]
    fn agent_prompt_carries_the_report_after_the_preamble() {
        let prompt = agent_prompt("# nixos-update-manager failure\n\nboom");
        assert!(prompt.starts_with("A nixos-update-manager daemon"));
        assert!(prompt.contains("Don't apply the update or run switch-to-configuration"));
        assert!(prompt.ends_with("# nixos-update-manager failure\n\nboom"));
    }

    /// Runs a stand-in for `strata` that records its argv and cwd.
    #[test]
    fn spawn_runs_strata_in_the_checkout_with_the_report_inline() {
        let dir = crate::test_support::scratch_dir("troubleshoot-spawn");
        let flake = dir.join("flake");
        std::fs::create_dir_all(&flake).unwrap();
        let log = dir.join("log");
        let fake = dir.join("strata");
        crate::test_support::write_executable(
            &fake,
            &format!(
                "#!/bin/sh\npwd > {log}\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> {log}\n",
                log = log.display()
            ),
        );
        let mut cfg = cfg();
        cfg.flake = flake.clone();
        cfg.frontend = crate::config::Frontend::Strata;
        let report = ErrorReport::new(Operation::Check, "boom".to_string());
        spawn_agent(fake.to_str().unwrap(), &cfg, &report, "REPORT-TEXT").unwrap();

        let logged = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(
            std::fs::canonicalize(lines[0]).unwrap(),
            std::fs::canonicalize(&flake).unwrap()
        );
        assert_eq!(&lines[1..3], ["agent", "spawn"]);
        assert!(logged.contains("NixOS update failed: check"));
        assert!(logged.contains("REPORT-TEXT"));

        // A non-zero exit is an error carrying strata's stderr.
        let failing = dir.join("strata-fails");
        crate::test_support::write_executable(&failing, "#!/bin/sh\necho nope >&2\nexit 3\n");
        let err = spawn_agent(failing.to_str().unwrap(), &cfg, &report, "x").unwrap_err();
        assert!(format!("{err:#}").contains("nope"), "{err:#}");
        // A missing binary is one too.
        assert!(spawn_agent("/nonexistent/strata", &cfg, &report, "x").is_err());
    }

    #[test]
    fn fallback_goes_agent_then_terminal_then_error() {
        use std::cell::Cell;
        let terminal_ran = Cell::new(false);
        // Agent works: the terminal is never touched.
        spawn_or_terminal(
            || Ok(()),
            || {
                terminal_ran.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!terminal_ran.get());
        // Agent fails: the terminal runs.
        spawn_or_terminal(
            || Err(anyhow!("no strata")),
            || {
                terminal_ran.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(terminal_ran.get());
        // Both fail: the error names both.
        let err = spawn_or_terminal(
            || Err(anyhow!("no strata")),
            || Err(anyhow!("no terminal is configured")),
        )
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("no strata") && text.contains("no terminal"),
            "{text}"
        );
    }

    #[test]
    fn report_opens_in_the_editor() {
        let argv = inner_argv(&cfg(), Action::Report, Path::new("/tmp/report.md"));
        assert_eq!(argv, vec!["nvim".to_string(), "/tmp/report.md".to_string()]);
    }

    /// The report is what someone debugs from; naming a branch that does not
    /// exist on their checkout would send them looking for it.
    #[test]
    fn guidance_names_the_configured_main_branch() {
        for op in [
            Operation::Check,
            Operation::Build,
            Operation::Apply(ApplyMode::Full),
        ] {
            let text = op.guidance("trunk");
            assert!(text.contains("`trunk`"), "{text}");
            assert!(!text.contains("`main`"), "{text}");
        }
    }
}
