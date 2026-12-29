# nixos-update-manager

A tray daemon that checks, builds and applies NixOS + Home-Manager flake
updates. Rust crate at the repository root, Nix packaging under `nix/`,
icon sources under `icons/`. Built and tested only through the flake.

## Project Structure

```
flake.nix            # packages, overlay, home module, checks, formatter, devShell
Cargo.toml           # one crate, three targets: lib + two binaries
src/
├── main.rs          # the daemon: tray, worker thread, scheduler
├── lib.rs           # the wire types shared by daemon and dialog (only this)
├── bin/review.rs    # nixos-update-review, the GTK4/libadwaita dialog
├── config.rs        # clap args -> Config; installable strings; branch-name validation
├── state.rs         # State machine + persisted PendingUpdate (state.json)
├── tray.rs          # ksni StatusNotifierItem and the contextual menu
├── ui.rs            # the Ui trait: what the worker pushes to a frontend, and Fanout
├── notify.rs        # notify-rust notifications with action buttons; the Notify trait the worker holds
├── strata.rs        # the Strata overlay tile frontend (--frontend strata)
├── palette.rs       # Strata palette commands (Commands1), one more Ui, on both frontends
├── control.rs       # art.calebstew.NixOSUpdateManager1 on the session bus: one more Ui
├── client.rs        # status / check / build subcommands, clients of control.rs
├── icons.rs         # loads the rendered PNGs into SNI pixmaps / dbusmenu icon-data
├── review.rs        # spawns the dialog, reads its choice on a detached thread
├── troubleshoot.rs  # failure report writer + editor / Claude launchers
├── cancel.rs        # SIGINT to the running nix child from the tray thread
├── test_support.rs  # #[cfg(test)] only: write_executable, scratch_dir, env_lock()
└── updater/
    ├── mod.rs       # Worker: check / build / apply / restore (run0, systemd-run and the system paths are NIXOS_UPDATE_* test seams)
    ├── git.rs       # worktree, fetch / adopt, fast-forward merge, push
    ├── boot.rs      # kernel / initrd / modules vs /run/booted-system: restart needed
    ├── system_unit.rs  # the system half through nixos-update-apply@.service
    ├── nix.rs       # nix subprocess wrappers (NIXOS_UPDATE_NIX test seam)
    ├── plan.rs      # dry-run parser -> BuildPlan
    ├── progress.rs  # --log-format internal-json parser -> fraction
    ├── roots.rs     # eval-only package diff of systemPackages / home.packages
    ├── diff.rs      # nix store diff-closures parser
    ├── inputs.rs    # `nix flake update` stderr parser -> input changes
    ├── message.rs   # the lock commit's message: inputs, installed packages, host
    └── tests/pipeline.rs  # the worker end to end against stand-in nix, run0, helper, systemd-run and profiles
apply-system.sh      # privileged half, installed to libexec, run via run0 or apply-unit.sh
apply-unit.sh        # the same half as a unit: validates the instance name, execs apply-system.sh
nix/package.nix      # buildRustPackage; wraps each binary separately
nix/icons.nix        # runCommand + resvg; colours are arguments
nix/hm-module.nix    # services.nixos-update-manager (Home-Manager)
nix/nixos-module.nix # nixosModules.default: nixos-update-apply@.service and its polkit rule
nix/docs.nix         # zola build of docs/ + resvg of the mark and social card
docs/                # the documentation site (Zola), deployed to GitHub Pages
├── config.toml      # base_url is a *sub-path* of calebstew.art
├── content/         # _index.md (overview), installation.md, configuration.md, control.md (scripting)
├── assets/social.svg # the 1280x640 social card (og:image, GitHub social preview)
├── templates/       # base, topbar, index (hero), page (3 columns), toc
│   └── mockups/     # components: tray, notification, dialog, tile, palette, terminal, glyph
└── static/style.css # teal/amber palette, light + dark; the mock-ups' own colours
icons/app.svg        # the application mark: site logo, favicon, README, desktop entry
.github/workflows/pages.yml   # nix build .#docs -> upload-pages-artifact -> deploy-pages
```

## Build Commands

```bash
nix build                 # the daemon (runs cargo test in the sandbox)
nix build .#nixos-update-manager-icons
nix build .#docs          # the documentation site
nix flake check           # both packages + the docs + the NixOS module + treefmt --ci
nix fmt                   # nixfmt + rustfmt
nix develop               # cargo/rustc/clippy/rust-analyzer + zola + GTK stack
cargo test                # inside the dev shell
```

The dev shell exports `NIXOS_UPDATE_APPLY_HELPER` and `NIXOS_UPDATE_ICON_DIR`
so `cargo run -- --flake <checkout>` behaves like the installed daemon.

