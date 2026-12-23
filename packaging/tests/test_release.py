from __future__ import annotations

import copy
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
RELEASE_PATH = ROOT / "packaging" / "release.py"
SPEC = importlib.util.spec_from_file_location("thegn_release", RELEASE_PATH)
assert SPEC is not None and SPEC.loader is not None
release = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = release
SPEC.loader.exec_module(release)


class ReleaseRendererTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.temp = Path(self.temporary.name)
        self.assets = self.temp / "assets"
        self.assets.mkdir()
        self.manifest = release.load_manifest()
        self.version = release.workspace_version()
        self.tag = f"v{self.version}"

    def make_asset(self, target: str, *, missing: str | None = None) -> tuple[Path, str]:
        archive_name, checksum_name = release._asset_names(self.manifest, self.tag, target)
        archive = self.assets / archive_name
        target_config = self.manifest["targets"][target]
        names = list(self.manifest["archive"]["root_files"])
        names[0] = target_config.get("binary", self.manifest["project"]["binary"])
        names = [name for name in names if name != missing]
        if target_config["platform"] != "unix":
            names.remove("thegn-musl")
        if target_config["platform"] == "unix":
            with tarfile.open(archive, "w:gz") as output:
                for name in names:
                    content = f"fixture:{name}\n".encode()
                    info = tarfile.TarInfo(name)
                    info.size = len(content)
                    info.mode = 0o755 if name in ("thegn", "thegn-musl") else 0o644
                    info.mtime = 0
                    output.addfile(info, io.BytesIO(content))
        else:
            with zipfile.ZipFile(archive, "w") as output:
                for name in names:
                    output.writestr(name, f"fixture:{name}\n")
        checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.assets / checksum_name).write_text(
            f"{checksum}  {archive_name}\n", encoding="utf-8"
        )
        return archive, checksum

    def make_active_assets(self) -> dict[str, str]:
        checksums: dict[str, str] = {}
        managers = release.selected_managers(self.manifest, None)
        for target in dict.fromkeys(
            self.manifest["managers"][manager]["target"] for manager in managers
        ):
            _, checksums[target] = self.make_asset(target)
        return checksums

    def write_tar_asset(
        self, entries: list[tuple[str, bytes, int]]
    ) -> tuple[Path, str]:
        target = "aarch64-apple-darwin"
        archive_name, checksum_name = release._asset_names(self.manifest, self.tag, target)
        archive_path = self.assets / archive_name
        with tarfile.open(archive_path, "w:gz") as output:
            for name, content, mode in entries:
                info = tarfile.TarInfo(name)
                info.size = len(content)
                info.mode = mode
                if name.endswith("/"):
                    info.type = tarfile.DIRTYPE
                output.addfile(info, io.BytesIO(content))
        checksum = hashlib.sha256(archive_path.read_bytes()).hexdigest()
        (self.assets / checksum_name).write_text(
            f"{checksum}  {archive_name}\n", encoding="utf-8"
        )
        return archive_path, checksum

    def render(self, output: Path | None = None) -> Path:
        output = output or self.temp / "rendered"
        managers = release.selected_managers(self.manifest, None)
        assets = release.validate_assets(self.manifest, self.tag, self.assets, managers)
        files = release.rendered_files(
            self.manifest,
            release.PACKAGING_DIR,
            self.version,
            managers,
            assets,
        )
        release.atomic_write_output(output, files)
        return output

    def test_tag_must_exactly_match_workspace_version(self) -> None:
        release.require_matching_tag(self.tag, self.version)
        for bad in (self.version, "v0.1.0", f"v{self.version}.1", "v0.1.0-beta.1"):
            with self.subTest(tag=bad), self.assertRaisesRegex(
                release.ReleaseError, "does not match workspace version"
            ):
                release.require_matching_tag(bad, self.version)

    def test_renders_all_active_managers_deterministically(self) -> None:
        checksums = self.make_active_assets()
        first = self.render(self.temp / "first")
        second = self.render(self.temp / "second")
        expected = {
            Path("homebrew/thegn.rb"),
            Path("aur/PKGBUILD"),
            Path("nfpm/thegn-deb.yaml"),
            Path("nfpm/thegn-rpm.yaml"),
        }
        actual = {path.relative_to(first) for path in first.rglob("*") if path.is_file()}
        self.assertEqual(expected, actual)
        for relative in expected:
            self.assertEqual((first / relative).read_bytes(), (second / relative).read_bytes())

        formula = (first / "homebrew/thegn.rb").read_text(encoding="utf-8")
        self.assertIn(f'version "{self.version}"', formula)
        self.assertIn(checksums["aarch64-apple-darwin"], formula)
        self.assertIn('bin.install "thegn"', formula)
        self.assertIn('bin.install "thegn-musl"', formula)
        self.assertIn('license any_of: ["MIT", "Apache-2.0"]', formula)
        self.assertIn('depends_on "gh" => :optional', formula)

        pkgbuild = (first / "aur/PKGBUILD").read_text(encoding="utf-8")
        self.assertIn(f"pkgver={release.arch_pkgver(self.version)}", pkgbuild)
        self.assertIn(f"/releases/download/{self.tag}/thegn-{self.tag}-", pkgbuild)
        self.assertIn(checksums["x86_64-unknown-linux-musl"], pkgbuild)
        self.assertIn("ln -s thegn", pkgbuild)
        self.assertNotIn("thegn-dev", pkgbuild)

        deb = (first / "nfpm/thegn-deb.yaml").read_text(encoding="utf-8")
        rpm = (first / "nfpm/thegn-rpm.yaml").read_text(encoding="utf-8")
        self.assertIn('arch: "amd64"', deb)
        self.assertIn('arch: "x86_64"', rpm)
        for text in (deb, rpm):
            self.assertIn("dst: /usr/bin/thegn", text)
            self.assertIn("dst: /usr/bin/tg", text)
            self.assertIn("dst: /usr/bin/thegn-musl", text)
            self.assertIn("LICENSE-MIT", text)
            self.assertIn("LICENSE-APACHE", text)
            self.assertIn("  - git", text)

    def test_rejects_missing_checksum(self) -> None:
        managers = ["homebrew"]
        archive, _ = self.make_asset("aarch64-apple-darwin")
        _, checksum_name = release._asset_names(
            self.manifest, self.tag, "aarch64-apple-darwin"
        )
        (self.assets / checksum_name).unlink()
        self.assertTrue(archive.exists())
        with self.assertRaisesRegex(release.ReleaseError, "missing release checksum"):
            release.validate_assets(self.manifest, self.tag, self.assets, managers)

    def test_rejects_non_lowercase_and_mismatched_checksums(self) -> None:
        _, checksum = self.make_asset("aarch64-apple-darwin")
        _, checksum_name = release._asset_names(
            self.manifest, self.tag, "aarch64-apple-darwin"
        )
        checksum_path = self.assets / checksum_name
        checksum_path.write_text(checksum.upper() + "\n", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "lowercase 64-hex"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])
        checksum_path.write_text("0" * 64 + "\n", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "checksum mismatch"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_archive_missing_required_root_file(self) -> None:
        self.make_asset("aarch64-apple-darwin", missing="LICENSE-APACHE")
        with self.assertRaisesRegex(release.ReleaseError, "missing root file.*LICENSE-APACHE"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_archive_link_used_as_required_file(self) -> None:
        target = "aarch64-apple-darwin"
        archive_name, checksum_name = release._asset_names(self.manifest, self.tag, target)
        archive_path = self.assets / archive_name
        with tarfile.open(archive_path, "w:gz") as output:
            for name in self.manifest["archive"]["root_files"]:
                info = tarfile.TarInfo(name)
                if name in ("thegn", "thegn-musl"):
                    info.type = tarfile.SYMTYPE
                    info.linkname = "/etc/passwd"
                    output.addfile(info)
                else:
                    content = f"fixture:{name}\n".encode()
                    info.size = len(content)
                    output.addfile(info, io.BytesIO(content))
        checksum = hashlib.sha256(archive_path.read_bytes()).hexdigest()
        (self.assets / checksum_name).write_text(
            f"{checksum}  {archive_name}\n", encoding="utf-8"
        )

        with self.assertRaisesRegex(release.ReleaseError, "non-regular member.*thegn"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_duplicate_archive_paths(self) -> None:
        target = "aarch64-apple-darwin"
        archive_name, checksum_name = release._asset_names(self.manifest, self.tag, target)
        archive_path = self.assets / archive_name
        with tarfile.open(archive_path, "w:gz") as output:
            for name in [*self.manifest["archive"]["root_files"], "thegn"]:
                content = f"fixture:{name}\n".encode()
                info = tarfile.TarInfo(name)
                info.size = len(content)
                output.addfile(info, io.BytesIO(content))
        checksum = hashlib.sha256(archive_path.read_bytes()).hexdigest()
        (self.assets / checksum_name).write_text(
            f"{checksum}  {archive_name}\n", encoding="utf-8"
        )

        with self.assertRaisesRegex(release.ReleaseError, "duplicate path 'thegn'"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_extra_archive_file_and_directory(self) -> None:
        entries = [
            (name, f"fixture:{name}\n".encode(), 0o755 if name in ("thegn", "thegn-musl") else 0o644)
            for name in self.manifest["archive"]["root_files"]
        ]
        self.write_tar_asset([*entries, ("evil.sh", b"echo bad\n", 0o755)])
        with self.assertRaisesRegex(release.ReleaseError, "unexpected member.*evil.sh"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

        self.write_tar_asset([*entries, ("extra/", b"", 0o755)])
        with self.assertRaisesRegex(release.ReleaseError, "unexpected member.*extra"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_archive_member_count_over_limit(self) -> None:
        entries = [
            (name, f"fixture:{name}\n".encode(), 0o755 if name in ("thegn", "thegn-musl") else 0o644)
            for name in self.manifest["archive"]["root_files"]
        ]
        entries.extend((f"extra-{index}", b"x", 0o644) for index in range(61))
        self.write_tar_asset(entries)
        with self.assertRaisesRegex(release.ReleaseError, "exceeds 64 members"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_oversized_archive_member_header(self) -> None:
        self.make_asset("aarch64-apple-darwin")
        with mock.patch.object(release, "MAX_MEMBER_BYTES", 8):
            with self.assertRaisesRegex(release.ReleaseError, "member exceeds 8 bytes"):
                release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_non_executable_unix_binary(self) -> None:
        entries = [
            (name, f"fixture:{name}\n".encode(), 0o644)
            for name in self.manifest["archive"]["root_files"]
        ]
        self.write_tar_asset(entries)
        with self.assertRaisesRegex(release.ReleaseError, "binary thegn is not executable"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_high_compression_ratio_archive(self) -> None:
        entries = [
            (
                name,
                b"\0" * (1024 * 1024) if name == "README.md" else f"fixture:{name}\n".encode(),
                0o755 if name in ("thegn", "thegn-musl") else 0o644,
            )
            for name in self.manifest["archive"]["root_files"]
        ]
        self.write_tar_asset(entries)
        with self.assertRaisesRegex(release.ReleaseError, "exceeds compression ratio"):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_rejects_unsafe_member_modes(self) -> None:
        for unsafe_name, unsafe_mode in (("thegn", 0o4755), ("README.md", 0o666)):
            with self.subTest(member=unsafe_name, mode=oct(unsafe_mode)):
                entries = [
                    (
                        name,
                        f"fixture:{name}\n".encode(),
                        unsafe_mode
                        if name == unsafe_name
                        else (0o755 if name in ("thegn", "thegn-musl") else 0o644),
                    )
                    for name in self.manifest["archive"]["root_files"]
                ]
                self.write_tar_asset(entries)
                with self.assertRaisesRegex(release.ReleaseError, "unsafe mode"):
                    release.validate_assets(
                        self.manifest, self.tag, self.assets, ["homebrew"]
                    )

    def test_accepts_ordinary_member_modes(self) -> None:
        # Positive control: this fixture also validates on the base branch.
        self.make_asset("aarch64-apple-darwin")
        release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew"])

    def test_inactive_windows_managers_fail_clearly(self) -> None:
        for manager in ("scoop", "winget"):
            with self.subTest(manager=manager), self.assertRaisesRegex(
                release.ReleaseError, release.WINDOWS_ERROR
            ):
                release.selected_managers(self.manifest, [manager])

    def test_enabled_windows_asset_can_render_both_manifests(self) -> None:
        manifest = copy.deepcopy(self.manifest)
        manifest["targets"]["x86_64-pc-windows-msvc"]["enabled"] = True
        manifest["managers"]["scoop"]["enabled"] = True
        manifest["managers"]["winget"]["enabled"] = True
        self.manifest = manifest
        _, checksum = self.make_asset("x86_64-pc-windows-msvc")
        managers = release.selected_managers(manifest, ["scoop", "winget"])
        assets = release.validate_assets(manifest, self.tag, self.assets, managers)
        files = release.rendered_files(
            manifest, release.PACKAGING_DIR, self.version, managers, assets
        )
        self.assertEqual({Path("scoop/thegn.json"), Path("winget/thegn.yaml")}, set(files))
        self.assertIn(checksum, files[Path("scoop/thegn.json")])
        self.assertIn(checksum.upper(), files[Path("winget/thegn.yaml")])

    def test_failed_validation_preserves_existing_output(self) -> None:
        output = self.temp / "output"
        output.mkdir()
        marker = output / "owned-by-caller"
        marker.write_text("keep\n", encoding="utf-8")
        self.make_asset("aarch64-apple-darwin")
        with self.assertRaises(release.ReleaseError):
            release.validate_assets(self.manifest, self.tag, self.assets, ["homebrew", "aur"])
        self.assertEqual("keep\n", marker.read_text(encoding="utf-8"))
        self.assertEqual([marker], list(output.iterdir()))

    def test_failed_staged_render_preserves_existing_output(self) -> None:
        output = self.temp / "output"
        output.mkdir()
        marker = output / "owned-by-caller"
        marker.write_text("keep\n", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "failed final validation"):
            release.atomic_write_output(output, {Path("bad.txt"): "@@UNKNOWN@@\n"})
        self.assertEqual("keep\n", marker.read_text(encoding="utf-8"))
        self.assertEqual([marker], list(output.iterdir()))

    def test_success_replaces_existing_output_only_after_staging(self) -> None:
        self.make_active_assets()
        output = self.temp / "output"
        output.mkdir()
        (output / "stale").write_text("stale\n", encoding="utf-8")
        self.render(output)
        self.assertFalse((output / "stale").exists())
        self.assertTrue((output / "homebrew/thegn.rb").is_file())

    def test_rejects_symlink_output_without_replacing_target(self) -> None:
        target = self.temp / "caller-owned"
        target.mkdir()
        marker = target / "marker"
        marker.write_text("keep\n", encoding="utf-8")
        output = self.temp / "rendered"
        output.symlink_to(target, target_is_directory=True)

        with self.assertRaisesRegex(release.ReleaseError, "must not be a symlink"):
            release.atomic_write_output(output, {Path("ok.txt"): "ok\n"})

        self.assertTrue(output.is_symlink())
        self.assertEqual("keep\n", marker.read_text(encoding="utf-8"))

    def test_template_rejects_unknown_placeholder(self) -> None:
        template = self.temp / "bad.tmpl"
        template.write_text("value=@@NOT_A_RENDER_VALUE@@\n", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "unknown placeholder"):
            release._render_template(template, {})

    def test_manifest_rejects_output_path_traversal(self) -> None:
        manifest = copy.deepcopy(self.manifest)
        manifest["managers"]["aur"]["output"] = "../PKGBUILD"
        with self.assertRaisesRegex(release.ReleaseError, "safe relative path"):
            release._validate_manifest(manifest, release.PACKAGING_DIR)

    def test_binstall_metadata_matches_archive_contract(self) -> None:
        host = tomllib.loads(
            (ROOT / "crates/thegn-host/Cargo.toml").read_text(encoding="utf-8")
        )
        binstall = host["package"]["metadata"]["binstall"]
        self.assertEqual(
            "{ repo }/releases/download/v{ version }/thegn-v{ version }-{ target }.{ archive-format }",
            binstall["pkg-url"],
        )
        self.assertEqual("tgz", binstall["pkg-fmt"])
        self.assertEqual("thegn{ binary-ext }", binstall["bin-dir"])
        windows = binstall["overrides"]["x86_64-pc-windows-msvc"]
        self.assertEqual("zip", windows["pkg-fmt"])
        self.assertEqual("tar.gz", self.manifest["archive"]["formats"]["unix"])
        self.assertEqual("zip", self.manifest["archive"]["formats"]["windows"])

    def test_templates_contain_no_release_specific_state(self) -> None:
        version = release.workspace_version()
        for config in self.manifest["managers"].values():
            path = release.PACKAGING_DIR / config["template"]
            text = path.read_text(encoding="utf-8")
            with self.subTest(path=path):
                self.assertNotIn(version, text)
                self.assertNotIn(f"v{version}", text)
                self.assertNotIn("REPLACE_WITH_", text)
                self.assertNotRegex(text, r"[0-9a-f]{64}")
                self.assertNotIn("secret", text.lower())

    def test_release_batteries_entry_binds_metadata_and_preserves_development_flake(self) -> None:
        release_entry = (ROOT / "nix/batteries-release.nix").read_text(encoding="utf-8")
        batteries = (ROOT / "nix/batteries.nix").read_text(encoding="utf-8")
        flake = (ROOT / "flake.nix").read_text(encoding="utf-8")
        self.assertIn('sha256sum ${verifiedBinary}', release_entry)
        self.assertIn('test "$actual_digest" = "${metadata.binary_sha256}"', release_entry)
        self.assertIn('(metadata.context or "release") == "release"', release_entry)
        self.assertIn('release-metadata.json', release_entry)
        self.assertIn("THEGN_BATTERIES_RELEASE_METADATA", batteries)
        self.assertIn('THEGN_BATTERIES_CONTEXT="${context}"', batteries)
        self.assertIn('THEGN_BATTERIES_BINARY="${thegn}/bin/thegn"', batteries)
        self.assertIn('THEGN_BATTERIES_REINSTALL="${reinstallCommand}"', batteries)
        self.assertIn('context ? "development"', batteries)
        self.assertIn("batteries = import ./nix/batteries.nix", flake)
        self.assertIn('context = "development"', flake)
        self.assertIn("inherit pkgs thegn;", flake)
        self.assertIn("--batteries-info", batteries)

    def test_batteries_record_context_compatibility_and_discovery_fixtures(self) -> None:
        binary = b"verified nix fixture binary"
        digest = hashlib.sha256(binary).hexdigest()
        current_record = {"schema_version": 1, "context": "release", "binary_sha256": digest}
        legacy_record = {"schema_version": 1, "binary_sha256": digest}
        wrong_record = {"schema_version": 1, "context": "development", "binary_sha256": digest}

        def resolved_release_context(record: dict[str, object]) -> str:
            return str(record.get("context", "release"))

        self.assertEqual(digest, hashlib.sha256(binary).hexdigest())
        self.assertEqual("release", resolved_release_context(current_record))
        self.assertEqual("release", resolved_release_context(legacy_record))
        self.assertNotEqual("release", resolved_release_context(wrong_record))
        development_descriptor = {
            "context": "development",
            "binary": "/nix/store/development/bin/thegn",
            "release_metadata": None,
            "reinstall": "nix run .#batteries",
        }
        self.assertEqual("development", development_descriptor["context"])
        self.assertIsNone(development_descriptor["release_metadata"])
        self.assertEqual("/nix/store/development/bin/thegn", development_descriptor["binary"])
        release_descriptor = {
            "context": "release",
            "binary": "/nix/store/release/bin/thegn",
            "release_metadata": "/nix/store/release/share/thegn/release-metadata.json",
            "reinstall": "nix run github:blakeashleyjr/thegn#batteries-release",
        }
        self.assertEqual("release", release_descriptor["context"])
        self.assertEqual(digest, current_record["binary_sha256"])
        self.assertIn("release-metadata.json", release_descriptor["release_metadata"])
        self.assertEqual("nix run .#batteries", development_descriptor["reinstall"])
        self.assertIn("batteries-release", release_descriptor["reinstall"])


class ReleaseManifestTests(unittest.TestCase):
    make_asset = ReleaseRendererTests.make_asset

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.temp = Path(self.temporary.name)
        self.assets = self.temp / "assets"
        self.assets.mkdir()
        self.manifest = release.load_manifest()
        self.version = release.workspace_version()
        self.tag = f"v{self.version}"
        self.commit = "a" * 40
        self.record_path = self.assets / f"thegn-{self.tag}-release.json"
        self.expected = release.expected_release_assets(self.manifest, self.tag)
        archive_names: list[str] = []
        for target, config in self.manifest["targets"].items():
            if config["enabled"]:
                archive_name, checksum_name = release._asset_names(
                    self.manifest, self.tag, target
                )
                self.make_asset(target)
                archive_names.extend((archive_name, checksum_name))
        completions = f"thegn-{self.tag}-completions.tar.gz"
        completions_checksum = f"{completions}.sha256"
        (self.assets / completions).write_bytes(b"completions fixture")
        completions_digest = hashlib.sha256((self.assets / completions).read_bytes()).hexdigest()
        (self.assets / completions_checksum).write_text(
            f"{completions_digest}  {completions}\n", encoding="utf-8"
        )
        archive_names.extend((completions, completions_checksum))
        for name in self.expected:
            if name not in archive_names and name != self.record_path.name:
                (self.assets / name).write_bytes(f"fixture:{name}".encode())
        self.write_record(archive_names)

    def write_record(self, names: list[str] | None = None, *, commit: str | None = None) -> None:
        names = names or [
            name
            for name in self.expected
            if name.endswith((".tar.gz", ".sha256"))
        ]
        record = {
            "tag": self.tag,
            "tag_object": "b" * 40,
            "commit": commit or self.commit,
            "workflow_sha": "c" * 40,
            "run_id": "12345",
            "assets": [
                {"name": name, "sha256": release._sha256(self.assets / name)}
                for name in names
            ],
        }
        self.record_path.write_text(json.dumps(record), encoding="utf-8")

    def build(self) -> dict:
        return release.build_release_manifest(
            self.manifest, self.tag, self.commit, self.assets, self.record_path
        )

    def test_manifest_accepts_the_exact_asset_set(self) -> None:
        result = self.build()
        self.assertEqual(self.expected, [asset["name"] for asset in result["assets"]])
        for asset in result["assets"]:
            path = self.assets / asset["name"]
            self.assertEqual(release._sha256(path), asset["sha256"])
            self.assertEqual(path.stat().st_size, asset["size"])

    def test_manifest_rejects_a_missing_completions_archive(self) -> None:
        (self.assets / f"thegn-{self.tag}-completions.tar.gz").unlink()
        with self.assertRaisesRegex(release.ReleaseError, "missing:.*completions"):
            self.build()

    def test_manifest_rejects_a_missing_matrix_leg(self) -> None:
        for name in release._asset_names(self.manifest, self.tag, "aarch64-apple-darwin"):
            (self.assets / name).unlink()
        with self.assertRaisesRegex(release.ReleaseError, "missing:.*aarch64-apple-darwin"):
            self.build()

    def test_manifest_rejects_an_extra_asset(self) -> None:
        (self.assets / f"thegn-{self.tag}-stale.tar.gz").write_bytes(b"stale")
        with self.assertRaisesRegex(release.ReleaseError, "unexpected:.*stale"):
            self.build()

    def test_expected_release_assets_include_sums_and_notices(self) -> None:
        names = release.expected_release_assets(self.manifest, self.tag)
        self.assertIn("SHA256SUMS", names)
        self.assertIn(f"thegn-{self.tag}-THIRD_PARTY_NOTICES.md", names)
        self.assertEqual(sorted(names), names)

        (self.assets / "SHA256SUMS").unlink()
        with self.assertRaisesRegex(release.ReleaseError, "SHA256SUMS"):
            self.build()

    def test_manifest_ignores_a_previous_manifest_asset(self) -> None:
        (self.assets / f"thegn-{self.tag}-manifest.json").write_text("{}", encoding="utf-8")
        self.assertEqual(self.expected, [asset["name"] for asset in self.build()["assets"]])

    def test_manifest_rejects_a_checksum_mismatch(self) -> None:
        archive_name, checksum_name = release._asset_names(
            self.manifest, self.tag, "x86_64-unknown-linux-gnu"
        )
        checksum = self.assets / checksum_name
        checksum.write_text(f"{'0' * 64}  {archive_name}\n", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "checksum mismatch"):
            self.build()

    def test_manifest_rejects_a_record_digest_mismatch(self) -> None:
        record = json.loads(self.record_path.read_text(encoding="utf-8"))
        record["assets"][0]["sha256"] = "0" * 64
        self.record_path.write_text(json.dumps(record), encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "record digest mismatch"):
            self.build()

    def test_manifest_rejects_a_record_for_another_commit(self) -> None:
        self.write_record(commit="d" * 40)
        with self.assertRaisesRegex(release.ReleaseError, "commit does not match"):
            self.build()

    def test_manifest_rejects_a_record_with_extra_or_missing_entries(self) -> None:
        record = json.loads(self.record_path.read_text(encoding="utf-8"))
        record["assets"].pop()
        record["assets"].append({"name": "unexpected", "sha256": "e" * 64})
        self.record_path.write_text(json.dumps(record), encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "do not exactly match"):
            self.build()

    def test_manifest_rejects_a_symlinked_asset(self) -> None:
        victim = self.assets / "symlink-target"
        victim.write_bytes(b"x")
        link = self.assets / "thegn-symlink"
        link.symlink_to(victim)
        with self.assertRaisesRegex(release.ReleaseError, "not a regular file"):
            self.build()

    def test_manifest_output_is_deterministic(self) -> None:
        first = self.temp / "first.json"
        second = self.temp / "second.json"
        for output in (first, second):
            release.write_release_manifest(output, self.assets, self.build())
        self.assertEqual(first.read_bytes(), second.read_bytes())

    def test_manifest_cli_exits_nonzero_on_refusal(self) -> None:
        (self.assets / f"thegn-{self.tag}-completions.tar.gz").unlink()
        stderr = io.StringIO()
        with self.assertRaises(SystemExit) as raised:
            with contextlib.redirect_stderr(stderr):
                release.main(
                    [
                        "manifest",
                        "--tag",
                        self.tag,
                        "--assets-dir",
                        str(self.assets),
                        "--record",
                        str(self.record_path),
                        "--commit",
                        self.commit,
                        "--output",
                        str(self.temp / "manifest.json"),
                    ]
                )
        self.assertEqual(2, raised.exception.code)
        self.assertIn("missing:", stderr.getvalue())
        self.assertIn("completions", stderr.getvalue())

    def test_manifest_cli_writes_and_prints_the_manifest(self) -> None:
        output = self.temp / "manifest.json"
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            result = release.main(
                [
                    "manifest",
                    "--tag",
                    self.tag,
                    "--assets-dir",
                    str(self.assets),
                    "--record",
                    str(self.record_path),
                    "--commit",
                    self.commit,
                    "--output",
                    str(output),
                ]
            )
        self.assertEqual(0, result)
        self.assertTrue(output.is_file())
        self.assertEqual(self.build(), json.loads(output.read_text(encoding="utf-8")))
        self.assertEqual(output.as_posix(), stdout.getvalue().strip())


class TrustedDigestTests(unittest.TestCase):
    make_asset = ReleaseRendererTests.make_asset
    setUp = ReleaseManifestTests.setUp
    write_record = ReleaseManifestTests.write_record
    build = ReleaseManifestTests.build

    def trusted(self) -> dict[str, str]:
        return {name: release._sha256(self.assets / name) for name in self.expected}

    def write_digest_file(self, name: str, value: object) -> Path:
        path = self.temp / name
        path.write_text(json.dumps(value), encoding="utf-8")
        return path

    def downloaded_assets(self) -> tuple[Path, list[str]]:
        download = self.temp / "download"
        download.mkdir()
        names: list[str] = []
        for target, config in self.manifest["targets"].items():
            if config["enabled"]:
                names.extend(release._asset_names(self.manifest, self.tag, target))
        completions = f"thegn-{self.tag}-completions.tar.gz"
        names.extend((completions, f"{completions}.sha256"))
        # Mirror the package job's download patterns exactly: archives,
        # checksums AND the upload broker's generation record. The alpha.121
        # release failed because this set and the verifier's disagreed.
        names.append(self.record_path.name)
        for name in names:
            (download / name).write_bytes((self.assets / name).read_bytes())
        return download, sorted(names)

    def test_verify_digests_accepts_matching_producer_digests(self) -> None:
        download, names = self.downloaded_assets()
        trusted = {name: release._sha256(download / name) for name in names}
        self.assertEqual(
            names,
            release.verify_downloaded_assets(self.manifest, self.tag, download, trusted),
        )

    def test_verify_digests_rejects_archive_and_checksum_replaced_together(self) -> None:
        target = "x86_64-unknown-linux-gnu"
        archive_name, checksum_name = release._asset_names(self.manifest, self.tag, target)
        download, names = self.downloaded_assets()
        required = list(self.manifest["archive"]["root_files"])
        required[0] = self.manifest["targets"][target].get(
            "binary", self.manifest["project"]["binary"]
        )
        replacement = download / archive_name
        with tarfile.open(replacement, "w:gz") as output:
            for name in required:
                content = f"substituted:{name}\n".encode()
                info = tarfile.TarInfo(name)
                info.size = len(content)
                info.mode = 0o755 if name in ("thegn", "thegn-musl") else 0o644
                info.mtime = 0
                output.addfile(info, io.BytesIO(content))
        digest = release._sha256(replacement)
        (download / checksum_name).write_text(
            f"{digest}  {archive_name}\n", encoding="utf-8"
        )
        managers = release.selected_managers(self.manifest, None)
        release.validate_assets(self.manifest, self.tag, download, managers)
        trusted = {name: release._sha256(self.assets / name) for name in names}
        archive_stem = archive_name.removesuffix(".tar.gz")
        with self.assertRaisesRegex(release.ReleaseError, archive_stem):
            release.verify_downloaded_assets(self.manifest, self.tag, download, trusted)
        trusted[checksum_name] = release._sha256(download / checksum_name)
        with self.assertRaisesRegex(release.ReleaseError, archive_name):
            release.verify_downloaded_assets(self.manifest, self.tag, download, trusted)

    def test_verify_digests_rejects_a_missing_trusted_entry(self) -> None:
        download, names = self.downloaded_assets()
        trusted = {name: release._sha256(download / name) for name in names[1:]}
        with self.assertRaisesRegex(release.ReleaseError, f"no trusted digest for {names[0]}"):
            release.verify_downloaded_assets(self.manifest, self.tag, download, trusted)

    def test_verify_digests_rejects_an_unexpected_downloaded_file(self) -> None:
        download, _ = self.downloaded_assets()
        (download / "unexpected.txt").write_text("extra", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "unexpected: unexpected.txt"):
            release.verify_downloaded_assets(self.manifest, self.tag, download, self.trusted())

    def test_trusted_digest_loader_rejects_malformed_input(self) -> None:
        digest = "a" * 64
        cases = (
            ("array", [], "JSON object"),
            ("uppercase", {"thegn-a.tar.gz": "A" * 64}, "lowercase 64-hex"),
            ("short", {"thegn-a.tar.gz": "a" * 63}, "lowercase 64-hex"),
            ("slash", {"thegn/a": digest}, "invalid trusted digest asset name"),
            ("dotdot", {"..": digest}, "invalid trusted digest asset name"),
            ("empty", {}, "must not be empty"),
        )
        for label, value, message in cases:
            with self.subTest(case=label):
                path = self.write_digest_file(f"{label}.json", value)
                with self.assertRaisesRegex(release.ReleaseError, message):
                    release.load_trusted_digests([path])

        with self.subTest(case="malformed-json"):
            malformed = self.temp / "malformed.json"
            malformed.write_text("{not-json", encoding="utf-8")
            with self.assertRaisesRegex(release.ReleaseError, "cannot read trusted digests"):
                release.load_trusted_digests([malformed])

        with self.subTest(case="aggregate-sums"):
            # SHA256SUMS is a fixed-name release asset (not thegn-prefixed), so the
            # loader must accept it; without this the whole manifest step rejects
            # the package job's digest set.
            sums = self.write_digest_file("sums.json", {"SHA256SUMS": digest})
            self.assertEqual(release.load_trusted_digests([sums]), {"SHA256SUMS": digest})

        with self.subTest(case="duplicate"):
            first = self.write_digest_file("first.json", {"thegn-a.tar.gz": digest})
            second = self.write_digest_file("second.json", {"thegn-a.tar.gz": digest})
            with self.assertRaisesRegex(release.ReleaseError, "given twice"):
                release.load_trusted_digests([first, second])
            duplicate = self.temp / "duplicate.json"
            duplicate.write_text(
                json.dumps({"thegn-a.tar.gz": digest})[:-1]
                + f',"thegn-a.tar.gz":"{digest}"}}',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(release.ReleaseError, "given twice"):
                release.load_trusted_digests([duplicate])

        with self.subTest(case="oversized"):
            oversized = self.temp / "oversized.json"
            oversized.write_bytes(b" " * (release.MAX_TRUSTED_DIGESTS_BYTES + 1))
            with self.assertRaisesRegex(release.ReleaseError, "exceed"):
                release.load_trusted_digests([oversized])

        with self.subTest(case="symlink"):
            target = self.write_digest_file("symlink-target.json", {"thegn-a.tar.gz": digest})
            link = self.temp / "symlink.json"
            link.symlink_to(target)
            with self.assertRaisesRegex(release.ReleaseError, "not a regular file"):
                release.load_trusted_digests([link])

    def test_manifest_with_trusted_digests_rejects_a_replaced_package(self) -> None:
        trusted = self.trusted()
        package = next(name for name in self.expected if name.endswith(".deb"))
        (self.assets / package).write_bytes(b"substituted package")
        with self.assertRaisesRegex(release.ReleaseError, f"{package} does not match"):
            release.build_release_manifest(
                self.manifest, self.tag, self.commit, self.assets, self.record_path, trusted=trusted
            )

    def test_manifest_with_trusted_digests_requires_the_exact_set(self) -> None:
        trusted = self.trusted()
        trusted.pop(self.expected[0])
        with self.assertRaisesRegex(release.ReleaseError, "missing:"):
            release.build_release_manifest(
                self.manifest, self.tag, self.commit, self.assets, self.record_path, trusted=trusted
            )
        trusted = self.trusted()
        trusted["thegn-extra"] = "a" * 64
        with self.assertRaisesRegex(release.ReleaseError, "unexpected: thegn-extra"):
            release.build_release_manifest(
                self.manifest, self.tag, self.commit, self.assets, self.record_path, trusted=trusted
            )

    def test_manifest_without_trusted_digests_is_unchanged(self) -> None:
        result = self.build()
        self.assertEqual(self.expected, [asset["name"] for asset in result["assets"]])

    def test_verify_digests_cli_exits_nonzero_on_refusal(self) -> None:
        download, names = self.downloaded_assets()
        wrong = {name: release._sha256(download / name) for name in names}
        wrong[names[0]] = "0" * 64
        digests = self.write_digest_file("cli-digests.json", wrong)
        stderr = io.StringIO()
        with self.assertRaises(SystemExit) as raised:
            with contextlib.redirect_stderr(stderr):
                release.main(
                    [
                        "verify-digests",
                        "--tag",
                        self.tag,
                        "--assets-dir",
                        str(download),
                        "--trusted-digests",
                        str(digests),
                    ]
                )
        self.assertEqual(2, raised.exception.code)
        self.assertIn(names[0], stderr.getvalue())


class StagedPayloadTests(unittest.TestCase):
    setUp = ReleaseRendererTests.setUp
    make_asset = ReleaseRendererTests.make_asset
    write_tar_asset = ReleaseRendererTests.write_tar_asset

    target = "x86_64-unknown-linux-gnu"

    def verified_attestation(self, archive: Path) -> Path:
        archive_digest = release._sha256(archive)
        verification = self.temp / "attestation.json"
        verification.write_text(
            json.dumps([{
                "verificationResult": {
                    "signature": {
                        "certificate": {
                            "sourceRepositoryURI": "https://github.com/blakeashleyjr/thegn",
                            "buildSignerURI": "https://github.com/blakeashleyjr/thegn/.github/workflows/release.yml@refs/tags/" + self.tag,
                            "sourceRepositoryDigest": "a" * 40,
                            "runnerEnvironment": "github-hosted",
                            "runInvocationURI": "https://github.com/blakeashleyjr/thegn/actions/runs/12345/attempts/1",
                        }
                    },
                    "statement": {"subject": [{"digest": {"sha256": archive_digest}}]},
                }
            }]),
            encoding="utf-8",
        )
        return verification

    def archive_and_trusted(self) -> tuple[Path, str, dict[str, str]]:
        archive, _ = self.make_asset(self.target)
        archive_name, _ = release._asset_names(self.manifest, self.tag, self.target)
        return archive, archive_name, {archive_name: release._sha256(archive)}

    def stage(self, trusted: dict[str, str] | None = None) -> tuple[Path, dict[str, str]]:
        archive, archive_name, original_trusted = self.archive_and_trusted()
        parent = self.temp / "package"
        parent.mkdir(exist_ok=True)
        output = parent / "stage"
        staged = release.stage_archive(
            self.manifest,
            self.tag,
            self.assets,
            self.target,
            output,
            original_trusted if trusted is None else trusted,
        )
        return output, staged

    def test_stage_writes_only_root_files_with_digests(self) -> None:
        archive, _, trusted = self.archive_and_trusted()
        parent = self.temp / "package"
        parent.mkdir()
        output = parent / "stage"
        staged = release.stage_archive(
            self.manifest, self.tag, self.assets, self.target, output, trusted
        )
        names = list(self.manifest["archive"]["root_files"])
        self.assertEqual(set(names), {path.name for path in output.iterdir()})
        with tarfile.open(archive, "r:gz") as source:
            contents = {member.name: source.extractfile(member).read() for member in source}
        for name in names:
            self.assertEqual(contents[name], (output / name).read_bytes())
            self.assertEqual(hashlib.sha256(contents[name]).hexdigest(), staged[name])
            expected_mode = 0o755 if name in ("thegn", "thegn-musl") else 0o644
            self.assertEqual(expected_mode, stat.S_IMODE((output / name).stat().st_mode))
        self.assertEqual([], list(parent.glob(".stage-*")))

    def test_stage_cleans_temp_dir_when_handoff_fails(self) -> None:
        _, _, trusted = self.archive_and_trusted()
        parent = self.temp / "package"
        parent.mkdir()
        output = parent / "stage"
        with mock.patch.object(release.os, "rename", side_effect=OSError("boom")):
            with self.assertRaisesRegex(release.ReleaseError, "cannot stage release archive"):
                release.stage_archive(
                    self.manifest, self.tag, self.assets, self.target, output, trusted
                )
        self.assertFalse(output.exists())
        self.assertEqual([], list(parent.glob(".stage-*")))

    def test_stage_refuses_existing_output_dir(self) -> None:
        _, _, trusted = self.archive_and_trusted()
        parent = self.temp / "package"
        parent.mkdir()
        for kind in ("directory", "dangling-symlink"):
            with self.subTest(kind=kind):
                output = parent / kind
                if kind == "directory":
                    output.mkdir()
                else:
                    output.symlink_to(parent / "missing")
                before = sorted(path.name for path in parent.iterdir())
                with self.assertRaisesRegex(release.ReleaseError, "already exists"):
                    release.stage_archive(
                        self.manifest, self.tag, self.assets, self.target, output, trusted
                    )
                self.assertEqual(before, sorted(path.name for path in parent.iterdir()))

    def test_stage_refuses_archive_not_matching_trusted_digest(self) -> None:
        archive, archive_name, trusted = self.archive_and_trusted()
        archive.write_bytes(archive.read_bytes() + b"changed")
        checksum_name = release._asset_names(self.manifest, self.tag, self.target)[1]
        (self.assets / checksum_name).write_text(
            f"{release._sha256(archive)}  {archive_name}\n", encoding="utf-8"
        )
        parent = self.temp / "package"
        parent.mkdir()
        output = parent / "stage"
        with self.assertRaisesRegex(release.ReleaseError, archive_name):
            release.stage_archive(
                self.manifest, self.tag, self.assets, self.target, output, trusted
            )
        self.assertFalse(output.exists())
        self.assertEqual([], list(parent.glob(".stage-*")))

    def test_stage_refuses_invalid_layout_without_residue(self) -> None:
        archive, archive_name, _ = self.archive_and_trusted()
        target_config = self.manifest["targets"][self.target]
        required = list(self.manifest["archive"]["root_files"])
        required[0] = target_config.get("binary", self.manifest["project"]["binary"])
        with tarfile.open(archive, "w:gz") as output:
            for name in required:
                content = f"fixture:{name}\n".encode()
                info = tarfile.TarInfo(name)
                info.size = len(content)
                info.mode = 0o755 if name in ("thegn", "thegn-musl") else 0o644
                output.addfile(info, io.BytesIO(content))
            content = b"extra"
            info = tarfile.TarInfo("extra")
            info.size = len(content)
            info.mode = 0o644
            output.addfile(info, io.BytesIO(content))
        trusted = {archive_name: release._sha256(archive)}
        parent = self.temp / "package"
        parent.mkdir()
        output = parent / "stage"
        with self.assertRaisesRegex(release.ReleaseError, "unexpected"):
            release.stage_archive(
                self.manifest, self.tag, self.assets, self.target, output, trusted
            )
        self.assertFalse(output.exists())
        self.assertEqual([], list(parent.glob(".stage-*")))

    def test_stage_never_uses_tar_extraction(self) -> None:
        _, _, trusted = self.archive_and_trusted()
        parent = self.temp / "package"
        parent.mkdir()
        with (
            mock.patch.object(tarfile.TarFile, "extract", side_effect=AssertionError),
            mock.patch.object(tarfile.TarFile, "extractall", side_effect=AssertionError),
        ):
            release.stage_archive(
                self.manifest, self.tag, self.assets, self.target, parent / "stage", trusted
            )

    def test_stage_refuses_a_non_unix_target(self) -> None:
        parent = self.temp / "package"
        parent.mkdir()
        with self.assertRaisesRegex(release.ReleaseError, "supports unix targets only"):
            release.stage_archive(
                self.manifest,
                self.tag,
                self.assets,
                "x86_64-pc-windows-msvc",
                parent / "stage",
                {},
            )

    def test_stage_verified_binary_emits_attested_release_metadata(self) -> None:
        archive, _, _ = self.archive_and_trusted()
        verification = self.verified_attestation(archive)
        parent = self.temp / "verified"
        parent.mkdir()
        output = parent / "stage"
        metadata_path = parent / "release-metadata.json"
        metadata = release.stage_verified_binary(
            self.manifest,
            self.tag,
            self.assets,
            self.target,
            output,
            metadata_path,
            verification,
            repository="blakeashleyjr/thegn",
            server_url="https://github.com",
            source_digest="a" * 40,
            run_id="12345",
        )
        self.assertEqual(release._sha256(output / "thegn"), metadata["binary_sha256"])
        self.assertEqual("release", metadata["context"])
        self.assertEqual(1, metadata["schema_version"])
        self.assertEqual(metadata, json.loads(metadata_path.read_text(encoding="utf-8")))

    def test_stage_verified_binary_refuses_missing_attestation_before_staging(self) -> None:
        self.archive_and_trusted()
        parent = self.temp / "verified"
        parent.mkdir()
        with self.assertRaisesRegex(release.ReleaseError, "cannot inspect attestation"):
            release.stage_verified_binary(
                self.manifest,
                self.tag,
                self.assets,
                self.target,
                parent / "stage",
                parent / "release-metadata.json",
                parent / "missing-attestation.json",
                repository="blakeashleyjr/thegn",
                server_url="https://github.com",
                source_digest="a" * 40,
                run_id="12345",
            )
        self.assertEqual([], list(parent.iterdir()))

    def test_stage_verified_binary_refuses_tampered_archive(self) -> None:
        archive, _, _ = self.archive_and_trusted()
        verification = self.verified_attestation(archive)
        archive.write_bytes(archive.read_bytes() + b"tampered")
        parent = self.temp / "verified"
        parent.mkdir()
        with self.assertRaisesRegex(release.ReleaseError, "attestation subject digest"):
            release.stage_verified_binary(
                self.manifest,
                self.tag,
                self.assets,
                self.target,
                parent / "stage",
                parent / "release-metadata.json",
                verification,
                repository="blakeashleyjr/thegn",
                server_url="https://github.com",
                source_digest="a" * 40,
                run_id="12345",
            )
        self.assertEqual([], list(parent.iterdir()))

    def make_payload(self) -> Path:
        payload = self.temp / "payload"
        binary = payload / "usr/bin/thegn"
        binary.parent.mkdir(parents=True)
        binary.write_bytes((self.temp / "package/stage/thegn").read_bytes())
        (binary.parent / "thegn-musl").write_bytes(
            (self.temp / "package/stage/thegn-musl").read_bytes()
        )
        (binary.parent / "tg").symlink_to("/usr/bin/thegn")
        licenses = payload / "usr/share/licenses/thegn"
        licenses.mkdir(parents=True)
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            (licenses / name).write_bytes((self.temp / "package/stage" / name).read_bytes())
        return payload

    def staged_payload(self) -> tuple[Path, dict[str, str]]:
        return self.stage()

    def test_payload_accepts_matching_tree(self) -> None:
        _, digests = self.staged_payload()
        payload = self.make_payload()
        release.verify_package_payload(digests, payload, "deb")

    def test_payload_rejects_replaced_binary(self) -> None:
        _, digests = self.staged_payload()
        payload = self.make_payload()
        (payload / "usr/bin/thegn").write_bytes(b"replaced")
        with self.assertRaisesRegex(release.ReleaseError, "deb payload bytes differ at usr/bin/thegn"):
            release.verify_package_payload(digests, payload, "deb")

    def test_payload_rejects_symlinked_binary(self) -> None:
        _, digests = self.staged_payload()
        payload = self.make_payload()
        binary = payload / "usr/bin/thegn"
        binary.unlink()
        binary.symlink_to("/bin/sh")
        with self.assertRaisesRegex(release.ReleaseError, "invalid entry usr/bin/thegn"):
            release.verify_package_payload(digests, payload, "deb")

    def test_payload_rejects_extra_file(self) -> None:
        _, digests = self.staged_payload()
        payload = self.make_payload()
        extra = payload / "usr/share/doc/thegn/x"
        extra.parent.mkdir(parents=True)
        extra.write_text("extra", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "unexpected entry usr/share/doc/thegn/x"):
            release.verify_package_payload(digests, payload, "deb")

    def test_payload_rejects_wrong_alias_target(self) -> None:
        _, digests = self.staged_payload()
        payload = self.make_payload()
        alias = payload / "usr/bin/tg"
        alias.unlink()
        alias.symlink_to("/bin/sh")
        with self.assertRaisesRegex(release.ReleaseError, "invalid entry usr/bin/tg"):
            release.verify_package_payload(digests, payload, "rpm")

    def test_payload_rejects_missing_license(self) -> None:
        _, digests = self.staged_payload()
        payload = self.make_payload()
        (payload / "usr/share/licenses/thegn/LICENSE-MIT").unlink()
        with self.assertRaisesRegex(release.ReleaseError, "missing entry"):
            release.verify_package_payload(digests, payload, "rpm")

    def test_staged_digest_loader_rejects_malformed_input(self) -> None:
        names = ("thegn", "thegn-musl", "LICENSE-MIT", "LICENSE-APACHE", "README.md")
        valid = {name: "a" * 64 for name in names}
        cases = (
            ("array", [], "JSON object"),
            ("missing", {name: digest for name, digest in valid.items() if name != "thegn"}, "exactly"),
            ("extra", {**valid, "extra": "a" * 64}, "exactly"),
            ("uppercase", {**valid, "thegn": "A" * 64}, "lowercase 64-hex"),
        )
        for label, value, message in cases:
            with self.subTest(case=label):
                path = self.temp / f"{label}.json"
                path.write_text(json.dumps(value), encoding="utf-8")
                with self.assertRaisesRegex(release.ReleaseError, message):
                    release.load_staged_digests(path)
        target = self.temp / "staged-target.json"
        target.write_text(json.dumps(valid), encoding="utf-8")
        link = self.temp / "staged-link.json"
        link.symlink_to(target)
        with self.assertRaisesRegex(release.ReleaseError, "not a regular file"):
            release.load_staged_digests(link)

    def test_stage_and_verify_payload_cli_exit_nonzero_on_refusal(self) -> None:
        archive, archive_name, trusted = self.archive_and_trusted()
        wrong = dict(trusted)
        wrong[archive_name] = "0" * 64
        digests = self.temp / "trusted.json"
        digests.write_text(json.dumps(wrong), encoding="utf-8")
        parent = self.temp / "package"
        parent.mkdir()
        stderr = io.StringIO()
        with self.assertRaises(SystemExit) as raised:
            with contextlib.redirect_stderr(stderr):
                release.main(
                    [
                        "stage", "--tag", self.tag, "--assets-dir", str(self.assets),
                        "--target", self.target, "--trusted-digests", str(digests),
                        "--output-dir", str(parent / "stage"), "--digests-out", str(self.temp / "digests.json"),
                    ]
                )
        self.assertEqual(2, raised.exception.code)
        self.assertIn(archive_name, stderr.getvalue())
        self.assertFalse((parent / "stage").exists())
        self.assertFalse((self.temp / "digests.json").exists())

        _, staged = self.stage()
        payload = self.make_payload()
        (payload / "usr/bin/thegn").write_bytes(b"tampered")
        staged_path = self.temp / "staged.json"
        staged_path.write_text(json.dumps(staged), encoding="utf-8")
        stderr = io.StringIO()
        with self.assertRaises(SystemExit) as raised:
            with contextlib.redirect_stderr(stderr):
                release.main(
                    [
                        "verify-payload", "--tag", self.tag, "--staged-digests", str(staged_path),
                        "--payload-root", str(payload), "--label", "deb",
                    ]
                )
        self.assertEqual(2, raised.exception.code)
        self.assertIn("deb payload bytes differ at usr/bin/thegn", stderr.getvalue())


class ReleaseAssetManifestTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.temp = Path(self.temporary.name)
        self.tag = f"v{release.workspace_version()}"
        self.asset = "thegn_0.1.0-amd64.deb"
        self.content = b"package bytes"
        self.digest = hashlib.sha256(self.content).hexdigest()

    def write_manifest(self, assets: list[dict[str, object]], **overrides: object) -> Path:
        value: dict[str, object] = {
            "schema_version": 1,
            "tag": self.tag,
            "commit": "fixture-commit",
            "tag_object": "fixture-tag-object",
            "workflow_sha": "fixture-workflow-sha",
            "run_id": "fixture-run-id",
            "assets": assets,
        }
        value.update(overrides)
        path = self.temp / "manifest.json"
        path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        return path

    def valid_asset(self, **overrides: object) -> dict[str, object]:
        value: dict[str, object] = {"name": self.asset, "sha256": self.digest, "size": len(self.content)}
        value.update(overrides)
        return value

    def test_load_release_manifest_accepts_the_producer_shape(self) -> None:
        path = self.write_manifest([self.valid_asset()])
        self.assertEqual({self.asset: (self.digest, len(self.content))}, release.load_release_manifest(path, self.tag))
        output = self.temp / "round-trip.json"
        value = {
            "schema_version": 1,
            "tag": self.tag,
            "commit": "fixture-commit",
            "tag_object": "fixture-tag-object",
            "workflow_sha": "fixture-workflow-sha",
            "run_id": "fixture-run-id",
            "assets": [self.valid_asset()],
        }
        release.write_release_manifest(output, self.temp / "assets", value)
        self.assertEqual({self.asset: (self.digest, len(self.content))}, release.load_release_manifest(output, self.tag))

    def test_load_release_manifest_rejects_wrong_tag(self) -> None:
        path = self.write_manifest([self.valid_asset()], tag="v0.0.0")
        with self.assertRaisesRegex(release.ReleaseError, "does not match requested tag"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_duplicate_asset_name(self) -> None:
        path = self.write_manifest([self.valid_asset(), self.valid_asset()])
        with self.assertRaisesRegex(release.ReleaseError, "duplicate asset name"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_duplicate_json_key(self) -> None:
        path = self.write_manifest([self.valid_asset()])
        content = path.read_text(encoding="utf-8")
        tag_pair = f'  "tag": "{self.tag}",\n'
        self.assertIn(tag_pair, content)
        path.write_text(content.replace(tag_pair, tag_pair + tag_pair, 1), encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "duplicate JSON key"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_converts_json_recursion_error_to_release_error(self) -> None:
        path = self.write_manifest([self.valid_asset()])
        with mock.patch.object(release.json, "loads", side_effect=RecursionError("maximum recursion depth exceeded")):
            with self.assertRaisesRegex(release.ReleaseError, "cannot read release manifest"):
                release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_uppercase_or_short_sha256(self) -> None:
        for digest in ("A" * 64, "a" * 63):
            with self.subTest(digest=digest):
                path = self.write_manifest([self.valid_asset(sha256=digest)])
                with self.assertRaisesRegex(release.ReleaseError, "sha256"):
                    release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_bool_or_negative_size(self) -> None:
        for size in (True, -1):
            with self.subTest(size=size):
                path = self.write_manifest([self.valid_asset(size=size)])
                with self.assertRaisesRegex(release.ReleaseError, "size"):
                    release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_extra_top_level_key(self) -> None:
        path = self.write_manifest([self.valid_asset()], extra="field")
        with self.assertRaisesRegex(release.ReleaseError, "exactly the producer fields"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_extra_asset_key(self) -> None:
        path = self.write_manifest([self.valid_asset(extra="field")])
        with self.assertRaisesRegex(release.ReleaseError, "exactly name, sha256, and size"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_schema_version_2(self) -> None:
        path = self.write_manifest([self.valid_asset()], schema_version=2)
        with self.assertRaisesRegex(release.ReleaseError, "schema_version"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_a_symlinked_manifest(self) -> None:
        target = self.write_manifest([self.valid_asset()])
        linked = self.temp / "linked.json"
        linked.symlink_to(target)
        with self.assertRaisesRegex(release.ReleaseError, "regular file"):
            release.load_release_manifest(linked, self.tag)

    def test_load_release_manifest_rejects_an_oversized_manifest(self) -> None:
        path = self.temp / "large.json"
        path.write_bytes(b" " * (release.MAX_TRUSTED_DIGESTS_BYTES + 1))
        with self.assertRaisesRegex(release.ReleaseError, "exceed"):
            release.load_release_manifest(path, self.tag)

    def test_load_release_manifest_rejects_empty_assets(self) -> None:
        path = self.write_manifest([])
        with self.assertRaisesRegex(release.ReleaseError, "non-empty"):
            release.load_release_manifest(path, self.tag)

    def test_verify_release_asset_files_accepts_matching_bytes(self) -> None:
        path = self.temp / self.asset
        path.write_bytes(self.content)
        self.assertEqual({self.asset: self.digest}, release.verify_release_asset_files({self.asset: (self.digest, len(self.content))}, [path]))

    def test_verify_release_asset_files_exact_requires_every_manifest_entry(self) -> None:
        path = self.temp / self.asset
        path.write_bytes(self.content)
        entries = {
            self.asset: (self.digest, len(self.content)),
            "thegn-extra.txt": (hashlib.sha256(b"x").hexdigest(), 1),
        }
        with self.assertRaisesRegex(release.ReleaseError, "do not exactly match"):
            release.verify_release_asset_files(entries, [path], exact=True)
        extra = self.temp / "thegn-extra.txt"
        extra.write_bytes(b"x")
        self.assertEqual(
            {self.asset: self.digest, extra.name: hashlib.sha256(b"x").hexdigest()},
            release.verify_release_asset_files(entries, [path, extra], exact=True),
        )

    def test_verify_release_asset_files_rejects_digest_mismatch(self) -> None:
        path = self.temp / self.asset
        path.write_bytes(self.content)
        with self.assertRaisesRegex(release.ReleaseError, "does not match"):
            release.verify_release_asset_files({self.asset: ("0" * 64, len(self.content))}, [path])

    def test_verify_release_asset_files_rejects_size_mismatch(self) -> None:
        path = self.temp / self.asset
        path.write_bytes(self.content)
        with self.assertRaisesRegex(release.ReleaseError, "size does not match"):
            release.verify_release_asset_files({self.asset: (self.digest, len(self.content) + 1)}, [path])

    def test_verify_release_asset_files_rejects_unknown_name(self) -> None:
        path = self.temp / self.asset
        path.write_bytes(self.content)
        with self.assertRaisesRegex(release.ReleaseError, "not in the release manifest"):
            release.verify_release_asset_files({}, [path])

    def test_verify_release_asset_files_rejects_a_symlinked_asset(self) -> None:
        target = self.temp / "target"
        target.write_bytes(self.content)
        linked = self.temp / self.asset
        linked.symlink_to(target)
        with self.assertRaisesRegex(release.ReleaseError, "not a regular file"):
            release.verify_release_asset_files({self.asset: (self.digest, len(self.content))}, [linked])

    def test_verify_release_asset_files_rejects_a_name_given_twice(self) -> None:
        path = self.temp / self.asset
        path.write_bytes(self.content)
        with self.assertRaisesRegex(release.ReleaseError, "more than once"):
            release.verify_release_asset_files({self.asset: (self.digest, len(self.content))}, [path, path])

    def test_verify_assets_cli_reports_each_match_and_exits_2_on_mismatch(self) -> None:
        manifest = self.write_manifest([self.valid_asset()])
        asset = self.temp / self.asset
        asset.write_bytes(self.content)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            release.main(["verify-assets", "--tag", self.tag, "--release-manifest", str(manifest), "--asset", str(asset)])
        self.assertIn(f"{self.asset}: matches the release manifest", stdout.getvalue())
        asset.write_bytes(b"package byteX")
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as raised:
            release.main(["verify-assets", "--tag", self.tag, "--release-manifest", str(manifest), "--asset", str(asset)])
        self.assertEqual(2, raised.exception.code)
        self.assertIn("does not match the release manifest", stderr.getvalue())

    def test_verify_assets_cli_does_not_require_the_workspace_version(self) -> None:
        tag = "v0.0.1-fixture"
        manifest = self.write_manifest([self.valid_asset()], tag=tag)
        asset = self.temp / self.asset
        asset.write_bytes(self.content)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            release.main(["verify-assets", "--tag", tag, "--release-manifest", str(manifest), "--asset", str(asset)])
        self.assertIn(f"{self.asset}: matches the release manifest", stdout.getvalue())

    def test_verify_assets_cli_rejects_an_invalid_tag_syntax(self) -> None:
        manifest = self.write_manifest([self.valid_asset()])
        asset = self.temp / self.asset
        asset.write_bytes(self.content)
        for tag in ("1.2.3", "v1.2.3;rm"):
            with self.subTest(tag=tag):
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as raised:
                    release.main(
                        ["verify-assets", "--tag", tag, "--release-manifest", str(manifest), "--asset", str(asset)]
                    )
                self.assertEqual(2, raised.exception.code)
                self.assertIn("invalid release tag", stderr.getvalue())


class ArchiveLimitBoundaryTests(unittest.TestCase):
    REQUIRED = ["thegn", "thegn-musl", "LICENSE-MIT", "LICENSE-APACHE", "README.md"]

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.temp = Path(self.temporary.name)

    def write_tar(self, entries, *, fmt=tarfile.GNU_FORMAT) -> Path:
        path = self.temp / "archive.tar.gz"
        with tarfile.open(path, "w:gz", format=fmt) as archive:
            for name, content, mode in entries:
                info = tarfile.TarInfo(name)
                info.mode = mode
                if name.endswith("/"):
                    info.type = tarfile.DIRTYPE
                    archive.addfile(info)
                else:
                    info.size = len(content)
                    archive.addfile(info, io.BytesIO(content))
        return path

    def write_zip(self, entries, *, deflate=False) -> Path:
        path = self.temp / "archive.zip"
        compression = zipfile.ZIP_DEFLATED if deflate else zipfile.ZIP_STORED
        with zipfile.ZipFile(path, "w", compression=compression) as archive:
            for name, content, mode in entries:
                info = zipfile.ZipInfo(name)
                if name.endswith("/"):
                    info.external_attr = (stat.S_IFDIR | 0o755) << 16
                    archive.writestr(info, b"")
                else:
                    info.external_attr = (stat.S_IFREG | mode) << 16
                    info.compress_type = compression
                    archive.writestr(info, content)
        return path

    def root_entries(self, content=lambda name: f"fixture:{name}\n".encode()) -> list[tuple[str, bytes, int]]:
        return [
            (name, content(name), 0o755 if name in ("thegn", "thegn-musl") else 0o644)
            for name in self.REQUIRED
        ]

    def validate(self, path: Path, platform: str) -> None:
        release._validate_archive_layout(path, platform, self.REQUIRED)

    def test_pax_header_policy_matrix(self) -> None:
        cases = (
            ("vendor", {"SCHILY.dev": "1"}, "unsupported PAX header"),
            ("xattr", {"SCHILY.xattr.user.fixture": "1"}, "unsupported PAX header"),
            ("sparse", {"GNU.sparse.major": "1"}, "is a sparse file"),
            (
                "posix",
                {"path": "README.md", "uid": "0", "gid": "0", "comment": "fixture"},
                None,
            ),
        )
        for name, headers, error in cases:
            with self.subTest(name=name):
                path = self.temp / f"{name}.tar.gz"
                with tarfile.open(path, "w:gz", format=tarfile.PAX_FORMAT) as archive:
                    for member_name, content, mode in self.root_entries():
                        info = tarfile.TarInfo(member_name)
                        info.mode = mode
                        info.size = len(content)
                        if member_name == "README.md":
                            info.pax_headers = headers
                        archive.addfile(info, io.BytesIO(content))
                if error is None:
                    self.assertIsNone(self.validate(path, "unix"))
                else:
                    with self.assertRaisesRegex(release.ReleaseError, error):
                        self.validate(path, "unix")

    def test_require_draft_cli_refuses_published_releases_with_exit_2(self) -> None:
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(0, release.main(["require-draft", "--is-draft", "true"]))
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as raised:
            release.main(["require-draft", "--is-draft", "false"])
        self.assertEqual(2, raised.exception.code)
        self.assertIn(release.DRAFT_RELEASE_ERROR, stderr.getvalue())

    def test_sparse_tar_member_is_refused(self) -> None:
        sparse_path = self.temp / "sparse.tar.gz"
        sparse_entries = self.root_entries()
        sparse_entries[-1] = ("README.md", b"sparse", 0o644)
        with tarfile.open(sparse_path, "w:gz", format=tarfile.GNU_FORMAT) as archive:
            for name, content, mode in sparse_entries:
                info = tarfile.TarInfo(name)
                info.mode = mode
                info.size = len(content)
                if name == "README.md":
                    info.type = tarfile.GNUTYPE_SPARSE
                archive.addfile(info, io.BytesIO(content))
        with self.assertRaisesRegex(release.ReleaseError, "is a sparse file"):
            self.validate(sparse_path, "unix")

        pax_path = self.temp / "sparse-pax.tar.gz"
        pax_entries = self.root_entries()
        with tarfile.open(pax_path, "w:gz", format=tarfile.PAX_FORMAT) as archive:
            for name, content, mode in pax_entries:
                info = tarfile.TarInfo(name)
                info.mode = mode
                info.size = len(content)
                if name in ("thegn", "thegn-musl"):
                    info.pax_headers = {"GNU.sparse.major": "1"}
                archive.addfile(info, io.BytesIO(content))
        with self.assertRaisesRegex(release.ReleaseError, "is a sparse file"):
            self.validate(pax_path, "unix")

    def test_truncated_archive_is_a_typed_release_error(self) -> None:
        entries = self.root_entries(lambda name: os.urandom(200_000))
        tar_path = self.write_tar(entries)
        tar_bytes = tar_path.read_bytes()
        tar_path.write_bytes(tar_bytes[: len(tar_bytes) // 2])
        with self.assertRaisesRegex(release.ReleaseError, "cannot inspect release archive"):
            self.validate(tar_path, "unix")

        # positive control: also passes at 13958491c0 (BadZipFile was already caught).
        zip_path = self.write_zip(entries)
        zip_bytes = zip_path.read_bytes()
        zip_path.write_bytes(zip_bytes[: len(zip_bytes) // 2])
        with self.assertRaisesRegex(release.ReleaseError, "cannot inspect release archive"):
            self.validate(zip_path, "windows")

    def test_member_count_limit_boundary(self) -> None:
        entries = self.root_entries() + [("./", b"", 0o755), ("./", b"", 0o755)]
        # positive control: the over-limit assertion also passes at 13958491c0.
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                path = writer(entries)
                with mock.patch.object(release, "MAX_MEMBERS", 7):
                    self.assertIsNone(self.validate(path, platform))
                with mock.patch.object(release, "MAX_MEMBERS", 6):
                    with self.assertRaisesRegex(release.ReleaseError, "exceeds 6 members"):
                        self.validate(path, platform)

    def test_path_length_limit_boundary(self) -> None:
        entries = self.root_entries()
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                path = writer(entries)
                with mock.patch.object(release, "MAX_PATH_CHARS", 14):
                    self.assertIsNone(self.validate(path, platform))
                with mock.patch.object(release, "MAX_PATH_CHARS", 13):
                    with self.assertRaisesRegex(release.ReleaseError, "overlong path"):
                        self.validate(path, platform)

    def test_member_size_limit_boundary(self) -> None:
        entries = self.root_entries(lambda name: b"x" * (1000 if name == "README.md" else 5))
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                path = writer(entries)
                with mock.patch.object(release, "MAX_MEMBER_BYTES", 1000):
                    self.assertIsNone(self.validate(path, platform))
                with mock.patch.object(release, "MAX_MEMBER_BYTES", 999):
                    with self.assertRaisesRegex(release.ReleaseError, "member exceeds 999 bytes"):
                        self.validate(path, platform)

    def test_expanded_size_limit_boundary(self) -> None:
        entries = self.root_entries()
        expanded = sum(len(content) for _, content, _ in entries)
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                path = writer(entries)
                with mock.patch.object(release, "MAX_EXPANDED_BYTES", expanded):
                    self.assertIsNone(self.validate(path, platform))
                with mock.patch.object(release, "MAX_EXPANDED_BYTES", expanded - 1):
                    with self.assertRaisesRegex(
                        release.ReleaseError, f"exceeds {expanded - 1} expanded bytes"
                    ):
                        self.validate(path, platform)

    def test_compression_ratio_limit_boundary(self) -> None:
        entries = self.root_entries(
            lambda name: b"\0" * 200_000 if name == "README.md" else f"fixture:{name}\n".encode()
        )
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                path = writer(entries, **({"deflate": True} if platform == "windows" else {}))
                compressed = path.stat().st_size
                expanded = sum(len(content) for _, content, _ in entries)
                ok = -(-expanded // compressed)
                self.assertGreaterEqual(ok, 2, f"expanded={expanded}, compressed={compressed}")
                with mock.patch.object(release, "MAX_COMPRESSION_RATIO", ok):
                    self.assertIsNone(self.validate(path, platform))
                with mock.patch.object(release, "MAX_COMPRESSION_RATIO", ok - 1):
                    with self.assertRaisesRegex(release.ReleaseError, "exceeds compression ratio"):
                        self.validate(path, platform)

    def test_archive_byte_limit_boundary(self) -> None:
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                path = writer(self.root_entries())
                size = path.stat().st_size
                expected = hashlib.sha256(path.read_bytes()).hexdigest()
                with mock.patch.object(release, "MAX_ARCHIVE_BYTES", size):
                    self.assertEqual(expected, release._sha256(path))
                    with path.open("rb") as handle:
                        self.assertEqual(expected, release._hash_open_file(handle, path))
                with mock.patch.object(release, "MAX_ARCHIVE_BYTES", size - 1):
                    with self.assertRaisesRegex(release.ReleaseError, f"exceeds {size - 1} bytes"):
                        release._sha256(path)
                    with path.open("rb") as handle:
                        with self.assertRaisesRegex(
                            release.ReleaseError, f"exceeds {size - 1} bytes"
                        ):
                            release._hash_open_file(handle, path)

    def test_nested_path_is_refused_by_the_root_only_schema(self) -> None:
        entries = self.root_entries() + [("sub/thegn", b"nested", 0o755)]
        # positive control: the depth-1 schema also rejects this at 13958491c0.
        for platform, writer in (("unix", self.write_tar), ("windows", self.write_zip)):
            with self.subTest(platform=platform):
                with self.assertRaisesRegex(release.ReleaseError, "unexpected member"):
                    self.validate(writer(entries), platform)


class AttestationVerificationTests(unittest.TestCase):
    SERVER = "https://github.com"
    REPO = "o/r"
    SHA = "e45b37fb590f7aac8d3580ab22be6cd2b450c43f"
    RUN = "12345"
    DIGEST = hashlib.sha256(b"archive").hexdigest()

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.temp = Path(self.temporary.name)

    def entry(self, **overrides):
        certificate = {
            "sourceRepositoryURI": f"{self.SERVER}/{self.REPO}",
            "buildSignerURI": (
                f"{self.SERVER}/{self.REPO}/.github/workflows/release.yml@refs/tags/v1.2.3"
            ),
            "sourceRepositoryDigest": self.SHA,
            "runnerEnvironment": "github-hosted",
            "runInvocationURI": (
                f"{self.SERVER}/{self.REPO}/actions/runs/{self.RUN}/attempts/1"
            ),
        }
        subject = [{
            "name": "thegn-v1.2.3-x.tar.gz",
            "digest": {"sha256": self.DIGEST},
        }]
        for key, value in overrides.items():
            if key == "subject":
                subject = value
            elif value is None:
                del certificate[key]
            else:
                certificate[key] = value
        return {
            "verificationResult": {
                "signature": {"certificate": certificate},
                "statement": {"subject": subject},
            }
        }

    def check(self, verification):
        return release.check_attestation_verification(
            verification,
            archive_sha256=self.DIGEST,
            repository=self.REPO,
            server_url=self.SERVER,
            source_digest=self.SHA,
            run_id=self.RUN,
        )

    def publication_fixture(self):
        manifest_path = self.temp / "thegn-v1.2.3-manifest.json"
        manifest_path.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "tag": "v1.2.3",
                    "commit": self.SHA,
                    "tag_object": "a" * 40,
                    "workflow_sha": self.SHA,
                    "run_id": self.RUN,
                    "assets": [
                        {
                            "name": "thegn-v1.2.3-x.tar.gz",
                            "sha256": "b" * 64,
                            "size": 10,
                        },
                        {
                            "name": "thegn-v1.2.3-homebrew.rb",
                            "sha256": "e" * 64,
                            "size": 10,
                        },
                        {
                            "name": "thegn-v1.2.3-PKGBUILD",
                            "sha256": "f" * 64,
                            "size": 10,
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        manifest_digest = hashlib.sha256(manifest_path.read_bytes()).hexdigest()
        verification = [
            self.entry(
                subject=[
                    {
                        "name": manifest_path.name,
                        "digest": {"sha256": manifest_digest},
                    }
                ]
            )
        ]
        workflow_run = {
            "id": int(self.RUN),
            "run_attempt": 1,
            "status": "completed",
            "conclusion": "success",
            "path": ".github/workflows/release.yml",
            "head_repository": {"full_name": self.REPO},
            "head_sha": self.SHA,
        }
        return manifest_path, verification, workflow_run

    def check_publication(self, manifest_path, verification, initial_workflow_run, **overrides):
        values = {
            "manifest_path": manifest_path,
            "verification": verification,
            "workflow_run": initial_workflow_run,
            "tag": "v1.2.3",
            "tag_object": "a" * 40,
            "commit": self.SHA,
            "repository": self.REPO,
            "server_url": self.SERVER,
        }
        values.update(overrides)
        return release.check_publication_identity(**values)

    def test_publication_identity_binds_manifest_attestation_to_current_tag_and_run(self) -> None:
        manifest, verification, workflow_run = self.publication_fixture()
        self.assertEqual(
            self.RUN,
            self.check_publication(manifest, verification, workflow_run),
        )

    def test_publication_identity_refuses_moved_tag_or_wrong_run(self) -> None:
        manifest, verification, workflow_run = self.publication_fixture()
        cases = (
            ({"tag_object": "c" * 40}, "tag identity"),
            ({"commit": "d" * 40}, "tag identity"),
            ({"workflow_run": {**workflow_run, "id": 54321}}, "run id"),
            ({"workflow_run": {**workflow_run, "run_attempt": 2}}, "not bound to this workflow run"),
            ({"workflow_run": {**workflow_run, "conclusion": "failure"}}, "successful release"),
            ({"workflow_run": {**workflow_run, "head_repository": {"full_name": "fork/r"}}}, "wrong repository"),
            ({"workflow_run": {**workflow_run, "head_sha": "e" * 40}}, "wrong source commit"),
        )
        for overrides, message in cases:
            with self.subTest(overrides=overrides), self.assertRaisesRegex(
                release.ReleaseError, message
            ):
                self.check_publication(manifest, verification, workflow_run, **overrides)

    def test_publication_receipt_binds_external_oids_to_release_and_publication_runs(self) -> None:
        manifest, verification, workflow_run = self.publication_fixture()
        receipt = release.build_publication_receipt(
            manifest_path=manifest,
            verification=verification,
            workflow_run=workflow_run,
            tag="v1.2.3",
            tag_object="a" * 40,
            commit=self.SHA,
            target="homebrew",
            target_repository="owner/homebrew-thegn",
            branch="main",
            outcome="committed",
            old_oid="c" * 40,
            new_oid="d" * 40,
            observed_oid="d" * 40,
            published_blobs={"Formula/thegn.rb": "e" * 64},
            aur_metadata_digests=None,
            aur_metadata_artifact_id=None,
            aur_metadata_producer_attempt=None,
            aur_metadata_producer_source_sha=None,
            repository=self.REPO,
            server_url=self.SERVER,
            publication_run_id="67890",
            publication_run_attempt=2,
            publication_source_sha=self.SHA,
            aur_metadata_sidecar_sha256=None,
        )
        self.assertEqual(1, receipt["schema_version"])
        self.assertEqual("committed", receipt["outcome"])
        self.assertEqual("c" * 40, receipt["old_oid"])
        self.assertEqual("d" * 40, receipt["new_oid"])
        self.assertEqual("d" * 40, receipt["observed_oid"])
        self.assertEqual(
            [{"path": "Formula/thegn.rb", "sha256": "e" * 64}],
            receipt["published_blobs"],
        )
        self.assertEqual("owner/homebrew-thegn", receipt["target_repository"])
        self.assertEqual(self.RUN, receipt["release"]["run_id"])
        self.assertEqual(1, receipt["release"]["run_attempt"])
        self.assertEqual(self.SHA, receipt["release"]["source_commit"])
        self.assertEqual("67890", receipt["publication_run"]["id"])
        self.assertEqual(2, receipt["publication_run"]["attempt"])
        self.assertIsNone(receipt["metadata_artifact_id"])
        self.assertEqual(
            hashlib.sha256(manifest.read_bytes()).hexdigest(),
            receipt["release"]["manifest_sha256"],
        )
        self.assertNotIn("key", json.dumps(receipt).lower())
        output = self.temp / "receipt.json"
        release.write_publication_receipt(output, receipt)
        self.assertEqual(receipt, json.loads(output.read_text(encoding="utf-8")))

    def test_publication_receipt_rejects_unverified_or_inconsistent_oids(self) -> None:
        manifest, verification, workflow_run = self.publication_fixture()
        base = {
            "manifest_path": manifest,
            "verification": verification,
            "workflow_run": workflow_run,
            "tag": "v1.2.3",
            "tag_object": "a" * 40,
            "commit": self.SHA,
            "target": "aur",
            "target_repository": "thegn-bin",
            "branch": "master",
            "outcome": "unchanged",
            "old_oid": "c" * 40,
            "new_oid": "c" * 40,
            "observed_oid": "c" * 40,
            "published_blobs": {"PKGBUILD": "f" * 64, ".SRCINFO": "a" * 64},
            "aur_metadata_digests": {"PKGBUILD": "f" * 64, ".SRCINFO": "a" * 64},
            "aur_metadata_sidecar_sha256": "b" * 64,
            "aur_metadata_artifact_id": "98765",
            "aur_metadata_producer_attempt": 1,
            "aur_metadata_producer_source_sha": self.SHA,
            "repository": self.REPO,
            "server_url": self.SERVER,
            "publication_run_id": "67890",
            "publication_run_attempt": 1,
            "publication_source_sha": self.SHA,
        }
        self.assertEqual(
            "unchanged", release.build_publication_receipt(**base)["outcome"]
        )
        aur_receipt = release.build_publication_receipt(**base)
        self.assertEqual("98765", aur_receipt["metadata_artifact_id"])
        self.assertEqual(
            {"run_id": "67890", "attempt": 1, "source_sha": self.SHA},
            aur_receipt["metadata_producer"],
        )
        rerun_receipt = release.build_publication_receipt(
            **{**base, "publication_run_attempt": 2}
        )
        self.assertEqual(1, rerun_receipt["metadata_producer"]["attempt"])
        self.assertEqual(2, rerun_receipt["publication_run"]["attempt"])
        cases = (
            ({"observed_oid": "d" * 40}, "does not match new OID"),
            ({"new_oid": "d" * 40, "observed_oid": "d" * 40}, "must retain its old OID"),
            (
                {"workflow_run": {**workflow_run, "run_attempt": 2}},
                "not bound to this workflow run",
            ),
            ({"branch": "main"}, "invalid aur publication branch"),
            (
                {"target_repository": "ssh://user:pass@example.invalid/repo"},
                "invalid publication target repository",
            ),
            (
                {"aur_metadata_digests": {"PKGBUILD": "f" * 64, ".SRCINFO": "0" * 64}},
                "verified metadata sidecar",
            ),
        )
        for overrides, message in cases:
            with self.subTest(overrides=overrides), self.assertRaisesRegex(
                release.ReleaseError, message
            ):
                release.build_publication_receipt(**{**base, **overrides})

    def test_aur_metadata_digest_sidecar_binds_exact_files_to_workflow_run(self) -> None:
        files = self.temp / "aur-files"
        files.mkdir()
        (files / "PKGBUILD").write_text("pkgname=thegn-bin\n", encoding="utf-8")
        (files / ".SRCINFO").write_text("pkgbase = thegn-bin\n", encoding="utf-8")
        sidecar_path = self.temp / "aur-metadata-digests.json"
        sidecar = release.write_aur_metadata_digest_sidecar(
            output=sidecar_path,
            files_dir=files,
            tag="v1.2.3",
            repository=self.REPO,
            run_id=self.RUN,
            run_attempt=1,
            source_sha=self.SHA,
        )
        self.assertEqual({"PKGBUILD", ".SRCINFO"}, set(sidecar["files"]))
        self.assertEqual(
            sidecar["files"],
            release.verify_aur_metadata_digest_sidecar(
                files_dir=files,
                sidecar_path=sidecar_path,
                tag="v1.2.3",
                repository=self.REPO,
                run_id=self.RUN,
                run_attempt=1,
                source_sha=self.SHA,
            ),
        )
        with self.assertRaisesRegex(release.ReleaseError, "different workflow run"):
            release.verify_aur_metadata_digest_sidecar(
                files_dir=files,
                sidecar_path=sidecar_path,
                tag="v1.2.3",
                repository=self.REPO,
                run_id=self.RUN,
                run_attempt=2,
                source_sha=self.SHA,
            )
        (files / ".SRCINFO").write_text("changed\n", encoding="utf-8")
        with self.assertRaisesRegex(
            release.ReleaseError, "does not match its workflow digest sidecar"
        ):
            release.verify_aur_metadata_digest_sidecar(
                files_dir=files,
                sidecar_path=sidecar_path,
                tag="v1.2.3",
                repository=self.REPO,
                run_id=self.RUN,
                run_attempt=1,
                source_sha=self.SHA,
            )

    def test_valid_attestations_are_accepted(self) -> None:
        self.assertEqual(1, self.check([self.entry()]))
        self.assertEqual(2, self.check([self.entry(), self.entry()]))

    def test_wrong_repository_is_refused(self) -> None:
        for repository in ("https://github.com/o/other", "https://github.com/o/r-fork"):
            with self.subTest(repository=repository):
                with self.assertRaisesRegex(release.ReleaseError, "wrong repository"):
                    self.check([self.entry(sourceRepositoryURI=repository)])

    def test_wrong_signer_workflow_is_refused(self) -> None:
        for signer in (
            "https://github.com/o/r/.github/workflows/ci.yml@refs/tags/v1.2.3",
            "https://github.com/o/r/.github/workflows/release.yml.evil@refs/tags/v1.2.3",
            "https://github.com/o/other/.github/workflows/release.yml@refs/tags/v1.2.3",
        ):
            with self.subTest(signer=signer):
                with self.assertRaisesRegex(release.ReleaseError, "wrong signer workflow"):
                    self.check([self.entry(buildSignerURI=signer)])

    def test_wrong_source_commit_is_refused(self) -> None:
        with self.assertRaisesRegex(release.ReleaseError, "wrong source commit"):
            self.check([self.entry(sourceRepositoryDigest="0" * 40)])

    def test_self_hosted_builder_is_refused(self) -> None:
        with self.assertRaisesRegex(release.ReleaseError, "untrusted runner"):
            self.check([self.entry(runnerEnvironment="self-hosted")])

    def test_stale_or_foreign_run_is_refused(self) -> None:
        values = (
            "https://github.com/o/r/actions/runs/123456/attempts/1",
            "https://github.com/o/r/actions/runs/1234/attempts/1",
            "https://github.com/o/r/actions/runs/12345",
            "https://github.com/o/other/actions/runs/12345/attempts/1",
        )
        for invocation in values:
            with self.subTest(invocation=invocation):
                with self.assertRaisesRegex(release.ReleaseError, "not bound to this workflow run"):
                    self.check([self.entry(runInvocationURI=invocation)])

    def test_wrong_subject_digest_is_refused(self) -> None:
        wrong = [{"name": "archive", "digest": {"sha256": hashlib.sha256(b"other").hexdigest()}}]
        for subject in (
            wrong,
            [],
            [{"name": "archive"}],
            [{"name": "archive", "digest": {"sha256": ""}}],
            [{"name": "archive", "digest": []}],
            [{"name": "archive", "digest": {"sha256": None}}],
        ):
            with self.subTest(subject=subject):
                with self.assertRaisesRegex(
                    release.ReleaseError, "subject digest does not match|malformed"
                ):
                    self.check([self.entry(subject=subject)])

    def test_every_attestation_must_pass(self) -> None:
        with self.assertRaisesRegex(release.ReleaseError, "untrusted runner"):
            self.check([self.entry(), self.entry(runnerEnvironment="self-hosted")])

    def test_malformed_verification_is_refused(self) -> None:
        cases = (
            [],
            {},
            ["x"],
            [{"unexpected": "shape"}],
            [self.entry(sourceRepositoryDigest=None)],
        )
        for verification in cases:
            with self.subTest(verification=verification):
                with self.assertRaisesRegex(release.ReleaseError, "malformed"):
                    self.check(verification)

    def test_invalid_arguments_are_refused(self) -> None:
        valid = [self.entry()]
        arguments = {
            "source_digest": "a" * 39,
            "run_id": "12a",
            "repository": "o",
            "server_url": "http://github.com",
        }
        for name, value in arguments.items():
            with self.subTest(name=name):
                kwargs = {
                    "archive_sha256": self.DIGEST,
                    "repository": self.REPO,
                    "server_url": self.SERVER,
                    "source_digest": self.SHA,
                    "run_id": self.RUN,
                    name: value,
                }
                with self.assertRaisesRegex(
                    release.ReleaseError, "invalid attestation check argument"
                ):
                    release.check_attestation_verification(valid, **kwargs)

    def test_loader_refuses_duplicate_keys_and_symlinks(self) -> None:
        duplicate = self.temp / "duplicate.json"
        duplicate.write_text(
            '[{"verificationResult":{},"verificationResult":{}}]', encoding="utf-8"
        )
        with self.assertRaisesRegex(release.ReleaseError, "duplicate JSON key"):
            release.load_attestation_verification(duplicate)

        malformed = self.temp / "malformed.json"
        malformed.write_text("not JSON", encoding="utf-8")
        with self.assertRaisesRegex(release.ReleaseError, "cannot read attestation verification"):
            release.load_attestation_verification(malformed)

        valid = self.temp / "valid.json"
        valid.write_text(json.dumps([self.entry()]), encoding="utf-8")
        self.assertEqual([self.entry()], release.load_attestation_verification(valid))
        symlink = self.temp / "symlink.json"
        symlink.symlink_to(valid)
        with self.assertRaises(release.ReleaseError):
            release.load_attestation_verification(symlink)

    def test_cli_exit_codes(self) -> None:
        archive = self.temp / "archive.tar.gz"
        archive.write_bytes(b"archive")
        verification = self.temp / "verification.json"
        verification.write_text(json.dumps([self.entry()]), encoding="utf-8")
        arguments = [
            "verify-attestation",
            "--archive", str(archive),
            "--verification", str(verification),
            "--repository", self.REPO,
            "--server-url", self.SERVER,
            "--source-digest", self.SHA,
            "--run-id", self.RUN,
        ]
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(0, release.main(arguments))
        verification.write_text(
            json.dumps([self.entry(runnerEnvironment="self-hosted")]), encoding="utf-8"
        )
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as raised:
                release.main(arguments)
        self.assertEqual(2, raised.exception.code)


class PublicationSagaTests(unittest.TestCase):
    TAG = "v1.2.3"
    REPOSITORY = "owner/thegn"
    RUN_ID = "67890"
    SOURCE_SHA = "a" * 40
    MANIFEST_SHA = "b" * 64

    def receipt(self, target: str, attempt: int) -> dict[str, object]:
        homebrew = target == "homebrew"
        return {
            "schema_version": 1,
            "target": target,
            "target_repository": "owner/homebrew-thegn" if homebrew else "thegn-bin",
            "branch": "main" if homebrew else "master",
            "outcome": "committed",
            "old_oid": "c" * 40,
            "new_oid": "d" * 40,
            "observed_oid": "d" * 40,
            "published_blobs": (
                [{"path": "Formula/thegn.rb", "sha256": "3" * 64}]
                if homebrew
                else [
                    {"path": "PKGBUILD", "sha256": "3" * 64},
                    {"path": ".SRCINFO", "sha256": "4" * 64},
                ]
            ),
            "metadata_sidecar_sha256": None if homebrew else "5" * 64,
            "metadata_artifact_id": None if homebrew else "98765",
            "metadata_producer": None
            if homebrew
            else {"run_id": self.RUN_ID, "attempt": attempt, "source_sha": self.SOURCE_SHA},
            "release": {
                "tag": self.TAG,
                "tag_object": "e" * 40,
                "source_commit": "f" * 40,
                "workflow_sha": "1" * 40,
                "run_id": "12345",
                "run_attempt": 1,
                "run_source_sha": "f" * 40,
                "repository": self.REPOSITORY,
                "manifest_sha256": self.MANIFEST_SHA,
            },
            "publication_run": {
                "id": self.RUN_ID,
                "attempt": attempt,
                "source_sha": self.SOURCE_SHA,
            },
        }

    def saga(self, **overrides):
        values = {
            "tag": self.TAG,
            "repository": self.REPOSITORY,
            "publication_run_id": self.RUN_ID,
            "publication_run_attempt": 1,
            "publication_source_sha": self.SOURCE_SHA,
            "homebrew_job_result": "success",
            "homebrew_ready": "false",
            "homebrew_outcome_hint": "",
            "homebrew_receipt_artifact_id": "",
            "homebrew_receipt": None,
            "homebrew_receipt_sha256": None,
            "aur_job_result": "success",
            "aur_ready": "false",
            "aur_outcome_hint": "",
            "aur_receipt_artifact_id": "",
            "aur_receipt": None,
            "aur_receipt_sha256": None,
        }
        values.update(overrides)
        return release.build_publication_saga_ledger(**values)

    def test_homebrew_only_receipt_is_partial_and_requires_reconciliation(self) -> None:
        ledger = self.saga(
            homebrew_ready="true",
            homebrew_receipt_artifact_id="101",
            homebrew_receipt=self.receipt("homebrew", 1),
            homebrew_receipt_sha256="3" * 64,
        )
        self.assertEqual("partial", ledger["state"])
        self.assertTrue(ledger["reconcile_required"])
        self.assertEqual("verified", ledger["targets"]["homebrew"]["state"])
        self.assertEqual("pending", ledger["targets"]["aur"]["state"])

    def test_aur_only_receipt_is_partial_and_requires_reconciliation(self) -> None:
        ledger = self.saga(
            aur_ready="true",
            aur_receipt_artifact_id="202",
            aur_receipt=self.receipt("aur", 1),
            aur_receipt_sha256="4" * 64,
        )
        self.assertEqual("partial", ledger["state"])
        self.assertTrue(ledger["reconcile_required"])
        self.assertEqual("pending", ledger["targets"]["homebrew"]["state"])
        self.assertEqual("verified", ledger["targets"]["aur"]["state"])

    def test_missing_receipt_after_a_possible_push_is_unknown_not_unchanged(self) -> None:
        ledger = self.saga(
            homebrew_job_result="failure",
            homebrew_ready="true",
            homebrew_outcome_hint="committed",
        )
        homebrew = ledger["targets"]["homebrew"]
        self.assertEqual("unknown", homebrew["state"])
        self.assertIsNone(homebrew.get("outcome"))
        self.assertTrue(ledger["reconcile_required"])
        self.assertIn("receipt is missing", homebrew["reason"])
        self.assertIn("not evidence", release.publication_saga_summary(ledger))
        self.assertIn("outcome hint: committed", release.publication_saga_summary(ledger))

    def test_disabled_and_skipped_targets_remain_distinct_from_unknown(self) -> None:
        ledger = self.saga(
            homebrew_job_result="failure",
            homebrew_ready="false",
            aur_job_result="skipped",
            aur_ready="unknown",
        )
        self.assertEqual("pending", ledger["state"])
        self.assertEqual("pending", ledger["targets"]["homebrew"]["state"])
        self.assertEqual("skipped", ledger["targets"]["aur"]["state"])
        self.assertFalse(ledger["reconcile_required"])

    def test_rerun_uses_prior_success_receipt_and_current_attempt_receipt(self) -> None:
        homebrew = self.receipt("homebrew", 1)
        aur = self.receipt("aur", 2)
        ledger = self.saga(
            publication_run_attempt=2,
            homebrew_job_result="success",
            homebrew_ready="true",
            homebrew_receipt_artifact_id="303",
            homebrew_receipt=homebrew,
            homebrew_receipt_sha256="5" * 64,
            aur_job_result="success",
            aur_ready="true",
            aur_receipt_artifact_id="404",
            aur_receipt=aur,
            aur_receipt_sha256="6" * 64,
        )
        self.assertEqual("complete", ledger["state"])
        self.assertFalse(ledger["reconcile_required"])
        self.assertEqual(1, ledger["targets"]["homebrew"]["receipt_publication_attempt"])
        self.assertEqual(2, ledger["targets"]["aur"]["receipt_publication_attempt"])
        self.assertEqual(self.MANIFEST_SHA, ledger["release_manifest_sha256"])

    def test_mismatched_manifest_receipts_are_inconsistent(self) -> None:
        aur = self.receipt("aur", 1)
        aur["release"]["manifest_sha256"] = "9" * 64
        ledger = self.saga(
            homebrew_ready="true",
            homebrew_receipt_artifact_id="501",
            homebrew_receipt=self.receipt("homebrew", 1),
            homebrew_receipt_sha256="7" * 64,
            aur_ready="true",
            aur_receipt_artifact_id="502",
            aur_receipt=aur,
            aur_receipt_sha256="8" * 64,
        )
        self.assertEqual("inconsistent", ledger["state"])
        self.assertTrue(ledger["reconcile_required"])


class PublicationLedgerTests(unittest.TestCase):
    TAG = "v1.2.3"
    MANIFEST_SHA = "b" * 64

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.remote = Path(self.temporary.name) / "ledger.git"
        self.bundle = Path(self.temporary.name) / "candidate.bundle"
        self.bundle.write_bytes(b"recoverable candidate fixture")
        subprocess.run(["git", "init", "--bare", str(self.remote)], check=True, capture_output=True)
        self.identity = {
            "tag": self.TAG,
            "tag_object": "c" * 40,
            "source_commit": "d" * 40,
            "workflow_sha": "e" * 40,
            "release_run_id": "12345",
            "release_run_attempt": 1,
            "repository": "owner/thegn",
        }

    def intent(self, target: str) -> dict[str, object]:
        return release.publication_ledger_intent(
            str(self.remote),
            tag=self.TAG,
            manifest_sha256=self.MANIFEST_SHA,
            identity=self.identity,
            target=target,
            old_oid="a" * 40,
            candidate_oid=("1" if target == "homebrew" else "2") * 40,
            target_repository=("owner/homebrew-thegn" if target == "homebrew" else "archlinux/thegn-bin"),
            target_ref=("refs/heads/main" if target == "homebrew" else "refs/heads/master"),
            candidate_bundle=self.bundle,
            approved_blobs=(
                {"Formula/thegn.rb": "3" * 64}
                if target == "homebrew"
                else {"PKGBUILD": "4" * 64, ".SRCINFO": "5" * 64}
            ),
        )

    def test_concurrent_target_intents_are_both_retained(self) -> None:
        barrier = threading.Barrier(2)
        failures: list[BaseException] = []

        def write_intent(target: str) -> None:
            try:
                barrier.wait()
                self.intent(target)
            except BaseException as error:
                failures.append(error)

        writers = [threading.Thread(target=write_intent, args=(target,)) for target in ("homebrew", "aur")]
        for writer in writers:
            writer.start()
        for writer in writers:
            writer.join()
        self.assertEqual([], failures)
        ledger = release.read_publication_ledger(str(self.remote), tag=self.TAG)
        self.assertEqual("1" * 40, ledger["targets"]["homebrew"]["candidate_oid"])
        self.assertEqual("2" * 40, ledger["targets"]["aur"]["candidate_oid"])
        self.assertTrue(ledger["targets"]["homebrew"]["candidate_bundle"])

    def test_lost_ledger_creation_race_is_retried(self) -> None:
        # The other broker creates the ledger ref between this push's ref
        # advertisement and its server-side update; the server then rejects
        # the create with "reference already exists" rather than a stale lease.
        real_git = release._ledger_git
        raced = []

        def racing_git(*arguments: str, cwd: Path) -> str:
            if "push" in arguments and not raced:
                raced.append(True)
                with mock.patch.object(release, "_ledger_git", real_git):
                    self.intent("aur")
                raise release.ReleaseError(
                    "publication ledger git operation failed: remote: error: cannot lock ref "
                    "'refs/heads/release-publication-ledger/x': reference already exists\n"
                    " ! [remote rejected] HEAD -> release-publication-ledger/x "
                    "(reference already exists)"
                )
            return real_git(*arguments, cwd=cwd)

        with mock.patch.object(release, "_ledger_git", racing_git):
            self.intent("homebrew")
        self.assertEqual([True], raced)
        ledger = release.read_publication_ledger(str(self.remote), tag=self.TAG)
        self.assertEqual("1" * 40, ledger["targets"]["homebrew"]["candidate_oid"])
        self.assertEqual("2" * 40, ledger["targets"]["aur"]["candidate_oid"])

    def test_intent_survives_crash_before_first_external_push(self) -> None:
        self.intent("homebrew")
        self.intent("aur")
        self.bundle.unlink()
        ledger = release.read_publication_ledger(str(self.remote), tag=self.TAG)
        target = ledger["targets"]["homebrew"]
        self.assertEqual("1" * 40, target["candidate_oid"])
        self.assertIn("cmVjb3ZlcmFibGUgY2FuZGlkYXRlIGZpeHR1cmU=", target["candidate_bundle"])
        self.assertIsNone(target["outcome"])
        self.assertEqual("2" * 40, ledger["targets"]["aur"]["candidate_oid"])

    def test_conflicting_manifest_or_intent_cannot_replace_approved_state(self) -> None:
        self.intent("homebrew")
        with self.assertRaisesRegex(release.ReleaseError, "different verified manifest"):
            release.publication_ledger_intent(
                str(self.remote),
                tag=self.TAG,
                manifest_sha256="f" * 64,
                identity={**self.identity, "source_commit": "9" * 40},
                target="aur",
                old_oid="a" * 40,
                candidate_oid="2" * 40,
                target_repository="archlinux/thegn-bin",
                target_ref="refs/heads/master",
                candidate_bundle=self.bundle,
                approved_blobs={"PKGBUILD": "4" * 64, ".SRCINFO": "5" * 64},
            )
        with self.assertRaisesRegex(release.ReleaseError, "already fixed"):
            release.publication_ledger_intent(
                str(self.remote),
                tag=self.TAG,
                manifest_sha256=self.MANIFEST_SHA,
                identity=self.identity,
                target="homebrew",
                old_oid="a" * 40,
                candidate_oid="9" * 40,
                target_repository="owner/homebrew-thegn",
                target_ref="refs/heads/main",
                candidate_bundle=self.bundle,
                approved_blobs={"Formula/thegn.rb": "3" * 64},
            )

    def test_fresh_workflow_reads_durable_outcomes_from_remote_ref(self) -> None:
        for target in ("homebrew", "aur"):
            self.intent(target)
        release.publication_ledger_outcome(
            str(self.remote),
            tag=self.TAG,
            manifest_sha256=self.MANIFEST_SHA,
            target="homebrew",
            outcome="committed",
            observed_oid="1" * 40,
        )
        ledger = release.read_publication_ledger(str(self.remote), tag=self.TAG)
        self.assertEqual("committed", ledger["targets"]["homebrew"]["outcome"])
        self.assertIsNone(ledger["targets"]["aur"]["outcome"])

    def test_unknown_observation_can_be_followed_by_verified_candidate(self) -> None:
        self.intent("homebrew")
        for outcome, observed in (("unknown", "unknown"), ("committed", "1" * 40)):
            release.publication_ledger_outcome(
                str(self.remote),
                tag=self.TAG,
                manifest_sha256=self.MANIFEST_SHA,
                target="homebrew",
                outcome=outcome,
                observed_oid=observed,
            )
        ledger = release.read_publication_ledger(str(self.remote), tag=self.TAG)
        target = ledger["targets"]["homebrew"]
        self.assertEqual("committed", target["outcome"])
        self.assertEqual(2, len(target["observations"]))


class PublicationReconcileTests(unittest.TestCase):
    TAG = "v1.2.3"
    MANIFEST_SHA = "b" * 64

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.ledger_remote = self.root / "ledger.git"
        self.registry_remote = self.root / "owner" / "homebrew-thegn.git"
        self.aur_remote = self.root / "archlinux" / "thegn-bin.git"
        self.repo = self.root / "repo"
        self.aur_repo = self.root / "aur-repo"
        self.bundle = self.root / "candidate.bundle"
        self.registry_remote.parent.mkdir(parents=True)
        self.aur_remote.parent.mkdir(parents=True)
        for remote in (self.ledger_remote, self.registry_remote, self.aur_remote):
            subprocess.run(
                ["git", "init", "--bare", str(remote)], check=True, capture_output=True
            )
        subprocess.run(
            ["git", "init", str(self.repo)], check=True, capture_output=True
        )
        subprocess.run(["git", "-C", str(self.repo), "config", "user.name", "Fixture"], check=True)
        subprocess.run(
            ["git", "-C", str(self.repo), "config", "user.email", "fixture@example.invalid"],
            check=True,
        )
        self.write_formula(
            'version "1.2.3"\n'
            'url "https://example.invalid/releases/download/v1.2.3/thegn.tar.gz"\n'
        )
        self.git("add", "Formula/thegn.rb")
        self.git("commit", "-m", "old")
        self.old_oid = self.git("rev-parse", "HEAD")
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")
        self.write_formula(
            'version "1.2.3"\n'
            'url "https://example.invalid/releases/download/v1.2.3/thegn.tar.gz"\n'
            "# candidate\n"
        )
        self.git("commit", "-am", "candidate")
        self.candidate_oid = self.git("rev-parse", "HEAD")
        self.git("bundle", "create", str(self.bundle), "HEAD")
        self._setup_aur_candidate()

    def _setup_aur_candidate(self) -> None:
        subprocess.run(["git", "init", str(self.aur_repo)], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(self.aur_repo), "config", "user.name", "Fixture"], check=True)
        subprocess.run(
            ["git", "-C", str(self.aur_repo), "config", "user.email", "fixture@example.invalid"],
            check=True,
        )
        (self.aur_repo / "PKGBUILD").write_text(
            "pkgname=thegn-bin\npkgver=1.2.3\n"
            "source=(https://example.invalid/releases/download/v1.2.3/thegn.tar.gz)\n",
            encoding="utf-8",
        )
        (self.aur_repo / ".SRCINFO").write_text(
            "pkgbase = thegn-bin\npkgver = 1.2.3\n", encoding="utf-8"
        )
        self._aur_git("add", "PKGBUILD", ".SRCINFO")
        self._aur_git("commit", "-m", "candidate")
        self.aur_candidate_oid = self._aur_git("rev-parse", "HEAD")
        self._aur_git("bundle", "create", str(self.root / "aur-candidate.bundle"), "HEAD")

    def _aur_git(self, *args: str) -> str:
        result = subprocess.run(
            ["git", "-C", str(self.aur_repo), *args], check=True,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        return result.stdout.strip()

    def approve_aur(self, approved_blobs: dict[str, str] | None = None) -> None:
        release.publication_ledger_intent(
            str(self.ledger_remote),
            tag=self.TAG,
            manifest_sha256=self.MANIFEST_SHA,
            identity={
                "tag": self.TAG, "tag_object": "c" * 40, "source_commit": "d" * 40,
                "workflow_sha": "e" * 40, "release_run_id": "12345",
                "release_run_attempt": 1, "repository": "owner/thegn",
            },
            target="aur",
            old_oid="",
            candidate_oid=self.aur_candidate_oid,
            target_repository="archlinux/thegn-bin",
            target_ref="refs/heads/master",
            candidate_bundle=self.root / "aur-candidate.bundle",
            approved_blobs=approved_blobs or {
                name: hashlib.sha256((self.aur_repo / name).read_bytes()).hexdigest()
                for name in ("PKGBUILD", ".SRCINFO")
            },
        )

    def git(self, *args: str) -> str:
        result = subprocess.run(
            ["git", "-C", str(self.repo), *args],
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        return result.stdout.strip()

    def write_formula(self, content: str) -> None:
        formula = self.repo / "Formula" / "thegn.rb"
        formula.parent.mkdir(exist_ok=True)
        formula.write_text(content, encoding="utf-8")

    def approve(self, approved_blobs: dict[str, str] | None = None) -> None:
        release.publication_ledger_intent(
            str(self.ledger_remote),
            tag=self.TAG,
            manifest_sha256=self.MANIFEST_SHA,
            identity={
                "tag": self.TAG,
                "tag_object": "c" * 40,
                "source_commit": "d" * 40,
                "workflow_sha": "e" * 40,
                "release_run_id": "12345",
                "release_run_attempt": 1,
                "repository": "owner/thegn",
            },
            target="homebrew",
            old_oid=self.old_oid,
            candidate_oid=self.candidate_oid,
            target_repository="owner/homebrew-thegn",
            target_ref="refs/heads/main",
            candidate_bundle=self.bundle,
            approved_blobs=approved_blobs or {
                "Formula/thegn.rb": hashlib.sha256(
                    (self.repo / "Formula" / "thegn.rb").read_bytes()
                ).hexdigest()
            },
        )

    def reconcile(self, registry_remote: Path | None = None) -> dict[str, object]:
        return release.publication_reconcile(
            str(self.ledger_remote),
            tag=self.TAG,
            homebrew_remote=str(registry_remote or self.registry_remote),
            aur_remote=str(self.aur_remote),
        )

    def test_recovers_candidate_tip_when_receipt_was_lost(self) -> None:
        self.approve()
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")

        result = self.reconcile()

        self.assertEqual("verified", result["targets"]["homebrew"]["state"])
        ledger = release.read_publication_ledger(str(self.ledger_remote), tag=self.TAG)
        self.assertEqual("committed", ledger["targets"]["homebrew"]["outcome"])

    def test_candidate_with_mismatched_metadata_is_not_recovered(self) -> None:
        self.write_formula('version "9.9.9"\nurl "https://example.invalid/old.tar.gz"\n')
        self.git("commit", "-am", "bad candidate metadata")
        self.candidate_oid = self.git("rev-parse", "HEAD")
        self.bundle.unlink()
        self.git("bundle", "create", str(self.bundle), "HEAD")
        self.approve()
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")

        result = self.reconcile()

        self.assertEqual("metadata_mismatch", result["targets"]["homebrew"]["state"])
        ledger = release.read_publication_ledger(str(self.ledger_remote), tag=self.TAG)
        self.assertIsNone(ledger["targets"]["homebrew"]["outcome"])

    def test_approved_old_tip_is_pending(self) -> None:
        self.approve()

        result = self.reconcile()

        self.assertEqual("pending", result["targets"]["homebrew"]["state"])

    def test_old_tip_is_classified_before_malformed_candidate_bundle(self) -> None:
        self.bundle.write_bytes(b"not a git bundle")
        self.approve()

        result = self.reconcile()

        self.assertEqual("pending", result["targets"]["homebrew"]["state"])
        self.assertEqual(self.old_oid, result["targets"]["homebrew"]["observed_oid"])

    def test_wrong_repository_with_same_ref_withholds_receipt(self) -> None:
        self.approve()
        wrong_remote = self.root / "fork" / "homebrew-thegn.git"
        wrong_remote.parent.mkdir()
        subprocess.run(["git", "init", "--bare", str(wrong_remote)], check=True, capture_output=True)
        self.git("push", str(wrong_remote), "HEAD:refs/heads/main")

        result = self.reconcile(wrong_remote)

        self.assertEqual("unreadable", result["targets"]["homebrew"]["state"])
        ledger = release.read_publication_ledger(str(self.ledger_remote), tag=self.TAG)
        self.assertIsNone(ledger["targets"]["homebrew"]["outcome"])

    def test_full_ref_matching_ignores_suffix_matching_ref(self) -> None:
        self.approve()
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/other/refs/heads/main")

        result = self.reconcile()

        # Only the exact approved ref counts: it still holds the old tip, not
        # the candidate pushed under the suffix-matching ref.
        self.assertEqual("pending", result["targets"]["homebrew"]["state"])
        self.assertEqual(self.old_oid, result["targets"]["homebrew"]["observed_oid"])

    def test_deleted_approved_ref_with_suffix_match_is_divergent(self) -> None:
        self.approve()
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/other/refs/heads/main")
        self.git("push", str(self.registry_remote), ":refs/heads/main")

        result = self.reconcile()

        self.assertEqual("divergent", result["targets"]["homebrew"]["state"])
        self.assertIsNone(result["targets"]["homebrew"]["observed_oid"])

    def test_divergent_maintainer_tip_is_reported_without_receipt(self) -> None:
        self.approve()
        self.write_formula('version "1.2.3"\n# maintainer update\n')
        self.git("commit", "-am", "maintainer update")
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")

        result = self.reconcile()

        self.assertEqual("divergent", result["targets"]["homebrew"]["state"])
        ledger = release.read_publication_ledger(str(self.ledger_remote), tag=self.TAG)
        self.assertIsNone(ledger["targets"]["homebrew"]["outcome"])

    def test_unreadable_remote_is_reported_distinctly(self) -> None:
        self.approve()

        result = self.reconcile(
            self.root / "missing" / "owner" / "homebrew-thegn.git"
        )

        self.assertEqual("unreadable", result["targets"]["homebrew"]["state"])

    def test_repeated_recovery_from_fresh_invocations_is_idempotent(self) -> None:
        self.approve()
        self.approve_aur()
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")
        self._aur_git("push", str(self.aur_remote), "HEAD:refs/heads/master")
        before = {
            "homebrew": subprocess.run(
                ["git", "ls-remote", str(self.registry_remote), "refs/heads/main"],
                check=True, capture_output=True, text=True,
            ).stdout,
            "aur": subprocess.run(
                ["git", "ls-remote", str(self.aur_remote), "refs/heads/master"],
                check=True, capture_output=True, text=True,
            ).stdout,
        }

        command = [
            sys.executable,
            str(RELEASE_PATH),
            "publication-reconcile",
            "--remote",
            str(self.ledger_remote),
            "--tag",
            self.TAG,
            "--homebrew-remote",
            str(self.registry_remote),
            "--aur-remote",
            str(self.aur_remote),
        ]
        first_process = subprocess.run(
            command, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
        )
        second_process = subprocess.run(
            command, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
        )
        first = json.loads(first_process.stdout)
        second = json.loads(second_process.stdout)

        self.assertEqual(first, second)
        self.assertEqual("complete", first["state"])
        ledger = release.read_publication_ledger(str(self.ledger_remote), tag=self.TAG)
        self.assertEqual(1, len(ledger["targets"]["homebrew"]["observations"]))
        self.assertEqual(1, len(ledger["targets"]["aur"]["observations"]))
        after = {
            "homebrew": subprocess.run(
                ["git", "ls-remote", str(self.registry_remote), "refs/heads/main"],
                check=True, capture_output=True, text=True,
            ).stdout,
            "aur": subprocess.run(
                ["git", "ls-remote", str(self.aur_remote), "refs/heads/master"],
                check=True, capture_output=True, text=True,
            ).stdout,
        }
        self.assertEqual(before, after)

    def test_simultaneous_targets_report_independent_outcomes(self) -> None:
        self.approve()
        self.approve_aur()
        self._aur_git("push", str(self.aur_remote), "HEAD:refs/heads/master")

        result = self.reconcile()

        self.assertEqual("pending", result["targets"]["homebrew"]["state"])
        self.assertEqual("verified", result["targets"]["aur"]["state"])
        self.assertEqual("partial", result["state"])

    def test_aur_srcinfo_digest_disagreement_is_not_recovered(self) -> None:
        self.approve_aur({
            "PKGBUILD": hashlib.sha256((self.aur_repo / "PKGBUILD").read_bytes()).hexdigest(),
            ".SRCINFO": "0" * 64,
        })
        self._aur_git("push", str(self.aur_remote), "HEAD:refs/heads/master")

        result = self.reconcile()

        self.assertEqual("metadata_mismatch", result["targets"]["aur"]["state"])
        self.assertEqual(
            self.aur_candidate_oid,
            result["targets"]["aur"]["observed_oid"],
        )
        ledger = release.read_publication_ledger(str(self.ledger_remote), tag=self.TAG)
        self.assertIsNone(ledger["targets"]["aur"]["outcome"])

    def test_approved_absent_aur_ref_is_pending(self) -> None:
        self.approve_aur()

        result = self.reconcile()

        self.assertEqual("pending", result["targets"]["aur"]["state"])
        self.assertIsNone(result["targets"]["aur"]["observed_oid"])

    def test_candidate_missing_srcinfo_is_metadata_mismatch(self) -> None:
        self._aur_git("rm", ".SRCINFO")
        self._aur_git("commit", "-m", "remove metadata")
        self.aur_candidate_oid = self._aur_git("rev-parse", "HEAD")
        bundle = self.root / "aur-candidate.bundle"
        bundle.unlink()
        self._aur_git("bundle", "create", str(bundle), "HEAD")
        self.approve_aur({"PKGBUILD": "4" * 64, ".SRCINFO": "5" * 64})
        self._aur_git("push", str(self.aur_remote), "HEAD:refs/heads/master")

        result = self.reconcile()

        self.assertEqual("metadata_mismatch", result["targets"]["aur"]["state"])
        self.assertEqual(self.aur_candidate_oid, result["targets"]["aur"]["observed_oid"])

    def test_receipt_persistence_failure_does_not_suppress_other_target(self) -> None:
        self.approve()
        self.approve_aur()
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")
        self._aur_git("push", str(self.aur_remote), "HEAD:refs/heads/master")
        real_outcome = release.publication_ledger_outcome

        def reject_homebrew(remote: str, **arguments: object) -> dict[str, object]:
            if arguments["target"] == "homebrew":
                raise release.ReleaseError("ledger CAS rejected")
            return real_outcome(remote, **arguments)

        with mock.patch.object(release, "publication_ledger_outcome", reject_homebrew):
            result = self.reconcile()

        self.assertEqual(
            "receipt_persistence_failed", result["targets"]["homebrew"]["state"]
        )
        self.assertEqual("verified", result["targets"]["aur"]["state"])
        self.assertEqual(
            self.candidate_oid,
            result["targets"]["homebrew"]["observed_oid"],
        )

    def test_unreadable_transport_name_with_metadata_is_not_misclassified(self) -> None:
        self.approve()
        missing = self.root / "missing-metadata" / "owner" / "homebrew-thegn.git"

        result = self.reconcile(missing)

        self.assertEqual("unreadable", result["targets"]["homebrew"]["state"])

    def test_same_tag_candidate_with_wrong_manifest_digest_is_rejected(self) -> None:
        self.approve({"Formula/thegn.rb": "0" * 64})
        self.git("push", str(self.registry_remote), "HEAD:refs/heads/main")

        result = self.reconcile()

        self.assertEqual("metadata_mismatch", result["targets"]["homebrew"]["state"])


class ReleaseAssetSizePrecheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.temp = Path(self.temporary.name)

    @staticmethod
    def listing(*assets):
        return {"assets": [{"name": n, "size": s} for n, s in assets]}

    def test_archive_cap_boundary(self) -> None:
        with mock.patch.object(release, "MAX_ARCHIVE_BYTES", 1000):
            self.assertEqual(
                ["a.tar.gz"], release.check_release_asset_sizes(self.listing(("a.tar.gz", 1000)), [])
            )
            with self.assertRaises(release.ReleaseError):
                release.check_release_asset_sizes(self.listing(("a.tar.gz", 1001)), [])

    def test_text_asset_cap_boundary(self) -> None:
        cap = release.MAX_TRUSTED_DIGESTS_BYTES
        self.assertEqual(
            ["x.sha256"], release.check_release_asset_sizes(self.listing(("x.sha256", cap)), [])
        )
        with self.assertRaises(release.ReleaseError):
            release.check_release_asset_sizes(self.listing(("x.sha256", cap + 1)), [])

    def test_aggregate_selected_download_cap_boundary_and_overflow(self) -> None:
        with (
            mock.patch.object(release, "MAX_ARCHIVE_BYTES", 1000),
            mock.patch.object(release, "MAX_SELECTED_DOWNLOAD_BYTES", 1500),
        ):
            at_limit = self.listing(("a.tar.gz", 750), ("b.tar.gz", 750))
            self.assertEqual(
                ["a.tar.gz", "b.tar.gz"],
                release.check_release_asset_sizes(at_limit, []),
            )
            one_over = self.listing(("a.tar.gz", 751), ("b.tar.gz", 750))
            with self.assertRaisesRegex(release.ReleaseError, "aggregate download limit"):
                release.check_release_asset_sizes(one_over, [])

    def test_aggregate_budget_applies_only_to_pattern_selected_assets(self) -> None:
        document = self.listing(
            ("linux.tar.gz", 700),
            ("darwin.tar.gz", 700),
            ("unselected.bin", 1000),
        )
        with (
            mock.patch.object(release, "MAX_ARCHIVE_BYTES", 1000),
            mock.patch.object(release, "MAX_SELECTED_DOWNLOAD_BYTES", 1400),
        ):
            self.assertEqual(
                ["darwin.tar.gz", "linux.tar.gz"],
                release.check_release_asset_sizes(document, ["*.tar.gz"]),
            )
            with self.assertRaisesRegex(release.ReleaseError, "aggregate download limit"):
                release.check_release_asset_sizes(document, [])

    def test_rejects_bad_shapes(self) -> None:
        bad = [
            [],
            {},
            {"assets": "x"},
            self.listing(("", 1)),
            self.listing(("a", True)),
            self.listing(("a", -1)),
            self.listing(("a", "3")),
            self.listing(("a", 1.5)),
            self.listing(("a", 1), ("a", 2)),
            {"assets": ["a"]},
        ]
        for document in bad:
            with self.subTest(document=document):
                with self.assertRaises(release.ReleaseError):
                    release.check_release_asset_sizes(document, [])

    def test_pattern_selection_ignores_unselected_oversized_asset(self) -> None:
        document = self.listing(("keep.tar.gz", 5), ("other.bin", release.MAX_ARCHIVE_BYTES + 1))
        self.assertEqual(
            ["keep.tar.gz"], release.check_release_asset_sizes(document, ["keep.*"])
        )
        with self.assertRaises(release.ReleaseError):
            release.check_release_asset_sizes(document, [])

    def test_empty_selection_refused(self) -> None:
        with self.assertRaises(release.ReleaseError):
            release.check_release_asset_sizes(self.listing(("a.tar.gz", 1)), ["nomatch*"])
        with self.assertRaises(release.ReleaseError):
            release.check_release_asset_sizes(self.listing(), [])

    def test_loader_refuses_symlink_and_duplicate_keys(self) -> None:
        good = self.temp / "good.json"
        good.write_text(json.dumps(self.listing(("a", 1))), encoding="utf-8")
        self.assertEqual(self.listing(("a", 1)), release.load_release_asset_listing(good))
        link = self.temp / "link.json"
        link.symlink_to(good)
        with self.assertRaises(release.ReleaseError):
            release.load_release_asset_listing(link)
        dup = self.temp / "dup.json"
        dup.write_text('{"assets": [], "assets": []}', encoding="utf-8")
        with self.assertRaises(release.ReleaseError):
            release.load_release_asset_listing(dup)

    def test_cli_exit_code_2(self) -> None:
        path = self.temp / "assets.json"
        path.write_text(json.dumps(self.listing(("a.tar.gz", 1))), encoding="utf-8")
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(
                0, release.main(["check-asset-sizes", "--assets-json", str(path), "--pattern", "*.tar.gz"])
            )
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as raised:
                release.main(["check-asset-sizes", "--assets-json", str(path), "--pattern", "zzz"])
        self.assertEqual(2, raised.exception.code)


class ReleaseAssetUploadPlanTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary_directory = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary_directory.name)

    def tearDown(self) -> None:
        self.temporary_directory.cleanup()

    def asset(self, name: str, payload: bytes) -> Path:
        path = self.root / name
        path.write_bytes(payload)
        return path

    @staticmethod
    def remote(path: Path) -> dict[str, str]:
        return {
            "name": path.name,
            "digest": "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest(),
        }

    def test_same_run_retry_reuses_exact_assets_and_selects_only_absent(self) -> None:
        archive = self.asset("thegn-v1.2.3-x86_64-unknown-linux-gnu.tar.gz", b"archive")
        checksum = self.asset("thegn-v1.2.3-x86_64-unknown-linux-gnu.sha256", b"sum")
        missing = self.asset("thegn-v1.2.3-completions.tar.gz", b"completions")
        inventory = [[self.remote(archive)], [self.remote(checksum)]]

        self.assertEqual(
            [missing], release.plan_release_asset_uploads(inventory, [archive, checksum, missing])
        )

    def test_fresh_run_release_record_conflict_fails_closed(self) -> None:
        record = self.asset("thegn-v1.2.3-release.json", b'{"run_id":"old"}')
        inventory = [self.remote(record)]
        record.write_bytes(b'{"run_id":"new"}')

        with self.assertRaisesRegex(release.ReleaseError, "conflicts with this generation"):
            release.plan_release_asset_uploads(inventory, [record])

    def test_generation_record_allows_same_run_retry_and_rejects_new_run(self) -> None:
        record_path = self.asset(
            "thegn-v1.2.3-release.json",
            json.dumps(
                {
                    "tag": "v1.2.3",
                    "commit": "a" * 40,
                    "tag_object": "b" * 40,
                    "workflow_sha": "c" * 40,
                    "run_id": "12345",
                    "assets": [],
                }
            ).encode(),
        )
        expected = {
            "tag": "v1.2.3",
            "commit": "a" * 40,
            "tag_object": "b" * 40,
            "workflow_sha": "c" * 40,
            "run_id": "12345",
        }
        release.verify_release_generation(record_path, **expected)
        with self.assertRaisesRegex(release.ReleaseError, "run_id does not match"):
            release.verify_release_generation(record_path, **(expected | {"run_id": "67890"}))

    def test_extra_and_malformed_inventory_fail_closed(self) -> None:
        requested = self.asset("thegn-v1.2.3-release.json", b"record")
        unrelated = {"name": "thegn-v1.2.3-extra.txt", "digest": "md5:bad"}
        self.assertEqual(
            [requested], release.plan_release_asset_uploads([unrelated], [requested])
        )
        malformed_existing = {"name": requested.name, "digest": "md5:bad"}
        with self.assertRaisesRegex(release.ReleaseError, "unusable digest metadata"):
            release.plan_release_asset_uploads([malformed_existing], [requested])

        missing_digest = {"name": requested.name}
        with self.assertRaisesRegex(release.ReleaseError, "no trusted SHA-256"):
            release.plan_release_asset_uploads([missing_digest], [requested])

        duplicate = [self.remote(requested), self.remote(requested)]
        with self.assertRaisesRegex(release.ReleaseError, "repeats"):
            release.plan_release_asset_uploads(duplicate, [requested])


class VerifiedBinaryConsumerTests(unittest.TestCase):
    TAG = "v1.2.3"
    REPOSITORY = "o/r"
    SOURCE = "e45b37fb590f7aac8d3580ab22be6cd2b450c43f"
    RUN_HEAD = "c" * 40
    RUN_ID = "12345"
    TARGET = "x86_64-unknown-linux-gnu"

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.assets = self.root / "assets"
        self.assets.mkdir()
        self.output = self.root / "staged"
        self.packaging = release.load_manifest()
        self.archive_name, _ = release._asset_names(
            self.packaging, self.TAG, self.TARGET
        )
        self.archive = self.assets / self.archive_name
        with tarfile.open(self.archive, "w:gz") as output:
            for name in release._archive_required_files(self.packaging, self.TARGET):
                content = f"verified fixture: {name}\n".encode()
                member = tarfile.TarInfo(name)
                member.size = len(content)
                member.mode = 0o755 if name in ("thegn", release.BRIDGE_NAME) else 0o644
                member.mtime = 0
                output.addfile(member, io.BytesIO(content))
        self.archive_digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.manifest = self.root / f"thegn-{self.TAG}-manifest.json"
        self.write_manifest(target=self.TARGET)

    def write_manifest(self, *, target: str, commit: str | None = None) -> None:
        archive_name, _ = release._asset_names(self.packaging, self.TAG, target)
        self.manifest.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "tag": self.TAG,
                    "commit": commit or self.SOURCE,
                    "tag_object": "b" * 40,
                    "workflow_sha": self.SOURCE,
                    "run_id": self.RUN_ID,
                    "assets": [
                        {
                            "name": archive_name,
                            "sha256": self.archive_digest,
                            "size": self.archive.stat().st_size,
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )

    def attestation(self, *, source: str | None = None):
        return [
            {
                "verificationResult": {
                    "signature": {
                        "certificate": {
                            "sourceRepositoryURI": "https://github.com/o/r",
                            "buildSignerURI": (
                                "https://github.com/o/r/.github/workflows/release.yml"
                                "@refs/tags/v1.2.3"
                            ),
                            "sourceRepositoryDigest": source or self.RUN_HEAD,
                            "runnerEnvironment": "github-hosted",
                            "runInvocationURI": (
                                "https://github.com/o/r/actions/runs/12345/attempts/1"
                            ),
                        }
                    },
                    "statement": {
                        "subject": [
                            {
                                "name": self.manifest.name,
                                "digest": {
                                    "sha256": hashlib.sha256(
                                        self.manifest.read_bytes()
                                    ).hexdigest()
                                },
                            }
                        ]
                    },
                }
            }
        ]

    def gh_response(self, *, verification=None):
        def run(command, **_kwargs):
            if command[:3] == ["gh", "attestation", "verify"]:
                if verification is None:
                    return type(
                        "Result",
                        (),
                        {"returncode": 1, "stdout": "", "stderr": "no attestation"},
                    )()
                value = verification
            elif command[1:3] == [
                "api",
                f"repos/{self.REPOSITORY}/actions/runs/{self.RUN_ID}",
            ]:
                value = {
                    "id": int(self.RUN_ID),
                    "run_attempt": 1,
                    "status": "completed",
                    "conclusion": "success",
                    "path": ".github/workflows/release.yml",
                    "head_repository": {"full_name": self.REPOSITORY},
                    "head_sha": self.RUN_HEAD,
                }
            elif command[1:3] == [
                "api",
                f"repos/{self.REPOSITORY}/git/ref/tags/{self.TAG}",
            ]:
                value = {"object": {"type": "tag", "sha": "b" * 40}}
            elif command[1:3] == [
                "api",
                f"repos/{self.REPOSITORY}/git/tags/{'b' * 40}",
            ]:
                value = {"object": {"type": "commit", "sha": self.SOURCE}}
            else:
                raise AssertionError(f"unexpected gh command: {command!r}")
            return type(
                "Result",
                (),
                {"returncode": 0, "stdout": json.dumps(value), "stderr": ""},
            )()

        return run

    def verify(self):
        return release.verify_and_stage_binary(
            release_manifest=self.manifest,
            assets_dir=self.assets,
            tag=self.TAG,
            repository=self.REPOSITORY,
            release_workflow=".github/workflows/release.yml",
            source_digest=self.SOURCE,
            target=self.TARGET,
            output_dir=self.output,
        )

    def test_verified_manifest_attestation_stages_binary_and_digest_metadata(self) -> None:
        verification = self.attestation()
        with mock.patch.object(
            release.subprocess,
            "run",
            side_effect=self.gh_response(verification=verification),
        ) as run:
            metadata = self.verify()
        attestation_call = next(
            call.args[0]
            for call in run.call_args_list
            if call.args[0][:3] == ["gh", "attestation", "verify"]
        )
        self.assertEqual(
            ["gh", "attestation", "verify"], attestation_call[:3]
        )
        self.assertEqual(
            self.RUN_HEAD,
            attestation_call[attestation_call.index("--source-digest") + 1],
        )
        self.assertEqual(self.SOURCE, metadata["release"]["source_commit"])
        self.assertEqual(self.archive_digest, metadata["archive"]["sha256"])
        self.assertEqual(
            hashlib.sha256((self.output / "thegn").read_bytes()).hexdigest(),
            metadata["binary"]["sha256"],
        )
        self.assertEqual(
            metadata,
            json.loads((self.output / "release-identity.json").read_text()),
        )

    def test_missing_attestation_does_not_stage_binary(self) -> None:
        with mock.patch.object(
            release.subprocess, "run", side_effect=self.gh_response()
        ):
            with self.assertRaisesRegex(release.ReleaseError, "attestation did not verify"):
                self.verify()
        self.assertFalse(self.output.exists())

    def test_wrong_attestation_source_does_not_stage_binary(self) -> None:
        with mock.patch.object(
            release.subprocess,
            "run",
            side_effect=self.gh_response(verification=self.attestation(source="0" * 40)),
        ):
            with self.assertRaisesRegex(release.ReleaseError, "wrong source commit"):
                self.verify()
        self.assertFalse(self.output.exists())

    def test_source_or_target_mismatch_does_not_stage_binary(self) -> None:
        self.write_manifest(target=self.TARGET, commit="0" * 40)
        with mock.patch.object(
            release.subprocess,
            "run",
            side_effect=self.gh_response(verification=self.attestation()),
        ) as run:
            with self.assertRaisesRegex(release.ReleaseError, "identity|source commit"):
                self.verify()
        self.assertTrue(
            any(
                call.args[0][:3] == ["gh", "attestation", "verify"]
                for call in run.call_args_list
            )
        )
        self.assertFalse(self.output.exists())

        self.write_manifest(target="aarch64-apple-darwin")
        with mock.patch.object(
            release.subprocess,
            "run",
            side_effect=self.gh_response(verification=self.attestation()),
        ):
            with self.assertRaisesRegex(release.ReleaseError, "does not contain target archive"):
                self.verify()
        self.assertFalse(self.output.exists())

    def test_manifest_snapshot_is_used_when_source_changes_during_attestation(self) -> None:
        verification = self.attestation()
        gh_run = self.gh_response(verification=verification)
        changed = False

        def run_and_change_manifest(command, **kwargs):
            nonlocal changed
            result = gh_run(command, **kwargs)
            if command[:3] == ["gh", "attestation", "verify"] and not changed:
                changed = True
                self.write_manifest(target=self.TARGET, commit="0" * 40)
            return result

        with mock.patch.object(release.subprocess, "run", side_effect=run_and_change_manifest):
            metadata = self.verify()
        self.assertTrue(changed)
        self.assertEqual(self.SOURCE, metadata["release"]["source_commit"])
        self.assertTrue(self.output.exists())

    def test_archive_snapshot_is_staged_if_source_changes_during_verification(self) -> None:
        verify_assets = release.verify_release_asset_files
        original_archive = self.archive.read_bytes()

        def verify_then_change(entries, paths, *, exact=False):
            result = verify_assets(entries, paths, exact=exact)
            self.archive.write_bytes(
                original_archive[:-1] + bytes([original_archive[-1] ^ 1])
            )
            return result

        with (
            mock.patch.object(
                release.subprocess,
                "run",
                side_effect=self.gh_response(verification=self.attestation()),
            ),
            mock.patch.object(
                release, "verify_release_asset_files", side_effect=verify_then_change
            ),
        ):
            metadata = self.verify()
        self.assertNotEqual(original_archive, self.archive.read_bytes())
        self.assertEqual(
            hashlib.sha256(original_archive).hexdigest(), metadata["archive"]["sha256"]
        )
        self.assertEqual(b"verified fixture: thegn\n", (self.output / "thegn").read_bytes())

    def test_competing_output_is_preserved_when_publication_loses_race(self) -> None:
        stage = release.stage_archive

        def stage_and_publish_winner(*args, **kwargs):
            staged = stage(*args, **kwargs)
            competing_stage = self.root / ".peer-staging"
            competing_stage.mkdir()
            (competing_stage / "candidate").write_text("peer candidate", encoding="utf-8")
            self.output.mkdir()
            (self.output / "winner").write_text("first invocation", encoding="utf-8")
            return staged

        with (
            mock.patch.object(
                release.subprocess,
                "run",
                side_effect=self.gh_response(verification=self.attestation()),
            ),
            mock.patch.object(release, "stage_archive", side_effect=stage_and_publish_winner),
        ):
            with self.assertRaisesRegex(release.ReleaseError, "already exists"):
                self.verify()
        self.assertEqual(
            "first invocation", (self.output / "winner").read_text(encoding="utf-8")
        )
        self.assertEqual(
            "peer candidate",
            (self.root / ".peer-staging" / "candidate").read_text(encoding="utf-8"),
        )
        self.assertEqual([], list(self.root.glob(".staged.verify-*")))

    def test_same_size_tampered_archive_does_not_stage_binary(self) -> None:
        original = self.archive.read_bytes()
        self.archive.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
        self.assertEqual(len(original), self.archive.stat().st_size)
        with mock.patch.object(
            release.subprocess,
            "run",
            side_effect=self.gh_response(verification=self.attestation()),
        ):
            with self.assertRaisesRegex(
                release.ReleaseError, "does not match the release manifest"
            ):
                self.verify()
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
