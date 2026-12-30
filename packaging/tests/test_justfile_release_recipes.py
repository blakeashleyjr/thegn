import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import textwrap
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
TEST_TAG = "v0.0.0-test"
HOST_TRIPLE = "x86_64-unknown-linux-gnu"
BINARY_BYTES = b"stub release binary\n"


def extract_recipe_body(recipe_name):
    lines = (REPO_ROOT / "justfile").read_text().splitlines()
    recipe_header = f"{recipe_name} "
    for index, line in enumerate(lines):
        if line.startswith(recipe_header) and line.endswith(":"):
            body = []
            for body_line in lines[index + 1 :]:
                if body_line and not body_line.startswith("    "):
                    break
                body.append(body_line)
            return textwrap.dedent("\n".join(body)).replace("{{tag}}", TEST_TAG)
    raise AssertionError(f"recipe {recipe_name!r} not found in justfile")


class ReleaseArtifactsRecipeTests(unittest.TestCase):
    def _write_executable(self, path, contents):
        path.write_text(contents)
        path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    def _run_recipe(self, cargo_target_dir=None):
        with tempfile.TemporaryDirectory() as temp_root:
            root = Path(temp_root)
            cwd = root / "checkout"
            stub_dir = root / "stubs"
            cwd.mkdir()
            stub_dir.mkdir()
            for filename in ("LICENSE-MIT", "LICENSE-APACHE", "README.md"):
                (cwd / filename).write_text(f"{filename}\n")

            self._write_executable(
                stub_dir / "rustc",
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "if sys.argv[1:] == ['-vV']:\n"
                f"    print('host: {HOST_TRIPLE}')\n",
            )
            self._write_executable(
                stub_dir / "cargo",
                "#!/usr/bin/env python3\n"
                "import os\n"
                "from pathlib import Path\n"
                "import sys\n"
                "args = sys.argv[1:]\n"
                "target = args[args.index('--target') + 1]\n"
                "target_dir = Path(os.environ.get('CARGO_TARGET_DIR', 'target'))\n"
                "binary = target_dir / target / 'release' / 'thegn'\n"
                "binary.parent.mkdir(parents=True, exist_ok=True)\n"
                f"binary.write_bytes({BINARY_BYTES!r})\n"
                "binary.chmod(0o755)\n",
            )
            self._write_executable(
                stub_dir / "shasum",
                "#!/usr/bin/env python3\n"
                "import hashlib\n"
                "from pathlib import Path\n"
                "import sys\n"
                "args = sys.argv[1:]\n"
                "if args[:2] != ['-a', '256']:\n"
                "    raise SystemExit('unsupported shasum arguments')\n"
                "if len(args) == 4 and args[2] == '-c':\n"
                "    for line in Path(args[3]).read_text().splitlines():\n"
                "        expected, filename = line.split('  ', 1)\n"
                "        actual = hashlib.sha256(Path(filename).read_bytes()).hexdigest()\n"
                "        if actual != expected:\n"
                "            raise SystemExit(f'{filename}: FAILED')\n"
                "        print(f'{filename}: OK')\n"
                "elif len(args) == 3:\n"
                "    filename = args[2]\n"
                "    digest = hashlib.sha256(Path(filename).read_bytes()).hexdigest()\n"
                "    print(f'{digest}  {filename}')\n"
                "else:\n"
                "    raise SystemExit('unsupported shasum arguments')\n",
            )

            env = os.environ.copy()
            bridge_stub = stub_dir / "bridge-stub"
            bridge_stub.write_bytes(b"bridge-fixture")
            env["THEGN_BRIDGE_BINARY"] = str(bridge_stub)
            env["PATH"] = f"{stub_dir}{os.pathsep}{env.get('PATH', '')}"
            if cargo_target_dir is None:
                env.pop("CARGO_TARGET_DIR", None)
            else:
                env["CARGO_TARGET_DIR"] = str(cargo_target_dir)

            result = subprocess.run(
                ["bash", "-c", extract_recipe_body("release-artifacts")],
                cwd=cwd,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )
            archive = (
                cwd
                / "target"
                / "release-artifacts"
                / f"thegn-{TEST_TAG}-{HOST_TRIPLE}.tar.gz"
            )
            archived_binary = None
            if archive.is_file():
                with tarfile.open(archive, "r:gz") as release_archive:
                    archived_binary = release_archive.extractfile("thegn").read()
            return result, archive.is_file(), archived_binary

    def test_copies_the_binary_from_cargo_target_dir(self):
        with tempfile.TemporaryDirectory() as external_target:
            target_dir = Path(external_target) / "cargo-target"
            result, archive_exists, archived_binary = self._run_recipe(target_dir)

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(archive_exists, result.stderr)
            self.assertEqual(archived_binary, BINARY_BYTES)

    def test_default_target_dir_still_works(self):
        # Positive control: this also passes with the original hard-coded target path.
        result, archive_exists, archived_binary = self._run_recipe()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(archive_exists, result.stderr)
        self.assertEqual(archived_binary, BINARY_BYTES)

    def test_recipe_has_no_hard_coded_cargo_output_path(self):
        for recipe_name in ("release-artifacts", "release-verify"):
            with self.subTest(recipe=recipe_name):
                self.assertNotIn('"target/$target/release', extract_recipe_body(recipe_name))


