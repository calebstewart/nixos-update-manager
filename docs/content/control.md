+++
title = "Scripting"
weight = 3
description = "The status, check and build subcommands, their exit codes, and the D-Bus interface behind them."
+++

The running daemon can be asked to check for updates and to build one, and
read from, without its tray menu: from a script, a post-switch hook, a desktop
action, or a terminal. Applying is not among them. It changes the running
system and asks for a password, so it stays behind a click on the tray, the
Strata tile, the notification or the review window.

## Subcommands

With no subcommand, `nixos-update-manager` is the daemon, as on the
[command line](@/configuration.md#command-line). With one of these it is a
client of the daemon already running in your session, and needs no `--flake`:

```
nixos-update-manager status [--json]
nixos-update-manager check [--wait]
nixos-update-manager build [--wait]
```

| Subcommand | What it does |
|---|---|
| `status` | Prints the daemon's status line, the one at the top of the tray menu. With `--json`, prints the state as one JSON object instead. |
| `check` | Checks for updates, exactly as *Check for updates* in the tray does: it notifies, and a scheduled check counts from it. Returns as soon as the check is queued. |
| `check --wait` | The same, then prints the status as it changes until the check ends, and exits with its outcome. |
| `build` | Downloads and builds the pending update, as *Build update* does. Returns once queued. |
| `build --wait` | The same, then follows the build's progress until it ends. |

```
$ nixos-update-manager check --wait
Checking for updates…
Updates available: 12 updated, 0 new, 0 removed · not built
$ echo $?
10
$ nixos-update-manager status --json
{"state":"updates-available","summary":"12 updated, 0 new, 0 removed · not built","built":false,"progress":null,"restart_pending":false,"has_error":false}
```

The JSON carries the interface's properties below, in snake_case: `state`,
`summary`, `built`, `progress` (`null` when not building), `restart_pending`
and `has_error`. Those names are stable; parse them, not the summary.

### Exit codes

| Code | Meaning |
|---|---|
| `0` | Up to date or nothing pending; or the request was queued; or `build --wait` built the update. |
| `10` | An update is available. |
| `2` | The check or build failed, a failure is recorded, an apply is blocked by local changes, or `build --wait` ended without a built update (cancelled, or the update went stale). |
| `3` | The daemon is not running: nothing owns its bus name, or there is no session bus. |
| `4` | The daemon refused the request: it is busy with a check, build or apply, or `build` found no unbuilt update. `status` returns it while one of those is running. |

`status` exits with the code for the state it reads; `check --wait` with the
code for the state the check ended in. Plain `check` and `build` exit `0` once
the daemon has queued the request.

## The D-Bus interface

The subcommands are a thin client of an interface on the session bus, which
any other D-Bus client can use too. The daemon serves it on both frontends.

| | |
|---|---|
| Bus name | `art.calebstew.NixOSUpdateManager` |
| Object path | `/art/calebstew/NixOSUpdateManager` |
| Interface | `art.calebstew.NixOSUpdateManager1` |

```
$ busctl --user introspect art.calebstew.NixOSUpdateManager /art/calebstew/NixOSUpdateManager
```

| Member | Type | What it is |
|---|---|---|
| `Check()` | method | Queue a check, as from the tray. Returns at once. |
| `Build()` | method | Queue a build of the pending update. Returns at once. |
| `State` | `s` | One of the states below. |
| `Summary` | `s` | The tray's status line, verbatim. For people, not for parsing. |
| `Built` | `b` | Whether the pending update is built. |
| `Progress` | `d` | The build's progress, 0 to 1; -1 when not building. |
| `RestartPending` | `b` | The installed system boots a different kernel than the running one. |
| `HasError` | `b` | The daemon holds a failure report from the last check, build or apply. |
| `Version` | `u` | The interface's version, `1`. Constant. |

Every property except `Version` emits
`org.freedesktop.DBus.Properties.PropertiesChanged`, so `busctl --user monitor
art.calebstew.NixOSUpdateManager` or any binding can follow them without
polling. Build progress changes at most once a second.

`State` is a fixed vocabulary: `idle` (no check yet), `checking`,
`up-to-date`, `updates-available`, `building`, `applying`, `error` (the last
check failed) and `blocked` (an apply was refused over local changes). A new
state may be added; renaming or removing one bumps `Version`.

Both methods are refused while the daemon is busy (`checking`, `building` or
`applying`), with the error
`art.calebstew.NixOSUpdateManager1.Error.Busy` — the same rule that greys
out the tray's entries. `Build()` is also refused unless an unbuilt update is
pending, with `art.calebstew.NixOSUpdateManager1.Error.NothingToBuild`.

Any program in your session can call them. Neither carries any authority of
its own: the daemon checks every request exactly as it checks a click on the
tray, and the worst either can do is start a check or a download.

If a second daemon is started in the same session, it cannot have the bus
name and runs without the interface.
