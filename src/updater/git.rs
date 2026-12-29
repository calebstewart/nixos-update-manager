use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};

/// Run git in `dir`, returning trimmed stdout, with stderr in the error.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_env(dir, args, &[])
}

/// [`git`] with extra environment variables.
fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(env.iter().copied())
        .output()
        .with_context(|| format!("failed to run git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed in {}:\n{}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    git(repo, &["rev-parse", "--verify", rev])
}

/// The fully qualified ref of the local branch `name`. Resolving this rather
/// than the bare name makes a missing branch an error instead of letting
/// `name` fall through to a tag, a remote-tracking ref or `HEAD`.
pub fn branch_ref(name: &str) -> String {
    format!("refs/heads/{name}")
}

/// The remote-tracking ref `remote`'s branch `name` is fetched into.
pub fn remote_branch_ref(remote: &str, name: &str) -> String {
    format!("refs/remotes/{remote}/{name}")
}

/// The environment of every git call that talks to a remote. The daemon
/// runs with no terminal, so a credential prompt could only hang: fail
/// instead, and let the caller fall back.
const NETWORK_ENV: &[(&str, &str)] = &[("GIT_TERMINAL_PROMPT", "0")];

/// Is `remote` configured in `repo`?
pub fn has_remote(repo: &Path, remote: &str) -> Result<bool> {
    Ok(git(repo, &["remote"])?.lines().any(|line| line == remote))
}

/// Fetch `remote`'s branch `name` into its remote-tracking ref, the same
/// ref a plain `git fetch` would update. Nothing local moves.
pub fn fetch_branch(repo: &Path, remote: &str, name: &str) -> Result<()> {
    let refspec = format!("+{}:{}", branch_ref(name), remote_branch_ref(remote, name));
    git_env(
        repo,
        &["fetch", "--quiet", "--no-tags", remote, &refspec],
        NETWORK_ENV,
    )?;
    Ok(())
}

/// Push the local branch `name` to the same branch on `remote`. No `+` on
/// the refspec, so the remote refuses anything but a fast-forward.
pub fn push_branch(repo: &Path, remote: &str, name: &str) -> Result<()> {
    let refspec = format!("{}:{}", branch_ref(name), branch_ref(name));
    git_env(repo, &["push", "--quiet", remote, &refspec], NETWORK_ENV)?;
    Ok(())
}

/// Is `ancestor` an ancestor of (or the same commit as) `descendant`?
///
/// `merge-base --is-ancestor` answers 0 or 1; anything else is git failing.
pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .output()
        .context("failed to run git merge-base")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor {ancestor} {descendant} failed in {}:\n{}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Move the worktree's branch, index and files to `rev`, leaving nothing
/// untracked: the update branch becomes exactly that commit.
pub fn reset_worktree(worktree: &Path, rev: &str) -> Result<()> {
    git(worktree, &["reset", "--quiet", "--hard", rev])?;
    git(worktree, &["clean", "-fdx"])?;
    Ok(())
}

/// Does `path` have uncommitted (staged or unstaged) changes in `repo`?
pub fn path_dirty(repo: &Path, path: &str) -> Result<bool> {
    Ok(!git(repo, &["status", "--porcelain", "--", path])?.is_empty())
}

/// The blob hash of `path` as it is on disk in `dir`, committed or not. It
/// identifies an updated lock file without committing it.
pub fn hash_object(dir: &Path, path: &str) -> Result<String> {
    git(dir, &["hash-object", "--", path])
}

/// The blob id of `path` as committed at `rev` -- the same id
/// [`hash_object`] gives the file on disk, so the two compare directly.
pub fn blob_at(repo: &Path, rev: &str, path: &str) -> Result<String> {
    rev_parse(repo, &format!("{rev}:{path}"))
}

/// The currently checked-out branch of `repo`, or None when detached.
///
/// The bare branch name. `symbolic-ref --short` is not used: it prints
/// `heads/<name>` when a tag of the same name exists, so the name would not
/// match the branch it is compared against.
pub fn current_branch(repo: &Path) -> Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
        .context("failed to run git symbolic-ref")?;
    if output.status.success() {
        let full = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let name = full.strip_prefix("refs/heads/").unwrap_or(&full);
        Ok(Some(name.to_string()))
    } else {
        Ok(None)
    }
}

