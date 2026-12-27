#!/bin/sh
# Privileged half of nixos-update-manager, run as root: via run0, or via
# nixos-update-apply@.service (nixos-update-apply-unit) when the NixOS module
# is installed. Either way the service it runs in has a scrubbed environment
# and PATH, so everything here is an absolute path substituted at build time.
set -eu

if [ "$#" -ne 2 ]; then
  echo "usage: nixos-update-apply-system <switch|boot> <nixos-system-store-path>" >&2
  exit 1
fi

action="$1"
system="$2"

case "$action" in
  switch | boot) ;;
  *)
    echo "nixos-update-apply-system: unknown action '$action'" >&2
    exit 1
    ;;
esac

# A top-level store path only: `*` matches `/` too, so without the first
# pattern `/nix/store/x-nixos-system-y/../../tmp/z` would pass the second.
case "$system" in
  /nix/store/*/*)
    echo "nixos-update-apply-system: refusing to activate '$system'" >&2
    exit 1
    ;;
  /nix/store/*-nixos-system-*) ;;
  *)
    echo "nixos-update-apply-system: refusing to activate '$system'" >&2
    exit 1
    ;;
esac

@nix@/bin/nix-env --profile /nix/var/nix/profiles/system --set "$system"
exec "$system/bin/switch-to-configuration" "$action"
