//! The system half of an apply through `nixos-update-apply@.service` (#13).
//!
//! `run0` starts a transient unit, and polkit is asked before that unit
//! exists, so the prompt can only say "run a program as root". With the
//! NixOS module installed there is a template unit instead, and starting an
//! instance of it is what polkit is asked about -- so the prompt names the
//! unit, and the instance name carries the action and the store path:
//! `nixos-update-apply@switch:<hash>-nixos-system-<host>-<label>.service`.
//!
//! The instance is not escaped, it is *validated*: the store path's
//! basename goes in verbatim, and anything `systemd-escape` would have to
//! change is refused instead. That keeps the prompt readable (an escaped
//! name has a `\x2d` for every `-`), and it means the unit takes `%i`, the
//! raw instance, and unescapes nothing -- see `apply-unit.sh`, which checks
//! the same allowlist again on the privileged side.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::{auth_declined, seam, units_failed_warning, HelperOutcome};

/// The template the NixOS module installs.
pub(super) const TEMPLATE: &str = "nixos-update-apply@.service";

/// What every instance's name starts with.
const PREFIX: &str = "nixos-update-apply@";

/// systemd's limit on a unit name, the suffix included.
const UNIT_NAME_MAX: usize = 255;

/// The unit that runs `action` on `system_path`. Refuses anything the
/// helper would refuse, and anything that cannot be named without escaping.
pub(super) fn unit_name(action: &str, system_path: &str) -> Result<String> {
    if !matches!(action, "switch" | "boot") {
        bail!("refusing unknown system action '{action}'");
    }
    let name = system_path
        .strip_prefix("/nix/store/")
        .filter(|name| !name.is_empty() && name.bytes().all(unescaped))
        .filter(|name| name.contains("-nixos-system-"));
    let Some(name) = name else {
        bail!("refusing to name a unit for '{system_path}': not a NixOS system in /nix/store");
    };
    let unit = format!("{PREFIX}{action}:{name}.service");
    if unit.len() > UNIT_NAME_MAX {
        bail!(
            "the store path '{system_path}' is too long for a unit name ({} of {UNIT_NAME_MAX} \
             characters)",
            unit.len()
        );
    }
    Ok(unit)
}

/// A byte a unit name carries as itself. This is also every byte a NixOS
/// toplevel's name can hold: `networking.hostName` is alphanumerics, `_` and
/// `-`, and `system.nixos.label` adds `:` and `.`.
fn unescaped(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'-')
}

/// Is the template installed? `systemctl cat` on the template reads its
/// unit file and nothing else: no instance is loaded into PID 1 and no
/// polkit question is asked. A missing template is a non-zero exit; a
/// masked one exits 0 but prints only `# Unit <name> is masked.`, so that
/// line is looked for too. Either falls back to `run0`. Asked at every apply
/// rather than once at startup, so installing or removing the module needs
/// no daemon restart.
pub(super) fn installed() -> bool {
    Command::new(systemctl())
        .args(["cat", "--no-pager", TEMPLATE])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("# Unit ") && line.ends_with(" is masked."))
        })
}