/// Create or refresh the update worktree with `branch` reset onto `main`, the
/// configured main branch.
pub fn ensure_worktree(flake: &Path, worktree: &Path, branch: &str, main: &str) -> Result<()> {
    git(flake, &["worktree", "prune"])?;

    let wt = worktree
        .to_str()
        .ok_or_else(|| anyhow!("worktree path is not valid UTF-8"))?;

    if !worktree.join(".git").exists() {
        git(
            flake,
            &["worktree", "add", "-B", branch, wt, &branch_ref(main)],
        )?;
        return Ok(());
    }

    if let Err(err) = refresh_worktree(worktree, branch, main) {
        // A broken worktree is disposable: recreate it once from scratch.
        log::warn!("worktree refresh failed, recreating: {err:#}");
        let _ = git(flake, &["worktree", "remove", "--force", wt]);
        let _ = git(flake, &["worktree", "prune"]);
        git(
            flake,
            &["worktree", "add", "-B", branch, wt, &branch_ref(main)],
        )?;
    }
    Ok(())
}

/// Put an existing worktree back at `main`, the main branch: `branch` reset onto it, nothing
/// tracked modified, nothing untracked left. `--force` because the previous
/// check's lock bump is still on disk, and once main's own lock has moved a
/// plain checkout refuses to overwrite it.
fn refresh_worktree(worktree: &Path, branch: &str, main: &str) -> Result<()> {
    git(
        worktree,
        &["checkout", "--force", "-B", branch, &branch_ref(main)],
    )?;
    git(worktree, &["reset", "--hard", &branch_ref(main)])?;
    git(worktree, &["clean", "-fdx"])?;
    Ok(())
}

