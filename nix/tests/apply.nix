# VM test (#15): one update applied end to end through the real daemon, as a
# Home-Manager user service, on two machines at once:
#
# - `machine` imports the NixOS module, so the system half goes through
#   `nixos-update-apply@.service`; its `passwordlessGroup` stands in for the
#   polkit agent a VM does not have.
# - `fallback` does not, so it goes through run0; a test-only polkit rule lets
#   the user manage units without asking.
#
# Each runs one check, build and apply, driven from the tray menu over dbusmenu
# -- the events a tray host sends -- with a stand-in notification server that
# records what the daemon says.
#
# Nothing is built in the VM and nothing is fetched. The update the daemon
# finds is the user's flake moving a local `payload` input from "1" to "2", and
# both generations are already in the store:
#
# - the systems are this test's own nodes' specialisations `v1` and `v2`, so
#   they are part of the image, and switching to one keeps the test
#   instrumentation the driver talks through;
# - the homes are `mkHome "1"` and `mkHome "2"`, added to the VM's store.
#
# The user's flake reaches both through this flake itself (`path:` of its
# source, whose own lock pins nixpkgs, whose source is in the store too), and
# evaluates exactly the expressions the host built: `checks.<system>.vm-apply`,
# its `config.nodes.<host>.specialisation.v<N>` and its `mkHome`. The check's
# plan saying there is nothing to build is the proof that the two agree.
#
# The new home generation changes the daemon's unit, so its own activation
# restarts it in the middle of the apply, and it is the restarted daemon that
# has to report the update as applied.
{
  self,
  # The nixpkgs this flake's lock pins, as the store path the user's flake
  # will find it at. Not `pkgs.path`: interpolating that copies it again.
  nixpkgsSource,
  nixosModule,
  homeModule,
}:
{
  hostPkgs,
  lib,
  ...
}:
let
  pkgs = hostPkgs;
  inherit (pkgs.stdenv.hostPlatform) system;

  # Changes the installed packages on both sides, so the check has something
  # to report, and the daemon's unit, so the home activation restarts it.
  payload =
    version:
    pkgs.runCommand "payload-${version}" { } ''
      mkdir -p $out/share
      echo ${version} > $out/share/payload
    '';

  # Standalone Home-Manager, from the source nixpkgs packages it with. Import
  # from a derivation, but a fixed-output one already in the store on both
  # sides; it spares this flake (and everyone who follows its inputs) a
  # home-manager input used only here.
  mkHome =
    version:
    import "${pkgs.home-manager.src}/modules" {
      inherit pkgs;
      configuration = {
        imports = [ homeModule ];
        home = {
          username = "alice";
          homeDirectory = "/home/alice";
          stateVersion = "25.11";
          packages = [ (payload version) ];
        };
        services.nixos-update-manager = {
          enable = true;
          flakePath = "/home/alice/config";
          remote = null;
        };
        # There is no graphical session, so the unit hangs off the user
        # manager's default target instead, which is what the first activation
        # then starts it from.
        systemd.user.services.nixos-update-manager = {
          Install.WantedBy = lib.mkForce [ "default.target" ];
          Service.Environment = [ "NIXOS_UPDATE_TEST_GENERATION=${version}" ];
        };
      };
    };

  homes = lib.genAttrs [ "1" "2" ] (version: (mkHome version).activationPackage);

  ctl = pkgs.writers.writePython3Bin "apply-ctl" {
    libraries = [ pkgs.python3Packages.dbus-next ];
    # dbus-next's method signatures are string annotations ("as", "a{sv}")
    # that are not Python names.
    flakeIgnore = [
      "E501"
      "F722"
      "F821"
    ];
  } (builtins.readFile ./apply-ctl.py);

  payloadFlake =
    version:
    pkgs.writeText "payload-flake.nix" ''
      { outputs = _: { version = "${version}"; }; }
    '';

  # The user's flake. Every host is one of this test's nodes, at the
  # specialisation the payload names.
  userFlake = pkgs.writeText "flake.nix" ''
    {
      inputs.manager.url = "path:${self}";
      inputs.payload.url = "git+file:///home/alice/payload";
      outputs = { manager, payload, ... }:
        let
          test = manager.checks.${system}.vm-apply;
          version = "v''${payload.version}";
        in
        {
          nixosConfigurations = builtins.mapAttrs (_: node: {
            config = node.specialisation.''${version}.configuration;
          }) test.config.nodes;
          homeConfigurations = builtins.mapAttrs (host: _: test.mkHome payload.version) {
            "alice@machine" = null;
            "alice@fallback" = null;
          };
        };
    }
  '';

  common =
    { lib, ... }:
    {
      virtualisation = {
        memorySize = 4096;
        cores = 4;
        # Everything the user's flake evaluates and builds, in the store
        # without a network: this flake's source, the nixpkgs its lock pins,
        # Home-Manager's, and both home generations. The systems come with
        # the image as specialisations.
        additionalPaths = [
          self.outPath
          nixpkgsSource
          pkgs.home-manager.src
        ]
        ++ lib.attrValues homes;
      };

      specialisation = lib.genAttrs [ "v1" "v2" ] (v: {
        configuration.environment.systemPackages = [ (payload (lib.removePrefix "v" v)) ];
      });

      users.users.alice = {
        isNormalUser = true;
        uid = 1000;
        extraGroups = [ "wheel" ];
        # The user manager runs without a login, and with it the daemon.
        linger = true;
      };

      nix.settings = {
        experimental-features = [
          "nix-command"
          "flakes"
        ];
        substituters = lib.mkForce [ ];
        flake-registry = "";
      };

      environment.systemPackages = [
        pkgs.git
        pkgs.jq
        ctl
      ];

      security.polkit.enable = true;

      systemd.user.services.apply-ctl-notifyd = {
        description = "Notification server stand-in";
        wantedBy = [ "default.target" ];
        serviceConfig.ExecStart = "${ctl}/bin/apply-ctl notifyd";
      };
    };
