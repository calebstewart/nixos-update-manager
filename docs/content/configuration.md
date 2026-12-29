+++
title = "Configuration"
weight = 2
description = "Every option on services.nixos-update-manager, and the flags behind them."
+++

Everything is configured through `services.nixos-update-manager`. Only
`flakePath` is required; the rest have defaults that work.

```nix
services.nixos-update-manager = {
  enable = true;
  flakePath = "${config.home.homeDirectory}/nixos";
  branch = "nixos-update";
  remote = "origin";
  autoPush = true;

  checkInterval = "6h";
  autoBuild = true;
  quietInputs = [ "my-dotfiles" ];

  terminal = pkgs.alacritty;
  terminalArgs = [ "-e" ];
  editor = "nvim";
  claudePackage = pkgs.claude-code;

  icons = {
    error = "#b91c1c";
    updatesAvailable = "#b45309";
  };
};
```

## Options

| Option | Type | Default | Purpose |
|---|---|---|---|
| `enable` | bool | `false` | Run the daemon as a user service bound to `graphical-session.target`. |
| `flakePath` | string | *required* | Git checkout of the flake to update and merge back into. |
| `branch` | string | `"nixos-update"` | Branch the update is built on, in a worktree of its own. Fast-forwarded into `mainBranch` after a successful apply. |
| `mainBranch` | string | `"main"` | The checkout's own branch: what checks build from and what a successful apply fast-forwards. Must differ from `branch`. |
| `remote` | null or string | `"origin"` | Remote a check fetches `mainBranch` from first. A remote branch that is ahead is the update, and no `nix flake update` runs. Null checks locally only. |
| `autoPush` | bool | `false` | After an apply merges this host's own lock bump, push `mainBranch` to `remote`, fast-forward only. A failed push is a caveat on the applied notification. |
| `checkInterval` | null or span | `null` | Check on this interval unasked (`"30m"`, `"6h"`, `"1h30m"`, `"1d"`). Null means only from the tray. |
| `autoBuild` | bool | `false` | Build as soon as a scheduled check finds an update. Applying is never automatic. |
| `quietInputs` | list of string | `[ ]` | Inputs whose movement alone a scheduled check does not notify about. Still updated and built. |
| `frontend` | `"tray"` or `"strata"` | `"strata"` with `programs.strata.enable`, else `"tray"` | A tray item, or a tile in Strata's overlay. See [Strata](#strata). |
| `terminal` | null or package | Strata's `terminal.package` with `programs.strata.enable`, else `null` | Terminal the troubleshooting entries open in. Null falls back to `$TERMINAL`; with neither, those entries are not offered. |
| `terminalArgs` | list of string | `[ "-e" ]` | Arguments that make `terminal` run a command. `[ ]` for a terminal that takes it positionally. |
| `editor` | null or string | `null` | Editor for the failure report, resolved from `PATH`. Null falls back to `$EDITOR`, then `nvim`. |
| `claudePackage` | null or package | `null` | Claude Code for "Troubleshoot with Claude", passed by absolute path. Null resolves `claude` from `PATH`. |
| `icons.<state>` | null or string | `null` | `#rrggbb` for one state's icon. Null keeps the icon package's own colour. |
| `iconPackage` | package | derived | The rendered icon theme the daemon is pointed at. Defaults to the icons package with the non-null `icons.*` applied. |
| `package` | package | this flake's | The daemon package. |

## The system unit