class ReleaseSmokeRecipeTests(unittest.TestCase):
    def _write_executable(self, path, contents):
        path.write_text(contents)
        path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    def _run_recipe(self, system, *, fail_command=None, candidate_exists=True):
        with tempfile.TemporaryDirectory() as temp_root:
            root = Path(temp_root)
            cwd = root / "checkout"
            stub_dir = root / "stubs"
            (cwd / "scripts").mkdir(parents=True)
            stub_dir.mkdir()
            log = root / "commands.log"
            candidate = cwd / "release-candidate"
            if candidate_exists:
                candidate.write_bytes(b"candidate")
                candidate.chmod(0o755)

            self._write_executable(
                stub_dir / "uname",
                f"#!/bin/sh\nprintf '%s\\n' '{system}'\n",
            )
            self._write_executable(
                cwd / "scripts" / "check-glibc-floor.sh",
                "#!/bin/sh\nprintf 'floor %s\\n' \"$*\" >> \"$COMMAND_LOG\"\n",
            )
            self._write_executable(
                stub_dir / "docker",
                "#!/bin/sh\n"
                "printf 'docker %s\\n' \"$*\" >> \"$COMMAND_LOG\"\n"
                "[ \"${FAIL_COMMAND:-}\" != docker ]\n",
            )
            self._write_executable(
                stub_dir / "sudo",
                "#!/bin/sh\n"
                "printf 'sudo %s\\n' \"$*\" >> \"$COMMAND_LOG\"\n"
                "[ \"${FAIL_COMMAND:-}\" != sudo ]\n",
            )
            env = os.environ.copy()
            env.update(
                {
                    "COMMAND_LOG": str(log),
                    "FAIL_COMMAND": fail_command or "",
                    "PATH": f"{stub_dir}{os.pathsep}{env.get('PATH', '')}",
                }
            )
            body = extract_recipe_body("release-smoke").replace(
                "{{binary}}", str(candidate)
            )
            result = subprocess.run(
                ["bash", "-c", body, "release-smoke", str(candidate)],
                cwd=cwd,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            return result, log.read_text().splitlines() if log.exists() else []

    def test_linux_release_smoke_checks_floor_and_runs_both_container_checks(self):
        result, commands = self._run_recipe("Linux")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any(line.startswith("floor ") and "2.28" in line for line in commands))
        docker_commands = [line for line in commands if line.startswith("docker ")]
        self.assertEqual(len(docker_commands), 3)
        self.assertTrue(any("release-candidate" in line for line in docker_commands))
        self.assertTrue(
            any("test/first-run-smoke-test.sh" in line for line in docker_commands)
        )

    def test_darwin_release_smoke_runs_both_checks_as_nobody(self):
        result, commands = self._run_recipe("Darwin")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sum(line.startswith("sudo ") for line in commands), 2)
        self.assertTrue(all("-u nobody" in line for line in commands))
        self.assertIn("release-candidate", commands[0])
        self.assertIn("test/first-run-smoke-test.sh", commands[1])

    def test_missing_candidate_blocks_release_smoke(self):
        result, commands = self._run_recipe("Linux", candidate_exists=False)

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(commands, [])

    def test_failed_release_smoke_check_stops_the_recipe(self):
        result, commands = self._run_recipe("Darwin", fail_command="sudo")

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(commands), 1)


def _is_release_serve_tcp(row):
    return (
        row[:3] == ["cargo", "nextest", "run"]
        and "--release" in row
        and "serve_tcp_process" in row
    )