Tests that set any stand-in variable (`NIXOS_UPDATE_NIX`, the seams in
`updater/mod.rs` -- `NIXOS_UPDATE_RUN0`, `_SYSTEMD_RUN`, `_CURRENT_SYSTEM`,
`_SYSTEM_PROFILE` -- `NIXOS_UPDATE_SYSTEMCTL`, `XDG_STATE_HOME`) hold
`test_support::env_lock()` for as long as it is set; `StandIns` in
`updater/tests/pipeline.rs` does this for you. So do the config tests that
parse `Args`, because clap reads the environment at parse time. New source
files must be `git add`ed (or `git add -N`) before any `nix` command: the flake
only sees tracked files, and `nix develop` itself builds the package (the dev
shell's `NIXOS_UPDATE_APPLY_HELPER` points into it), so a failing test or an
untracked module makes even `nix develop` fail. `nix/package.nix` carries
`nativeCheckInputs = [ git ]` because the `git.rs` tests drive a real git in
the sandbox. There is no VM test; the unit is covered by `checks.nixos-module`
(it evaluates and keeps the settings an apply depends on), and the
`system_unit.rs` tests run `apply-unit.sh` and `apply-system.sh` themselves
against a stand-in helper and `nix-env`.

## Conventions

- Every `--flag` has a `NIXOS_UPDATE_*` environment equivalent. `--flake` is
  required; there is no sensible default for someone else's checkout. A
  repeatable flag (`--quiet-input`, `--terminal-arg`) takes a comma-separated
  environment value, and clap applies the same delimiter to the flag, so such
  an argument cannot contain a comma.
- `main` below means the configured `--main-branch` (`mainBranch` in the
  module, `main` by default), always resolved as `refs/heads/<name>`
  (`git::branch_ref`) so a tag, a remote-tracking ref or `HEAD` of that name
  can never stand in for it. `config.rs` validates it at startup
  (`git check-ref-format --branch`, literal: no `HEAD`, `refs/`, `@{-1}` or
  leading `-`) and refuses one equal to `--branch`, because the worktree
  `-B`/`reset --hard`s that branch. The persisted field keeps the name
  `main_rev` because it is part of state.json: do not "fix" it.
- A test that runs a script it wrote itself must write it with
  `test_support::write_executable`, never `std::fs::write`. The tests run in
  parallel threads of one process, and a fork on any other thread inherits the
  still-open writable descriptor (`O_CLOEXEC` only closes it at that child's
  exec), so `execve` of the script fails with `ETXTBSY` ("Text file busy"),
  about 1 run in 25. `write_executable` writes the file from a short-lived
  `/bin/sh` child, so this process never holds a writable descriptor to it.
  Scratch directories come from `test_support::scratch_dir`, which is per-PID
  so two `cargo test` runs on one machine do not overwrite each other's
  scripts.
- No freedesktop icon names anywhere. Tray icons go out as SNI pixmaps, menu
  icons as dbusmenu `icon-data`, notifications get absolute PNG paths.
- `nix fmt` uses `nixfmt-tree` extended with rustfmt; `checks.formatting`
  runs `treefmt --ci` on the source, so an unformatted commit fails
  `nix flake check`.
- The home module takes `self` and is wrapped in flake.nix with a `_file`, so
  its options keep a source position for consumers' option documentation.
  Keep `defaultText` values as strings, never derivations.
- Nothing in `nix/` reads flake inputs; `nix/package.nix`, `nix/icons.nix` and
  `nix/docs.nix` are plain `callPackage` derivations. `nix/nixos-module.nix`
  follows the home module: it takes `self`, is wrapped in flake.nix with a
  `_file`, and reads no inputs.

## Check, build and apply

An update goes through three explicit stages, and the tray menu shows exactly
the action for the stage it is in:

1. **Check** is evaluation only. It bumps the lock in the worktree, diffs
   `environment.systemPackages` and `home.packages` old-vs-new by name and
   version (`builtins.parseDrvName`, in the `--apply`, so the split is nix's
   own), and dry-runs a build of both toplevels for the plan: *N paths to
   fetch (X MiB), M derivations to build locally*. Seconds, and nothing is
   built -- only the sources of the inputs that moved are fetched. That is
   what makes `checkInterval` viable.
2. **Build** (`Build update` in the tray, `Build` in the notification and the
   dialog, or `autoBuild`) runs the two `nix build`s with `--log-format
   internal-json` and streams progress. The fraction is *(paths fetched +
   derivations built) / the dry run's totals* and nothing else: nix's
   `copyPaths` and `builds` activities count exactly what the dry run promised,
   so it is exact, monotonic and ends at 100 %. Nix's own `setExpected` byte
   totals are parsed and deliberately ignored -- they grow while substituters
   are queried, and a bar built on them runs backwards. Bytes are shown, never
   used. A cancel sends SIGINT to the child from the *tray thread* (the worker
   is blocked reading the pipe) and is checked before the exit status, since an
   interrupted nix exits non-zero.
3. **Review / Apply**: `diff-closures` against what is running, the four
   modes. The system half goes through `nixos-update-apply@.service` when the
   NixOS module is installed, `run0` otherwise.

Things that are the way they are on purpose:

- **The worktree refresh is `checkout --force -B` + `reset --hard` + `clean
  -fdx`.** The previous check's lock bump is left uncommitted on disk, and a
  plain checkout refuses to overwrite it once `main`'s own lock moves, which
  used to fall through to a full recreate on every check. The recreate path is
  only for a genuinely broken worktree.
- **The roots diff, not the derivation graph.** Diffing the `.drv` closures
  needs no build either, and was measured across two generations: 752
  "changed" names against 141 real ones, because build-time inputs (patches,
  crate sources, hooks, compilers) dominate. Restricting to installed names
  still gave ~70 % recall. The roots diff is exact for what the user asked to
  install; the closure diff after the build is the complete picture.
- **`Unchanged` is a check outcome.** The same `main` rev with the same
  `flake.lock` blob (`lock_hash`) and the same adopted commit (below) is the
  same update, so a re-check leaves a pending update alone -- including a
  *built* one. That is also what lets a scheduled check stay silent: it
  notifies only on something new.
- **Quiet inputs stay updated; they only lose the notification.** `quietInputs`
  (`--quiet-input`) names inputs the user develops, which move many times a
  day. They are bumped, checked and (under `autoBuild`) built like any other,
  and the tray shows the update; a *scheduled* check just does not notify when
  every non-quiet entry in the parsed input list is one the previous pending
  update already carried, identically. An input counts as quiet when its attr
  path is a quiet name or lies under one (`my-dev/nixpkgs`), matched on whole
  `/` segments, never a bare string prefix (`my-dev` is not `my-devtools`).
  Nothing is quiet unless at least one quiet input actually moved, so an empty
  parse (the `inputs.rs` decoration failing) and an empty `quietInputs` both
  notify exactly as before; the accepted cost is that a non-quiet entry the
  parser drops while a quiet one parses makes that check silent. A manual
  check always reports. The comparison is against the previous pending update,
  not "all moved inputs are quiet", because the input list is always
  main->new: with an unapplied nixpkgs update pending, every dev commit would
  otherwise re-announce nixpkgs, which is the very nag the option exists to
  stop. Under `autoBuild` only a *built* previous update vouches for the
  movement: the announcement is then the build's, so an unbuilt previous update
  (a failed, cancelled or killed build) was never offered and its inputs were
  never "told about".
- **The remote comes before `nix flake update`.** With several hosts on one
  repository, each daemon used to commit its own lock bump to its own `main`,
  and the histories diverged on `flake.lock`. A check now fetches `--remote`'s
  (default `origin`; `--remote ""` turns it off) main branch into its
  remote-tracking ref first, with `GIT_TERMINAL_PROMPT=0` because the daemon
  has no terminal. When that ref is ahead and `main` fast-forwards to it, the
  commit *is* the update: the old roots and the baseline are evaluated with the
  worktree still on `main` at its own lock (nothing to set aside), then the
  update branch is `reset --hard` onto the commit and `PendingUpdate.adopted`
  records it. Only when the remote has nothing new (equal, behind, diverged,
  missing, unreachable) does the check bump the lock itself. A failed fetch
  goes by the last fetched ref: those commits are already local, and bumping
  instead would mint the second lock this exists to avoid. `adopted` is part
  of the update's identity, next to `main_rev` and `lock_hash`, and every "does
  the worktree still hold the update" guard also checks that the branch is
  still on it: a remote commit that changed only configuration carries
  `main`'s own lock, so the lock alone would pass a reset worktree and the
  merge would read as already done. An adopted update's input list is empty,
  because no `nix flake update` printed one. Applying one fast-forwards `main`
  to the adopted commit; nothing is committed.
- **The lock commit says what changed, for one host.** `updater/message.rs`
  builds the message from `PendingUpdate.inputs` and `.roots`: a subject naming
  the top-level inputs (72 columns, nixpkgs first, the rest counted), an
  `Inputs:` section, and the directly installed packages under `Packages on
  <host>:`. Roots, not the closure diff, whose rows are mostly noise in a
  history; the host is named because several can share the repository and the
  list is only true of the one that commits. The format is fixed, with no
  option. It is a pure function that cannot fail: anything unknown is a line or
  a section less, down to `flake: update inputs`. The commit passes
  `--cleanup=whitespace` so a user's `commit.cleanup=strip` cannot drop lines.
  Never parse the message back: `is_update_merge` goes by content. Adopted
  updates are someone else's commit and keep its message.
- **`autoPush` pushes right after the merge, before home activation**, for the
  same reason the merge goes there. No `+` on the refspec, so it is
  fast-forward only. A failure is a caveat on "Update applied", like a failed
  merge. Adopted updates are never pushed: the commit came from the remote.
  `--auto-push` without a remote is refused at startup.
- **A restart is detected, never performed.** After the build, the new system's
  `kernel`, `initrd` and `kernel-modules` links are compared with
  `/run/booted-system` (`updater/boot.rs`, readlinks only). A difference sets
  `PendingUpdate.restart_needed`, and the one-click apply on every surface
  becomes `HomeAndBoot`. The default travels through `ReviewRequest.modes[0]`,
  not through the new field, so a dialog that predates `restart_needed` still
  defaults correctly; the field only drives the banner, which is why it did
  not bump `PROTOCOL_VERSION` (the dialog checks for equality). *Restart
  pending* is a computed property, not a `State`: it is booted-vs-**profile**
  (so a `HomeAndBoot` apply counts), recomputed at startup and after every
  check and apply outcome, and pushed through `Ui::set_restart_pending` only on
  a change. It is orthogonal to the update states, so a pending update's text
  wins and the tooltip carries both. Unknown (no `/run/booted-system`, no
  `kernel` link) is never a restart. The booted path is `Config.booted_system`
  so the tests can aim it at a link tree without the environment lock.
- **A built update is only as good as the lock in the worktree.** The
  out-links prove what was built, not that the lock it was built from still
  exists: every check starts by hard-resetting the worktree onto `main`, so a
  check that fails after that point leaves a built update in `state.json` whose
  lock is gone. `restore()`, `do_apply` and `merge_back` therefore all require
  the worktree's (or the branch's) `flake.lock` to hash to `lock_hash` -- or,
  for a state file from before `lock_hash` existed, to differ from `main_rev`'s
  lock. Without that, `merge_back` saw no lock change and `main == branch`,
  took "already merged" and returned `Ok`: the new system ran while `main` kept
  the old lock.
