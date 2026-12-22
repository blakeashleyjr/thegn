#!/usr/bin/env python3
"""Exercise the production build script in real, dependency-free Cargo builds."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parent.parent


class MetadataTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="thegn-metadata-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "CARGO_"))}
        self.env.update(RUSTC_WRAPPER="", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                        GIT_AUTHOR_NAME="Fixture", GIT_COMMITTER_NAME="Fixture",
                        GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid",
                        CARGO_TARGET_DIR=str(self.root / "target"))
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.command(self.repo, "git", "init", "-b", "main")
        self.package(self.repo)
        self.command(self.repo, "git", "add", ".")
        self.command(self.repo, "git", "commit", "-m", "initial")

    def package(self, root):
        package = root / "crates/thegn-host"
        (package / "src").mkdir(parents=True)
        (root / "Cargo.toml").write_text('[workspace]\nmembers=["crates/thegn-host"]\nresolver="2"\n')
        (package / "Cargo.toml").write_text('[package]\nname="identity-fixture"\nversion="0.1.0"\nedition="2024"\n')
        (package / "src/main.rs").write_text('fn main() { println!("{}|{}", env!("THEGN_GIT_SHA"), env!("THEGN_BUILD_TIME")); }\n')
        shutil.copy2(ROOT / "crates/thegn-host/build.rs", package / "build.rs")

    def command(self, cwd, *args, env=None):
        return subprocess.run(args, cwd=cwd, env=env or self.env, check=True,
                              capture_output=True, text=True, timeout=60)

    def build(self, root, fresh=False, env=None):
        result = self.command(root, "cargo", "build", "--offline", "-v", env=env)
        if fresh:
            self.assertIn("Fresh identity-fixture", result.stderr, result.stderr)
            self.assertNotIn("Compiling identity-fixture", result.stderr)
        output = self.command(root, str(self.root / "target/debug/identity-fixture")).stdout.strip()
        return output.split("|")[0]

    def head(self, root):
        return self.command(root, "git", "rev-parse", "--short", "HEAD").stdout.strip()

    def logged_git_env(self, log):
        wrapper = self.root / "git-wrapper"
        wrapper.mkdir(exist_ok=True)
        git = shutil.which("git")
        self.assertIsNotNone(git)

        def quote(path):
            return "'" + str(path).replace("'", "'\\''") + "'"

        script = wrapper / "git"
        script.write_text(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> {quote(log)}\n"
            f"exec {quote(git)} \"$@\"\n"
        )
        script.chmod(0o755)
        env = dict(self.env)
        env["PATH"] = str(wrapper) + os.pathsep + self.env.get("PATH", "")
        return env

    def force_build_script(self, root):
        build_rs = root / "crates/thegn-host/build.rs"
        stamp = max(time.time_ns(), build_rs.stat().st_mtime_ns) + 1_000_000_000
        os.utime(build_rs, ns=(stamp, stamp))

    def test_main_ref_packing_switch_and_detached(self):
        self.assertEqual(self.build(self.repo), self.head(self.repo))
        self.build(self.repo, fresh=True)
        self.command(self.repo, "git", "commit", "--allow-empty", "-m", "metadata only")
        self.assertEqual(self.build(self.repo), self.head(self.repo))
        self.command(self.repo, "git", "pack-refs", "--all", "--prune")
        self.assertEqual(self.build(self.repo), self.head(self.repo))
        self.build(self.repo, fresh=True)
        self.command(self.repo, "git", "commit", "--allow-empty", "-m", "packed to loose")
        self.assertEqual(self.build(self.repo), self.head(self.repo))
        self.command(self.repo, "git", "checkout", "-b", "other", "HEAD~1")
        self.assertEqual(self.build(self.repo), self.head(self.repo))
        self.command(self.repo, "git", "checkout", "--detach", "main")
        self.assertEqual(self.build(self.repo), self.head(self.repo))
        self.build(self.repo, fresh=True)

    def test_linked_worktree_and_outer_hook_environment(self):
        linked = self.root / "linked"
        self.command(self.repo, "git", "worktree", "add", "-b", "linked", str(linked))
        self.command(linked, "git", "commit", "--allow-empty", "-m", "linked identity")
        hostile = dict(self.env, GIT_DIR=str(self.repo / ".git"), GIT_WORK_TREE=str(self.repo))
        self.assertEqual(self.build(linked, env=hostile), self.head(linked))
        self.build(linked, fresh=True, env=hostile)
        self.command(linked, "git", "commit", "--allow-empty", "-m", "advance")
        self.assertEqual(self.build(linked, env=hostile), self.head(linked))
        self.build(linked, fresh=True, env=hostile)

    def test_build_script_git_spawn_budget(self):
        log = self.root / "git.log"
        env = self.logged_git_env(log)
        self.assertEqual(self.build(self.repo, env=env), self.head(self.repo))
        self.assertLessEqual(len(log.read_text().splitlines()), 3)
        self.command(self.repo, "git", "checkout", "--detach", "main")
        log.write_text("")
        self.force_build_script(self.repo)
        self.assertEqual(self.build(self.repo, env=env), self.head(self.repo))
        self.assertLessEqual(len(log.read_text().splitlines()), 3)

    def test_separate_git_directory_with_trailing_space(self):
        separate = self.root / "separate"
        gitdir = self.root / "metadata "
        self.command(
            self.root,
            "git",
            "init",
            "-b",
            "main",
            f"--separate-git-dir={gitdir}",
            str(separate),
        )
        self.package(separate)
        self.command(separate, "git", "add", ".")
        self.command(separate, "git", "commit", "-m", "initial")
        self.assertEqual(self.build(separate), self.head(separate))
        self.build(separate, fresh=True)
        self.command(separate, "git", "commit", "--allow-empty", "-m", "metadata only")
        self.assertEqual(self.build(separate), self.head(separate))
        self.build(separate, fresh=True)

    @unittest.skipIf(os.name == "nt", "colon in fixture path is not valid on Windows")
    def test_git_path_with_newline_cannot_inject_cargo_directives(self):
        fake_bin = self.root / "fake-bin"
        fake_bin.mkdir()
        fake_git = fake_bin / "git"
        fake_git.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "args = sys.argv[1:]\n"
            "if args[:1] == ['rev-parse'] and '--git-path' in args:\n"
            "    name = args[args.index('--git-path') + 1]\n"
            "    print(os.environ['FAKE_GIT_HEAD'] if name == 'HEAD' else os.environ['FAKE_GIT_PACKED'])\n"
            "    sys.exit(0)\n"
            "if args[:2] == ['rev-parse', '--short']:\n"
            "    print('abc123')\n"
            "    sys.exit(0)\n"
            "sys.exit(1)\n"
        )
        fake_git.chmod(0o755)
        weird = self.root / "head\ncargo:warning=INJECTED\nx"
        weird.write_text("ref: refs/heads/main\n")
        custom = dict(
            self.env,
            PATH=str(fake_bin) + os.pathsep + os.environ.get("PATH", ""),
            FAKE_GIT_HEAD=str(weird),
            FAKE_GIT_PACKED=str(self.root / "packed-refs"),
        )
        result = self.command(self.repo, "cargo", "build", "--offline", "-v", env=custom)
        self.assertNotIn("INJECTED", result.stderr, result.stderr)
        output = self.command(
            self.repo, str(self.root / "target/debug/identity-fixture")
        ).stdout.strip()
        self.assertEqual(output.split("|")[0], "abc123")

    @unittest.skipIf(os.name == "nt", "colon in fixture path is not valid on Windows")
    def test_git_environment_scrub_is_case_insensitive(self):
        fake_bin = self.root / "fake-bin"
        fake_bin.mkdir()
        fake_git = fake_bin / "git"
        fake_git.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "args = sys.argv[1:]\n"
            "if args[:1] == ['rev-parse'] and '--git-path' in args:\n"
            "    print('/nonexistent/thegn-fake-git-path')\n"
            "    sys.exit(0)\n"
            "if args[:2] == ['rev-parse', '--short']:\n"
            "    hostile = any(k.lower() == 'git_dir' for k in os.environ)\n"
            "    print('evil' if hostile else 'abc123')\n"
            "    sys.exit(0)\n"
            "sys.exit(1)\n"
        )
        fake_git.chmod(0o755)
        custom = dict(
            self.env,
            PATH=str(fake_bin) + os.pathsep + os.environ.get("PATH", ""),
            git_dir="/outer/repo",
        )
        self.command(self.repo, "cargo", "build", "--offline", "-v", env=custom)
        output = self.command(
            self.repo, str(self.root / "target/debug/identity-fixture")
        ).stdout.strip()
        self.assertEqual(output.split("|")[0], "abc123")

    def test_archive_stays_fresh_without_git_metadata(self):
        archive = self.root / "archive"
        self.package(archive)
        self.assertEqual(self.build(archive), "")
        self.assertEqual(self.build(archive, fresh=True), "")


if __name__ == "__main__":
    unittest.main()