/// Has flake.lock changed in the worktree relative to HEAD?
///
/// `git diff --quiet` exits 1 for "differs" and something else (128, usually)
/// when git itself failed, so only 0 and 1 are answers.
pub fn lock_changed(worktree: &Path) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["diff", "--quiet", "--", "flake.lock"])
        .output()
        .context("failed to run git diff")?;
    match output.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!(
            "git diff --quiet -- flake.lock failed in {}:\n{}",
            worktree.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Commit the worktree's `flake.lock` with `message`.
///
/// `--cleanup=whitespace` rather than whatever `commit.cleanup` says: `strip`
/// would drop every line that starts with the user's comment character.
pub fn commit_lock(worktree: &Path, message: &str) -> Result<()> {
    git(worktree, &["add", "flake.lock"])?;
    git(worktree, &["commit", "--cleanup=whitespace", "-m", message])?;
    Ok(())
}

/// Fast-forward `main`, the configured main branch, in the user's checkout to
/// the update branch. Only ever fast-forwards; any failure leaves the checkout
/// untouched.
pub fn merge_back(flake: &Path, branch: &str, main: &str) -> Result<()> {
    if current_branch(flake)?.as_deref() == Some(main) {
        git(flake, &["merge", "--ff-only", branch])?;
    } else {
        // Not on main: fast-forward the ref without touching the working tree.
        let refspec = format!("{branch}:{}", branch_ref(main));
        git(flake, &["fetch", ".", &refspec])?;
    }
    Ok(())
}

/// Everything `git status --porcelain` reports for `repo`, untracked files
/// included. Ignored files are not: they are invisible to a build either way.
///
/// Not through [`git`]: that trims stdout, and the first line's status
/// columns can begin with a space (` M flake.lock`).
pub fn status_porcelain(repo: &Path) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .context("failed to run git status")?;
    if !output.status.success() {
        bail!(
            "git status failed in {}:\n{}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// The changed paths in a porcelain status, the first three by name and the
/// rest counted: "a, b, c (+2 more)". `None` when the checkout is clean.
///
/// Every kind of change counts, untracked files included: the worktree builds
/// from committed `main`, so none of it is in the update.
pub fn changes_summary(porcelain: &str) -> Option<String> {
    let names: Vec<&str> = porcelain
        .lines()
        .filter(|line| line.len() > 3)
        .map(|line| line[3..].trim())
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return None;
    }
    let shown = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
    let more = names.len().saturating_sub(3);
    let suffix = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    Some(format!("{shown}{suffix}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A scratch repository with `flake.lock` committed on `main`.
    pub(crate) fn scratch_repo(name: &str) -> std::path::PathBuf {
        scratch_repo_on(name, "main")
    }

    /// The same, on a main branch of another name.
    pub(crate) fn scratch_repo_on(name: &str, main: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("nixos-update-manager-git-test-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("flake");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", main]).unwrap();
        std::fs::write(repo.join("flake.lock"), "v1\n").unwrap();
        commit_all(&repo, "init");
        repo
    }

    pub(crate) fn commit_all(dir: &Path, message: &str) {
        git(dir, &["add", "-A"]).unwrap();
        git(
            dir,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                message,
            ],
        )
        .unwrap();
    }

    fn assert_at_main(repo: &Path, worktree: &Path) {
        assert_eq!(
            rev_parse(worktree, "HEAD").unwrap(),
            rev_parse(repo, "main").unwrap()
        );
        assert_eq!(
            current_branch(worktree).unwrap().as_deref(),
            Some("nixos-update")
        );
        assert_eq!(status_porcelain(worktree).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(worktree.join("flake.lock")).unwrap(),
            std::fs::read_to_string(repo.join("flake.lock")).unwrap()
        );
    }

    #[test]
    fn a_checked_lock_does_not_block_a_refresh_after_main_moved() {
        let repo = scratch_repo("moved");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        std::fs::write(repo.join("flake.lock"), "v2\n").unwrap();
        commit_all(&repo, "bump by hand");

        refresh_worktree(&wt, "nixos-update", "main").unwrap();
        assert_at_main(&repo, &wt);
    }

    #[test]
    fn ensure_worktree_refreshes_in_place_after_main_moved() {
        let repo = scratch_repo("in-place");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        std::fs::write(repo.join("flake.lock"), "v2\n").unwrap();
        commit_all(&repo, "bump by hand");
        // `worktree remove` deletes the admin directory, so a marker in it
        // survives only an in-place refresh, not a recreate.
        let admin = git(&wt, &["rev-parse", "--absolute-git-dir"]).unwrap();
        let marker = Path::new(admin.trim()).join("refreshed-in-place");
        std::fs::write(&marker, "").unwrap();

        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        assert_at_main(&repo, &wt);
        assert!(marker.exists(), "the worktree was recreated, not refreshed");
    }

    #[test]
    fn a_refresh_drops_a_stale_branch_commit_and_stray_files() {
        let repo = scratch_repo("stale");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        std::fs::write(wt.join("flake.lock"), "committed but never merged\n").unwrap();
        commit_all(&wt, "flake: update inputs");
        std::fs::write(wt.join("flake.lock"), "checked again\n").unwrap();
        std::fs::write(wt.join("stray.nix"), "").unwrap();
        std::fs::write(repo.join("flake.lock"), "v2\n").unwrap();
        std::fs::write(repo.join("stray.nix"), "tracked on main now\n").unwrap();
        commit_all(&repo, "bump by hand");

        refresh_worktree(&wt, "nixos-update", "main").unwrap();
        assert_at_main(&repo, &wt);
        std::fs::write(wt.join("leftover"), "").unwrap();
        refresh_worktree(&wt, "nixos-update", "main").unwrap();
        assert!(!wt.join("leftover").exists());
    }

    /// Configure identity in `repo` so commits made in its worktrees work.
    fn configure_identity(repo: &Path) {
        for (k, v) in [
            ("user.name", "test"),
            ("user.email", "test@example.invalid"),
            ("commit.gpgsign", "false"),
        ] {
            git(repo, &["config", k, v]).unwrap();
        }
    }

    /// Guards the bug: with no `main` branch the worktree used to fail with
    /// "invalid reference: main", so no check could ever run.
    #[test]
    fn the_worktree_follows_a_main_branch_that_is_not_main() {
        let repo = scratch_repo_on("trunk-wt", "trunk");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "trunk").unwrap();
        assert_eq!(
            rev_parse(&wt, "HEAD").unwrap(),
            rev_parse(&repo, "trunk").unwrap()
        );
        assert_eq!(
            current_branch(&wt).unwrap().as_deref(),
            Some("nixos-update")
        );
        assert!(rev_parse(&repo, "main").is_err());

        std::fs::write(repo.join("flake.lock"), "v2\n").unwrap();
        commit_all(&repo, "bump by hand");
        refresh_worktree(&wt, "nixos-update", "trunk").unwrap();
        assert_eq!(
            rev_parse(&wt, "HEAD").unwrap(),
            rev_parse(&repo, "trunk").unwrap()
        );
    }

    /// The `merge --ff-only` path: the main branch is checked out.
    #[test]
    fn merge_back_fast_forwards_a_checked_out_main_branch_of_any_name() {
        let repo = scratch_repo_on("trunk-merge", "trunk");
        configure_identity(&repo);
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "trunk").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        commit_lock(&wt, "flake: update inputs").unwrap();

        merge_back(&repo, "nixos-update", "trunk").unwrap();
        assert_eq!(
            rev_parse(&repo, "trunk").unwrap(),
            rev_parse(&repo, "nixos-update").unwrap()
        );
    }

    /// A tag named like the main branch must not hide that the branch is
    /// checked out: `symbolic-ref --short` would give `heads/trunk` here.
    #[test]
    fn merge_back_fast_forwards_a_checked_out_main_branch_under_a_same_named_tag() {
        let repo = scratch_repo_on("trunk-tag", "trunk");
        configure_identity(&repo);
        git(&repo, &["tag", "trunk"]).unwrap();
        assert_eq!(current_branch(&repo).unwrap().as_deref(), Some("trunk"));

        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "trunk").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        commit_lock(&wt, "flake: update inputs").unwrap();

        merge_back(&repo, "nixos-update", "trunk").unwrap();
        assert_eq!(
            rev_parse(&repo, &branch_ref("trunk")).unwrap(),
            rev_parse(&repo, &branch_ref("nixos-update")).unwrap()
        );
        // The fast-forward path also moves the working tree.
        assert_eq!(
            std::fs::read_to_string(repo.join("flake.lock")).unwrap(),
            "checked\n"
        );
    }

    /// The `fetch . branch:main` path, with a decoy `main`: a refspec that
    /// still said `main` would move the decoy and leave `trunk` behind.
    #[test]
    fn merge_back_moves_the_main_branch_ref_when_another_branch_is_checked_out() {
        let repo = scratch_repo_on("trunk-fetch", "trunk");
        configure_identity(&repo);
        git(&repo, &["branch", "main"]).unwrap();
        let decoy = rev_parse(&repo, "main").unwrap();
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "trunk").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        commit_lock(&wt, "flake: update inputs").unwrap();
        git(&repo, &["checkout", "-q", "-b", "side"]).unwrap();

        merge_back(&repo, "nixos-update", "trunk").unwrap();
        assert_eq!(
            rev_parse(&repo, "trunk").unwrap(),
            rev_parse(&repo, "nixos-update").unwrap()
        );
        assert_eq!(rev_parse(&repo, "main").unwrap(), decoy);
    }

    #[test]
    fn a_clean_checkout_has_no_changes() {
        assert_eq!(changes_summary(""), None);
        assert_eq!(changes_summary("\n\n"), None);
    }

    #[test]
    fn tracked_and_untracked_changes_both_count() {
        assert_eq!(
            changes_summary(" M flake.lock\n").as_deref(),
            Some("flake.lock")
        );
        assert_eq!(
            changes_summary("?? modules/new.nix\n").as_deref(),
            Some("modules/new.nix")
        );
    }

    #[test]
    fn many_changes_are_summarised() {
        let status = " M a\nA  b\n?? c\nD  d\nR  e -> f\n";
        assert_eq!(
            changes_summary(status).as_deref(),
            Some("a, b, c (+2 more)")
        );
    }

    #[test]
    fn odd_lines_never_panic() {
        assert_eq!(changes_summary("M\n??\n x"), None);
    }

    #[test]
    fn blob_at_matches_hash_object_once_committed() {
        let repo = scratch_repo("blob-at");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        let h = hash_object(&wt, "flake.lock").unwrap();
        commit_all(&wt, "flake: update inputs");
        assert_eq!(blob_at(&repo, "nixos-update", "flake.lock").unwrap(), h);
    }

    /// A `commit.cleanup` of `strip` is the user's, for messages they edit.
    #[test]
    fn commit_lock_keeps_the_message_whatever_the_cleanup_mode() {
        let repo = scratch_repo("commit-message");
        configure_identity(&repo);
        git(&repo, &["config", "commit.cleanup", "strip"]).unwrap();
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        let message = "subject\n\n# heading\n  a \u{2192} b\n  # c";
        commit_lock(&wt, message).unwrap();
        assert_eq!(git(&wt, &["log", "-1", "--format=%B"]).unwrap(), message);
    }

    /// The precondition of #23: the state in which `merge_back` used to
    /// report "already merged".
    #[test]
    fn a_refresh_leaves_the_branch_on_main_s_lock() {
        let repo = scratch_repo("reset");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        std::fs::write(wt.join("flake.lock"), "checked\n").unwrap();
        let h = hash_object(&wt, "flake.lock").unwrap();
        ensure_worktree(&repo, &wt, "nixos-update", "main").unwrap();
        assert_ne!(hash_object(&wt, "flake.lock").unwrap(), h);
        assert!(!lock_changed(&wt).unwrap());
        assert_eq!(
            blob_at(&repo, "nixos-update", "flake.lock").unwrap(),
            blob_at(&repo, "main", "flake.lock").unwrap()
        );
    }

    /// The recreate-after-a-failed-refresh fallback has its own start point.
    /// The refresh is broken by a stale index lock.
    #[test]
    fn a_broken_worktree_is_recreated_from_a_main_branch_of_any_name() {
        let repo = scratch_repo_on("trunk-recreate", "trunk");
        let wt = repo.parent().unwrap().join("worktree");
        ensure_worktree(&repo, &wt, "nixos-update", "trunk").unwrap();
        std::fs::write(repo.join(".git/worktrees/worktree/index.lock"), "").unwrap();
        assert!(refresh_worktree(&wt, "nixos-update", "trunk").is_err());

        ensure_worktree(&repo, &wt, "nixos-update", "trunk").unwrap();
        assert_eq!(
            rev_parse(&wt, "HEAD").unwrap(),
            rev_parse(&repo, "trunk").unwrap()
        );
        assert!(rev_parse(&repo, "main").is_err());
    }

    /// The name is a local branch or nothing: `HEAD` and a remote-tracking
    /// name are revisions, not branches, and must not be followed or created.
    #[test]
    fn a_main_branch_that_is_only_a_revision_is_an_error_not_a_new_ref() {
        let repo = scratch_repo_on("not-a-branch", "trunk");
        let wt = repo.parent().unwrap().join("worktree");
        let head = rev_parse(&repo, "HEAD").unwrap();
        git(&repo, &["update-ref", "refs/remotes/origin/trunk", &head]).unwrap();
        for bad in ["HEAD", "origin/trunk"] {
            assert!(ensure_worktree(&repo, &wt, "nixos-update", bad).is_err());
            assert!(rev_parse(&repo, &branch_ref(bad)).is_err(), "{bad}");
        }
    }
}
