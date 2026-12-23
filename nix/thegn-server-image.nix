# Host-neutral Linux OCI image for a long-lived `thegn serve` process.
#
# This image contains the release host binary, the static musl worker binary,
# and the tools the server may invoke. Host recipes choose the registry and
# runtime network configuration.
{
  pkgs,
  thegn,
  thegnMusl,
  # The browser client bundle (nix/thegn-web.nix), served at `/`.
  thegnWeb,
  version,
}: let
  uid = "1000";
  gid = "1000";

  # mosh-server refuses to start without a UTF-8 native locale. Build only the
  # locales the image needs: the full glibcLocales archive is far larger.
  locales = pkgs.glibcLocales.override {
    allLocales = false;
    locales = ["C.UTF-8/UTF-8" "en_US.UTF-8/UTF-8"];
  };

  bridgeAlias = pkgs.runCommand "thegn-server-bridge-alias" {} ''
    mkdir -p $out/bin
    ln -s ${thegnMusl}/bin/thegn $out/bin/thegn-musl
  '';

  runtimeEnv = pkgs.buildEnv {
    name = "thegn-server-env";
    paths = [
      thegn
      bridgeAlias
      pkgs.git
      pkgs.gh
      pkgs.openssh
      pkgs.cacert
      pkgs.tini
      pkgs.su-exec
      pkgs.coreutils
      pkgs.mosh
      pkgs.ncurses
      pkgs.procps
      (pkgs.lib.getBin pkgs.sqlite)
    ];
    pathsToLink = ["/bin" "/share"];
  };

  etcFiles = pkgs.runCommand "thegn-server-etc" {} ''
    mkdir -p $out/etc
    cat > $out/etc/passwd <<EOF
    root:x:0:0:root:/root:/bin/sh
    thegn:x:${uid}:${gid}:thegn:/data:/bin/sh
    nobody:x:65534:65534:nobody:/nonexistent:/bin/false
    EOF
    cat > $out/etc/group <<EOF
    root:x:0:
    thegn:x:${gid}:
    nogroup:x:65534:
    EOF
  '';

  entrypoint = pkgs.writeShellScript "thegn-server-entrypoint" ''
    set -eu
    mkdir -p /data
    runtime_dir="$(mktemp -d /tmp/thegn-runtime.XXXXXXXX)"
    chown ${uid}:${gid} "$runtime_dir"
    chmod 0700 "$runtime_dir"
    export HOME=/data
    export XDG_STATE_HOME=/data
    export XDG_RUNTIME_DIR="$runtime_dir"
    export THEGN_BRIDGE_BINARY=/bin/thegn-musl
    # The bundle in this image is only a fallback: `thegn serve` uses it when
    # `serve.browser_bundle_dir` (config or THEGN_SERVE_BROWSER_BUNDLE_DIR) is
    # empty, so an operator's own bundle or `browser_bundle_dir = "off"` wins.
    export THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR="${thegnWeb}"
    exec ${pkgs.tini}/bin/tini -- ${pkgs.su-exec}/bin/su-exec ${uid}:${gid} \
      ${thegn}/bin/thegn serve --no-pair-url "$@"
  '';
in
  pkgs.dockerTools.buildLayeredImage {
    name = "thegn-server";
    tag = version;
    contents = [
      runtimeEnv
      etcFiles
      pkgs.dockerTools.usrBinEnv
      pkgs.dockerTools.binSh
    ];
    fakeRootCommands = ''
      mkdir -p ./data ./tmp
      chmod 1777 ./tmp
      chown ${uid}:${gid} ./data
    '';
    config = {
      Entrypoint = ["${entrypoint}"];
      User = "0:0";
      Env = [
        "HOME=/data"
        "USER=thegn"
        "PATH=/bin:/usr/bin"
        "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
        "LANG=C.UTF-8"
        "LOCALE_ARCHIVE=${locales}/lib/locale/locale-archive"
        # ncurses has no `xterm-ghostty` entry, so Ghostty's own comes first.
        "TERMINFO_DIRS=${pkgs.ghostty.terminfo}/share/terminfo:/share/terminfo"
      ];
      Labels = {
        "thegn.managed" = "true";
        "thegn.image.role" = "server";
        "org.opencontainers.image.version" = version;
        "org.opencontainers.image.description" = "thegn host-neutral server runtime";
      };
    };
  }
