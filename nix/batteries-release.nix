{
  pkgs,
  verifiedBinary,
  releaseMetadata,
  alacrittyProfile,
  alacritty,
  firaCodeNerdFont,
}: let
  metadata = builtins.fromJSON (builtins.readFile releaseMetadata);
  validMetadata =
    metadata.schema_version == 1
    && (metadata.context or "release") == "release"
    && metadata.binary == "thegn"
    && builtins.match "[0-9a-f]{64}" metadata.binary_sha256 != null
    && builtins.match "[0-9a-f]{64}" metadata.archive_sha256 != null
    && builtins.match "[0-9a-f]{40}|[0-9a-f]{64}" metadata.source_digest != null
    && metadata.repository == "blakeashleyjr/thegn"
    && builtins.match "[0-9]+" metadata.run_id != null
    && metadata.tag != ""
    && metadata.target == "x86_64-unknown-linux-gnu";
  thegnRelease =
    assert validMetadata;
    pkgs.runCommand "thegn-verified-release" {nativeBuildInputs = [pkgs.coreutils];} ''
      actual_digest="$(sha256sum ${verifiedBinary} | cut -d ' ' -f 1)"
      test "$actual_digest" = "${metadata.binary_sha256}"
      install -Dm755 ${verifiedBinary} "$out/bin/thegn"
      install -Dm644 ${releaseMetadata} "$out/share/thegn/release-metadata.json"
    '';
in
  import ./batteries.nix {
    inherit pkgs alacrittyProfile alacritty firaCodeNerdFont;
    thegn = thegnRelease;
    releaseMetadata = "${thegnRelease}/share/thegn/release-metadata.json";
    context = "release";
    reinstallCommand = "nix run github:blakeashleyjr/thegn#batteries";
  }