- **A rate-limited scheduled check is a quiet retry, not a failure.** `nix
  flake update` makes one GitHub REST request per direct `github:` input on
  every run, ignoring `tarball-ttl` (measured on nix 2.35: transitive inputs
  come from their own lock files and cost nothing, tarballs come from
  `github.com/.../archive/` and do not count), against an unauthenticated
  budget of 60 an hour per IP. nix fails after one request with `HTTP error
  403`/`429` and GitHub's "rate limit exceeded" body, and that pair -- never
  either alone, which would also swallow a bad token or a private repo -- is
  what `rate_limited()` matches. A scheduled check refused that way puts back
  the state it found, including the pending update's lock, which
  `ensure_worktree` had already reset (without that the next check sees no
  `previous`, calls the update new and deletes a finished build's out-links),
  and retries within the hour. Three in a row (`QUIET_RATE_LIMITS`) and the
  next is an ordinary failure, so a flake that is over budget every time still
  says so. The retry also puts an adopted update's worktree back on the
  adopted commit. Manual checks always report. The fix for users is
  `access-tokens`.
- **Progress is throttled at the source.** A five-path build emits ~7000
  records and every `tray.update` makes ksni re-hash every pixmap, so the tray
  and notification are refreshed on a whole-percent change and at most once a
  second, with the boundaries (start, between the two builds, end) forced.
- **Every notification either expires or has an owner.** A notification is
  shown with `Timeout::Never` only when something is going to take it down:
  the stage banner ("Checking for updates", "Applying updates") and the build's
  progress bar last exactly as long as their stage (on the Strata frontend
  the check banner and the progress notification are not shown at all, so
  their Slots stay empty -- the tile shows both; "Applying updates" is kept),
  and the two actionable ones
  -- the pending update's `Build` / `Apply now` and the failure's report
  buttons -- are withdrawn when their button stops meaning anything (the build
  or apply has started; the next success cleared the failure) and on quit,
  where the channel behind every button is about to be dropped. Outcomes, which
  nobody owns, carry a timeout instead. The exception is `Notifier::error`:
  `Critical` is the one urgency the major servers refuse to expire, so a
  timeout there would be ignored, and it reports something that already
  happened, so no later transition withdraws it either. A scheduled find on
  Strata goes out with `Urgency::Low` (the notification centre, no toast; still
  `Timeout::Never`, still owned by the pending Slot and withdrawn as before),
  and a manual check is unchanged. Every notification on both frontends carries
  the `desktop-entry` hint `art.calebstew.NixOSUpdateManager`, which the home
  module's desktop entry (see Icons) answers.
- **Owned notifications live in a `Slot`, and the two actionable ones wait on
  an id rather than a handle.** `NotificationHandle::wait_for_action` consumes
  the handle, so a thread parked in it is a notification nothing can close;
  `notify_rust::handle_action` takes the id over its own connection and returns
  on `NotificationClosed` too, which lets the worker thread close the handle
  the slot still holds and end that wait. A slot holds one notification at a
  time, so showing the built shape of an update takes down the unbuilt one. It
  also carries an epoch bumped by every close, because those notifications
  reach the bus from their own thread: a withdrawal that overtakes the show
  suppresses it rather than leaving something on screen that was already meant
  to be gone. The stage banner and the progress bar are additionally
  `Hint::Transient`, so closing them leaves nothing in the notification centre.
- **Notifications wait for a server, the worker does not.** At login the
  daemon can start before anything owns `org.freedesktop.Notifications`, and a
  send then fails with `ServiceUnknown` -- which once lost the blocked notice
  outright, since it is sent once, on the transition. So `notify.rs` holds
  every notification in a `Gate` until `GetServerInformation` answers (polled
  every 500 ms on a thread of its own, for at most 60 s), then delivers the
  queue in order and runs everything inline from then on.
  `GetServerInformation`, not `NameHasOwner`, because an activatable server has
  no owner until a call starts it. Queued owned notifications still read their
  slot's epoch when they are asked for, so a stage that ends before the server
  appears never shows its banner; the build's progress bar is the one thing
  not held back -- it returns a handle to the worker, so before the server it
  is simply the tray's alone.
- **Blocked is a refused apply, not a dirty checkout.** Check and build read
  only committed `main` through the worktree, so uncommitted work cannot affect
  them and they never block. The hazard is at apply time: if the running system
  was not built from committed `main`, applying an update built from `main`
  silently replaces it. So a check also evaluates `main`'s system and home
  toplevels at `main`'s *own* lock (the bumped lock is set aside in the
  worktree and restored byte for byte, verified against `lock_hash`) and
  records them as `PendingUpdate.baseline`. Equal to `/run/current-system` and
  the home profile means the update is exactly the lock bump. Different (a
  rollback, an unswitched commit, a build from uncommitted work) means it also
  carries or reverts other changes, and the tray and the notification say so.
  The baseline is only evaluated once the lock has moved, so an up-to-date
  check stays at two evaluations. A half also matches when it runs the update's
  own build, which is a partial apply, not drift. What runs can move without
  `main` moving, so the comparison is redone on restore, on an unchanged
  re-check and after the build. Apply is refused only when `flake.lock` itself
  is modified, or when the checkout is dirty and the baseline differs or is
  *unknown* (it did not evaluate, or `state.json` predates it; refusing is the
  safe side). The daemon never stashes. It says so once (notification on the
  transition only) and re-polls every 30 s, leaving through `restore()`, which
  no longer looks at the working tree at all. A manual check while Blocked
  runs; scheduled ones skip. The baseline is daemon-only and never crosses the
  pipe. Known limitation: a configuration that embeds `self.rev` /
  `self.dirtyRev` has a toplevel that depends on the commit, so after a daemon
  apply its next baseline differs from what runs and it sees "includes other
  changes" and a dirty-checkout refusal.
