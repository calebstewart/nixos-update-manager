#!/bin/sh
# ExecStart of nixos-update-apply@.service (nix/nixos-module.nix), which
# passes its raw instance name (%i): "<switch|boot>:<store path basename>".
# The unit's name is what the polkit prompt shows, so it carries the store
# path verbatim. %i rather than %I: nothing is unescaped, so a `\x2f` in a
# hand-started instance reaches this script as a backslash and is refused
# here, instead of becoming a `/` that names something outside the store.
#
# This only splits and validates the instance. The arguments then go to the
# same helper run0 runs, which validates them again.
set -eu

if [ "$#" -ne 1 ]; then
  echo "usage: nixos-update-apply-unit <switch|boot>:<nixos-system-store-name>" >&2
  exit 1
fi

instance="$1"

case "$instance" in
  switch:*) action=switch ;;
  boot:*) action=boot ;;
  *)
    echo "nixos-update-apply-unit: refusing instance '$instance'" >&2
    exit 1
    ;;
esac

name="${instance#*:}"

# The characters a unit name may carry unescaped, which are also every
# character a NixOS toplevel's name can contain (hostname and
# system.nixos.label). Anything else is refused, never unescaped.
case "$name" in
  "" | *[!A-Za-z0-9:_.-]*)
    echo "nixos-update-apply-unit: refusing instance '$instance'" >&2
    exit 1
    ;;
esac

exec @helper@ "$action" "/nix/store/$name"
