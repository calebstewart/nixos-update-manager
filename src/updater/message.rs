//! The message of the commit an apply makes for the update's lock.
//!
//! It is decoration on a commit that has to happen, so building it cannot
//! fail: whatever the update does not know -- a state.json from before the
//! fields existed, a `nix flake update` log that did not parse -- is a line or
//! a section less, down to the bare `flake: update inputs`. Nothing reads the
//! message back: the daemon recognises its own merge by content.

use nixos_update_manager::{Change, InputChange, InputKind, PackageChange, Scope};

/// Longest subject the names of the inputs may make; git's own tools wrap or
/// cut beyond it. A single input's name is never cut.
const SUBJECT_WIDTH: usize = 72;

/// How many packages are listed before the rest are only counted. High enough
/// for an ordinary update to be complete, low enough that a rename across a
/// whole package set does not bury the history.
const MAX_PACKAGES: usize = 100;

/// The whole message: a subject naming the inputs, then what moved, then the
/// directly installed packages that changed on `host`. The heading names the
/// host because several can share one repository, and the list is only true of
/// the one that commits.
pub fn lock_commit(inputs: &[InputChange], roots: &[PackageChange], host: &str) -> String {
    let sections = [
        Some(subject(inputs)),
        section("Inputs:", input_lines(inputs)),
        section(&format!("Packages on {host}:"), package_lines(roots)),
    ];
    sections
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `heading` over its indented lines, or nothing when there are none.
fn section(heading: &str, lines: Vec<String>) -> Option<String> {
    (!lines.is_empty()).then(|| format!("{heading}\n  {}", lines.join("\n  ")))
}

/// `flake: update nixpkgs, home-manager and 3 more`: as many top-level inputs
/// as fit, nixpkgs first because it is what moves the system. With none known,
/// `flake: update inputs`.
fn subject(inputs: &[InputChange]) -> String {
    let mut names: Vec<&str> = inputs
        .iter()
        .filter(|i| i.is_top_level())
        .map(|i| i.name.as_str())
        .collect();
    names.sort_by_key(|name| *name != "nixpkgs");
    if names.is_empty() {
        return "flake: update inputs".to_string();
    }

    let naming = |shown: usize| {
        let list = names[..shown].join(", ");
        match names.len() - shown {
            0 => format!("flake: update {list}"),
            more => format!("flake: update {list} and {more} more"),
        }
    };
    (1..=names.len())
        .rev()
        .map(naming)
        .find(|subject| subject.chars().count() <= SUBJECT_WIDTH)
        .unwrap_or_else(|| naming(1))
}

/// One line per top-level input, the refs aligned, and a count of the rest.
fn input_lines(inputs: &[InputChange]) -> Vec<String> {
    let rows: Vec<(String, Option<String>)> = inputs
        .iter()
        .filter(|i| i.is_top_level())
        .map(|input| {
            let before = input.before.as_deref().map(InputChange::short);
            let after = input.after.as_deref().map(InputChange::short);
            match input.kind {
                InputKind::Updated => (input.name.clone(), arrow(before, after)),
                InputKind::Added => (format!("+ {}", input.name), after),
                InputKind::Removed => (format!("- {}", input.name), before),
            }
        })
        .collect();

    // The colon belongs to the label, so it counts towards the column.
    let width = rows
        .iter()
        .filter(|(_, refs)| refs.is_some())
        .map(|(label, _)| label.chars().count() + 1)
        .max()
        .unwrap_or(0);
    let mut lines: Vec<String> = rows
        .iter()
        .map(|(label, refs)| match refs {
            Some(refs) => format!("{:width$} {refs}", format!("{label}:")),
            None => label.clone(),
        })
        .collect();

    let nested = inputs.len() - rows.len();
    if nested > 0 {
        let noun = if nested == 1 { "input" } else { "inputs" };
        let also = if rows.is_empty() { "" } else { "also " };
        lines.push(format!("({nested} transitive {noun} {also}changed)"));
    }
    lines
}

/// One line per changed package: upgrades, then additions, then removals. A
/// package that changed the same way in the system and in home is one line;
/// one that changed differently is a line each, saying which is which.
fn package_lines(roots: &[PackageChange]) -> Vec<String> {
    let rank = |change: Change| match change {
        Change::Upgraded => 0,
        Change::Added => 1,
        Change::Removed => 2,
    };
    let same = |a: &PackageChange, b: &PackageChange| {
        a.name == b.name && a.change == b.change && a.before == b.before && a.after == b.after
    };

    let mut rows: Vec<&PackageChange> = Vec::new();
    for root in roots {
        if !rows.iter().any(|row| same(row, root)) {
            rows.push(root);
        }
    }
    rows.sort_by(|a, b| (rank(a.change), &a.name).cmp(&(rank(b.change), &b.name)));

    let mut lines: Vec<String> = rows
        .iter()
        .take(MAX_PACKAGES)
        .map(|package| {
            let (before, after) = (versions(&package.before), versions(&package.after));
            let (sign, detail) = match package.change {
                Change::Upgraded => ("", arrow(before, after)),
                Change::Added => ("+ ", after),
                Change::Removed => ("- ", before),
            };
            let mut line = format!("{sign}{}", package.name);
            if let Some(detail) = detail {
                line.push(' ');
                line.push_str(&detail);
            }
            if rows.iter().filter(|r| r.name == package.name).count() > 1 {
                line.push_str(match package.scope {
                    Scope::System => " (system)",
                    Scope::Home => " (home)",
                });
            }
            line
        })
        .collect();
    if rows.len() > MAX_PACKAGES {
        lines.push(format!("(and {} more)", rows.len() - MAX_PACKAGES));
    }
    lines
}

fn versions(list: &[String]) -> Option<String> {
    (!list.is_empty()).then(|| list.join(", "))
}

/// `old → new`, with `?` for a side that is not known. Nothing when neither
/// is, or when both read the same: an arrow would claim a change it does not
/// show.
fn arrow(before: Option<String>, after: Option<String>) -> Option<String> {
    if before == after {
        return None;
    }
    let side = |value: Option<String>| value.unwrap_or_else(|| "?".to_string());
    Some(format!("{} \u{2192} {}", side(before), side(after)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value line as nix prints it, its rev starting with `rev`.
    fn locked(rev: &str, date: &str) -> Option<String> {
        Some(format!(
            "'github:o/r/{rev:0<40}?narHash=sha256-x%3D' ({date})"
        ))
    }

    fn input(
        name: &str,
        kind: InputKind,
        before: Option<String>,
        after: Option<String>,
    ) -> InputChange {
        InputChange {
            name: name.into(),
            kind,
            before,
            after,
        }
    }

    fn bumped(name: &str) -> InputChange {
        input(
            name,
            InputKind::Updated,
            locked("801bef6", "2026-12-10"),
            locked("56c02bc", "2026-12-26"),
        )
    }

    fn package(name: &str, before: &[&str], after: &[&str], scope: Scope) -> PackageChange {
        PackageChange {
            name: name.into(),
            change: match (before, after) {
                ([], [_, ..]) => Change::Added,
                ([_, ..], []) => Change::Removed,
                _ => Change::Upgraded,
            },
            before: before.iter().map(|v| v.to_string()).collect(),
            after: after.iter().map(|v| v.to_string()).collect(),
            size: None,
            scope,
        }
    }

    #[test]
    fn the_whole_message() {
        let inputs = [
            input(
                "home-manager",
                InputKind::Updated,
                locked("1a2b3c4", "2026-12-01"),
                locked("5d6e7f8", "2026-12-20"),
            ),
            bumped("home-manager/nixpkgs"),
            bumped("nixpkgs"),
            bumped("strata/crane"),
            bumped("strata/nixpkgs"),
        ];
        let roots = [
            package("btop", &[], &["1.4.0"], Scope::System),
            package("firefox", &["141.0"], &["142.0"], Scope::System),
            package("ripgrep", &["14.1.1"], &["15.0.0"], Scope::Home),
        ];
        assert_eq!(
            lock_commit(&inputs, &roots, "desk"),
            "\
flake: update nixpkgs, home-manager

Inputs:
  home-manager: 1a2b3c4 (2026-12-01) \u{2192} 5d6e7f8 (2026-12-20)
  nixpkgs:      801bef6 (2026-12-10) \u{2192} 56c02bc (2026-12-26)
  (3 transitive inputs also changed)

Packages on desk:
  firefox 141.0 \u{2192} 142.0
  ripgrep 14.1.1 \u{2192} 15.0.0
  + btop 1.4.0"
        );
    }

    /// An old state.json, or a log that did not parse.
    #[test]
    fn an_update_that_knows_nothing_keeps_the_bare_subject() {
        assert_eq!(lock_commit(&[], &[], "desk"), "flake: update inputs");
        assert_eq!(
            lock_commit(&[], &[package("eza", &["1"], &["2"], Scope::Home)], "desk"),
            "flake: update inputs\n\nPackages on desk:\n  eza 1 \u{2192} 2"
        );
    }

    #[test]
    fn only_transitive_inputs_moving_names_none() {
        assert_eq!(
            lock_commit(&[bumped("strata/crane")], &[], "desk"),
            "flake: update inputs\n\nInputs:\n  (1 transitive input changed)"
        );
    }

    #[test]
    fn a_subject_that_does_not_fit_counts_the_rest() {
        let inputs: Vec<_> = [
            "disko",
            "home-manager",
            "lanzaboote",
            "nixos-hardware",
            "nixpkgs",
            "sops-nix",
        ]
        .map(bumped)
        .into();
        let subject = subject(&inputs);
        assert_eq!(
            subject,
            "flake: update nixpkgs, disko, home-manager, lanzaboote and 2 more"
        );
        assert!(subject.len() <= SUBJECT_WIDTH);
    }

    #[test]
    fn an_overlong_input_name_is_not_cut() {
        let long = "x".repeat(SUBJECT_WIDTH);
        assert_eq!(subject(&[bumped(&long)]), format!("flake: update {long}"));
        assert_eq!(
            subject(&[bumped(&long), bumped("y")]),
            format!("flake: update {long} and 1 more")
        );
    }

    #[test]
    fn added_removed_and_half_known_inputs() {
        let inputs = [
            input(
                "agenix",
                InputKind::Added,
                None,
                locked("abcdef1", "2026-12-02"),
            ),
            input("gone", InputKind::Removed, None, None),
            input(
                "half",
                InputKind::Updated,
                locked("801bef6", "2026-12-10"),
                None,
            ),
            input("nameonly", InputKind::Updated, None, None),
        ];
        assert_eq!(
            input_lines(&inputs),
            [
                "+ agenix: abcdef1 (2026-12-02)",
                "- gone",
                "half:     801bef6 (2026-12-10) \u{2192} ?",
                "nameonly",
            ]
        );
    }

    #[test]
    fn packages_are_grouped_by_what_happened_to_them() {
        let roots = [
            package("added", &[], &["1"], Scope::System),
            package("dropped", &["1"], &[], Scope::System),
            package("zsh", &["5.8"], &["5.9"], Scope::System),
            package("eza", &["1"], &["2"], Scope::Home),
            package(
                "python3",
                &["3.12", "3.13.1"],
                &["3.12", "3.13.2"],
                Scope::Home,
            ),
        ];
        assert_eq!(
            package_lines(&roots),
            [
                "eza 1 \u{2192} 2",
                "python3 3.12, 3.13.1 \u{2192} 3.12, 3.13.2",
                "zsh 5.8 \u{2192} 5.9",
                "+ added 1",
                "- dropped 1",
            ]
        );
    }

    #[test]
    fn packages_without_versions_are_only_named() {
        let mut added = package("script", &[], &[], Scope::Home);
        added.change = Change::Added;
        let rebuilt = package("nixvim", &[], &[], Scope::Home);
        assert_eq!(package_lines(&[added, rebuilt]), ["nixvim", "+ script"]);
    }

    #[test]
    fn a_package_in_both_scopes_is_one_line_unless_they_differ() {
        let roots = [
            package("git", &["2.50"], &["2.51"], Scope::System),
            package("vim", &["9.0"], &["9.1"], Scope::System),
            package("git", &["2.50"], &["2.51"], Scope::Home),
            package("vim", &["8.2"], &["9.1"], Scope::Home),
        ];
        assert_eq!(
            package_lines(&roots),
            [
                "git 2.50 \u{2192} 2.51",
                "vim 9.0 \u{2192} 9.1 (system)",
                "vim 8.2 \u{2192} 9.1 (home)",
            ]
        );
    }

    #[test]
    fn a_very_long_package_list_is_cut_and_counted() {
        let roots: Vec<_> = (0..MAX_PACKAGES + 7)
            .map(|n| package(&format!("p{n:03}"), &["1"], &["2"], Scope::System))
            .collect();
        let lines = package_lines(&roots);
        assert_eq!(lines.len(), MAX_PACKAGES + 1);
        assert_eq!(lines.last().unwrap(), "(and 7 more)");
        assert_eq!(package_lines(&roots[..MAX_PACKAGES]).len(), MAX_PACKAGES);
    }
}