- **The scheduler lives in the daemon, not a systemd timer.** It has to know
  daemon state (never during a build or apply, not while an apply is refused,
  reset by a manual check), a timer could only poke the control interface's
  `Check`, which is a manual check and always reports, and its
  lifetime already is the session. The loop is `recv_timeout` over the worker's
  own schedule, capped at an hour because `Instant + Duration::MAX` panics.
- **A failed build leaves the update pending and unbuilt**, hidden behind the
  failure block until the next successful check -- the same convention as a
  failed apply.
- **Home activation runs in a transient unit** (`systemd-run --user --wait
  --collect`), never as a child of the daemon. The new generation nearly always
  carries a changed `app-art.calebstew.NixOSUpdateManager.service`, and
  sd-switch stops every changed unit before it starts any -- so when the
  `activate` script sat in the daemon's cgroup, stopping the daemon killed the
  activation between those two phases and left the shell, the polkit agent and
  the daemon itself stopped with nothing to start them.
- **The activation's output goes to `<cache_dir>/home-activation.log`, never
  `--pipe`.** The pipe's read end is the `systemd-run` client, a child of the
  daemon in its cgroup, so stopping the daemon killed it; sd-switch's next
  write then hit EPIPE, and it panicked before it started anything, leaving the
  daemon stopped. The file (`StandardOutput=truncate:`, stderr on the same
  file) outlives both processes, and a failed activation quotes its last 40
  lines. The `systemd-run` stand-in in `pipeline.rs` honours that property.
- **Main having moved is not by itself a stale update.** The daemon can still
  be stopped before the activation script returns, or the script can fail; the
  lock merge already happens before activation for that reason. So `restore()`
  and `apply` judge `main` against the update (`MainAt`). Still at `main_rev`
  (*Checked*), or on the update's *own* merge (*Merged*: the adopted commit, or
  one commit on `main_rev` that changes only `flake.lock`, to the update's
  lock, recognised by content, not by "main == update branch"), the update is
  pending, and a retry skips the half already done (`os_done` / `home_done`).
  Moved any other way, it is stale. `restore()` treats a persisted update whose
  two paths are what the system runs as *applied* -- checked first, before
  `main_rev`, which the merge has legitimately moved -- and sends the "Update
  applied" notification the old daemon never got to. A check after such a
  partial apply finds `main`'s lock already current and returns `Unchanged`,
  not up to date, so the half still pending is not dropped.
- **With the NixOS module, the system half is a unit, not `run0`.** `run0`
  starts a transient unit, and polkit is asked before that unit exists, so the
  prompt cannot say what will run. `nixosModules.default` installs
  `nixos-update-apply@.service`. The daemon starts
  `nixos-update-apply@<switch|boot>:<store name>.service` when `systemctl cat`
  finds the template (checked at every apply, so adding or removing the module
  needs no daemon restart, and a masked template falls back to `run0`), and
  uses `run0` otherwise. A flag set by the module would mean configuring both
  the NixOS and the Home-Manager side. The instance is validated, never
  escaped: anything `systemd-escape` would change is refused (allowed:
  `[A-Za-z0-9:_.-]`, containing `-nixos-system-`, at most 255 characters), and
  the unit takes the raw `%i`. So the prompt is readable, and a `\x2f` is a
  refused backslash rather than a `/`. `apply-unit.sh` checks the same
  allowlist, and `apply-system.sh` still validates its two arguments (and
  refuses a path below a toplevel). A path the unit cannot name is an error,
  not a silent fallback to `run0`. `systemctl`, like `run0`, comes from PATH and
  not the wrapper (`NIXOS_UPDATE_SYSTEMCTL` is the test seam). The optional
  polkit rule (`passwordlessGroup`, off by default) is limited to
  `verb == "start"` on names matching the same allowlist, and amounts to root.
- **Status 4 through the unit:** `systemctl start` cannot return the helper's
  status, so the unit has `SuccessExitStatus=4`. A failed instance would make
  every later switch exit 4, so the unit also has
  `CollectMode=inactive-or-failed`. The daemon lists the failed units itself
  after a `switch` (`units_failed_warning`, leaving the module's own instances
  out; `boot` activates nothing and is not asked). `systemctl`'s own exit 4 is
  a declined prompt (`EXIT_NOPERMISSION`), checked on stderr first and never
  read as the switch's status. The unit is `restartIfChanged = false` and
  `X-StopOnRemoval=false`, because the switch it runs nearly always changes it.
- **Exit status 4 from `switch-to-configuration` is a finished switch, not a
  failed one.** The profile, boot entry and activation are all done by then;
  the status only says some unit is `failed` afterwards, and it lists *every*
  failed unit on the system, whether the switch touched it or not. It was
  once treated as a failure and the result was the worst of both worlds: the
  new system already running, `flake.lock` unmerged and home stale -- the
  very things a retry would then skip. (The trigger was `fwupd-refresh.timer`
  elapsing in the window where activation had `polkit.service` stopped.) The
  daemon now counts the OS half as done and carries the warning as a caveat
  on the "Update applied" notification, next to a failed lock merge. Every
  other non-zero status is still a failure.

