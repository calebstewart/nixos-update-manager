# Home-Manager module: `services.nixos-update-manager`.
#
# Takes `self` so the package defaults can point at this flake's own outputs
# without requiring the consumer to apply the overlay. flake.nix wraps the
# result with a `_file` so the options still carry a source position.
{ self }:
{
  lib,
  config,
  pkgs,
  ...
}:
let
  cfg = config.services.nixos-update-manager;
  system = pkgs.stdenv.hostPlatform.system;
  ownPackages = self.packages.${system};

  # Null means "the icon package's own colour for that state". The stewardship
  # of the palette stays with the icons derivation; this only lets a host
  # recolour one state without respelling the rest.
  mkIconColor =
    when:
    lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "#f38ba8";
      description = ''
        Colour (`#rrggbb`) of the icon shown ${when}. Null keeps the icon
        package's default.
      '';
    };

  # A status icon is the application mark's tile in this colour with a white
  # glyph on it, so the colour has to carry white.
  mkStatusColor =
    when:
    lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "#b91c1c";
      description = ''
        Colour (`#rrggbb`) of the rounded tile behind the status icon shown
        ${when}. The glyph on it is white, so pick a colour dark enough to
        carry white; a pale colour chosen for the older, tile-less icons
        will need darkening. Null keeps the icon package's default.
      '';
    };

  iconOverrides = lib.filterAttrs (_: v: v != null) cfg.icons;

  # Strata's own Home-Manager module, read without importing or requiring it:
  # with Strata enabled in the same configuration, the tile and Strata's
  # terminal are the natural defaults. `or` covers a configuration that does
  # not declare `programs.strata` at all.
  strataOn = config.programs.strata.enable or false;
