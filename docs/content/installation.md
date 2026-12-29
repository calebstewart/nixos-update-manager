+++
title = "Installation"
weight = 1
description = "The flake input, the Home-Manager module, and how to check it came up."
+++

The daemon is installed as a Home-Manager user service. The module is the
supported path: it writes the systemd unit, passes the rendered icon theme, and
turns every option on the [configuration](@/configuration.md) page into a
command-line flag.

## Requirements

- **NixOS with flakes**, managed from a **git checkout** that declares
  `nixosConfigurations.<hostname>` and
  `homeConfigurations."<user>@<hostname>"`. The host defaults to the machine's
  hostname and the user to `$USER`; both can be overridden.
- **Standalone Home-Manager** for the user's home generation. The daemon
  activates the two halves separately, which is what the four apply modes are.
- **systemd 256 or later**, for `run0` — unless you install the
  [system unit](#the-system-unit), which needs no `run0`. Either way the
  privileged half of an apply is authorized through polkit, so the prompt is
  your desktop's own polkit agent — which has to be running in the session.
- **A StatusNotifierItem host** — most bars and desktop shells are one — and a
  notification daemon.
- **Committed work, before you apply.** The daemon builds from what is
  committed on `main`, so uncommitted changes are left out of the update. They
  only stop an apply when they might be what is running; see
  [the checkout and the branch](@/configuration.md#the-checkout-and-the-branch).

## Add the flake

Add the input, import `homeModules.default`, and set `flakePath`:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    home-manager.url = "github:nix-community/home-manager";
    home-manager.inputs.nixpkgs.follows = "nixpkgs";

    nixos-update-manager.url = "github:calebstewart/nixos-update-manager";
    nixos-update-manager.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    { nixpkgs, home-manager, nixos-update-manager, ... }:
    {
      homeConfigurations."alice@laptop" = home-manager.lib.homeManagerConfiguration {
        pkgs = nixpkgs.legacyPackages.x86_64-linux;
        modules = [
          nixos-update-manager.homeModules.default
          {
            home.username = "alice";
            home.homeDirectory = "/home/alice";
            home.stateVersion = "24.11";

            services.nixos-update-manager = {
              enable = true;
              flakePath = "/home/alice/nixos";
            };
          }
        ];
      };
    };
}
```

`flakePath` is the only option with no default, because there is no sensible
default for someone else's checkout. Everything else has one — see
[Configuration](@/configuration.md).

The module is also exported as `homeManagerModules.default`, the older spelling,
for consumers that still look for it. Both are the same module.

`inputs.nixpkgs.follows` is worth setting. Without it you build the daemon
against this flake's pinned nixpkgs and pull a second copy of it into your
lock file.

## What the module installs

- The `nixos-update-manager` package into `home.packages`, which is the daemon
  and the `nixos-update-review` dialog beside it — they are two binaries of one
  crate, so they can never come from different generations.
- An `app-art.calebstew.NixOSUpdateManager.service` user unit, `PartOf` and
  `WantedBy` `graphical-session.target`, restarted on failure. Its `ExecStart`
  is the daemon with every configured option spelled out as a flag. The name is
  systemd's convention for apps, and is how the desktop portal knows which app
  the daemon is.
- Nothing outside your home. The privileged half of an apply is a small helper
  in the package's `libexec`, invoked through `run0` at the moment it is needed
  — or through the [system unit](#the-system-unit), if the NixOS module
  installed it.

Everything the daemon writes lives under `~/.cache/nixos-update-manager`: the
`worktree/` it checks in, the `result-system` and `result-home` out-links of a
built update, the `state.json` that carries a pending update across restarts,
and the `troubleshoot.md` of the most recent failure.

## The system unit

Optional, and recommended. `run0` starts a transient unit, and polkit is asked
before that unit exists — so the prompt can only say that *something* wants to
run as root. The NixOS module installs a unit for it instead,
`nixos-update-apply@.service`, and the prompt names what it starts:

```
Authentication is required to start
'nixos-update-apply@switch:<hash>-nixos-system-laptop-26.05.20261201.abcdef0.service'.
```

That is the action (`switch` or `boot`) and the store path being activated.
Import `nixosModules.default` into the host's NixOS configuration:

```nix
nixosConfigurations.laptop = nixpkgs.lib.nixosSystem {
  modules = [
    nixos-update-manager.nixosModules.default
    { services.nixos-update-manager.enable = true; }
    # ...
  ];
};
```

The daemon looks for the unit at every apply (`systemctl cat
nixos-update-apply@.service`): with it, the system half starts the unit and
waits for it; without it — the module not imported, or the unit masked — it goes
through `run0` exactly as before. Nothing in the Home-Manager configuration
changes, and installing or removing the module needs no daemon restart.

The password is still asked. To let an admin group start the unit without one,
see [`passwordlessGroup`](@/configuration.md#the-system-unit) — and read what
it allows first.

The unit takes nothing but its instance name and refuses any it would not have
been given: the action must be `switch` or `boot`, and the rest a NixOS system
directly in `/nix/store`, written with only the characters a unit name holds
unescaped. The helper it runs checks the same again.

Don't turn on `system.autoUpgrade` as well. Both switch the system, and
autoUpgrade can run `nixos-rebuild switch` unattended against a flake other
than the daemon's checkout. The running system then drifts from the update the
daemon checked and built, and can pick up a kernel change the daemon never
reported as needing a restart. With both enabled, the module prints a warning
at evaluation time. It is not an error, so a host can still deliberately let
autoUpgrade apply a remote's commits while the daemon only reports. A
Home-Manager-only setup with no NixOS module gets no such warning.

## Check that it came up

Rebuild your home generation, then:

```bash
systemctl --user status app-art.calebstew.NixOSUpdateManager
```

A tray icon appears once the daemon has a StatusNotifierItem host to register
with. Before the first check it shows the *idle* mark; "Check for updates" in
its menu runs one. The same daemon answers in a terminal, which is the quickest
check that it is running in your session:

{{ <terminal session="login" /> }}

If the icon is missing, the daemon's log is the place to look:

```bash
journalctl --user -u app-art.calebstew.NixOSUpdateManager -f
```

The unit is bound to `graphical-session.target`. If your compositor does not
reach that target, nothing starts it — that is worth ruling out first.

## Running it by hand

The daemon takes every option as a flag, so it runs outside the module too —
useful for trying it before wiring it into a configuration:

```bash
nix run github:calebstewart/nixos-update-manager -- --flake ~/nixos
```

Run it from a terminal in the session that owns the tray. Stop the user service
first if it is already running, or the two will fight over the same worktree.
The [command-line reference](@/configuration.md#command-line) lists the flags
and their environment-variable equivalents.

## Without the module

The packages and an overlay are exported for the cases the module does not
cover:

```nix
# nixos-update-manager.packages.${system}:
#   nixos-update-manager        the daemon and the review dialog
#   nixos-update-manager-icons  the rendered icon theme
#   default                     = nixos-update-manager

# Or, to get both under those names in `pkgs`:
nixpkgs.overlays = [ nixos-update-manager.overlays.default ];
```

Installing the package alone gets you the binaries but no unit and no icon
theme on the command line — the daemon then falls back to the icons baked into
its wrapper, which is the package's own default palette.