## Review dialog

"Review changes…" opens a GTK4/libadwaita window listing the flake inputs that
moved and the per-package `old → new` versions. It is opened twice per update:
before the build (`built: false`) it shows the installed-package changes and
the plan as a banner, and its one action is `Build`; after the build it shows
the closure diff with the four apply modes on an `AdwSplitButton`. It is the
crate's **second binary** (`nixos-update-review`, `src/bin/review.rs`),
sharing `src/lib.rs` with the daemon and nothing else.

Things that are the way they are on purpose:

- **A separate process, not a window in the daemon.** The tray keeps its
  current footprint, GTK is resident only while the window is up, and a GUI
  crash cannot take the tray down. The daemon writes one line of JSON
  (`ReviewRequest`) to the child's stdin and reads one line back
  (`ReviewChoice`) on a **detached thread**, then sends an ordinary
  `Command::Apply` -- the same shape `notify.rs` already uses for the "Apply
  now" button. The stdin write is on that thread, not the worker: a large
  update exceeds the pipe buffer and would deadlock the worker against a child
  that has not started reading.
- **The dialog carries no authority.** Its entire outbound vocabulary is
  `ApplyMode` plus `Build`, exactly what the tray already sends, and
  `Worker::build` / `Worker::apply` re-check the pending state, `main_rev`, the
  lock hash and the out-links as usual. So a request that goes stale while the
  window is open produces an apply the daemon refuses, and `ReviewRequest`
  needs no rev echoed back -- which also keeps `Command` `Copy`, as `tray.rs`'s
  `Fn` closures require.
- **The wire spellings are pinned by tests** (`lib.rs`). They are the only
  contract between two binaries, so a rename that compiles on both sides would
  otherwise fail silently at runtime. `PROTOCOL_VERSION` exists because a home
  activation can leave an old daemon running against a new dialog until the
  unit restarts. It checks for equality, so an additive, display-only
  `#[serde(default)]` field (`restart_needed`) does not bump it: a bump would
  make an old dialog reject a request it would otherwise render correctly.
- **GTK4, not Qt.** The Rust bindings are C-ABI and mature, so there is no
  `cxx-qt` C++ glue and no libstdc++ ABI hazard between the plugin and the
  host. libadwaita picks up the desktop's named colours, so the dialog is
  themed with no plumbing of its own.
- **The window floats via a "ghost parent".** Wayland has no
  `_NET_WM_WINDOW_TYPE_DIALOG`; the only signal is `xdg_toplevel.set_parent()`,
  and GTK emits it only for a parent that has actually been *mapped*. So the
  dialog maps one that cannot be seen -- 1×1, non-resizable (so a tiling
  compositor floats it rather than tiling it), undecorated and
  `opacity 0` -- and keeps it for its lifetime. Measured on Hyprland: a plain
  toplevel is tiled full-height, `set_modal(true)` alone does nothing, and
  hiding the parent *before* presenting the child does not float it either.
  Every hide-it-afterwards variant is a timing race with a visible flash; this
  one has no race. Close the ghost with the window or the process never exits.
- **`nix flake update`'s output is on stderr**, not stdout -- nix prints the
  lock diff through its *warning* logger -- and the entries are multi-line.
  `updater/inputs.rs` parses it, leniently: this is decoration, so a nix format
  change must yield an empty list rather than break update checking.
- **`diff.rs` keeps what it used to throw away.** It parsed versions and the
  size delta only to classify a line; both are now retained. A row with **no
  versions on either side is normal** -- nix prints only a size delta when a
  package is rebuilt at the same version (6 of 33 rows in a real check) -- and
  renders as "same version, rebuilt". That is also why the size delta is shown
  despite not being version information: it is the only thing those rows have.
- **`PendingUpdate`'s newer fields are `#[serde(default)]`.** `load_pending`
  swallows deserialize errors and returns None, so without the default an
  existing `state.json` would be silently discarded on upgrade -- which reads to
  the user as the tray forgetting a pending update.
- **`dontWrapGApps` plus a manual `wrapProgram`.** `wrapGAppsHook4` would wrap
  both binaries and fight the existing `postFixup`; taking `gappsWrapperArgs`
  by hand gives each binary only what it needs. The daemon finds the dialog as
  a *sibling* of its own executable, which survives makeWrapper because both
  wrappers stay in `$out/bin`.

## Strata frontend

`--frontend strata` (`frontend = "strata"` in the module) replaces the tray
item with one `menu` tile in Strata's overlay (`src/strata.rs`),
`art.calebstew.NixOSUpdateManager/updates`. The daemon owns that bus name
because Strata checks a non-Flatpak app id against the caller's owned names.
The worker sees only `Ui`; `Config.frontend.is_strata()` is how a module words
things differently. The default is `tray`, except that the home module defaults
`frontend` to `strata` and `terminal` to `programs.strata.terminal.package`
when the same configuration sets `programs.strata.enable`. It reads those with
`or`, so neither flake imports or requires the other (`checks.hm-module`
evaluates it against a stub of the two options). It never names the tile in
`programs.strata.overlay.tiles`: a list the user writes would replace it, and
pre-approving the tile is theirs to decide.

Things that are the way they are on purpose:

- **The rows are the tray's contextual block, flattened, with Check last.** A
  tile row has no `enabled`, so a row that cannot act right now is left out
  rather than shown dead. Checking and Applying therefore have no rows, and
  Building has only Cancel, which goes through the `Canceller` as in the tray.
  There is no Quit row: the daemon is a session service, and Quit in the
  overlay would lose update checks with no way back from the same UI. A
  `select` for a row not in the current list raced a state change and is
  dropped. The precedence is the tray's: Blocked > Building > recorded failure
  > pending update. The Claude row shows whenever a failure is recorded; only
  "Open failure report" needs a terminal.
