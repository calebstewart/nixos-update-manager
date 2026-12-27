# The documentation site at https://calebstew.art/nixos-update-manager.
#
# A plain callPackage derivation like the other two, reading nothing from the
# flake: `nix build .#docs` here and the Pages workflow run the same one, so CI
# cannot drift from what you preview locally.
{
  lib,
  stdenvNoCC,
  cacert,
  zola,
  resvg,
  inter,
}:
stdenvNoCC.mkDerivation {
  pname = "nixos-update-manager-docs";
  version = "0.1.0";

  # Only docs/ and the application mark. The site does not depend on the
  # crate, so a Rust change must not re-realize it -- and `zola build` would
  # otherwise see target/ and the rest of the checkout in its source.
  # icons/app.svg is the mark's one source; the build copies it in as the
  # favicon and logo rather than keeping a second copy under docs/.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../docs/config.toml
      ../docs/assets
      ../docs/content
      ../docs/static
      ../docs/templates
      ../icons/app.svg
    ];
  };

  nativeBuildInputs = [
    zola
    resvg
  ];

  # Zola 0.23 builds a reqwest client up front for `load_data`, and panics if
  # it cannot load any CA certificates -- which a sandboxed build has none of.
  # This site fetches nothing; the certificates are only there so the client
  # constructs.
  SSL_CERT_FILE = "${cacert}/etc/ssl/certs/ca-bundle.crt";

  # Link previews and home-screen icons want PNG, not SVG, so the mark and
  # the social card are rasterized here, before zola copies static/. The
  # card is the one file with text: Inter from nixpkgs, and no system fonts,
  # so it renders the same on every machine. That PNG is also what to upload
  # as the repository's social preview (GitHub has no API for it).
  buildPhase = ''
    runHook preBuild
    cd docs
    cp ../icons/app.svg static/icon.svg
    resvg --width 512 --height 512 ../icons/app.svg static/icon.png
    resvg --width 180 --height 180 ../icons/app.svg static/apple-touch-icon.png
    resvg --skip-system-fonts --use-fonts-dir ${inter}/share/fonts \
      --width 1280 --height 640 assets/social.svg static/social.png
    zola build --output-dir ./public
    runHook postBuild
  '';

  doCheck = true;
  checkPhase = ''
    runHook preCheck
    for f in index.html icon.svg icon.png apple-touch-icon.png social.png style.css; do
      test -s "public/$f" || { echo "missing from the site: $f" >&2; exit 1; }
    done
    # A component that emits a blank line or an indented line is turned into
    # a code block by the markdown pass that runs after it: escaped tags in
    # a <pre> are the tell.
    if grep -rl '<code>&lt;\(div\|svg\|span\)' public; then
      echo "a component's HTML was rendered as code (blank line in a component?)" >&2
      exit 1
    fi
    runHook postCheck
  '';

  installPhase = ''
    runHook preInstall
    cp -r ./public $out
    runHook postInstall
  '';

  meta = {
    description = "Documentation site for nixos-update-manager";
    homepage = "https://calebstew.art/nixos-update-manager";
    license = lib.licenses.mit;
    platforms = lib.platforms.all;
  };
}