/// Start the instance for `action` on `system_path` and wait for it.
///
/// The unit is `Type=oneshot`, so `systemctl start` returns once the helper
/// has exited. What it cannot return is the helper's exit status, which is
/// what tells a finished switch with failed units (4) apart from a clean
/// one. The unit counts 4 as success (`SuccessExitStatus=4`, so a switch
/// that finished never leaves the instance failed and listed by the next
/// one), and a successful `switch` is followed by the same question
/// `switch-to-configuration` asked to decide on 4: which units are failed
/// now. None is a clean switch; some is the status-4 caveat, with the
/// names. `boot` activates nothing, so it never exits 4 and is not asked.
///
/// systemctl's own exit status says nothing about the switch's: a declined
/// prompt is 4 too (`EXIT_NOPERMISSION`), which is why the declined check
/// reads stderr first and no exit code is ever taken for the helper's.
pub(super) fn run(action: &str, system_path: &str) -> Result<HelperOutcome> {
    let unit = unit_name(action, system_path)?;
    log::info!("running system {action} via {unit}");
    let output = Command::new(systemctl())
        .args(["start", &unit])
        .output()
        .context("failed to run systemctl")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        if auth_declined(&stderr) {
            log::warn!("{unit}: authentication declined: {}", stderr.trim());
            return Ok(HelperOutcome::Declined);
        }
        bail!("system {action} failed:\n{}", stderr.trim());
    }
    if action != "switch" {
        return Ok(HelperOutcome::Done { warning: None });
    }
    let failed = match failed_units() {
        Ok(failed) => failed,
        Err(err) => {
            log::warn!("could not list failed units after the switch: {err:#}");
            return Ok(HelperOutcome::Done { warning: None });
        }
    };
    if failed.is_empty() {
        return Ok(HelperOutcome::Done { warning: None });
    }
    // The same line switch-to-configuration prints, so the caveat reads the
    // same whichever path the switch took.
    let warning = units_failed_warning(&format!(
        "warning: the following units failed: {}",
        failed.join(", ")
    ));
    log::warn!("system {action} finished with failed units: {warning}");
    Ok(HelperOutcome::Done {
        warning: Some(warning),
    })
}