- **The glyph is hand-written path data, not generated from `icons/`.** Strata
  strokes `glyph-path` in its own colour with no fill or dash array, so there
  is no tile: it gets the tile's white glyph scaled x1.4 about the centre to
  fill the 24-unit grid (baseline at y=20.5 in every state there), the dashed
  baseline is written as segments and the solid arrowhead as the same triangle
  closed, and colour is lost. `icons/*.svg` stay the source of truth; when
  they change, update the constants in `strata.rs`. The error dot is `h.01`,
  not zero-length: Strata strokes on a canvas, which prunes zero-length
  subpaths (Strata's own glyphs do the same). The building bar at 0 % is
  omitted, because a round cap would draw a dot; its length is `15·percent/100`
  in hundredths, exact per whole percent.
- **Signals are believed only from the Strata name's current owner.** Any peer
  can send a signal with Strata's interface and path. Every `NameOwnerChanged`
  that gives the name an owner is a fresh strata-core with none of our tiles,
  so the tile is registered again with the current state.
- **The tray item stands in when the tile cannot be the UI**: the tile is
  denied, `Register` fails, or the Strata name has had no owner for 10 s
  (`ABSENT_GRACE`, counted from startup too). `pending` does not count,
  because the overlay's request row is itself visible. An approved tile takes
  the UI back and the tray item is withdrawn. The 10 s matches Strata keeping a
  closed app's tile dimmed for 10 s, so a strata-core restart does not flash a
  tray item. With no session bus at all the tray item is shown for good.
- **Updates are diffed and coalesced to one per 100 ms** on the tile thread,
  because Strata draws at most ten a second. The thread polls the bus every
  50 ms, and `Ui::shutdown` waits for it (up to 2 s) so the tile is removed
  before the process exits.
- **Notifications are quieter here**: see "Every notification either expires or
  has an owner".

## Strata palette

Strata's palette (`Mod+Space`) gets the daemon's commands from two layers,
split so that none is offered twice -- Strata merges nothing, and a desktop
action and a command with the same label would both show as "NixOS Updates:
Check for updates".

Things that are the way they are on purpose:

- **Check is a desktop action, everything else a command.** The hidden entry
  has `Actions=check;` with `Exec=<daemon> check`, a client of the control
  interface: static, nothing to approve, works on either frontend, and Check is
  the one command that always means something. `src/palette.rs` registers the
  rest over `art.calebstew.Strata.Commands1` (Strata's
  `docs/external-commands.md`), and never a `check`. `checks.hm-module`
  asserts the entry has exactly that one action.
- **The command set is the tile's rows.** `palette::commands` is
  `strata::rows` without Check, with the apply rows folded into one
  `apply` command that `opens` a view. A row that cannot act is left out
  rather than sent `enabled: false`, as on the tile. Progress is not in the set
  (the tile shows it), so a build sends one `SetCommands` at its start and one
  at its end; sends are diffed and at most one per 100 ms. An empty first set
  is not sent, so the approval card names real commands. A failed
  `SetCommands` (a strata-core that took the name but is not serving yet) is
  retried after 5 s rather than counted as sent. An `Invoked` counts only for
  an id in the registered set, so the tile's `apply-*` ids can never apply
  without the view. "Review changes" has no "…": in the palette that means a
  view. The palette also runs on the tray frontend, where Claude opens in the
  terminal, so its `View` has `claude_available` false there without one.
- **Apply is a view item with `confirm`, never a one-Enter command.** The
  palette ranks by habit, so a flat Apply would become the first row after a
  letter or two. The view lists `apply_items` (the tile's apply rows, default
  first and tagged `default`), each with `confirm`; a `Chosen` whose mode is
  not offered now is dropped, and an open view is updated or closed when the
  state moves. A pick is the user's own, delivered by Strata as a unicast
  signal believed only from the owner of `art.calebstew.Strata.Commands`, the
  same channel as a tile row; the control bus still has no Apply.
- **Both frontends, on the connection owning the app id.** Strata allows one
  connection per app id and checks it owns the name, so `palette::Server`
  attaches beside `control::Server`: the tile thread on Strata,
  `control::spawn`'s thread on the tray. It is one more `Ui` in `Fanout`,
  independent of the tile's approval and of the tray fallback. With no owner of
  Strata's commands name nothing is sent; a new owner gets the set again.
  `attach` turns on `set_signal_match_mode(true)`, because by default the dbus
  crate hands a signal to the *first* matching receiver only, and the tile's
  NameOwnerChanged receiver would swallow the commands name's changes.
- **Not pre-approved.** The module never sets
  `programs.strata.permissions.commands`, for the same reason it never names
  the tile. `denied` stops all `SetCommands` until it is forgotten or
  strata-core restarts. The Inbox mutex is never held across a D-Bus call, so
  the worker cannot wait on Strata, and palette calls time out after 1 s,
  because they block the thread that also drives the tile and the control
  interface.

## Control interface

`art.calebstew.NixOSUpdateManager1` at `/art/calebstew/NixOSUpdateManager` on
the session bus (`src/control.rs`), and the `status`, `check` and `build`
subcommands that are its clients (`src/client.rs`). Documented for users in
`docs/content/control.md`.

Things that are the way they are on purpose:

- **The control interface is one more `Ui`, not a worker feature.** `ui::Fanout`
  feeds it beside the frontend, so the worker knows nothing of it. It queues
  one `PropertiesChanged` per change rather than diffing on each poll, so a
  `--wait` client cannot miss a `checking` that ends within one poll.
- **The bus name is owned on both frontends, by one connection.** On Strata it
  is the tile's connection, because Strata checks the registering connection
  owns the app id. On the tray it is a connection of its own
  (`control::spawn`). A daemon that cannot have the name runs without the
  interface. Method dispatch is written by hand on the `dbus` crate already in
  the tree.
- **No Apply on the bus.** `Check()` and `Build()` only. Apply changes the
  running system and asks for a password, so it stays behind a click. Like the
  tray and the dialog, the interface carries no authority: the worker
  re-checks every command, and answers `Busy` or `NothingToBuild` as errors.
- **With no subcommand the binary is the daemon.** `subcommand_negates_reqs`
  keeps `--flake` required for the daemon alone. The exit codes (0 up to date,
  done or queued; 10 update available; 2 failed or blocked; 3 not running; 4
  busy or refused) and the `status --json` spelling are a documented contract,
  pinned by tests. A recorded failure exits 2 even in `updates-available`, as
  the tray lets a failure win; `build --wait` exits 0 only when the update ends
  up built, and gives up with 2 if the daemon has not started the request
  within 60 s. `tray::status_line` is a free function so `Summary` is the
  tray's line verbatim.

## Failure reports

A failed check or apply records an `ErrorReport` on the worker and grows two
menu entries -- "Open failure report" and "Troubleshoot with Claude" -- which
also appear as buttons on the error notification. Both write the same
deterministic Markdown to `<cache_dir>/troubleshoot.md` and open it in the
user's terminal: one in `$EDITOR`, the other as the opening prompt of a Claude
Code session cwd'd to the flake checkout. One writer, two ways to open it.

The tray menu is **contextual and exclusive**: between "Check for updates" and
"Quit" there is at most one block, and a recorded failure beats a pending
update. The consequence is deliberate -- a failed apply leaves `State::
UpdatesAvailable` so its idempotence guards can resume it, but the Apply
submenu is hidden until the next successful check clears the failure.

Things that are the way they are on purpose:

- **The report is written on click, not on failure.** It quotes `git status`,
  the branch revs and the daemon's own journal, and those are only worth having
  as of the moment someone is about to debug them. `last_error` is likewise
  in-memory only, unlike `PendingUpdate`: it quotes this boot's journal.
- **The journal comes from `INVOCATION_ID`**, falling back to `-t
  nixos-update-manager` for a bare `cargo run`. `journalctl` is deliberately
  not in the `makeWrapper` PATH, for the same reason `run0` is not: it has to
  match the running system.
- **Both quoting sections are capped** (32 KiB of error, 24 KiB of log, tails
  kept). A failed `nix build` puts its entire log into the anyhow chain *and*
  the journal, and an unbounded report is one nobody reads.
- **Claude gets the path in prose plus `--add-dir <cache_dir> -- <prompt>`**,
  not an `@` reference: `@` is CLAUDE.md import syntax, and the report lives
  outside the checkout the session is rooted in. The positional prompt (no
  `-p`) is what starts an interactive session with it already submitted, and
  the `--` is load-bearing -- `--add-dir` takes `<directories...>`, so without
  it the prompt is read as another directory and the session opens empty.
- **`editor` is a PATH-resolved string, `claudePackage` an absolute store
  path.** The editor should be whichever editor the home profile installs, not
  a second one from the store; Claude should not depend on the unit's PATH.
- **On the Strata frontend, Troubleshoot starts a hosted agent.** `strata agent
  spawn --title "NixOS update failed: <op>" --name troubleshoot-<op>-<MMDD> --
  <prompt>` (PATH-resolved, cwd = the checkout, because Strata's CLI has no cwd
  flag), with the report inline in the prompt, because a hosted agent has no
  `--add-dir`. If the spawn fails the terminal launcher runs, and with no
  terminal the error notification shows. The tile's Claude row therefore needs
  no terminal, only the report row does. The cost: the agent works in a new
  worktree and branch that must be merged before the next check.
- With no terminal configured at all the terminal entries are never shown
  rather than shown broken.

## Icons

The daemon borrows no freedesktop icon names at all. Besides the application
mark (below), it ships sixteen source SVGs of its own: eight status badges (idle, checking, up-to-date,
updates-available, applying, building, error, blocked) and eight menu glyphs
(search, apply, review, report, troubleshoot, quit, build, cancel), with
`building` rendered as 21 frames (`building-000` … `building-100`, one per
5 %) that the daemon picks between by rounding the build's fraction. Nothing
is looked up by name, so the icons survive a broken Qt or GTK platform theme:

- the tray icon goes out as an SNI **pixmap** (ARGB32, big-endian), with
  `IconName` deliberately left empty -- a host prefers the name whenever it can
  resolve one, so setting both would mean our art is never drawn;
- menu entries go out as dbusmenu **`icon-data`** (raw PNG), with `icon-name`
  empty for the same reason;
- notifications get an **absolute path** to the 64px PNG.

**Every status icon is the application mark, recoloured.** The rounded tile
of `icons/app.svg` (`x=1 y=1 22x22 rx=5.5`, `currentColor`) in the state's
colour, and on it the mark's own white glyph at stroke 2.4: an arrow landing on
a baseline (`M12 5.5v8`, `m8 10.5 4 4 4-4`, `M6.5 18h11`). That glyph is the
identity and must stay in every state -- a tray icon's first job is to say
*which daemon* it belongs to, and an earlier draft that used a plain ring as
the constant element failed at exactly that (a ring plus a checkmark is
indistinguishable from any VPN or sync indicator). The tile supplies its own
contrast, which is what lets one palette read on light and dark panels; the
cost, accepted, is that a resting state is a block of colour rather than a
bare glyph. State is carried by three channels:

| Channel | Values |
|---|---|
| tile colour | one per state -- cool while the daemon works (checking blue, building sky, applying violet), warm when it is the user's turn (decide amber, fix the checkout orange, broke red), slate and green at rest. Teal is the mark's alone. |
| arrowhead | stroked chevron (settled) / solid (wants attention, or data moving): the same triangle filled *and* stroked, so under the round join it has exactly the chevron's footprint |
| baseline | solid (settled) / three butt dashes `3.2 1.9` over the round-capped extent `x 5.3-18.7` (busy) / gapped under the tip (blocked: the arrow cannot land) / track at 35 % with a solid segment growing left to right (building) |

Consequences worth knowing before editing the art. The baseline sits at `y=18`
in every state on purpose, so the glyph does not visibly jump when the daemon
changes state -- including across the 21 building frames. `idle` and
`up-to-date` are deliberately the same shape, separated only by hue -- both mean
"nothing to do", and `idle` only exists until the first check runs. `error` is
the single state that breaks the pattern: the arrow is replaced by an
exclamation landing on the baseline. An earlier design kept a ~70 % arrow beside
the bang; inside the tile at 16px that left two marks of ~4px each, and the
tile, its hue and the baseline already say which daemon it is. The glyph is
white and hard-coded, like `app.svg`'s, so every status colour has to carry
white: the defaults are 600-700 shades, and an override picked for the older
bare pastel glyphs (the `icons.<state>` option descriptions say so) will need
darkening. The menu glyphs stay bare, stroke 2, `currentColor`: menu rows are
monochrome, and a tile there would be noise.

`icons/` holds the SVG sources -- one 24px grid, everything coloured through
`currentColor` -- and `nix/icons.nix` rasterizes them with `resvg
--stylesheet`, one colour per argument (the states are `Status` context, the
menu glyphs are `Actions`):

```nix
pkgs.nixos-update-manager-icons.override { error = "#b91c1c"; }
```

The building frames come out of that same stylesheet: `building.svg` draws the
bar as a second copy of the baseline with `stroke-linecap="butt"` (a round cap
on a zero-length dash renders as a dot, so 0 % would not be empty), and each
frame's CSS sets `#progress { stroke-dasharray: <L> 100 }` with `L` the first
`11·p/100` units of the 11-unit baseline. Verified on resvg 0.48 to render
byte-identically to an explicit `h<L>` path. Lengths are absolute because resvg
does **not** honour `pathLength`; the derivation computes them in hundredths
(`p·11`), exact for every whole percent. The plain `building.png` is the 0 % frame, so the state has
a name without a fraction; a frame the daemon cannot load falls back to
`applying`'s pixmaps (and `blocked` to `error`'s), so an icons derivation that
predates a state still keeps the tray on our own art.

