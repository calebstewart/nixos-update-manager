# Status icons for the update-manager tray and its notifications.
#
# Deliberately a separate derivation from the daemon: the daemon takes the
# rendered tree by path at runtime (--icon-dir), so recolouring the set
# re-realizes only this runCommand. Baking it into the daemon instead would put
# the store path in that package's postFixup, and every recolour -- every host
# on a different colour scheme -- would recompile the Rust crate.
#
# Each colour is its own argument so a caller can change one without respelling
# the rest:
#
#   pkgs.nixos-update-manager-icons.override { error = "#ff0000"; }
#
# Each status colour is the colour of that state's *tile*: the status icons are
# the application mark's rounded tile, recoloured, with a white glyph inside, so
# a colour must carry white (the defaults are 600-700 shades; a pale colour
# chosen for the old bare glyphs gives white on pale). The SVG sources draw the
# tile in `currentColor`; a one-line stylesheet is what assigns the colour,
# which is why nothing here has to rewrite the sources. The
# building state's progress frames come out of the same stylesheet: one
# `stroke-dasharray` per frame on the bar's path, so the 21 frames are one SVG
# rendered 21 times rather than 21 sources to keep in step.
{
  lib,
  runCommand,
  resvg,

  idle ? "#475569",
  checking ? "#2563eb",
  upToDate ? "#15803d",
  updatesAvailable ? "#d97706",
  applying ? "#7c3aed",
  building ? "#0e7490",
  error ? "#dc2626",
  blocked ? "#c2410c",

  # The tray menu's own glyphs. One neutral colour for all of them: these are
  # actions, so unlike the status icons they carry no meaning in their hue.
  menu ? "#cdd6f4",

  # The application mark's tile (icons/app.svg): the desktop entry's icon, and
  # the same mark the README and the docs site use. Not a state, so the
  # daemon never looks it up.
  app ? "#0f766e",
}:
let
  # The building icon is rendered once per this many percent. The daemon
  # rounds its progress to the nearest frame; at 16px a finer step is invisible.
  progressStep = 5;

  # The baseline runs from x=6.5 to x=17.5: 11 user units. A frame at p % draws
  # the first 11*p/100 of it. Computed in hundredths (p*11), which is exact for
  # every whole percent, because resvg does not honour `pathLength` and the
  # length must be absolute.
  frameCss =
    p:
    let
      hundredths = p * 11;
    in
    "#progress { stroke-dasharray: ${toString (hundredths / 100)}.${lib.fixedWidthNumber 2 (lib.mod hundredths 100)} 100; }";

  # Argument names are camelCase for the Nix side; `file` is the SVG stem and
  # the icon name the daemon looks up. This table is the only place the two
  # spellings meet. `source` is the SVG to render when it is not `file`, and
  # `extraCss` is appended to the colour stylesheet.
  status = [
    {
      file = "idle";
      color = idle;
    }
    {
      file = "checking";
      color = checking;
    }
    {
      file = "up-to-date";
      color = upToDate;
    }
    {
      file = "updates-available";
      color = updatesAvailable;
    }
    {
      file = "applying";
      color = applying;
    }
    # Rendered as the source stands it is the 0 % frame: the fallback when the
    # daemon wants the state without a fraction.
    {
      file = "building";
      color = building;
    }
    {
      file = "error";
      color = error;
    }
    {
      file = "blocked";
      color = blocked;
    }
  ]
  # building-000 … building-100, zero-padded so the daemon can format the name.
  ++ map (
    step:
    let
      p = step * progressStep;
    in
    {
      file = "building-${lib.fixedWidthNumber 3 p}";
      source = "building";
      color = building;
      extraCss = frameCss p;
    }
  ) (lib.range 0 (100 / progressStep));

  actions =
    map
      (file: {
        inherit file;
        color = menu;
      })
      [
        "search"
        "apply"
        "review"
        "report"
        "troubleshoot"
        "quit"
        "build"
        "cancel"
      ];

  # Freedesktop contexts: the state badges are Status, the menu glyphs are
  # Actions. Keeping them apart is what lets "checking" and "search" coexist.
  # The application mark is Applications, alone in `apps`.
  contexts = [
    {
      dir = "status";
      icons = status;
    }
    {
      dir = "actions";
      icons = actions;
    }
    {
      dir = "apps";
      icons = [
        {
          file = "app";
          color = app;
        }
      ];
    }
  ];

  allIcons = lib.concatMap (
    ctx:
    map (
      icon:
      {
        source = icon.file;
        extraCss = "";
      }
      // icon
      // {
        inherit (ctx) dir;
      }
    ) ctx.icons
  ) contexts;

  # 16-48 are what SNI hosts pick from for the tray; 64 is what the daemon
  # hands to the notification server.
  sizes = [
    16
    22
    24
    32
    48
    64
  ];

  stylesheet = icon: ''
    printf 'svg { color: %s; }\n%s\n' ${lib.escapeShellArg icon.color} ${lib.escapeShellArg icon.extraCss} \
      > "$stylesheets/${icon.file}.css"
  '';

  render =
    icon:
    lib.concatMapStringsSep "\n" (size: ''
      resvg --stylesheet "$stylesheets/${icon.file}.css" \
        --width ${toString size} --height ${toString size} \
        ${../icons + "/${icon.source}.svg"} \
        "$out/share/icons/hicolor/${toString size}x${toString size}/${icon.dir}/nixos-update-${icon.file}.png"
    '') sizes;

  themeDirs = lib.concatMap (
    ctx: map (size: "${toString size}x${toString size}/${ctx.dir}") sizes
  ) contexts;
in
runCommand "nixos-update-manager-icons"
  {
    nativeBuildInputs = [ resvg ];
    passthru = {
      inherit sizes progressStep;
      colors = {
        inherit
          idle
          checking
          upToDate
          updatesAvailable
          applying
          building
          error
          blocked
          menu
          app
          ;
      };
    };
    meta = {
      description = "Status and menu icons for the NixOS update manager tray, and its application mark";
      platforms = lib.platforms.linux;
    };
  }
  ''
    mkdir -p ${lib.concatMapStringsSep " " (dir: "\"$out/share/icons/hicolor/${dir}\"") themeDirs}

    stylesheets=$(mktemp -d)
    ${lib.concatMapStringsSep "\n" stylesheet allIcons}

    ${lib.concatMapStringsSep "\n" render allIcons}

    cat > $out/share/icons/hicolor/index.theme <<'EOF'
    [Icon Theme]
    Name=Hicolor
    Comment=NixOS update manager icons
    Directories=${lib.concatStringsSep "," themeDirs}
    ${lib.concatMapStringsSep "\n" (
      ctx:
      lib.concatMapStringsSep "\n" (size: ''
        [${toString size}x${toString size}/${ctx.dir}]
        Size=${toString size}
        Context=${
          {
            status = "Status";
            actions = "Actions";
            apps = "Applications";
          }
          .${ctx.dir}
        }
        Type=Fixed
      '') sizes
    ) contexts}
    EOF
  ''