The NixOS module, `nixosModules.default`, has its own
`services.nixos-update-manager` in the host's NixOS configuration. It installs
the unit the daemon applies the system half through; see
[Installation](@/installation.md#the-system-unit).

```nix
services.nixos-update-manager = {
  enable = true;
  # passwordlessGroup = "wheel";
};
```

| Option | Type | Default | Purpose |
|---|---|---|---|
| `enable` | bool | `false` | Install `nixos-update-apply@.service`. The daemon then starts it for the system half of an apply instead of `run0`, and the polkit prompt names the unit and the store path. |
| `passwordlessGroup` | null or string | `null` | Members of this group start the unit without authenticating. Null keeps the prompt. |
| `package` | package | this flake's | The package whose helper the unit runs. |

`passwordlessGroup` adds a polkit rule that only covers *starting* an
instance of this unit whose name the unit would accept. That is still the power
to activate any NixOS system closure in the store, which is root in all but
name — so only name a group that could already become root without a password.

## The checkout and the branch

`flakePath` must be a git checkout that declares
`nixosConfigurations.<hostname>` and `homeConfigurations."<user>@<hostname>"`.
It is a *path*, not a flake reference: the daemon runs git in it.

The daemon never touches your working copy. It keeps a `git worktree` of the
checkout on `branch` under `~/.cache/nixos-update-manager/worktree`, runs
`nix flake update` there, and builds from that. After an apply succeeds, the
lock bump is fast-forwarded from `branch` into `mainBranch` (`main` unless you set it), leaving the checkout as
if you had updated and committed it yourself.

The commit message says what the update changed:

```text
flake: update nixpkgs, home-manager

Inputs:
  home-manager: 1a2b3c4 (2026-12-01) → 5d6e7f8 (2026-12-20)
  nixpkgs:      801bef6 (2026-12-10) → 56c02bc (2026-12-26)
  (3 transitive inputs also changed)

Packages on desktop:
  firefox 141.0 → 142.0
  ripgrep 14.1.1 → 15.0.0
  + btop 1.4.0
```

The packages are the ones your configuration installs directly
(`environment.systemPackages` and `home.packages`), `+` for one that is new and
`-` for one that is gone. They are listed under the host that applied the
update, because another host on the same repository may install others.

Checks and builds therefore never wait for a clean checkout: uncommitted work
is simply not in the update. The risk is narrower, and it is at apply time. If
the running system was not built from committed `main`, applying an update
built from `main` would replace it. So every check also evaluates what `main`
builds at its *own* lock and compares that with `/run/current-system` and the
home profile. When they match, the update is exactly the lock bump. When they
differ, the tray and the notification say the update also carries or reverts
other changes. That happens after a rollback, after a commit you never switched
to, and after a switch built from uncommitted work.

An apply is refused, in the blocked state, in two cases:

- `flake.lock` itself is modified in the checkout, since the merge back would
  go over it.
- `git status --porcelain --untracked-files=all` prints anything *and* the
  running system is not what `main` builds, or could not be compared. The
  uncommitted work may be what is running.

The daemon says so once, re-polls every 30 seconds, and clears itself when you
commit or discard the changes.

## Several hosts on one repository

When more than one machine runs the daemon against clones of the same
repository, each would otherwise commit its own lock bump to its own `main`.
The histories diverge, and the next pull conflicts on `flake.lock`. So a check
starts by fetching `mainBranch` from `remote` (`origin` unless you set it):

- If the remote's branch is ahead and your `main` fast-forwards to it, that
  commit *is* the update. No `nix flake update` runs. The check evaluates and
  plans the remote's commit as it is, lock included, and an apply fast-forwards
  `main` to it. The review dialog lists no moved inputs for such an update,
  since nix never printed any; the package changes are there as usual.
- Otherwise the check updates the lock locally as it always has. That covers a
  remote with nothing new, one that is behind your `main`, one that has
  diverged from it (logged; reconcile the two by hand), one the checkout does
  not have, and one that cannot be reached. Offline, the check goes by
  whatever was fetched last, so an update another host pushed before you went
  offline is still adopted.

Fetching updates only the remote-tracking ref `refs/remotes/<remote>/<main>`,
as `git fetch` would. Nothing of yours moves until an apply.

```nix
autoPush = true;
```

With `autoPush`, an apply that merged a lock bump of this host's own pushes
`main` to `remote` straight after the merge, so the next host to check adopts
it. The push is fast-forward only. If it fails (another host pushed first, or
the remote is unreachable) the update stays applied and merged, and the
"Update applied" notification carries the reason as a caveat. The daemon runs
git without a terminal, so the remote has to be reachable without a prompt: an
SSH agent, or a credential helper.

## Checking on a schedule

```nix
checkInterval = "6h";
autoBuild = true;
```

`checkInterval` is a run of `<number><unit>` pairs — `s`, `m`, `h`, `d` — so
`"90s"`, `"6h"` and `"1h30m"` are all valid and zero is not. A check evaluates
only. It puts nothing in the store, which is what makes an interval this short
reasonable.

The scheduler lives inside the daemon rather than in a systemd timer, because
it has to know daemon state: it never starts a check during a build or an
apply, or while an apply is refused, and a manual check resets the clock.
A scheduled check that finds nothing new is silent — the same `main` revision
with the same `flake.lock` is the same update, so it notifies only on something
genuinely new.

`autoBuild` extends that to the build: a scheduled check that finds an update
goes straight on to building it, and you get the notification with the update
already built. Applying is never automatic, with or without this.

### Quiet inputs

An input you develop yourself can move many times a day. Name it, and a
scheduled check stops announcing it:

```nix
quietInputs = [ "my-dotfiles" ];
```

Quiet inputs are still updated, checked and (with `autoBuild`) built, and the
tray still shows the update. A scheduled check stays silent when nothing but
quiet inputs moved since the update it last told you about. So a pending
nixpkgs update is not announced again on every commit to a quiet input, but
nixpkgs moving again is. A name covers that input's own inputs
(`my-dotfiles/nixpkgs`) but not other names that merely start the same. A check
from the tray always reports, and if the daemon cannot read nix's list of moved
inputs it notifies as usual.

### GitHub's API rate limit

`nix flake update` asks GitHub's API for the latest revision of every direct
`github:` input: one request per input per check, whatever `tarball-ttl` says.
Inputs of inputs come from their own lock files and cost nothing, and neither
does a `git+https://github.com/...` input.

Without a token GitHub allows 60 requests an hour per IP address, shared with
every `nix flake update` you run yourself and with anyone else behind the same
address. A flake with a few dozen `github:` inputs on a short `checkInterval`
can run out.

A scheduled check that is refused is retried quietly, within the hour and no
later than the next interval. The pending update and the tray state are kept.
After three refusals in a row it is reported as an ordinary failure. A check
from the tray always reports.

The fix is a token in nix's `access-tokens` setting, which raises the limit to
5000 requests an hour. The daemon runs nix as you, so either the system
`nix.conf` or `~/.config/nix/nix.conf` works. A fine-grained token with no
permissions is enough for public repositories. Keep the token out of the
store: `!include` a secret file rather than putting it in `nix.settings`.
`GITHUB_TOKEN` in the environment is not read by nix.

```nix
# NixOS
nix.extraOptions = ''
  !include /run/secrets/nix-access-tokens
'';
```

```
# /run/secrets/nix-access-tokens (from sops-nix, agenix, ...)
access-tokens = github.com=github_pat_...
```

See [GitHub's documentation](https://docs.github.com/rest/overview/resources-in-the-rest-api#rate-limiting)
for the limits themselves.

## Strata

On [Strata](https://github.com/calebstewart/strata) the daemon can be a tile in
the overlay instead of a tray item. When the same Home-Manager configuration
sets `programs.strata.enable`, that is the default, and so is Strata's own
terminal (`programs.strata.terminal.package`) for the troubleshooting entries;
set `frontend = "tray"` or `terminal` to override either. Otherwise, choose the
tile by hand:

```nix
services.nixos-update-manager.frontend = "strata";
```

Either way, the module leaves `programs.strata.overlay.tiles` alone, since any
list you write would replace one it set. Name the tile there yourself:

```nix
programs.strata.overlay.tiles = [
  "network"
  "external:art.calebstew.NixOSUpdateManager/updates"
  "external"
];
```

Naming the tile in `programs.strata.overlay.tiles` places it and approves it.
Without that, the overlay asks once whether to allow it.

The tile shows the state ("Up to date", "12 packages", "Building 42%") with
one more line under it, and its list holds the same actions as the tray menu,
with *Check for updates* last. Rows that cannot do anything at the moment are
left out, and the tile has no *Quit*: the daemon is a session service.
Notifications are the same as with the tray, a little quieter: no banner while
a check runs, and no progress notification during a build, because the tile
shows both.

{{ <tile state="unbuilt" /> }}

If the tile is denied, or nothing provides Strata's tile service for 10
seconds, the tray item appears in its place, so the daemon always has
somewhere to click. That 10 seconds also counts from startup, and a quick
restart of Strata does not bring the tray item up. When the tile is approved
later (Strata starts, or you allow it from the palette's Permissions mode), the
tile takes over again and the tray item goes away.

### The palette

Strata's palette (`Mod+Space`) offers the daemon's commands too, in two ways.

*Check for updates* is a desktop action of the hidden desktop entry the module
installs, so the palette lists it as "NixOS Updates: Check for updates" with
nothing to approve. It runs `nixos-update-manager check` against the running
daemon (see [Scripting](@/control.md)).

Everything else follows the daemon's state, like the tile's rows: *Build
update* (with the download and the number of local builds), *Review changes*,
*Cancel build*, the failure report entries, and *Apply update…*. These are
added by the running daemon, on either frontend, so they disappear when they
cannot do anything and come back when they can.

{{ <palette state="search" /> }}

The first time, Strata asks on a card whether to add the daemon's commands to
the palette. The module does not answer for you. To allow them in Nix:

```nix
programs.strata.permissions.commands."art.calebstew.NixOSUpdateManager" = true;
```

*Apply update…* is never one keystroke. It opens a list of the update's apply
modes, its default first, and each mode asks for a second `Enter`. The system
half still asks for your password as usual.

{{ <palette state="apply" /> }}

To leave *Check for updates* out of the palette, add
`"art.calebstew.NixOSUpdateManager"` to `programs.strata.palette.hideActions`.
To drop the other commands, deny the card, or deny them later from the
palette's *Permissions…*.

## Troubleshooting entries

When a check, build or apply fails, the menu and the error notification grow
*Open failure report* and *Troubleshoot with Claude*. Both write the same
Markdown to `~/.cache/nixos-update-manager/troubleshoot.md` — `git status`, the
branch revisions, the daemon's own journal for this boot, the error chain —
and open it in a terminal. These four options are what they open it *with*:

<div class="mock-pair">

{{ <tray state="error" /> }}

{{ <notification kind="failed" /> }}

</div>

```nix
terminal = pkgs.alacritty;
terminalArgs = [ "-e" ];        # [ "-e" ] suits most; [ ] for kitty-style
editor = "nvim";
claudePackage = pkgs.claude-code;
```

`terminal` is the one that gates the rest. With no `terminal` and no
`$TERMINAL` in the environment, neither entry is shown at all, rather than
shown and broken.

`editor` is deliberately a `PATH`-resolved string rather than a package: the
report should open in whichever editor your home profile installs, not in a
second copy from the store. `claudePackage` is the opposite — an absolute store
path, so it does not depend on the unit's `PATH`. The Claude entry opens an
interactive session rooted in the flake checkout with the report already
submitted as its first prompt.

On the [Strata](#strata) frontend *Troubleshoot with Claude* does something
else: it runs `strata agent spawn` (resolved from `PATH`, so it matches the
running Strata) with the flake checkout as its working directory, and the
failure report goes into the prompt itself, below a short preamble that asks for
the cause and a proposed fix and says not to apply the update. The agent is
titled `NixOS update failed: <operation>` and works on a branch named
`troubleshoot-<operation>-<MMDD>`. The entry is shown whenever a failure is
recorded, since it needs no terminal. If `strata` is missing or fails, the
terminal session above is used instead, and with no terminal either you get an
error notification. *Open failure report* still needs a terminal. The tray
frontend always opens the terminal session.

The agent works in a new worktree and branch (`<checkout>-wt/troubleshoot-…`),
never in your checkout. A fix it writes lands on that branch, and you merge it
(`strata agent merge`, or by hand) before the daemon's next check sees it, since
the daemon builds from committed `main`. Each click also leaves a worktree
behind until you close or discard the agent.

## Icons and colours

The daemon ships its own icons and looks up no freedesktop icon names at all,
so the tray survives a broken Qt or GTK icon theme. Every status icon is the
application mark's rounded tile with the same white glyph — an arrow landing on
a baseline — and the state is carried by the tile's colour, the arrowhead and
the baseline.

{{ <status_icons /> }}

Each state's colour is an option: the colour of that state's tile. The glyph on
it is white, so pick colours dark enough to carry white; a pale colour chosen
for the older, tile-less icons will need darkening. Null keeps the icon
package's default, so you can respell one without restating the palette. The
defaults:

```nix
icons = {
  idle = "#475569";
  checking = "#2563eb";
  upToDate = "#15803d";
  updatesAvailable = "#d97706";
  applying = "#7c3aed";
  building = "#0369a1";
  error = "#dc2626";
  blocked = "#c2410c";
  menu = "#cdd6f4";     # the menu glyphs, bare, which take no meaning from hue
};
```

The hues are chosen so the temperature says whose turn it is: cool while the
daemon is working, warm when it is yours.

The package also renders the application mark — the tile at the top of this
page — which the module's hidden desktop entry uses as its icon. Its tile
colour is the package's `app` argument, with no option of its own.

Setting any of these re-renders the icons package, which is a `runCommand`
around `resvg` — a recolour does not rebuild the Rust crate. That is also why
the daemon takes the icon theme as a runtime path rather than baking it in.

`iconPackage` is the escape hatch, and it is the one that matters while the
module is enabled: the unit always passes `--icon-dir`, so overriding
`nixos-update-manager-icons` inside `package` only changes what the binary
falls back to on its own. To render the icons yourself:

```nix
iconPackage = pkgs.nixos-update-manager-icons.override {
  error = "#b91c1c";
  building = "#0e7490";
};
```

## Command line

The module turns the options above into flags, but the daemon runs by hand too.
Each flag's environment-variable equivalent is what a unit file of your own
would set. The `status`, `check` and `build` subcommands, which talk to a
daemon that is already running, are on [Scripting](@/control.md).

```
nixos-update-manager --flake PATH [--branch NAME] [--main-branch NAME] [--host NAME] [--user NAME]
    [--cache-dir DIR] [--icon-dir DIR] [--terminal CMD] [--terminal-arg ARG]...
    [--editor CMD] [--claude PATH] [--review-dialog PATH]
    [--remote NAME] [--auto-push]
    [--check-interval SPAN] [--auto-build] [--quiet-input NAME]...
    [--frontend tray|strata]
```

| Flag | Environment | Default |
|---|---|---|
| `--flake PATH` | `NIXOS_UPDATE_FLAKE` | *required* |
| `--host NAME` | `NIXOS_UPDATE_HOST` | the machine's hostname |
| `--user NAME` | `NIXOS_UPDATE_USER` | `$USER` |
| `--branch NAME` | `NIXOS_UPDATE_BRANCH` | `nixos-update` |
| `--main-branch NAME` | `NIXOS_UPDATE_MAIN_BRANCH` | `main` |
| `--cache-dir DIR` | `NIXOS_UPDATE_CACHE_DIR` | `$XDG_CACHE_HOME/nixos-update-manager` |
| `--icon-dir DIR` | `NIXOS_UPDATE_ICON_DIR` | set by the package's wrapper |
| `--terminal CMD` | `NIXOS_UPDATE_TERMINAL` | `$TERMINAL` |
| `--terminal-arg ARG` | `NIXOS_UPDATE_TERMINAL_ARG` (comma-separated) | `-e`, repeatable; `--terminal-arg ""` for none |
| `--editor CMD` | `NIXOS_UPDATE_EDITOR` | `$EDITOR`, then `nvim` |
| `--claude PATH` | `NIXOS_UPDATE_CLAUDE` | `claude` from `PATH` |
| `--review-dialog PATH` | `NIXOS_UPDATE_REVIEW_DIALOG` | `nixos-update-review` beside the daemon |
| `--remote NAME` | `NIXOS_UPDATE_REMOTE` | `origin`; `--remote ""` for none |
| `--auto-push` | `NIXOS_UPDATE_AUTO_PUSH` | off |
| `--check-interval SPAN` | `NIXOS_UPDATE_CHECK_INTERVAL` | off |
| `--auto-build` | `NIXOS_UPDATE_AUTO_BUILD` | off |
| `--quiet-input NAME` | `NIXOS_UPDATE_QUIET_INPUTS` (comma-separated) | none; repeatable |
| `--frontend tray\|strata` | `NIXOS_UPDATE_FRONTEND` | `tray` |

`--host` and `--user` name the flake attributes to build:
`nixosConfigurations.<host>` and `homeConfigurations."<user>@<host>"`. Override
them when the attribute names do not match the machine — a shared configuration
built under one hostname, say.

Passing any `--terminal-arg` replaces the default rather than adding to it, so
a terminal that takes its command positionally is spelled `--terminal-arg ""`;
the empty argument is dropped rather than passed on. The environment variable
separates arguments with commas, and the flag splits on them too, so an
argument cannot itself contain a comma. In the module that is
`terminalArgs = [ ]`.
