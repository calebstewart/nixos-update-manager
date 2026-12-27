# NixOS module: `services.nixos-update-manager` on the system side.
#
# Installs `nixos-update-apply@.service`, the unit the daemon (a Home-Manager
# user service) starts for the privileged half of an apply instead of going
# through run0. Starting a unit is what polkit is asked about, so the prompt
# names the unit -- and the instance name is `<switch|boot>:<store name>`, so
# it names the system being activated too. Without this module the daemon uses
# run0 as before; it looks for the template at every apply.
#
# Takes `self` for the package default, like the home module, and is wrapped
# in flake.nix with a `_file` so the options keep a source position.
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
in
{
  options.services.nixos-update-manager = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Whether to install `nixos-update-apply@.service`, the unit the
        Home-Manager daemon then applies the system half of an update
        through. The polkit prompt names the unit, and with it the action and
        the store path being activated, instead of run0's anonymous transient
        unit. The password is still asked unless
        {option}`passwordlessGroup` is set. Without this the daemon uses run0.
      '';
    };

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${system}.nixos-update-manager;
      defaultText = lib.literalExpression "nixos-update-manager.packages.\${system}.nixos-update-manager";
      description = ''
        The package whose `libexec` helper the unit runs. It need not be the
        one the Home-Manager module runs the daemon from: the two only share
        the unit's instance name.
      '';
    };

    passwordlessGroup = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "wheel";
      description = ''
        Members of this group may start the apply unit without
        authenticating. Null (the default) keeps the password prompt.

        The polkit rule is limited to starting `nixos-update-apply@` instances
        whose names the unit accepts, but that is still the power to activate
        any NixOS system closure in the store -- root, in effect. Only name a
        group that could already become root without a password.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    # A warning, not an assertion: someone may deliberately let autoUpgrade
    # apply a remote's commits while the daemon only reports.
    warnings = lib.optional config.system.autoUpgrade.enable ''
      services.nixos-update-manager and system.autoUpgrade are both on: both
      switch the system, so updates the daemon builds can be overtaken by
      autoUpgrade's own. Turn one off: system.autoUpgrade.enable = false, or
      leave the NixOS module out.
    '';

    # The unit is useless without polkit: only root could start it.
    security.polkit.enable = lib.mkDefault true;

    systemd.services."nixos-update-apply@" = {
      description = "Apply NixOS system %i";
      # The switch this unit runs nearly always changes this very unit (a new
      # package), and switch-to-configuration would restart or stop it in the
      # middle of its own activation. Neither a change nor the module's
      # removal touches a running instance; the next start picks up the new
      # file.
      restartIfChanged = false;
      stopIfChanged = false;
      unitConfig = {
        "X-StopOnRemoval" = false;
        # A failed instance is collected rather than left `failed`, or every
        # later switch would find it, list it, and exit 4.
        CollectMode = "inactive-or-failed";
      };
      serviceConfig = {
        Type = "oneshot";
        # %i, not %I: the raw instance, which the script validates without
        # unescaping anything.
        ExecStart = "${cfg.package}/libexec/nixos-update-apply-unit %i";
        # switch-to-configuration's "finished, but some unit is failed". The
        # switch is done, so the instance must not be left failed; the daemon
        # asks systemd for the failed units itself afterwards.
        SuccessExitStatus = 4;
        TimeoutStartSec = "infinity";
      };
    };

    # Mirrors apply-unit.sh's allowlist, so the rule never covers a name the
    # unit itself would refuse.
    security.polkit.extraConfig = lib.mkIf (cfg.passwordlessGroup != null) ''
      polkit.addRule(function (action, subject) {
        if (action.id == "org.freedesktop.systemd1.manage-units" &&
            action.lookup("verb") == "start" &&
            /^nixos-update-apply@(switch|boot):[A-Za-z0-9:_.-]+\.service$/.test(action.lookup("unit")) &&
            subject.isInGroup(${builtins.toJSON cfg.passwordlessGroup})) {
          return polkit.Result.YES;
        }
      });
    '';
  };
}