@unittest.skipUnless(shutil.which("just"), "just is required to exercise recipe arguments")
class ReleaseGateInvocationTests(unittest.TestCase):
    def _write_executable(self, path, contents):
        path.write_text(contents)
        path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    def _run_gate(self, entrypoint, *, fail=None, candidate=None):
        with tempfile.TemporaryDirectory() as temp_root:
            root = Path(temp_root)
            checkout = root / "checkout"
            stubs = root / "stubs"
            checkout.mkdir()
            stubs.mkdir()
            (checkout / "scripts").mkdir()
            (checkout / "test").mkdir()
            (checkout / "justfile").symlink_to(REPO_ROOT / "justfile")
            log = root / "commands.jsonl"
            real_just = shutil.which("just")

            subprocess.run(["git", "init", "-q"], cwd=checkout, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.invalid"], cwd=checkout, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=checkout, check=True)
            (checkout / "tracked").write_text("fixture\n")
            subprocess.run(["git", "add", "tracked"], cwd=checkout, check=True)
            subprocess.run(["git", "commit", "-qm", "fixture"], cwd=checkout, check=True)
            tip = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=checkout, check=True, capture_output=True, text=True
            ).stdout.strip()

            self._write_executable(
                stubs / "cargo",
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "with open(os.environ['COMMAND_LOG'], 'a') as log: log.write(json.dumps(['cargo', *args]) + '\\n')\n"
                "if args[:2] == ['build', '--release']:\n"
                "    binary = pathlib.Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release' / 'thegn'\n"
                "    binary.parent.mkdir(parents=True, exist_ok=True)\n"
                "    binary.write_text('candidate')\n"
                "    binary.chmod(0o755)\n"
                "if os.environ.get('FAIL_AT') == 'clippy' and args[:1] == ['clippy']: raise SystemExit(1)\n"
                "if os.environ.get('FAIL_AT') == 'nextest' and args[:2] == ['nextest', 'run']: raise SystemExit(1)\n",
            )
            self._write_executable(
                stubs / "just",
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, subprocess, sys\n"
                "args = sys.argv[1:]\n"
                "with open(os.environ['COMMAND_LOG'], 'a') as log: log.write(json.dumps(['just', *args]) + '\\n')\n"
                "if args and os.environ.get('FAIL_AT') == args[0]: raise SystemExit(1)\n"
                # `serve-tcp-release` is not stubbed: it runs against the cargo stub.
                "if args and args[0] in ('check-host-cross', '_test-shell', 'smoke'): raise SystemExit(0)\n"
                "raise SystemExit(subprocess.call([os.environ['REAL_JUST'], '--justfile', 'justfile', *args]))\n",
            )
            self._write_executable(stubs / "uname", "#!/bin/sh\nprintf 'Linux\\n'\n")
            self._write_executable(
                stubs / "docker",
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "with open(os.environ['COMMAND_LOG'], 'a') as log: log.write(json.dumps(['docker', *sys.argv[1:]]) + '\\n')\n"
                "raise SystemExit(1 if os.environ.get('FAIL_AT') == 'docker' else 0)\n",
            )
            self._write_executable(
                checkout / "scripts" / "check-glibc-floor.sh",
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "with open(os.environ['COMMAND_LOG'], 'a') as log: log.write(json.dumps(['glibc', *sys.argv[1:]]) + '\\n')\n",
            )
            (checkout / "test" / "first-run-smoke-test.sh").write_text("#!/bin/sh\nexit 0\n")
            env = os.environ.copy()
            env.update(
                {
                    "COMMAND_LOG": str(log),
                    "FAIL_AT": fail or "",
                    "CARGO_TARGET_DIR": str(root / "external-cargo-target"),
                    "PATH": f"{stubs}{os.pathsep}{env.get('PATH', '')}",
                    "REAL_JUST": real_just,
                }
            )
            if entrypoint == "integration-check":
                args = ["integration-check", "thegn-host", "all()", tip, tip]
            else:
                candidate_path = checkout / "target" / "release" / (candidate or "candidate")
                candidate_path.parent.mkdir(parents=True, exist_ok=True)
                candidate_path.write_text("pre-tag candidate")
                candidate_path.chmod(0o755)
                args = ["release-gate", str(candidate_path.relative_to(checkout))]
            result = subprocess.run(
                [real_just, "--justfile", "justfile", *args],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            commands = (
                [json.loads(line) for line in log.read_text().splitlines()]
                if log.exists()
                else []
            )
            return result, commands

    def test_batch_entrypoint_builds_candidate_and_runs_the_complete_release_gate(self):
        result, commands = self._run_gate("integration-check")

        self.assertEqual(result.returncode, 0, result.stderr)
        cargo = [row[1:] for row in commands if row[0] == "cargo"]
        self.assertIn(
            [
                "build",
                "--release",
                "--locked",
                "-p",
                "thegn-host",
                "--bin",
                "thegn",
                "--features",
                "iroh",
            ],
            cargo,
        )
        release_clippy = [
            row for row in cargo if row[:1] == ["clippy"] and "--locked" in row
        ]
        self.assertEqual(len(release_clippy), 3)

        def release_options(row):
            return row[row.index("-p") + 2 : row.index("--all-targets")]

        self.assertIn(
            ["--no-default-features", "--features", "iroh"],
            map(release_options, release_clippy),
        )
        self.assertIn(["--features", "iroh"], map(release_options, release_clippy))
        self.assertIn(["--no-default-features"], map(release_options, release_clippy))
        self.assertIn(["just", "check-host-cross"], commands)
        self.assertIn(["just", "_test-shell"], commands)
        self.assertIn(["just", "smoke"], commands)
        self.assertIn(["just", "release-gate"], commands)
        self.assertFalse(any(_is_release_serve_tcp(row) for row in commands))
        self.assertNotIn(["just", "serve-tcp-release"], commands)
        docker_runs = [row for row in commands if row[:2] == ["docker", "run"]]
        self.assertEqual(len(docker_runs), 2)
        self.assertTrue(any("target/release/thegn" in row for row in docker_runs))
        self.assertTrue(any("test/first-run-smoke-test.sh" in row for row in docker_runs))
        self.assertTrue(any(row == ["glibc", "target/release/thegn", "2.28"] for row in commands))

    def test_pre_tag_entrypoint_preserves_candidate_as_one_positional_path(self):
        candidate = "candidate ; touch SHOULD_NOT_EXIST"
        result, commands = self._run_gate("release-gate", candidate=candidate)

        self.assertEqual(result.returncode, 0, result.stderr)
        docker_runs = [row for row in commands if row[:2] == ["docker", "run"]]
        self.assertEqual(len(docker_runs), 2)
        self.assertTrue(any(f"target/release/{candidate}" in row for row in docker_runs))
        self.assertTrue(any("test/first-run-smoke-test.sh" in row for row in docker_runs))
        self.assertIn(["just", "_test-shell"], commands)
        self.assertIn(["just", "serve-tcp-release"], commands)
        self.assertIn(["just", "smoke"], commands)
        self.assertTrue(any(_is_release_serve_tcp(row) for row in commands))
        self.assertLess(
            commands.index(["just", "_test-shell"]),
            commands.index(["just", "serve-tcp-release"]),
        )
        self.assertLess(
            commands.index(["just", "serve-tcp-release"]),
            commands.index(["just", "smoke"]),
        )
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text()
        self.assertIn(
            "just release-gate target/x86_64-unknown-linux-gnu/release/thegn", workflow
        )
        self.assertIn(
            "just release-gate target/aarch64-apple-darwin/release/thegn", workflow
        )
        self.assertNotIn("just release-gate binary=", workflow)

    def test_test_shell_no_longer_runs_the_release_profile_test(self):
        # THE-4133: `just test` / pre-push must not pay for a release compile.
        lines = (REPO_ROOT / "justfile").read_text().splitlines()
        header = next(line for line in lines if line.startswith("_test-shell:"))
        self.assertNotIn("serve-tcp-release", header.split(":", 1)[1].split())
        self.assertTrue(any(line.startswith("serve-tcp-release:") for line in lines))

    def test_pre_tag_release_serve_tcp_failure_blocks_release_gate(self):
        result, commands = self._run_gate(
            "release-gate", fail="nextest", candidate="target/release/thegn"
        )
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(["just", "smoke"], commands)

    def test_failures_in_each_release_leg_block_both_entrypoints(self):
        for entrypoint in ("integration-check", "release-gate"):
            for failing_leg in (
                "clippy",
                "check-host-cross",
                "_test-shell",
                "serve-tcp-release",
                "nextest",
                "smoke",
                "docker",
            ):
                if (entrypoint, failing_leg) == ("integration-check", "serve-tcp-release"):
                    continue  # THE-4246: batch callers skip this pre-tag leg.
                with self.subTest(entrypoint=entrypoint, failing_leg=failing_leg):
                    result, _ = self._run_gate(entrypoint, fail=failing_leg)
                    self.assertNotEqual(result.returncode, 0, result.stderr)


@unittest.skipUnless(shutil.which("just"), "just is required to exercise the recipes")
class CheckHostCrossTests(unittest.TestCase):
    HOST_CHECK = ["cargo", "check", "--locked", "-p", "thegn-host", "--all-targets"]
    DARWIN_CHECK = [*HOST_CHECK, "--target", "aarch64-apple-darwin"]
    WINDOWS_CHECK = [*HOST_CHECK, "--target", "x86_64-pc-windows-gnu"]

    def _run(self, recipe, *, system, mingw=False, covered=None, strict=False, fail_target=None, rust_std=(), real_just=False):
        with tempfile.TemporaryDirectory() as temp_root:
            root = Path(temp_root)
            checkout = root / "checkout"
            stubs = root / "stubs"
            checkout.mkdir()
            stubs.mkdir()
            (checkout / "justfile").symlink_to(REPO_ROOT / "justfile")
            log = root / "commands.jsonl"
            for triple in rust_std:
                (root / "sysroot" / "lib" / "rustlib" / triple).mkdir(parents=True)

            logger = (
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "name = os.path.basename(sys.argv[0])\n"
                "with open(os.environ['COMMAND_LOG'], 'a') as log: log.write(json.dumps([name, *sys.argv[1:]]) + '\\n')\n"
                "target = sys.argv[sys.argv.index('--target') + 1] if '--target' in sys.argv else 'native'\n"
                "raise SystemExit(name == 'cargo' and target == os.environ['FAIL_TARGET'])\n"
            )
            scripts = {
                "cargo": logger,
                # Nested recipes (check-wasm, check-android) are not under test.
                **({} if real_just else {"just": logger}),
                "uname": f"#!/bin/sh\nprintf '{system}\\n'\n",
                "rustc": f"#!/bin/sh\nprintf '%s\\n' '{root / 'sysroot'}'\n",
            }
            for name, contents in scripts.items():
                (stubs / name).write_text(contents)
                (stubs / name).chmod(0o755)

            # The suite runs inside `nix develop`, which exports the mingw cc.
            env = {
                key: value
                for key, value in os.environ.items()
                if key != "CC_x86_64_pc_windows_gnu" and not key.startswith("THEGN_CROSS_")
            }
            env.update(
                COMMAND_LOG=str(log),
                FAIL_TARGET=fail_target or "",
                PATH=f"{stubs}{os.pathsep}{env.get('PATH', '')}",
            )
            if mingw:
                env["CC_x86_64_pc_windows_gnu"] = "/bin/true"
            if covered is not None:
                env["THEGN_CROSS_COVERED_ELSEWHERE"] = covered
            if strict:
                env["THEGN_CROSS_STRICT"] = "1"
            result = subprocess.run(
                [shutil.which("just"), "--justfile", "justfile", recipe],
                cwd=checkout,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            commands = (
                [json.loads(line) for line in log.read_text().splitlines()]
                if log.exists()
                else []
            )
            return result, commands

    def test_linux_without_darwin_coverage_fails(self):
        result, commands = self._run("check-host-cross", system="Linux", mingw=True)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FAIL — thegn-host was not typechecked for:", result.stderr)
        self.assertIn("aarch64-apple-darwin", result.stderr)
        self.assertEqual(commands, [self.WINDOWS_CHECK])

    def test_linux_with_darwin_covered_elsewhere_passes(self):
        result, commands = self._run(
            "check-host-cross", system="Linux", mingw=True, covered="aarch64-apple-darwin"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("aarch64-apple-darwin covered elsewhere", result.stderr)
        self.assertEqual(commands, [self.WINDOWS_CHECK])

    def test_darwin_without_mingw_fails(self):
        result, commands = self._run("check-host-cross", system="Darwin")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CC_x86_64_pc_windows_gnu", result.stderr)
        self.assertEqual(commands, [self.DARWIN_CHECK])

    def test_darwin_with_windows_covered_elsewhere_passes(self):
        result, commands = self._run(
            "check-host-cross", system="Darwin", covered="x86_64-pc-windows-gnu"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(commands, [self.DARWIN_CHECK])

    def test_darwin_with_mingw_checks_both(self):
        result, commands = self._run("check-host-cross", system="Darwin", mingw=True)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(commands, [self.DARWIN_CHECK, self.WINDOWS_CHECK])

    def test_a_type_error_on_either_target_fails(self):
        for target in ("aarch64-apple-darwin", "x86_64-pc-windows-gnu"):
            with self.subTest(target=target):
                result, _ = self._run(
                    "check-host-cross", system="Darwin", mingw=True, fail_target=target
                )
                self.assertNotEqual(result.returncode, 0)

    def test_check_cross_gaps_fail_only_in_strict_mode(self):
        darwin, windows = "aarch64-apple-darwin", "x86_64-pc-windows-gnu"
        for gap, rust_std, mingw in (
            ("no mingw cc", (darwin, windows), False),
            ("no windows rust-std", (darwin,), True),
            ("no darwin rust-std", (windows,), True),
        ):
            for strict in (False, True):
                with self.subTest(gap=gap, strict=strict):
                    result, _ = self._run(
                        "check-cross", system="Linux", mingw=mingw, strict=strict, rust_std=rust_std
                    )
                    self.assertEqual(result.returncode != 0, strict, result.stderr)

    def test_strict_check_cross_requires_darwin_host_coverage(self):
        darwin, windows = "aarch64-apple-darwin", "x86_64-pc-windows-gnu"
        leaves_only, _ = self._run(
            "check-cross", system="Linux", mingw=True, strict=True, rust_std=(darwin, windows)
        )
        covered, _ = self._run(
            "check-cross",
            system="Linux",
            mingw=True,
            strict=True,
            covered=darwin,
            rust_std=(darwin, windows),
        )

        self.assertNotEqual(leaves_only.returncode, 0)
        self.assertIn("NOT covered: thegn-host", leaves_only.stderr)
        self.assertEqual(covered.returncode, 0, covered.stderr)

    def test_check_cross_gate_fails_without_host_toolchains(self):
        darwin, windows = "aarch64-apple-darwin", "x86_64-pc-windows-gnu"
        for gap, system, mingw, covered in (
            ("no mingw cc", "Darwin", False, None),
            ("no darwin host coverage", "Linux", True, None),
        ):
            with self.subTest(gap=gap):
                result, _ = self._run(
                    "check-cross-gate",
                    system=system,
                    mingw=mingw,
                    covered=covered,
                    rust_std=(darwin, windows),
                    real_just=True,
                )
                self.assertNotEqual(result.returncode, 0, result.stderr)
        result, _ = self._run(
            "check-cross-gate",
            system="Darwin",
            mingw=True,
            rust_std=(darwin, windows),
            real_just=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_full_gate_runs_the_strict_cross_gate(self):
        justfile = (REPO_ROOT / "justfile").read_text()
        ci = next(line for line in justfile.splitlines() if line.startswith("ci:"))
        self.assertIn(" check-cross-gate ", ci)
        self.assertNotIn(" check-cross ", ci)

    @staticmethod
    def _workflow_job(workflow, job):
        body = workflow.split(f"\n  {job}:\n", 1)[1]
        # Keep the job's final newline: the next job may follow without a blank line.
        return re.split(r"(?<=\n)  [A-Za-z0-9_-]+:\n", body, maxsplit=1)[0]

    @staticmethod
    def _job_condition(job):
        lines = job.split("    if: ", 1)[1].splitlines()
        kept = [lines[0]]
        for line in lines[1:]:
            if not line.startswith("      "):
                break
            kept.append(line)
        return "\n".join(kept)

    def test_ci_covers_each_target_some_job_declares_covered_elsewhere(self):
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text()
        cross = self._workflow_job(workflow, "check-cross")
        darwin = self._workflow_job(workflow, "check-host-darwin")
        self.assertIn("run: nix develop --command just check-host-cross", cross)
        self.assertIn('THEGN_CROSS_STRICT: "1"', cross)
        self.assertIn("THEGN_CROSS_COVERED_ELSEWHERE: aarch64-apple-darwin\n", cross)

        # The job that covers Darwin runs whenever the routine cross gate does,
        # fails the workflow on error, and really executes the host check.
        self.assertEqual(self._job_condition(darwin), self._job_condition(cross))
        self.assertNotIn("extras", self._job_condition(darwin))
        self.assertIn("github.event_name != 'pull_request'", self._job_condition(darwin))
        self.assertNotIn("continue-on-error", darwin)
        self.assertIn("runs-on: macos-15", darwin)
        self.assertIn("just check-host-cross", darwin)
        self.assertIn("THEGN_CROSS_COVERED_ELSEWHERE: x86_64-pc-windows-gnu\n", darwin)

        # The release jobs' own claims stay accurate.
        linux = self._workflow_job(workflow, "release-smoke-linux")
        self.assertIn("THEGN_CROSS_COVERED_ELSEWHERE: aarch64-apple-darwin\n", linux)


if __name__ == "__main__":
    unittest.main()
