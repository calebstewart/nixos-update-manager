{
  description = "Tray daemon that checks, builds and applies NixOS + Home-Manager flake updates";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;

      # The daemon drives switch-to-configuration and run0, so Linux only. No
      # flake-utils: two systems is short enough to spell out.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # The icons are a separate derivation from the daemon on purpose. The
      # daemon takes the rendered tree by path at runtime (--icon-dir), so a
      # recolour re-realizes one runCommand instead of recompiling the crate.
      mkPackages = pkgs: rec {
        nixos-update-manager-icons = pkgs.callPackage ./nix/icons.nix { };
        nixos-update-manager = pkgs.callPackage ./nix/package.nix {
          inherit nixos-update-manager-icons;
        };
      };

      # The documentation site. Deliberately outside mkPackages: the overlay
      # adds what a consumer installs, and nobody installs a website.
      mkDocs = pkgs: pkgs.callPackage ./nix/docs.nix { };

      formatter =
        pkgs:
        pkgs.nixfmt-tree.override {
          runtimeInputs = [ pkgs.rustfmt ];
          settings.formatter.rustfmt = {
            command = "rustfmt";
            options = [
              "--edition"
              "2021"
            ];
            includes = [ "*.rs" ];
          };
        };

      # The module is a function of `self` (it needs its own packages for the
      # defaults), and a function has no source position. The wrapper gives it
      # one, so a consumer's option documentation credits these options to this
      # file rather than to whichever file imported the module.
      homeModule = {
        _file = "${self}/nix/hm-module.nix";
        imports = [ (import ./nix/hm-module.nix { inherit self; }) ];
      };

      # The system half's unit, wrapped the same way for the same reason.
      nixosModule = {
        _file = "${self}/nix/nixos-module.nix";
        imports = [ (import ./nix/nixos-module.nix { inherit self; }) ];
      };
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          packages = mkPackages pkgs;
        in
        packages
        // {
          default = packages.nixos-update-manager;
          docs = mkDocs pkgs;
        }
      );

      overlays.default = final: _prev: mkPackages final;

      nixosModules.default = nixosModule;

      homeModules.default = homeModule;
      # The older spelling, for consumers that still look for it.
      homeManagerModules.default = homeModule;

      formatter = forAllSystems formatter;

      checks = forAllSystems (
        pkgs:
        mkPackages pkgs
        // {
          # A broken template or a dead `@/` link fails the build, so the site
          # cannot go stale unnoticed between pushes to it.
          docs = mkDocs pkgs;

          # The NixOS module evaluates, and the unit it renders keeps the
          # settings an apply depends on. The system_unit.rs tests run the
          # scripts the unit runs; a real systemd and polkit are not run.
          nixos-module =
            let
              nixos = lib.nixosSystem {
                modules = [
                  nixosModule
                  {
                    nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system;
                    boot.isContainer = true;
                    system.stateVersion = lib.trivial.release;
                    services.nixos-update-manager = {
                      enable = true;
                      passwordlessGroup = "wheel";
                    };
                  }
                ];
              };
              unit =
                pkgs.writeText "nixos-update-apply@.service"
                  nixos.config.systemd.units."nixos-update-apply@.service".text;
              rules = pkgs.writeText "nixos-update-apply.rules" nixos.config.security.polkit.extraConfig;
              # Both switch the system, so turning on system.autoUpgrade as
              # well must warn -- and the host above, without it, must not.
              ours = lib.any (lib.hasPrefix "services.nixos-update-manager and system.autoUpgrade");
              withAutoUpgrade = nixos.extendModules {
                modules = [ { system.autoUpgrade.enable = true; } ];
              };
            in
            assert !ours nixos.config.warnings;
            assert ours withAutoUpgrade.config.warnings;
            pkgs.runCommand "nixos-update-manager-nixos-module" { } ''
              grep -qx 'ExecStart=.*/libexec/nixos-update-apply-unit %i' ${unit}
              grep -qx 'SuccessExitStatus=4' ${unit}
              grep -qx 'Type=oneshot' ${unit}
              grep -qx 'X-RestartIfChanged=false' ${unit}
              grep -qx 'X-StopOnRemoval=false' ${unit}
              grep -qx 'CollectMode=inactive-or-failed' ${unit}
              grep -q 'subject.isInGroup("wheel")' ${rules}
              mkdir $out
              cp ${unit} $out/nixos-update-apply@.service
              cp ${rules} $out/nixos-update-apply.rules
            '';

          # The Home-Manager module's Strata defaults, without a Strata (or a
          # Home-Manager) input: the module is evaluated on its own, disabled,
          # against no `programs.strata` at all and against a stub of the two
          # options it reads. Disabled is enough, the defaults are options.
          hm-module =
            let
              stubTerminal = pkgs.writeShellScriptBin "stub-terminal" "";
              strataStub = enable: {
                options.programs.strata = {
                  enable = lib.mkOption { default = enable; };
                  terminal.package = lib.mkOption { default = stubTerminal; };
                };
              };
              eval =
                extra:
                (lib.evalModules {
                  modules = [
                    homeModule
                    {
                      config._module.args.pkgs = pkgs;
                      # What the (disabled) config block would set, declared
                      # so the module still evaluates without Home-Manager.
                      options = lib.genAttrs [ "assertions" "home" "xdg" "systemd" ] (
                        _: lib.mkOption { type = lib.types.anything; }
                      );
                    }
                  ]
                  ++ extra;
                }).config.services.nixos-update-manager;
              cases = {
                absent = eval [ ];
                off = eval [ (strataStub false) ];
                on = eval [ (strataStub true) ];
              };
              ok =
                cases.absent.frontend == "tray"
                && cases.absent.terminal == null
                && cases.off.frontend == "tray"
                && cases.off.terminal == null
                && cases.on.frontend == "strata"
                && cases.on.terminal == stubTerminal
                && cases.on.terminalArgs == [ "-e" ];
              enabled =
                (lib.evalModules {
                  modules = [
                    homeModule
                    {
                      config._module.args.pkgs = pkgs;
                      options = lib.genAttrs [ "assertions" "home" "xdg" "systemd" ] (
                        _: lib.mkOption { type = lib.types.anything; }
                      );
                      config.services.nixos-update-manager = {
                        enable = true;
                        flakePath = "/flake";
                      };
                    }
                  ];
                }).config;
              # The hidden entry carries exactly one action, Check: the palette
              # commands supply the rest, and Strata lists duplicates twice.
              entry = enabled.xdg.dataFile."applications/art.calebstew.NixOSUpdateManager.desktop".text;
              entryOk =
                lib.hasInfix "\nActions=check;\n" entry
                && lib.hasInfix "[Desktop Action check]\nName=Check for updates\nExec=" entry
                && builtins.length (lib.splitString "[Desktop Action " entry) == 2
                && lib.hasInfix " check\n" entry;
              # xdg-desktop-portal takes the daemon's app id from the unit's
              # name and looks for a desktop entry of that id.
              appIds = map (file: lib.removeSuffix ".desktop" (baseNameOf file)) (
                lib.attrNames enabled.xdg.dataFile
              );
              unitOk = lib.attrNames enabled.systemd.user.services == map (id: "app-${id}") appIds;
            in
            assert lib.assertMsg entryOk "hm-module: the desktop entry's actions are not just Check";
            assert lib.assertMsg unitOk "hm-module: the user unit is not named app-<desktop entry id>";
            assert lib.assertMsg ok "hm-module: the Strata defaults do not follow programs.strata.enable";
            pkgs.runCommand "nixos-update-manager-hm-module" { } "touch $out";

          # treefmt --ci fails on any file its formatters would change, so
          # `nix flake check` catches what `nix fmt` would have fixed. The tree
          # root is explicit: there is no git checkout in the sandbox, and
          # without one treefmt falls back to the directory holding its config
          # file -- which is /nix/store, all of it.
          formatting =
            pkgs.runCommand "nixos-update-manager-formatting"
              {
                nativeBuildInputs = [ (formatter pkgs) ];
              }
              ''
                cp -r ${self} src
                chmod -R u+w src
                cd src
                treefmt --ci --walk filesystem --tree-root "$PWD"
                touch $out
              '';
        }
      );

      devShells = forAllSystems (
        pkgs:
        let
          packages = mkPackages pkgs;
        in
        {
          default = pkgs.mkShell {
            name = "nixos-update-manager";

            inputsFrom = [ packages.nixos-update-manager ];

            packages = with pkgs; [
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer
              resvg
              # `zola serve` in docs/ previews the site at 127.0.0.1:1111.
              zola
              (formatter pkgs)
            ];

            # `cargo run` has no $out/libexec to find the privileged helper in,
            # and no wrapper to hand it the icons; point it at the store
            # copies so a dev build behaves like the installed one.
            NIXOS_UPDATE_APPLY_HELPER = "${packages.nixos-update-manager}/libexec/nixos-update-apply-system";
            NIXOS_UPDATE_ICON_DIR = "${packages.nixos-update-manager-icons}/share/icons";
          };
        }
      );
    };
}
