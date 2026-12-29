#!/usr/bin/env python3
"""THE-3201 pre-push guard fixtures; stdlib, Git and no build required."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
GUARD = ROOT / "nix/pre-push-merge-base-guard.py"


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("GIT_") and key != "THEGN_ALLOW_UNRELATED_PUSH"
    }
    env.update(
        {
            "HOME": "/tmp/the3201-home",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "PATH": os.environ.get("PATH", ""),
        }
    )
    if extra:
        env.update(extra)
    return env


def run(
    *args: str,
    cwd: Path,
    env: dict[str, str],
    check: bool = True,
    input_text: str | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        list(args),
        cwd=cwd,
        env=env,
        check=check,
        text=True,
        input=input_text,
        capture_output=True,
        timeout=15,
    )


def git(*args: str, cwd: Path, env: dict[str, str]) -> str:
    return run("git", *args, cwd=cwd, env=env).stdout.strip()


def hook_metadata(path: Path) -> tuple[int, int, int, int, int]:
    entry = os.lstat(path)
    return (entry.st_dev, entry.st_ino, entry.st_size, entry.st_mtime_ns, entry.st_ctime_ns)


class PrePushGuardTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="the3201-")
        self.root = Path(self.temporary.name)
        self.env = clean_env({"HOME": str(self.root / "home")})
        (self.root / "home").mkdir()
        self.remote = self.root / "remote.git"
        self.work = self.root / "work"
        run("git", "init", "--bare", str(self.remote), cwd=self.root, env=self.env)
        run("git", "clone", str(self.remote), str(self.work), cwd=self.root, env=self.env)
        git("config", "user.name", "THE-3201 fixture", cwd=self.work, env=self.env)
        git("config", "user.email", "the3201@example.invalid", cwd=self.work, env=self.env)
        (self.work / "README").write_text("main history\n")
        self.commit("main base")
        git("branch", "-M", "main", cwd=self.work, env=self.env)
        git("push", "-u", "origin", "main", cwd=self.work, env=self.env)
        git("fetch", "origin", cwd=self.work, env=self.env)
        self.install_direct_hook()

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def commit(self, message: str) -> None:
        git("add", "-A", cwd=self.work, env=self.env)
        run(
            "git",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
            cwd=self.work,
            env=self.env,
        )

    def install_direct_hook(self) -> None:
        hooks = self.work / ".git/hooks"
        hooks.mkdir(exist_ok=True)
        (self.work / "nix").mkdir()
        shutil.copy2(GUARD, self.work / "nix/pre-push-merge-base-guard.py")
        # Keep the guard untracked so `add -A` never commits it to one
        # branch and a later checkout of another branch removes it.
        with (self.work / ".git/info/exclude").open("a") as exclude:
            exclude.write("/nix/\n")
        hook = hooks / "pre-push"
        hook.write_text(
            "#!/bin/sh\n"
            "# thegn THE-3201 pre-push guard\n"
            "exec python3 nix/pre-push-merge-base-guard.py\n"
        )
        hook.chmod(0o755)

    def make_orphan(self, name: str) -> str:
        git("checkout", "--orphan", name, cwd=self.work, env=self.env)
        git("rm", "-rf", ".", cwd=self.work, env=self.env)
        (self.work / f"{name}.txt").write_text("unrelated\n")
        self.commit(f"{name} orphan")
        return git("rev-parse", "HEAD", cwd=self.work, env=self.env)

    def push_remote_ref_exists(self, ref: str) -> bool:
        result = run(
            "git", "ls-remote", "--exit-code", "origin", ref,
            cwd=self.work, env=self.env, check=False
        )
        return result.returncode == 0

    def test_orphan_ref_refused(self) -> None:
        self.make_orphan("old")
        result = run("git", "push", "origin", "old", cwd=self.work, env=self.env, check=False)
        self.assertNotEqual(result.returncode, 0)
        output = result.stdout + result.stderr
        self.assertIn("refs/heads/old", output)
        self.assertIn("THEGN_ALLOW_UNRELATED_PUSH", output)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old"))

    def test_guard_parser_self_test(self) -> None:
        result = run(sys.executable, str(GUARD), "--self-test", cwd=self.work, env=self.env)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_normal_branch_pushes(self) -> None:
        git("checkout", "-b", "good", "main", cwd=self.work, env=self.env)
        (self.work / "good.txt").write_text("related\n")
        self.commit("good change")
        run("git", "push", "origin", "good", cwd=self.work, env=self.env)
        self.assertTrue(self.push_remote_ref_exists("refs/heads/good"))

    def test_tag_pushes_are_unaffected(self) -> None:
        orphan_sha = self.make_orphan("old")
        git("tag", "light-old", orphan_sha, cwd=self.work, env=self.env)
        git("tag", "-a", "annotated-old", "-m", "old history", orphan_sha, cwd=self.work, env=self.env)
        run("git", "push", "origin", "light-old", cwd=self.work, env=self.env)
        run("git", "push", "origin", "annotated-old", cwd=self.work, env=self.env)
        self.assertTrue(self.push_remote_ref_exists("refs/tags/light-old"))
        self.assertTrue(self.push_remote_ref_exists("refs/tags/annotated-old"))

    def test_override_allows_orphan(self) -> None:
        self.make_orphan("old")
        env = clean_env({"THEGN_ALLOW_UNRELATED_PUSH": "1"})
        run("git", "push", "origin", "old", cwd=self.work, env=env)
        self.assertTrue(self.push_remote_ref_exists("refs/heads/old"))

    def test_multi_ref_names_each_orphan_and_pushes_nothing(self) -> None:
        self.make_orphan("old")
        self.make_orphan("old2")
        git("checkout", "-b", "good", "main", cwd=self.work, env=self.env)
        (self.work / "good.txt").write_text("related\n")
        self.commit("good change")
        result = run(
            "git", "push", "origin", "old", "old2", "good",
            cwd=self.work, env=self.env, check=False
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refs/heads/old", result.stderr)
        self.assertIn("refs/heads/old2", result.stderr)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old"))
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old2"))
        self.assertFalse(self.push_remote_ref_exists("refs/heads/good"))

    def test_branch_deletion_allowed(self) -> None:
        git("checkout", "-b", "good", "main", cwd=self.work, env=self.env)
        run("git", "push", "origin", "good", cwd=self.work, env=self.env)
        run("git", "push", "origin", ":good", cwd=self.work, env=self.env)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/good"))

    def test_missing_origin_main_requires_override(self) -> None:
        orphan_sha = self.make_orphan("old")
        git("update-ref", "-d", "refs/remotes/origin/main", cwd=self.work, env=self.env)
        git("tag", "orphan-tag", orphan_sha, cwd=self.work, env=self.env)
        run("git", "push", "origin", "orphan-tag", cwd=self.work, env=self.env)
        git("checkout", "-b", "good", "main", cwd=self.work, env=self.env)
        # Without origin/main even a related branch cannot be verified, so
        # it needs the override too; deleting it afterwards stays exempt.
        refused = run("git", "push", "origin", "good", cwd=self.work, env=self.env, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/good"))
        override = dict(self.env, THEGN_ALLOW_UNRELATED_PUSH="1")
        run("git", "push", "origin", "good", cwd=self.work, env=override)
        run("git", "push", "origin", ":refs/heads/good", cwd=self.work, env=self.env)
        result = run("git", "push", "origin", "old", cwd=self.work, env=self.env, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot verify history", result.stderr)
        self.assertIn("THEGN_ALLOW_UNRELATED_PUSH", result.stderr)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old"))

    def test_divergent_local_main_does_not_replace_origin_main(self) -> None:
        orphan_sha = self.make_orphan("old")
        git("update-ref", "refs/heads/main", orphan_sha, cwd=self.work, env=self.env)
        result = run("git", "push", "origin", "old", cwd=self.work, env=self.env, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refs/heads/old", result.stderr)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old"))

    def test_tagged_orphan_renamed_as_branch_is_refused(self) -> None:
        orphan_sha = self.make_orphan("old")
        git("tag", "old-tag", orphan_sha, cwd=self.work, env=self.env)
        run("git", "push", "origin", "old-tag", cwd=self.work, env=self.env)
        result = run(
            "git", "push", "origin", "refs/tags/old-tag:refs/heads/old",
            cwd=self.work, env=self.env, check=False
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refs/heads/old", result.stderr)
        self.assertTrue(self.push_remote_ref_exists("refs/tags/old-tag"))
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old"))

    def test_prek_env_mode(self) -> None:
        orphan_sha = self.make_orphan("old")
        check_env = clean_env(
            {
                "PRE_COMMIT_LOCAL_BRANCH": "refs/heads/old",
                "PRE_COMMIT_TO_REF": orphan_sha,
                "PRE_COMMIT_REMOTE_BRANCH": "refs/heads/old",
            }
        )
        refused = run(
            sys.executable, str(GUARD), cwd=self.work, env=check_env,
            check=False, input_text=""
        )
        self.assertNotEqual(refused.returncode, 0)
        check_env["PRE_COMMIT_TO_REF"] = git("rev-parse", "refs/heads/main", cwd=self.work, env=self.env)
        allowed = run(sys.executable, str(GUARD), cwd=self.work, env=check_env, input_text="")
        self.assertEqual(allowed.returncode, 0, allowed.stderr)

    def test_real_prek(self) -> None:
        prek = shutil.which("prek")
        if prek is None:
            self.skipTest("prek is not available in this environment")
        source_config = os.environ.get("THEGN_PRE_COMMIT_CONFIG")
        if not source_config or not Path(source_config).is_file():
            self.skipTest("run in the development shell to exercise its generated hook config")
        config = self.work / ".pre-commit-config.yaml"
        shutil.copyfile(source_config, config)
        run(
            prek, "install", "-c", str(config), "-t", "pre-push",
            cwd=self.work, env=self.env
        )
        migrated = self.work / ".git/hooks/pre-push.legacy"
        self.assertTrue(migrated.is_file())
        self.assertIn("thegn THE-3201 pre-push guard", migrated.read_text())
        orphan_sha = self.make_orphan("old")
        refused = run(
            "git", "push", "origin", "old", cwd=self.work,
            env=clean_env({**self.env, "SKIP": "clippy,cargo-test,smoke,treefmt"}),
            check=False
        )
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("refs/heads/old", refused.stdout + refused.stderr)

        git("tag", "old-tag", orphan_sha, cwd=self.work, env=self.env)
        tag_push = run(
            "git", "push", "origin", "old-tag", cwd=self.work,
            env=clean_env({**self.env, "SKIP": "clippy,cargo-test,smoke,treefmt"}),
            check=False
        )
        self.assertEqual(tag_push.returncode, 0, tag_push.stdout + tag_push.stderr)
        renamed = run(
            "git", "push", "origin", "refs/tags/old-tag:refs/heads/from-old-tag",
            cwd=self.work,
            env=clean_env({**self.env, "SKIP": "clippy,cargo-test,smoke,treefmt"}),
            check=False
        )
        self.assertNotEqual(renamed.returncode, 0)
        self.assertIn("refs/heads/from-old-tag", renamed.stdout + renamed.stderr)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/from-old-tag"))

        self.make_orphan("old2")
        git("checkout", "-b", "good", "main", cwd=self.work, env=self.env)
        (self.work / "good.txt").write_text("related\n")
        self.commit("good change")
        mixed = run(
            "git", "push", "origin", "old", "old2", "good", cwd=self.work,
            env=clean_env({**self.env, "SKIP": "clippy,cargo-test,smoke,treefmt"}),
            check=False
        )
        self.assertNotEqual(mixed.returncode, 0)
        self.assertIn("refs/heads/old", mixed.stdout + mixed.stderr)
        self.assertIn("refs/heads/old2", mixed.stdout + mixed.stderr)
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old"))
        self.assertFalse(self.push_remote_ref_exists("refs/heads/old2"))
        self.assertFalse(self.push_remote_ref_exists("refs/heads/good"))
        normal = run(
            "git", "push", "origin", "good", cwd=self.work,
            env=clean_env({**self.env, "SKIP": "clippy,cargo-test,smoke,treefmt"}),
            check=False
        )
        self.assertEqual(normal.returncode, 0, normal.stdout + normal.stderr)
        self.assertTrue(self.push_remote_ref_exists("refs/heads/good"))

    def test_composed_dev_shell_entry_preserves_existing_hook(self) -> None:
        nix = shutil.which("nix")
        if nix is None:
            self.skipTest("nix is not available; this fixture runs on the Linux VM")
        hooks = self.work / ".git/hooks"
        sentinel_hook = hooks / "pre-existing-foreign-hook"
        sentinel_hook.write_text("#!/bin/sh\nexit 0\n")
        sentinel_hook.chmod(0o755)
        before = (
            hook_metadata(hooks),
            {path.name: hook_metadata(path) for path in hooks.iterdir()},
        )
        result = subprocess.run(
            [nix, "develop", str(ROOT), "--command", "sh", "-c", "true"],
            cwd=self.work,
            env=self.env,
            check=False,
            text=True,
            capture_output=True,
            timeout=120,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        after = (
            hook_metadata(hooks),
            {path.name: hook_metadata(path) for path in hooks.iterdir()},
        )
        self.assertEqual(after, before)


class ShellHookTest(unittest.TestCase):
    def test_dev_shell_hook_does_not_install_into_git_hooks(self) -> None:
        flake = (ROOT / "flake.nix").read_text()
        precommit = flake.split("      preCommit = git-hooks.lib.", 1)[1].split("      # The one hook-adjacent", 1)[0]
        self.assertIn("install.enable = false;", precommit)
        # Other shells also start their hook with devShellHook; check the default one.
        default_shell = flake.split("      devShells.default = pkgs.mkShell {\n", 1)[1].split("\n      };", 1)[0]
        shell_hook = default_shell.split("        shellHook = devShellHook", 1)[1].split("\n", 1)[0]
        dev_shell_body = flake.split("      devShellHook = ''\n", 1)[1].split("\n      '';", 1)[0]
        self.assertIn("preCommit.shellHook", shell_hook)
        self.assertNotIn(".git/hooks", shell_hook)
        self.assertNotIn(".git/hooks", dev_shell_body)
        self.assertNotIn("no-unrelated-push", precommit)

        with tempfile.TemporaryDirectory(prefix="the3201-shell-hook-") as temporary:
            repo = Path(temporary)
            env = clean_env({"HOME": str(repo / "home")})
            (repo / "home").mkdir()
            run("git", "init", "-q", cwd=repo, env=env)
            hooks = repo / ".git/hooks"
            before = {path.name: path.read_bytes() for path in hooks.iterdir()}
            source = flake.split("      hookExtras = ''\n", 1)[1].split("\n      '';", 1)[0]
            source = source.replace("${pkgs.python3}/bin/python3", sys.executable)
            source = source.replace(
                "${./nix/detect-legacy-post-checkout.py}",
                str(ROOT / "nix/detect-legacy-post-checkout.py"),
            )
            source = source.replace("''${", "${")
            run("sh", "-c", source, cwd=repo, env={**env, "CI": ""})
            after = {path.name: path.read_bytes() for path in hooks.iterdir()}
            self.assertEqual(after, before)


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        run(sys.executable, str(GUARD), "--self-test", cwd=ROOT, env=clean_env())
        print("THE-3201 pure parser self-test passed")
    else:
        unittest.main()