in
{
  options.services.nixos-update-manager = {
    enable = lib.mkEnableOption "the NixOS update-manager tray daemon";

    package = lib.mkOption {
      type = lib.types.package;
      default = ownPackages.nixos-update-manager;
      defaultText = lib.literalExpression "nixos-update-manager.packages.\${system}.nixos-update-manager";
      description = ''
        The update-manager package to run. The system half of an apply goes
        through `run0` with this package's helper, unless the host's NixOS
        configuration imports `nixosModules.default` and enables
        `services.nixos-update-manager` there: then the daemon starts that
        module's `nixos-update-apply@.service` instead, and the polkit prompt
        names the unit and the store path being activated.
      '';
    };

    # The hues are chosen so the temperature says whose turn it is: cool while
    # the daemon is working (checking, building, applying), warm when it is
    # the user's (an update to decide on, a checkout to fix, something broke).
    # Overriding one keeps the rest at their defaults.
    icons = {
      idle = mkStatusColor "when no check has run yet";
      checking = mkStatusColor "while checking for updates";
      upToDate = mkStatusColor "when up to date";
      updatesAvailable = mkStatusColor "when an update is waiting to be built or applied";
      applying = mkStatusColor "while applying updates";
      building = mkStatusColor "while building the update";
      error = mkStatusColor "when the last operation failed";
      blocked = mkStatusColor "when uncommitted changes in the checkout block an update";

      # The menu glyphs are actions, so they take no meaning from their hue and
      # share one neutral colour.
      menu = mkIconColor "on the tray menu's own entries";
    };

    iconPackage = lib.mkOption {
      type = lib.types.package;
      default = ownPackages.nixos-update-manager-icons.override iconOverrides;
      defaultText = lib.literalExpression "nixos-update-manager.packages.\${system}.nixos-update-manager-icons.override <the non-null icons.*>";
      description = ''
        Rendered icon theme the daemon draws its tray and notification icons
        from. The daemon is pointed at it with `--icon-dir`, so this -- not
        {option}`package` -- is the icon knob while the module is in charge;
        overriding `nixos-update-manager-icons` on {option}`package` only
        affects the binary's own default, which the unit overrides.
      '';
    };

    flakePath = lib.mkOption {
      type = lib.types.str;
      example = "/home/alice/nixos";
      description = ''
        Git checkout of the flake to update and merge back into. It must
        declare `nixosConfigurations.<hostname>` and
        `homeConfigurations."<user>@<hostname>"`.
      '';
    };

    mainBranch = lib.mkOption {
      type = lib.types.str;
      default = "main";
      example = "master";
      description = ''
        The checkout's own branch: what a check builds from, and what a
        successful apply fast-forwards to the update. It must differ from
        {option}`branch`.
      '';
    };

    branch = lib.mkOption {
      type = lib.types.str;
      default = "nixos-update";
      description = ''
        Branch the update check builds on, in a worktree of its own. A
        successful apply fast-forwards
        {option}`mainBranch` to it.
      '';
    };

    remote = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = "origin";
      example = "upstream";
      description = ''
        Git remote a check fetches {option}`mainBranch` from before anything
        else. When the remote's branch is ahead and fast-forwards from the
        local one -- another host already pushed an update -- that commit is
        the update, and no `nix flake update` runs; the apply fast-forwards
        {option}`mainBranch` to it. Otherwise (nothing new, diverged, or the
        remote unreachable) the check updates the lock locally as usual.
        Null checks locally only.
      '';
    };

    autoPush = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        After an apply has merged a lock bump of this host's own, push
        {option}`mainBranch` to {option}`remote`, fast-forward only, so other
        hosts adopt the same lock. A push that fails is reported as a caveat
        on the "Update applied" notification; the apply itself stands.
        Requires {option}`remote`.
      '';
    };

    frontend = lib.mkOption {
      type = lib.types.enum [
        "tray"
        "strata"
      ];
      default = if strataOn then "strata" else "tray";
      defaultText = "`\"strata\"` when `programs.strata.enable`, `\"tray\"` otherwise";
      description = ''
        Where the daemon shows itself. `"tray"` is a StatusNotifierItem with
        a contextual menu. `"strata"` is one tile in Strata's overlay instead,
        `external:art.calebstew.NixOSUpdateManager/updates`; name it in
        `programs.strata.overlay.tiles` to place it and approve it without
        asking. If the tile is denied, or Strata is not running, the tray
        item stands in until the tile is approved. Defaults to `"strata"`
        when the same configuration enables `programs.strata`.
      '';
    };

    # When something fails, the daemon writes a report to its cache directory
    # and opens it in a terminal of its own -- in the editor, or as the opening
    # prompt of a Claude Code session rooted in the flake checkout. These are
    # what it opens it with.
    terminal = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = if strataOn then config.programs.strata.terminal.package else null;
      defaultText = "`programs.strata.terminal.package` when `programs.strata.enable`, null otherwise";
      example = lib.literalExpression "pkgs.alacritty";
      description = ''
        Terminal emulator the troubleshooting entries open in. With none, the
        daemon falls back to `$TERMINAL`, and without that the entries are not
        offered at all rather than offered broken. Strata's terminal runs a
        command as `<exe> -e <command>`, which the default
        {option}`terminalArgs` matches.
      '';
    };

    terminalArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "-e" ];
      description = ''
        Arguments that make {option}`terminal` run a command, placed before the
        command itself. Empty for a terminal that takes it positionally.
      '';
    };

    editor = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "nvim";
      description = ''
        Editor the failure report opens in. Resolved from the daemon's PATH
        rather than the store on purpose, so it picks up the editor the home
        profile installs instead of a second one. Null lets the daemon fall
        back to `$EDITOR`, then `nvim`.
      '';
    };

    claudePackage = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = null;
      example = lib.literalExpression "pkgs.claude-code";
      description = ''
        Claude Code used by the "Troubleshoot with Claude" entry. Passed by
        absolute path, so unlike {option}`editor` it does not depend on the
        unit's PATH. Null resolves `claude` from PATH instead.
      '';
    };

    checkInterval = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "([0-9]+(s|m|h|d))+");
      default = null;
      example = "6h";
      description = ''
        How often the daemon checks for updates on its own, as a time span
        ("30m", "6h", "1h30m", "1d"). Null means only when asked from the
        tray. A check only evaluates -- it downloads and builds nothing
        unless {option}`autoBuild` is set -- and the daemon never starts one
        while a build or apply is running or the checkout has local changes.
        Each check makes one GitHub API request per direct `github:` input;
        without `access-tokens` in nix.conf GitHub allows 60 an hour, so keep
        short intervals for flakes with few inputs or set a token.
      '';
    };

    autoBuild = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Build an update as soon as a scheduled check finds one, instead of
        waiting for "Build update" in the tray or the review dialog. Applying
        is never automatic.
      '';
    };

    quietInputs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "my-dotfiles"
        "my-overlay"
      ];
      description = ''
        Flake inputs you develop yourself, which move many times a day. They
        are still updated, checked and (with {option}`autoBuild`) built, and
        the tray still shows the update, but a scheduled check whose only new
        changes are these inputs (or their own inputs, `name/…`) sends no
        notification. A check from the tray always reports. Only has an
        effect together with {option}`checkInterval`.
      '';
    };
  };

  config = lib.mkIf (cfg.enable && pkgs.stdenv.hostPlatform.isLinux) {
    assertions = [
      {
        assertion = cfg.flakePath != "";
        message = "services.nixos-update-manager.flakePath must name the flake checkout to update.";
      }
      {
        assertion = cfg.mainBranch != cfg.branch;
        message = "services.nixos-update-manager.mainBranch and branch must be different branches.";
      }
      {
        assertion = cfg.autoPush -> cfg.remote != null;
        message = "services.nixos-update-manager.autoPush needs a remote to push to.";
      }
    ];

    home.packages = [ cfg.package ];

    # A hidden entry, so notification servers and Strata can name and group the
    # daemon's notifications ("desktop-entry" hint) and offer per-app rules. It
    # lives here rather than in the package because the icon is the icons
    # package's, and putting that store path in the package would make a
    # palette change recompile the crate. `Icon=` is an absolute path, never a
    # theme name: the application mark (icons/app.svg), not a state badge.
    #
    # Its one action is Strata's palette row "NixOS Updates: Check for
    # updates" (#42): a client of the control interface, so it needs no
    # approval and works on either frontend. Only Check is here, because it is
    # the one command that always means something; the rest follow the
    # daemon's state as palette commands (src/palette.rs), and Strata would
    # list a command and an action of the same name twice.
    xdg.dataFile."applications/art.calebstew.NixOSUpdateManager.desktop".text = ''
      [Desktop Entry]
      Type=Application
      Name=NixOS Updates
      NoDisplay=true
      Exec=${lib.getExe cfg.package}
      Icon=${cfg.iconPackage}/share/icons/hicolor/64x64/apps/nixos-update-app.png
      Actions=check;

      [Desktop Action check]
      Name=Check for updates
      Exec=${lib.getExe cfg.package} check
      Icon=${cfg.iconPackage}/share/icons/hicolor/64x64/actions/nixos-update-search.png
    '';

    # systemd's naming convention for apps, `app-<AppID>.service`. It is the
    # unit's name that xdg-desktop-portal reads the daemon's app id from, and
    # the id must be the desktop entry's above. An alias would not do: the
    # portal sees the unit's real name.
    systemd.user.services."app-art.calebstew.NixOSUpdateManager" = {
      Unit = {
        Description = "NixOS update-manager tray daemon";
        PartOf = [ "graphical-session.target" ];
        After = [ "graphical-session.target" ];
      };

      Service = {
        Type = "simple";
        # escapeShellArgs rather than a plain join: terminalArgs is a
        # user-supplied list, and systemd honours the single quotes it emits.
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "--flake"
            cfg.flakePath
            "--branch"
            cfg.branch
            "--main-branch"
            cfg.mainBranch
            # Always passed: an empty name is how "no remote" is spelled.
            "--remote"
            (if cfg.remote == null then "" else cfg.remote)
            "--icon-dir"
            "${cfg.iconPackage}/share/icons"
            "--frontend"
            cfg.frontend
          ]
          ++ lib.optionals (cfg.terminal != null) [
            "--terminal"
            (lib.getExe cfg.terminal)
          ]
          # Always pass at least one, or the daemon's own "-e" default applies.
          # An empty argument is how "this terminal needs none" is spelled; the
          # daemon drops it.
          ++ lib.concatMap (arg: [
            "--terminal-arg"
            arg
          ]) (if cfg.terminalArgs == [ ] then [ "" ] else cfg.terminalArgs)
          ++ lib.optionals (cfg.editor != null) [
            "--editor"
            cfg.editor
          ]
          ++ lib.optionals (cfg.claudePackage != null) [
            "--claude"
            (lib.getExe cfg.claudePackage)
          ]
          ++ lib.optionals (cfg.checkInterval != null) [
            "--check-interval"
            cfg.checkInterval
          ]
          ++ lib.optional cfg.autoBuild "--auto-build"
          ++ lib.optional cfg.autoPush "--auto-push"
          ++ lib.concatMap (name: [
            "--quiet-input"
            name
          ]) cfg.quietInputs
        );
        Restart = "on-failure";
        RestartSec = 5;
      };

      Install = {
        WantedBy = [ "graphical-session.target" ];
      };
    };
  };
}