in
{
  name = "nixos-update-manager-apply";

  nodes.machine = {
    imports = [
      common
      nixosModule
    ];
    services.nixos-update-manager = {
      enable = true;
      passwordlessGroup = "wheel";
    };
  };

  nodes.fallback = {
    imports = [ common ];
    # run0's transient unit, with no agent to ask.
    security.polkit.extraConfig = ''
      polkit.addRule(function (action, subject) {
        if (action.id == "org.freedesktop.systemd1.manage-units" && subject.user == "alice") {
          return polkit.Result.YES;
        }
      });
    '';
  };

  # The user's flake reads these through `manager.checks.<system>.vm-apply`.
  passthru = { inherit mkHome; };

  testScript =
    { nodes, ... }:
    let
      new = host: nodes.${host}.specialisation.v2.configuration.system.build.toplevel;
    in
    ''
      import json
      import shlex

      machines = [machine, fallback]
      expected_system = {"machine": "${new "machine"}", "fallback": "${new "fallback"}"}
      new_home = "${homes."2"}"


      def alice(command):
          env = "XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus"
          return f"cd /home/alice && su alice -c {shlex.quote(f'{env} {command}')}"


      def as_alice(m, command):
          return m.succeed(alice(command))


      def tray(m):
          return json.loads(as_alice(m, "apply-ctl tray"))


      def wait_for_label(m, label):
          m.wait_until_succeeds(
              alice("apply-ctl tray") + f" | grep -F {shlex.quote(json.dumps(label))}", timeout=900
          )


      def notifications(m):
          out = as_alice(m, "cat /run/user/1000/notifications.jsonl || true")
          return [json.loads(line)["summary"] for line in out.splitlines()]


      def daemon_pid(m):
          return as_alice(m, "systemctl --user show -P MainPID nixos-update-manager.service").strip()


      start_all()

      with subtest("the user's flake and home are set up"):
          for m in machines:
              m.wait_for_unit("user@1000.service")
              m.wait_for_unit("apply-ctl-notifyd.service", "alice")
              as_alice(m, "git config --global user.name alice")
              as_alice(m, "git config --global user.email alice@example.invalid")
              as_alice(m, "git config --global init.defaultBranch main")
              as_alice(m, "mkdir payload && cd payload && git init -q && install -m 644 ${payloadFlake "1"} flake.nix && git add flake.nix && git commit -qm v1")
              as_alice(m, "mkdir config && cd config && git init -q && install -m 644 ${userFlake} flake.nix && git add flake.nix && nix flake lock && git add flake.lock && git commit -qm init")
              # The update: the payload moves on after main locked it.
              as_alice(m, "cd payload && install -m 644 ${payloadFlake "2"} flake.nix && git commit -qam v2")
              as_alice(m, "systemd-run --user --wait --pipe --collect ${homes."1"}/activate")
              m.wait_for_unit("nixos-update-manager.service", "alice")

      with subtest("check"):
          for m in machines:
              m.wait_until_succeeds(alice("apply-ctl tray"), timeout=60)
              as_alice(m, "apply-ctl click 'Check for updates'")
          for m in machines:
              wait_for_label(m, "Build update")
              tooltip = tray(m)["tooltip"]
              # The generations the flake evaluates to are the ones in the
              # store: had they differed, the check would plan a build.
              assert "Nothing to fetch, nothing to build locally" in tooltip, tooltip

      with subtest("build"):
          for m in machines:
              as_alice(m, "apply-ctl click 'Build update'")
          for m in machines:
              wait_for_label(m, "System + home now")

      with subtest("apply"):
          pids = {m.name: daemon_pid(m) for m in machines}
          for m in machines:
              as_alice(m, "apply-ctl click 'System + home now'")
          for m in machines:
              m.wait_until_succeeds(
                  "grep -F '\"Update applied\"' /run/user/1000/notifications.jsonl", timeout=900
              )

      for m in machines:
          with subtest(f"{m.name}: the system and home profiles are the new generation"):
              system = m.succeed("readlink -f /nix/var/nix/profiles/system").strip()
              assert system == expected_system[m.name], f"{system} != {expected_system[m.name]}"
              running = m.succeed("readlink -f /run/current-system").strip()
              assert running == expected_system[m.name], running
              home = as_alice(m, "readlink -f ~/.local/state/nix/profiles/home-manager").strip()
              assert home == new_home, f"{home} != {new_home}"

          with subtest(f"{m.name}: the lock bump is merged into main"):
              as_alice(m, "git -C config diff --quiet")
              main = as_alice(m, "git -C config rev-parse main").strip()
              branch = as_alice(m, "git -C config rev-parse nixos-update").strip()
              assert main == branch, f"main {main} is not the update branch {branch}"
              locked = as_alice(m, "git -C config show main:flake.lock | jq -r .nodes.payload.locked.rev").strip()
              payload = as_alice(m, "git -C payload rev-parse HEAD").strip()
              assert locked == payload, f"main locks payload {locked}, not {payload}"

          with subtest(f"{m.name}: the restarted daemon reports the update as applied"):
              pid = daemon_pid(m)
              assert pid not in ("0", pids[m.name]), f"daemon {pids[m.name]} was not restarted ({pid})"
              m.succeed(
                  "journalctl -b _SYSTEMD_USER_UNIT=nixos-update-manager.service _PID=" + pid
                  + " | grep -F 'pending update was applied before this restart'"
              )
              assert notifications(m).count("Update applied") == 1, notifications(m)

      with subtest("machine: the system half ran in the module's unit"):
          machine.succeed(
              "journalctl -b _SYSTEMD_USER_UNIT=nixos-update-manager.service | grep -F 'via nixos-update-apply@switch:'"
          )
          machine.succeed("journalctl -b -u 'nixos-update-apply@*' | grep -F 'Apply NixOS system switch:'")

      with subtest("fallback: the system half ran through run0"):
          fallback.succeed(
              "journalctl -b _SYSTEMD_USER_UNIT=nixos-update-manager.service | grep -F 'via run0'"
          )
    '';
}