/// The units in the `failed` state, by name, leaving out our own instances
/// (the module collects those, but a failure of this very listing is no
/// reason to blame one on the switch).
fn failed_units() -> Result<Vec<String>> {
    let output = Command::new(systemctl())
        .args([
            "list-units",
            "--state=failed",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--full",
        ])
        .output()
        .context("failed to run systemctl list-units")?;
    if !output.status.success() {
        bail!(
            "systemctl list-units failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| !unit.starts_with(PREFIX))
        .map(str::to_string)
        .collect())
}

/// Resolved from PATH, never the wrapper, for the reason `run0` is: it has
/// to talk to the running system's PID 1, and on NixOS the session's PATH
/// carries that system's own systemd. `NIXOS_UPDATE_SYSTEMCTL` in the tests.
fn systemctl() -> PathBuf {
    seam("NIXOS_UPDATE_SYSTEMCTL", "systemctl")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Output;

    const SYSTEM: &str =
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-laptop-26.05.20261201.abcdef0";

    #[test]
    fn the_instance_carries_the_action_and_the_store_name_verbatim() {
        assert_eq!(
            unit_name("switch", SYSTEM).unwrap(),
            "nixos-update-apply@switch:0123456789abcdfghijklmnpqrsvwxyz-nixos-system-laptop-26.05.20261201.abcdef0.service"
        );
        assert!(unit_name("boot", SYSTEM)
            .unwrap()
            .starts_with("nixos-update-apply@boot:0123"));
        // A label may carry `:` and `_`; the unit splits on the first `:`.
        assert!(unit_name("switch", "/nix/store/h-nixos-system-my_host-a:b").is_ok());
    }

    #[test]
    fn anything_the_helper_would_refuse_gets_no_unit() {
        for (action, path) in [
            ("test", SYSTEM),
            ("switch:x", SYSTEM),
            ("", SYSTEM),
            ("switch", "/nix/store/"),
            ("switch", "/tmp/abc-nixos-system-x"),
            ("switch", "/nix/store/abc-home-manager-generation"),
            ("switch", "/nix/store/abc-nixos-system-x/../../tmp/y"),
            ("switch", "/nix/store/abc-nixos-system-x/bin"),
            ("switch", "/nix/store/abc-nixos-system-x\\x2f.."),
            ("switch", "/nix/store/abc-nixos-system-x y"),
            ("switch", "/nix/store/abc-nixos-system-x+y"),
            ("switch", "/nix/store/abc-nixos-system-x\n"),
            ("switch", "nix/store/abc-nixos-system-x"),
        ] {
            assert!(
                unit_name(action, path).is_err(),
                "{action} {path:?} was given a unit"
            );
        }
    }

    #[test]
    fn a_name_too_long_for_systemd_is_refused() {
        let long = format!("/nix/store/abc-nixos-system-{}", "a".repeat(220));
        let err = unit_name("switch", &long).unwrap_err().to_string();
        assert!(err.contains("too long"), "{err}");
        let fits = format!("/nix/store/abc-nixos-system-{}", "a".repeat(190));
        assert!(unit_name("switch", &fits).is_ok());
    }

    /// Run one of the repository's shell scripts with its `@…@`
    /// substitutions filled in, the way `nix/package.nix` installs it.
    fn run_script(name: &str, source: &str, subst: &[(&str, &str)], args: &[&str]) -> Output {
        let dir = crate::test_support::scratch_dir(name);
        let mut script = source.to_string();
        for (from, to) in subst {
            script = script.replace(from, to);
        }
        let path = dir.join("script");
        crate::test_support::write_executable(&path, &script);
        Command::new(&path).args(args).output().unwrap()
    }

    /// A stand-in helper that records its arguments one per line.
    fn recording_helper(name: &str) -> (PathBuf, PathBuf) {
        let dir = crate::test_support::scratch_dir(name);
        let log = dir.join("args");
        let _ = std::fs::remove_file(&log);
        let helper = dir.join("helper");
        crate::test_support::write_executable(
            &helper,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", log.display()),
        );
        (helper, log)
    }

    #[test]
    fn the_unit_script_hands_a_valid_instance_to_the_helper() {
        let (helper, log) = recording_helper("apply-unit-valid-helper");
        let helper = helper.display().to_string();
        let instance = unit_name("boot", SYSTEM).unwrap();
        let instance = instance
            .strip_prefix(PREFIX)
            .unwrap()
            .strip_suffix(".service")
            .unwrap();
        let out = run_script(
            "apply-unit-valid",
            include_str!("../../apply-unit.sh"),
            &[("@helper@", &helper)],
            &[instance],
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("boot\n{SYSTEM}\n")
        );
    }

    #[test]
    fn the_unit_script_refuses_what_the_daemon_would_never_name() {
        let (helper, log) = recording_helper("apply-unit-refuse-helper");
        let helper = helper.display().to_string();
        for args in [
            &[][..],
            &["switch:a-nixos-system-b", "extra"][..],
            &["test:a-nixos-system-b"][..],
            &["switch"][..],
            &["switch:"][..],
            &["switch:a-nixos-system-b\\x2f..\\x2f..\\x2ftmp"][..],
            &["switch:../../tmp/a-nixos-system-b"][..],
            &["switch:a-nixos-system-b c"][..],
        ] {
            let out = run_script(
                "apply-unit-refuse",
                include_str!("../../apply-unit.sh"),
                &[("@helper@", &helper)],
                args,
            );
            assert_eq!(out.status.code(), Some(1), "{args:?} was accepted");
            assert!(!log.exists(), "{args:?} reached the helper");
        }
    }

    /// The helper keeps its own validation, and now refuses a path below a
    /// toplevel, which its `*-nixos-system-*` pattern alone let through.
    #[test]
    fn the_helper_refuses_anything_but_a_toplevel_system() {
        let dir = crate::test_support::scratch_dir("apply-system-helper");
        let calls = dir.join("calls");
        let _ = std::fs::remove_file(&calls);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        crate::test_support::write_executable(
            &dir.join("bin/nix-env"),
            &format!("#!/bin/sh\necho \"nix-env $*\" >> '{}'\n", calls.display()),
        );
        let nix = dir.display().to_string();
        let run = |args: &[&str]| {
            run_script(
                "apply-system",
                include_str!("../../apply-system.sh"),
                &[("@nix@", &nix)],
                args,
            )
        };
        for args in [
            &["test", SYSTEM][..],
            &["switch"][..],
            &["switch", "/tmp/a-nixos-system-b"][..],
            &["switch", "/nix/store/a-nixos-system-b/../../tmp/c"][..],
            &["switch", "/nix/store/a-home-manager-generation"][..],
        ] {
            let out = run(args);
            assert_eq!(out.status.code(), Some(1), "{args:?} was accepted");
        }
        assert!(!calls.exists(), "a refused path reached nix-env");

        // A valid one gets as far as setting the profile (and then fails to
        // exec a switch-to-configuration that does not exist).
        let out = run(&["switch", SYSTEM]);
        assert!(!out.status.success());
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            format!("nix-env --profile /nix/var/nix/profiles/system --set {SYSTEM}\n")
        );
    }
}