It is a **separate derivation from the daemon on purpose**. The daemon takes the
rendered tree as a runtime path (`--icon-dir`), so a recolour re-realizes one
`runCommand`; folding the store path into `nix/package.nix`'s wrapper would
put it in that derivation's `postFixup` and make every palette change recompile
the Rust crate.

The colours are also module options (`services.nixos-update-manager.icons.<state>`),
null by default so the icons package's own palette applies; `iconPackage` is
the escape hatch, and it is the one that matters while the module is enabled:
the unit always passes `--icon-dir`, so overriding `nixos-update-manager-icons`
on `package` only changes the binary's standalone default.

The home module also installs a **hidden desktop entry**,
`applications/art.calebstew.NixOSUpdateManager.desktop` (`Name=NixOS Updates`,
`NoDisplay=true`, `Exec=` the daemon, `Icon=` the absolute path of the 64px
application mark, `apps/nixos-update-app.png`, one `[Desktop Action check]`: see "Strata palette"), which is what the `desktop-entry` hint on
every notification names, so a notification server can group them and offer
per-app rules. It is generated in the module, not the package: the icon path is
the icons package's, and putting that store path in the package would make a
palette change recompile the crate. Users of the bare package get no entry.

The user unit is `app-art.calebstew.NixOSUpdateManager.service` for the same
identity: xdg-desktop-portal reads a caller's app id from its unit's name
(`app-<AppID>.service`) and wants a desktop entry of that id, so the two must
match (`checks.hm-module` asserts it). There is no alias for the old name,
`nixos-update-manager.service`.

**The application mark, `icons/app.svg`, is not a state icon.** It is the
project's identity: the arrow on a baseline, shortened and stroked at 2.4 so
it holds at 16px, in white on a rounded tile -- and the template every status
icon is drawn on, so `idle.svg` is this file in slate. Change the glyph or the
tile here and change the eight status sources (and `strata.rs`, scaled) with
it. The tile is
part of the mark and supplies its own contrast, which is why one file works on
light and dark backgrounds with no media query (GitHub's README, a favicon, a
desktop entry). The tile is `currentColor`, with `color="#0f766e"` on the root
for everything that renders the file as is; `nix/icons.nix` recolours it from
its `app` argument (no module option) into the `apps` context. The daemon
never looks it up, and notifications keep the per-state badge, which says
something. The README points at the file and `nix/docs.nix` copies it in;
the one copy kept by hand is inlined in `docs/assets/social.svg` (resvg
resolves no external images there), so keep the two in step.

## Documentation site

`docs/` is a Zola site published to GitHub Pages at
<https://calebstew.art/nixos-update-manager>, and linked from the landing page
in `calebstewart.github.io`'s `config.toml`. It documents three things and
stops there: what the daemon is, how to install it, and every option. The
design notes live here in CLAUDE.md, not on the site.

Things that are the way they are on purpose:

- **Pages is on the Actions source, not a branch.** `.github/workflows/pages.yml`
  runs `nix build .#docs` and hands `result/` to `upload-pages-artifact`, so
  nothing is ever committed to a `gh-pages` branch and CI builds the same
  derivation you preview with. The store tree is copied out with `cp -rL`
  first: the upload action will not follow the symlink, and the store is
  read-only.
- **A *project* Pages site, so `base_url` carries a sub-path.** Every internal
  link goes through `get_url` or a `@/`-prefixed markdown link, both rewritten
  against it. A hand-written `/foo/` would resolve against the domain root and
  land on the landing page's 404.
- **Zola 0.23 is Tera 2: no `{% import %}`, no macros, and no shortcodes.**
  `templates/toc.html` is an `{% include %}` with the caller setting
  `toc_entries`. `current_url` is what the nav compares against, which keeps it
  out of the page/section distinction. Shortcodes became *components*:
  `{% component tray(state) %}…{% endcomponent tray %}` in any template file
  (they live in `templates/mockups/`), called as `{{ <tray state="built" /> }}`
  from markdown or a template, `{% <feature title="…"> %}…{% </feature> %}`
  with a body. Non-string arguments are braced (`size={32}`, `name={s[0]}`);
  defaults in the definition are not. A body arrives unrendered, hence
  `body | markdown | safe`, which also resolves `@/` links.
- **A component must never emit a blank line.** Its output is spliced into the
  markdown before the markdown is rendered, so a blank (or whitespace-only)
  line ends the HTML block and the rest is indented code -- escaped tags in a
  `<pre>`. Every tag in `templates/mockups/` is `{%-`-trimmed for that reason,
  and the check phase of `nix/docs.nix` fails the build on the symptom.
- **The mock-ups quote the code.** Every label, status line, notification
  body and CLI line in `templates/mockups/` is copied from `tray.rs`,
  `state.rs`, `lib.rs`, `notify.rs`, `review.rs`, `strata.rs`, `palette.rs` and `client.rs`,
  around one example update (12 packages, 38 paths of 412.0 MiB, 2 local
  builds; 60 % is 23 paths and 1 build) so the numbers agree across
  surfaces. Renaming a string in the code means updating its mock-up. They are
  drawn in their own colours in both schemes -- a dark desktop in the icons
  package's default palette, which is made for dark panels -- and the glyphs
  are `icons/*.svg` path for path (`mockups/glyph.html`).
- **The mobile nav is a `<details>`.** Its `<summary>` is the menu button and
  the TOC below the wide breakpoint is another, so the site has no
  JavaScript at all.
- **Syntax highlighting is `style = "class"`** with a light and a dark theme.
  The generated stylesheets are named after zola's highlighter
  (`giallo-light.css`, `giallo-dark.css`) and every span carries *both*
  classes, so both files are linked and the dark one is gated on
  `prefers-color-scheme`.
- **`SSL_CERT_FILE` is set in `nix/docs.nix`.** Zola 0.23 builds a reqwest
  client up front for `load_data` and panics when the sandbox has no CA
  certificates. The site fetches nothing; this only lets the client construct.
- **The palette is teal and amber**, the icons' own rule: cool while the
  daemon works, warm when it is your turn. Teal is the accent, amber is kept
  for warnings and the user's-turn highlights (the hero's emphasis, the Apply
  stage). Light tokens on `:root`, dark under `prefers-color-scheme`.
- **The mark and the social card are rendered in the build.** `nix/docs.nix`
  copies `icons/app.svg` to `icon.svg` (the favicon and logo), renders it to
  `icon.png` and `apple-touch-icon.png`, and renders `docs/assets/social.svg`
  to `social.png` with `resvg --skip-system-fonts` and Inter from nixpkgs, so
  it is the same on every machine and fetches nothing. `social.png` is the
  `og:image`, and the file to upload by hand as the repository's social
  preview (GitHub has no API for it). For a local `zola serve`, copy
  `icons/app.svg` to `docs/static/icon.svg` first; the copies are gitignored.
- **The overview leads with a warning, and Zola renders it bare.**
  `github_alerts = true` turns `> [!WARNING]` into a blockquote carrying
  `markdown-alert-warning` and *no label of its own*, so the word "Warning" is
  a `::before` in the stylesheet. The README carries the same text, where
  GitHub renders the alert itself.
