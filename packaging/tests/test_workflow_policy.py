from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml


ROOT = Path(__file__).resolve().parents[2]


def read_workflow(name: str) -> dict:
    with (ROOT / ".github" / "workflows" / name).open(encoding="utf-8") as handle:
        workflow = yaml.safe_load(handle)
    if not isinstance(workflow, dict):
        raise AssertionError(f"{name} is not a YAML mapping")
    return workflow


class WorkflowPolicyTests(unittest.TestCase):
    def test_publication_broker_and_target_credentials_are_isolated(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        broker = jobs["upload"]
        self.assertEqual(
            {"contents": "write", "id-token": "write", "attestations": "write"},
            broker["permissions"],
        )
        broker_text = "\n".join(
            json.dumps(step, sort_keys=True) for step in broker["steps"]
        )
        for credential in (
            "HOMEBREW_TAP_DEPLOY_KEY",
            "AUR_DEPLOY_KEY",
            "RELEASE_LEDGER_TOKEN",
        ):
            self.assertNotIn(credential, broker_text)

        publishers = {
            "publish-homebrew": "HOMEBREW_TAP_DEPLOY_KEY",
            "publish-aur": "AUR_DEPLOY_KEY",
        }
        for job_name, target_credential in publishers.items():
            job = jobs[job_name]
            with self.subTest(job=job_name):
                self.assertEqual("read", job["permissions"]["contents"])
                self.assertNotIn("id-token", job["permissions"])
                self.assertEqual("read", job["permissions"]["attestations"])
                steps_text = "\n".join(
                    json.dumps(step, sort_keys=True) for step in job["steps"]
                )
                other_credential = (
                    "AUR_DEPLOY_KEY"
                    if target_credential == "HOMEBREW_TAP_DEPLOY_KEY"
                    else "HOMEBREW_TAP_DEPLOY_KEY"
                )
                self.assertIn(target_credential, steps_text)
                self.assertNotIn(other_credential, steps_text)

    def test_external_publication_completion_requires_both_targets(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        saga = jobs["publication-saga"]
        self.assertCountEqual(["publish-homebrew", "publish-aur"], saga["needs"])
        writer = next(
            step for step in saga["steps"]
            if step.get("name") == "Write read-only cross-target saga ledger"
        )
        self.assertIn("needs.publish-homebrew.result", str(writer["env"]))
        self.assertIn("needs.publish-aur.result", str(writer["env"]))
        reconcile = next(
            step for step in saga["steps"]
            if step.get("name") == "Reconcile both registry tips and durable receipts"
        )
        self.assertIn("publication-reconcile", reconcile["run"])
        self.assertIn("$HOMEBREW_REPOSITORY", reconcile["run"])
        fail_closed = next(
            step for step in saga["steps"]
            if step.get("name") == "Fail on incomplete or ambiguous publication state"
        )
        self.assertIn('[ "$state" = complete ]', fail_closed["run"])
        self.assertIn('[ "$reconciled" = complete ]', fail_closed["run"])
        self.assertIn("inspect the saga ledger and reconcile both targets", fail_closed["run"])

    def test_release_reads_retry_transient_github_failures_only(self) -> None:
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            gh = bindir / "gh"
            gh.write_text(
                "#!/usr/bin/env bash\n"
                'count=0; [[ ! -f "$COUNT_PATH" ]] || count=$(cat "$COUNT_PATH")\n'
                'count=$((count + 1)); echo "$count" > "$COUNT_PATH"\n'
                'if ((count <= FAILURES)); then echo "$FAILURE_TEXT" >&2; exit 1; fi\n'
                'echo "read succeeded"\n',
                encoding="utf-8",
            )
            gh.chmod(0o755)
            sleeper = bindir / "sleep"
            sleeper.write_text("#!/usr/bin/env bash\necho \"$1\" >> \"$SLEEP_PATH\"\n", encoding="utf-8")
            sleeper.chmod(0o755)
            environment = os.environ.copy()
            environment.update(
                {
                    "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                    "COUNT_PATH": str(root / "count"),
                    "SLEEP_PATH": str(root / "sleeps"),
                    "FAILURES": "2",
                    "FAILURE_TEXT": "error connecting to api.github.com",
                }
            )
            transient = subprocess.run(
                ["bash", str(ROOT / ".github/scripts/gh-retry.sh"), "gh", "api", "repos/example/repo"],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(0, transient.returncode, transient.stderr)
            self.assertEqual("read succeeded\n", transient.stdout)
            self.assertEqual(["1", "2"], (root / "sleeps").read_text(encoding="utf-8").splitlines())

            (root / "count").unlink()
            (root / "sleeps").unlink()
            environment.update({"FAILURES": "5", "FAILURE_TEXT": "HTTP 404: not found"})
            terminal = subprocess.run(
                ["bash", str(ROOT / ".github/scripts/gh-retry.sh"), "gh", "api", "repos/example/repo"],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(0, terminal.returncode)
            self.assertEqual(["1"], (root / "count").read_text(encoding="utf-8").splitlines())
            self.assertFalse((root / "sleeps").exists())

    def test_release_download_retry_discards_partial_attempt_files(self) -> None:
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            gh = bindir / "gh"
            gh.write_text(
                "#!/usr/bin/env bash\n"
                'count=0; [[ ! -f "$COUNT_PATH" ]] || count=$(cat "$COUNT_PATH")\n'
                'count=$((count + 1)); echo "$count" > "$COUNT_PATH"\n'
                'while (($#)); do [[ $1 != --dir ]] || { destination=$2; break; }; shift; done\n'
                'if ((count == 1)); then touch "$destination/partial"; echo "TLS handshake timeout" >&2; exit 1; fi\n'
                'echo complete > "$destination/asset.tar.gz"\n',
                encoding="utf-8",
            )
            gh.chmod(0o755)
            sleeper = bindir / "sleep"
            sleeper.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
            sleeper.chmod(0o755)
            destination = root / "assets"
            environment = os.environ.copy()
            environment.update(
                {
                    "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                    "COUNT_PATH": str(root / "count"),
                }
            )
            result = subprocess.run(
                [
                    "bash",
                    str(ROOT / ".github/scripts/download-release-assets.sh"),
                    "v1.2.3",
                    str(destination),
                ],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(0, result.returncode, result.stderr)
            self.assertEqual(["asset.tar.gz"], sorted(path.name for path in destination.iterdir()))

    def test_release_read_retry_refuses_mutating_commands(self) -> None:
        commands = (
            ["gh", "api", "--method", "POST", "repos/example/repo/releases"],
            ["gh", "api", "repos/example/repo/releases", "--field", "tag_name=v1"],
            ["gh", "api", "repos/example/repo/releases", "--raw-field", "tag_name=v1"],
        )
        for command in commands:
            with self.subTest(command=command):
                result = subprocess.run(
                    ["bash", str(ROOT / ".github/scripts/gh-retry.sh"), *command],
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(2, result.returncode)
                self.assertIn("only accepts idempotent GET", result.stderr)

    def test_release_alpha_retries_the_same_run_and_stops_on_failed_completion(self) -> None:
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            gh = bindir / "gh"
            gh.write_text(
                "#!/usr/bin/env bash\n"
                'printf "%s\\n" "$*" >> "$GH_LOG"\n'
                'count=0; [[ ! -f "$COUNT_PATH" ]] || count=$(cat "$COUNT_PATH")\n'
                'count=$((count + 1)); echo "$count" > "$COUNT_PATH"\n'
                'if ((count == 1)); then echo "error connecting to api.github.com" >&2; exit 1; fi\n'
                'if ((count == 2)); then echo "TLS handshake timeout" >&2; exit 1; fi\n'
                'if [[ "$GH_CASE" == failed ]]; then printf "completed\\tfailure\\n"; else printf "completed\\tsuccess\\n"; fi\n',
                encoding="utf-8",
            )
            gh.chmod(0o755)
            environment = os.environ.copy()
            environment.update(
                {
                    "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                    "GH_LOG": str(root / "gh.log"),
                    "COUNT_PATH": str(root / "count"),
                    "GH_CASE": "success",
                    "RELEASE_POLL_INTERVAL": "0",
                }
            )
            success = subprocess.run(
                ["python3", str(ROOT / "scripts/release-alpha.py"), "watch", "123456"],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(0, success.returncode, success.stderr)
            calls = (root / "gh.log").read_text(encoding="utf-8").splitlines()
            self.assertEqual(3, len(calls))
            self.assertTrue(all(call.startswith("run view 123456 ") for call in calls))

            (root / "count").unlink()
            (root / "gh.log").unlink()
            environment["GH_CASE"] = "failed"
            failed = subprocess.run(
                ["python3", str(ROOT / "scripts/release-alpha.py"), "watch", "789"],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(1, failed.returncode)
            self.assertEqual(3, len((root / "gh.log").read_text(encoding="utf-8").splitlines()))
            self.assertIn("concluded failure", failed.stderr)

    def test_pre_push_gate_reports_failed_test_from_the_full_log(self) -> None:
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            environment = os.environ.copy()
            environment["THEGN_GATE_LOG_DIR"] = str(root / "logs")
            result = subprocess.run(
                [
                    "bash",
                    str(ROOT / "scripts/pre-push-test-gate.sh"),
                    "bash",
                    "-c",
                    "printf '%s\\n' 'FAIL [  0.100s] thegn_core::tests::full_log_regression'; echo stderr-marker >&2; for i in {1..65}; do echo output-$i; done; exit 7",
                ],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(7, result.returncode)
            self.assertIn("thegn_core::tests::full_log_regression", result.stderr)
            logs = list((root / "logs").glob("*.log"))
            self.assertEqual(1, len(logs))
            content = logs[0].read_text(encoding="utf-8")
            self.assertIn("output-65", content)
            self.assertIn("stderr-marker", content)
            self.assertIn("thegn_core::tests::full_log_regression", content)

    def test_run_blocks_do_not_interpolate_untrusted_or_secret_expressions(self) -> None:
        forbidden = ("${{ github.event.inputs", "${{ inputs.", "${{ secrets.", "${{ steps.")
        for name in ("release.yml", "sandbox-image.yml"):
            workflow = read_workflow(name)
            for job_name, job in workflow["jobs"].items():
                for step in job.get("steps", []):
                    script = step.get("run", "")
                    if not isinstance(script, str):
                        continue
                    with self.subTest(workflow=name, job=job_name, step=step.get("name")):
                        for expression in forbidden:
                            self.assertNotIn(expression, script)

    def test_release_source_checkouts_use_admitted_sha(self) -> None:
        workflow = read_workflow("release.yml")
        expected = "${{ needs.admit.outputs.sha }}"
        for job_name in ("bridge", "build", "upload", "completions", "package", "verify-manifest"):
            checkouts = [
                step
                for step in workflow["jobs"][job_name]["steps"]
                if step.get("uses", "").startswith("actions/checkout@")
                and step.get("with", {}).get("path") != "trusted-workflow"
            ]
            self.assertTrue(checkouts, f"{job_name} must check out admitted source")
            for step in checkouts:
                self.assertEqual(expected, step.get("with", {}).get("ref"))

    def test_build_jobs_stage_retry_helpers_from_trusted_workflow_before_tag_checkout(self) -> None:
        workflow = read_workflow("release.yml")
        for job_name in ("build", "upload", "package", "verify-manifest"):
            steps = workflow["jobs"][job_name]["steps"]
            trusted_index = next(
                index
                for index, step in enumerate(steps)
                if step.get("uses", "").startswith("actions/checkout@")
                and step.get("with", {}).get("path") == "trusted-workflow"
            )
            stage_index = next(
                index
                for index, step in enumerate(steps)
                if step.get("name") == "Stage trusted release retry helper"
            )
            source_index = next(
                index
                for index, step in enumerate(steps)
                if step.get("uses", "").startswith("actions/checkout@")
                and step.get("with", {}).get("path") != "trusted-workflow"
            )
            with self.subTest(job=job_name):
                self.assertEqual("${{ needs.admit.outputs.workflow_sha }}", steps[trusted_index]["with"]["ref"])
                self.assertLess(trusted_index, stage_index)
                self.assertLess(stage_index, source_index)
                self.assertEqual("${{ needs.admit.outputs.sha }}", steps[source_index]["with"]["ref"])
                self.assertIn("gh-retry.sh", steps[stage_index]["run"])

    def test_server_image_smoke_gates_artifact_retention(self) -> None:
        steps = read_workflow("release.yml")["jobs"]["server-image"]["steps"]
        build_index = next(
            index for index, step in enumerate(steps) if step.get("name") == "Build versioned OCI archive"
        )
        smoke_indexes = [
            index
            for index, step in enumerate(steps)
            if step.get("run", "").strip() == "bash test/server-image-smoke.sh"
        ]
        upload_indexes = [
            index
            for index, step in enumerate(steps)
            if step.get("uses", "").startswith("actions/upload-artifact@")
        ]
        self.assertEqual(1, len(smoke_indexes))
        self.assertEqual(1, len(upload_indexes))
        self.assertLess(build_index, smoke_indexes[0])
        self.assertLess(smoke_indexes[0], upload_indexes[0])
        # A failing smoke stops the upload only while neither step opts out.
        for index in (smoke_indexes[0], upload_indexes[0]):
            self.assertNotIn("continue-on-error", steps[index])
            self.assertNotIn("if", steps[index])

    def test_external_publication_uses_trusted_workflow_checkout(self) -> None:
        workflow = read_workflow("release.yml")
        for job_name in ("publish-homebrew", "publish-aur", "aur-srcinfo"):
            checkouts = [
                step
                for step in workflow["jobs"][job_name]["steps"]
                if step.get("uses", "").startswith("actions/checkout@")
            ]
            with self.subTest(job=job_name):
                self.assertEqual(1, len(checkouts))
                self.assertEqual("${{ github.sha }}", checkouts[0].get("with", {}).get("ref"))
                steps = workflow["jobs"][job_name]["steps"]
                checkout_index = steps.index(checkouts[0])
                helper_index = next(
                    index
                    for index, step in enumerate(steps)
                    if "$GITHUB_WORKSPACE/.github/scripts/" in step.get("run", "")
                )
                self.assertLess(checkout_index, helper_index)
                ruleset_indexes = [
                    index
                    for index, step in enumerate(steps)
                    if step.get("name") == "Verify the active publication ledger ruleset"
                ]
                if job_name != "aur-srcinfo":
                    self.assertEqual(1, len(ruleset_indexes))
                for ruleset_index in ruleset_indexes:
                    self.assertLess(checkout_index, ruleset_index)

    def test_no_workflow_trusts_first_seen_host_keys(self) -> None:
        for path in sorted((ROOT / ".github" / "workflows").rglob("*.yml")):
            content = path.read_text(encoding="utf-8")
            with self.subTest(workflow=path.name):
                self.assertNotIn("accept-new", content)
                self.assertNotIn("StrictHostKeyChecking=no", content)

    def test_external_publication_pins_host_keys(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name in ("publish-homebrew", "publish-aur"):
            steps = jobs[job_name]["steps"]
            ssh_scripts = [
                step.get("run", "")
                for step in steps
                if "ssh -i" in step.get("run", "")
            ]
            with self.subTest(job=job_name):
                self.assertTrue(ssh_scripts, "publication must contain SSH commands")
                for script in ssh_scripts:
                    for required in (
                        "StrictHostKeyChecking=yes",
                        "UserKnownHostsFile=",
                        ".github/known_hosts",
                        "GlobalKnownHostsFile=/dev/null",
                    ):
                        with self.subTest(required=required):
                            self.assertIn(required, script)

    def test_external_publishers_reverify_signed_identity_before_keys(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        helper = (ROOT / ".github" / "scripts" / "verify-release-publication-identity.sh").read_text(
            encoding="utf-8"
        )
        for job_name in ("publish-homebrew", "publish-aur"):
            job = jobs[job_name]
            steps = job.get("steps", [])
            names = [step.get("name") for step in steps]
            identity_index = names.index("Re-verify immutable release identity before publication")
            key_index = names.index(
                "Materialize Homebrew deploy key"
                if job_name == "publish-homebrew"
                else "Materialize AUR deploy key"
            )
            step_script = steps[identity_index].get("run", "")
            with self.subTest(job=job_name):
                self.assertLess(identity_index, key_index)
                self.assertEqual("read", job.get("permissions", {}).get("actions"))
                # GITHUB_TOKEN stays read-only: ledger writes use the dedicated
                # RELEASE_LEDGER_TOKEN, gated by the verified ledger ruleset.
                self.assertEqual("read", job.get("permissions", {}).get("contents"))
                self.assertIn("Verify the active publication ledger ruleset", names[:key_index])
                self.assertIn(".github/scripts/verify-release-publication-identity.sh", step_script)
                for required in (
                    "actions/runs/$run_id",
                    'git -C "$GITHUB_WORKSPACE" ls-remote origin',
                    "gh attestation verify",
                    "--source-digest \"$run_head_sha\"",
                    "verify-publication-identity",
                    '[[ ${GITHUB_REF:-} == refs/heads/main ]]',
                    'workflow_checkout_sha == "$expected_workflow_sha"',
                    "--tag-object",
                    "--commit",
                ):
                    self.assertIn(required, helper)

    def test_publish_release_is_serialized_and_verifies_before_transition(self) -> None:
        workflow = read_workflow("release.yml")
        self.assertEqual("release-${{ inputs.tag || github.ref_name }}", workflow["concurrency"]["group"])
        self.assertFalse(workflow["concurrency"]["cancel-in-progress"])
        triggers = workflow.get("on", workflow.get(True, {}))
        self.assertIn(
            "publish-release",
            triggers["workflow_dispatch"]["inputs"]["operation"]["options"],
        )
        job = workflow["jobs"]["publish-release"]
        self.assertEqual("admit", job["needs"])
        self.assertEqual({"contents": "write", "attestations": "read"}, job["permissions"])
        steps = job["steps"]
        names = [step.get("name", "") for step in steps]
        inventory_index = names.index("Download and verify the exact release asset set")
        identity_index = names.index("Reverify signed release identity and live tag")
        publish_index = names.index("Publish or confirm the verified release")
        self.assertLess(inventory_index, identity_index)
        self.assertLess(identity_index, publish_index)
        self.assertIn("--exact", steps[inventory_index]["run"])
        self.assertIn("verify-release-publication-identity.sh", steps[identity_index]["run"])
        self.assertIn("finalize-release.sh", steps[publish_index]["run"])
        self.assertNotIn("gh release upload", "\n".join(step.get("run", "") for step in steps))
        releasing = (ROOT / "RELEASING.md").read_text(encoding="utf-8")
        self.assertIn("Manual UI publication is break-glass only", releasing)
        self.assertIn("stop every queued or running workflow for that tag first", releasing)

    def test_homebrew_publication_follows_verified_release(self) -> None:
        workflow = read_workflow("release.yml")
        homebrew = workflow["jobs"]["publish-homebrew"]
        self.assertIn("always()", homebrew["if"])
        self.assertIn("inputs.operation == 'publish-external'", homebrew["if"])
        self.assertIn("inputs.operation == 'publish-release'", homebrew["if"])
        self.assertIn("needs.publish-release.result == 'success'", homebrew["if"])
        self.assertEqual(["publish-release"], homebrew["needs"])
        release_branch = homebrew["if"].split("||", 1)[1]
        self.assertIn("needs.publish-release.result == 'success'", release_branch)
        self.assertIn("always()", homebrew["if"])
        cases = (
            ("publish-release", "success", True),
            ("publish-release", "failure", False),
            ("publish-release", "skipped", False),
            ("publish-external", "skipped", True),
        )
        for operation, release_result, expected in cases:
            with self.subTest(operation=operation, release_result=release_result):
                allowed = (
                    operation == "publish-external"
                    or (operation == "publish-release" and release_result == "success")
                )
                self.assertEqual(expected, allowed)
        publish = next(
            step for step in homebrew["steps"] if step.get("name") == "Publish Homebrew formula"
        )
        self.assertIn("PUBLICATION_OPERATION", publish["env"])
        self.assertIn("--require-target homebrew", publish["run"])
        self.assertIn('"${required_targets[@]}"', publish["run"])
        self.assertEqual(
            "github.event_name == 'workflow_dispatch' && inputs.operation == 'publish-external'",
            workflow["jobs"]["aur-srcinfo"]["if"],
        )
        dispatch_guard = next(
            step for step in homebrew["steps"] if step.get("name") == "Require a main-branch dispatch"
        )
        self.assertIn("Homebrew publication must be dispatched", dispatch_guard["run"])
        self.assertEqual(
            "github.event_name == 'workflow_dispatch' && inputs.operation == 'publish-external'",
            workflow["jobs"]["publish-aur"]["if"],
        )

    def test_release_publication_replay_is_read_only_after_verified_publish(self) -> None:
        script = (ROOT / ".github/scripts/finalize-release.sh").read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            state_path = root / "state"
            log_path = root / "gh.log"
            stub = bindir / "gh"
            stub.write_text(
                "#!/usr/bin/env bash\n"
                'if [[ "$1 $2" == "release view" ]]; then cat "$STATE_PATH"; exit 0; fi\n'
                'if [[ "$1 $2" == "release edit" ]]; then echo edit >> "$LOG_PATH"; echo false > "$STATE_PATH"; exit 0; fi\n'
                "exit 2\n",
                encoding="utf-8",
            )
            stub.chmod(0o755)
            environment = os.environ.copy()
            environment.update(
                {
                    "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                    "TAG": "v1.2.3",
                    "GITHUB_TOKEN": "fixture",
                    "STATE_PATH": str(state_path),
                    "LOG_PATH": str(log_path),
                }
            )
            state_path.write_text("true\n", encoding="utf-8")
            first = subprocess.run(["bash", str(ROOT / ".github/scripts/finalize-release.sh")], env=environment, check=False)
            self.assertEqual(0, first.returncode)
            self.assertEqual(["edit"], log_path.read_text(encoding="utf-8").splitlines())
            second = subprocess.run(["bash", str(ROOT / ".github/scripts/finalize-release.sh")], env=environment, check=False)
            self.assertEqual(0, second.returncode)
            self.assertEqual(["edit"], log_path.read_text(encoding="utf-8").splitlines())
            state_path.write_text("unknown\n", encoding="utf-8")
            invalid = subprocess.run(["bash", str(ROOT / ".github/scripts/finalize-release.sh")], env=environment, check=False)
            self.assertNotEqual(0, invalid.returncode)
            self.assertEqual(["edit"], log_path.read_text(encoding="utf-8").splitlines())

    def test_release_publication_edit_recovers_before_and_after_effect(self) -> None:
        for mode in ("before", "after"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as temporary_directory:
                root = Path(temporary_directory)
                bindir = root / "bin"
                bindir.mkdir()
                state_path = root / "state"
                count_path = root / "count"
                edit_log = root / "edits"
                gh = bindir / "gh"
                gh.write_text(
                    "#!/usr/bin/env bash\n"
                    'if [[ "$1 $2" == "release view" ]]; then cat "$STATE_PATH"; exit 0; fi\n'
                    'if [[ "$1 $2" == "release edit" ]]; then\n'
                    '  echo edit >> "$EDIT_LOG"\n'
                    '  count=0; [[ ! -f "$COUNT_PATH" ]] || count=$(cat "$COUNT_PATH")\n'
                    '  count=$((count + 1)); echo "$count" > "$COUNT_PATH"\n'
                    '  if [[ "$EDIT_MODE" == after ]]; then echo false > "$STATE_PATH"; fi\n'
                    '  if ((count == 1)); then echo "TLS handshake timeout" >&2; exit 1; fi\n'
                    '  echo false > "$STATE_PATH"; exit 0\n'
                    'fi\nexit 2\n',
                    encoding="utf-8",
                )
                gh.chmod(0o755)
                sleeper = bindir / "sleep"
                sleeper.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
                sleeper.chmod(0o755)
                environment = os.environ.copy()
                environment.update(
                    {
                        "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                        "TAG": "v1.2.3",
                        "GITHUB_TOKEN": "fixture",
                        "STATE_PATH": str(state_path),
                        "COUNT_PATH": str(count_path),
                        "EDIT_LOG": str(edit_log),
                        "EDIT_MODE": mode,
                    }
                )
                state_path.write_text("true\n", encoding="utf-8")
                result = subprocess.run(
                    ["bash", str(ROOT / ".github/scripts/finalize-release.sh")],
                    cwd=root,
                    env=environment,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(0, result.returncode, result.stderr)
                self.assertEqual("false\n", state_path.read_text(encoding="utf-8"))
                expected_edits = 1 if mode == "after" else 2
                self.assertEqual(expected_edits, len(edit_log.read_text(encoding="utf-8").splitlines()))

    def test_external_publication_requires_successful_published_state_before_download(self) -> None:
        script = (ROOT / ".github/scripts/require-published-release.sh").read_text(encoding="utf-8")
        for failure_text in ("HTTP 404: not found", "TLS handshake timeout"):
            with self.subTest(failure_text=failure_text), tempfile.TemporaryDirectory() as temporary_directory:
                root = Path(temporary_directory)
                bindir = root / "bin"
                bindir.mkdir()
                gh = bindir / "gh"
                gh.write_text(
                    "#!/usr/bin/env bash\n"
                    'echo "$FAILURE_TEXT" >&2\nexit 1\n',
                    encoding="utf-8",
                )
                gh.chmod(0o755)
                sleeper = bindir / "sleep"
                sleeper.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
                sleeper.chmod(0o755)
                marker = root / "downloaded"
                environment = os.environ.copy()
                environment.update(
                    {
                        "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                        "FAILURE_TEXT": failure_text,
                    }
                )
                result = subprocess.run(
                    ["bash", "-c", f"{script} && touch {shlex.quote(str(marker))}", "gate", "v1.2.3"],
                    cwd=ROOT,
                    env=environment,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(0, result.returncode)
                self.assertFalse(marker.exists())

    def test_homebrew_publisher_does_not_receive_nix_setup_or_pat(self) -> None:
        job = read_workflow("release.yml")["jobs"]["publish-homebrew"]
        self.assertFalse(any(step.get("uses") == "./.github/actions/ci-setup" for step in job["steps"]))
        self.assertNotIn("NIX_GITHUB_TOKEN", yaml.safe_dump(job))

    def test_no_workflow_or_setup_action_handles_the_nix_token(self) -> None:
        workflows = ROOT / ".github" / "workflows"
        for path in sorted([*workflows.glob("*.yml"), *workflows.glob("*.yaml")]):
            with self.subTest(workflow=path.name):
                text = path.read_text(encoding="utf-8")
                self.assertNotIn("secrets.NIX_GITHUB_TOKEN", text)
                self.assertNotIn("nix-token:", text)
        action_path = ROOT / ".github" / "actions" / "ci-setup" / "action.yml"
        action = yaml.safe_load(action_path.read_text(encoding="utf-8"))
        self.assertNotIn("nix-token", action.get("inputs", {}))
        self.assertNotIn("access-tokens", yaml.safe_dump(action))

    def test_committed_known_hosts_match_published_fingerprints(self) -> None:
        known_hosts = ROOT / ".github" / "known_hosts"
        fingerprints: dict[str, list[str]] = {}
        for line in known_hosts.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            fields = line.split()
            self.assertEqual(3, len(fields), f"invalid known_hosts entry: {line}")
            host, key_type, blob = fields
            self.assertEqual("ssh-ed25519", key_type)
            self.assertIn(host, {"github.com", "aur.archlinux.org"})
            fingerprint = base64.b64encode(hashlib.sha256(base64.b64decode(blob)).digest())
            fingerprints.setdefault(host, []).append(fingerprint.decode("ascii").rstrip("="))
        self.assertEqual({"github.com", "aur.archlinux.org"}, set(fingerprints))
        self.assertEqual(1, len(fingerprints["github.com"]))
        self.assertEqual(1, len(fingerprints["aur.archlinux.org"]))
        self.assertEqual(
            {
                "github.com": "+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU",
                "aur.archlinux.org": "RFzBCUItH9LZS0cKB5UE6ceAYhBD5C8GeOBip8Z11+4",
            },
            {host: values[0] for host, values in fingerprints.items()},
        )

    def test_create_release_never_deletes(self) -> None:
        workflow_path = ROOT / ".github" / "workflows" / "release.yml"
        content = workflow_path.read_text(encoding="utf-8")
        self.assertNotIn("gh release delete", content)
        self.assertNotIn("create-gh-release-action", content)
        steps = read_workflow("release.yml")["jobs"]["create-release"]["steps"]
        self.assertTrue(steps, "create-release must have a rehearsal step")
        actions = [step for step in steps if step.get("uses")]
        self.assertEqual(1, len(actions), "create-release may only check out its trusted workflow revision")
        self.assertEqual(
            "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
            actions[0]["uses"],
        )
        self.assertEqual("${{ needs.admit.outputs.workflow_sha }}", actions[0]["with"]["ref"])

    def test_create_release_rehearsal(self) -> None:
        if shutil.which("bash") is None or shutil.which("awk") is None:
            self.skipTest("bash and awk are required for the release rehearsal")
        steps = read_workflow("release.yml")["jobs"]["create-release"]["steps"]
        step = next(
            (
                candidate
                for candidate in steps
                if candidate.get("name") == "Create the draft release only if absent"
            ),
            None,
        )
        self.assertIsNotNone(
            step, "create-release must expose a shell script for rehearsal"
        )
        script = step["run"]
        with tempfile.TemporaryDirectory() as temporary_directory:
            temporary_path = Path(temporary_directory)
            stub_dir = temporary_path / "bin"
            stub_dir.mkdir()
            log_path = temporary_path / "gh.log"
            stub = stub_dir / "gh"
            stub.write_text(
                "#!/bin/sh\n"
                'printf \'%s\\n\' "$*" >> "$GH_LOG"\n'
                'if [ "$1" = api ]; then\n'
                '  [ "$GH_CASE" != api_error ] || exit 1\n'
                '  printf \'%s\\n\' "$GH_ROWS"\n'
                'fi\n',
                encoding="utf-8",
            )
            stub.chmod(0o755)
            tag = "v1.2.3-alpha.1"
            cases = (
                ("absent", "v0.9.0\ttrue\n", 0, True, True),
                ("draft", f"{tag}\ttrue\n", 0, False, False),
                ("published", f"{tag}\tfalse\n", 1, False, False),
                ("duplicate", f"{tag}\ttrue\n{tag}\tfalse\n", 1, False, False),
                ("api_error", "", 1, False, False),
            )
            for case, rows, expected_status, expect_release, expect_prerelease in cases:
                with self.subTest(case=case):
                    log_path.write_text("", encoding="utf-8")
                    environment = os.environ.copy()
                    environment.update(
                        {
                            "PATH": f"{stub_dir}{os.pathsep}{environment.get('PATH', '')}",
                            "GH_CASE": case,
                            "GH_LOG": str(log_path),
                            "GH_ROWS": rows,
                            "GH_REPO": "o/r",
                            "GH_TOKEN": "x",
                            "TAG": tag,
                            "GITHUB_WORKSPACE": str(ROOT),
                        }
                    )
                    result = subprocess.run(
                        ["bash", "-c", script],
                        cwd=ROOT,
                        env=environment,
                        check=False,
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(expected_status, result.returncode, result.stderr)
                    calls = log_path.read_text(encoding="utf-8").splitlines()
                    release_calls = [call for call in calls if call.startswith("release ")]
                    self.assertEqual(expect_release, bool(release_calls))
                    if expect_release:
                        self.assertEqual(1, len(release_calls))
                        self.assertTrue(
                            release_calls[0].startswith(f"release create {tag} ")
                        )
                        self.assertIn("--draft", release_calls[0])
                        self.assertIn("--verify-tag", release_calls[0])
                        self.assertEqual(
                            expect_prerelease, "--prerelease" in release_calls[0]
                        )

    def test_release_creation_and_upload_rehearsal_preserves_generation_state(self) -> None:
        if shutil.which("bash") is None:
            self.skipTest("bash is required for the release broker rehearsal")
        workflow = read_workflow("release.yml")
        create_step = next(
            step
            for step in workflow["jobs"]["create-release"]["steps"]
            if step.get("name") == "Create the draft release only if absent"
        )
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            state_path = root / "release.json"
            log_path = root / "mutations.log"
            stub = bindir / "gh"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import hashlib, json, os, pathlib, sys\n"
                "state_path = pathlib.Path(os.environ['STATE_PATH'])\n"
                "state = json.loads(state_path.read_text())\n"
                "args = sys.argv[1:]\n"
                "def save(): state_path.write_text(json.dumps(state))\n"
                "def mutation(value):\n"
                "    with open(os.environ['MUTATION_LOG'], 'a') as log: log.write(value + '\\n')\n"
                "if args[0] == 'api' and any('releases?per_page=100' in x for x in args):\n"
                "    release = state.get('release')\n"
                "    if release: print(f\"{release['tag']}\\t{str(release['draft']).lower()}\")\n"
                "elif args[:2] == ['release', 'create']:\n"
                "    mutation('create ' + ' '.join(args[2:]))\n"
                "    state['release'] = {'id': 77, 'tag': args[2], 'draft': True, 'notes': '', 'assets': []}\n"
                "    save()\n"
                "elif args[:2] == ['release', 'view']:\n"
                "    release = state['release']\n"
                "    if '--jq' in args:\n"
                "        field = args[args.index('--jq') + 1]\n"
                "        key = {'isDraft': 'draft', 'databaseId': 'id'}.get(field.removeprefix('.'), field.removeprefix('.'))\n"
                "        print(str(release.get(key, False)).lower() if isinstance(release.get(key), bool) else release[key])\n"
                "    elif 'assets' in args[args.index('--json') + 1].split(','):\n"
                "        print(json.dumps({'isDraft': release['draft'], 'assets': release['assets']}))\n"
                "elif args[0] == 'api' and any(x.endswith('/assets?per_page=100') for x in args):\n"
                "    print(json.dumps([state['release']['assets']]))\n"
                "elif args[:2] == ['release', 'upload']:\n"
                "    names = args[3:]\n"
                "    mutation('upload ' + ' '.join(pathlib.Path(name).name for name in names))\n"
                "    release = state['release']\n"
                "    for name in names:\n"
                "        path = pathlib.Path(name)\n"
                "        release['assets'].append({'name': path.name, 'digest': 'sha256:' + hashlib.sha256(path.read_bytes()).hexdigest()})\n"
                "    save()\n"
                "elif args[:2] == ['release', 'delete'] or (args[0] == 'api' and '--method' in args and args[args.index('--method') + 1] == 'DELETE'):\n"
                "    mutation('forbidden ' + ' '.join(args)); sys.exit(1)\n"
                "else:\n"
                "    print('unexpected gh invocation: ' + repr(args), file=sys.stderr); sys.exit(2)\n",
                encoding="utf-8",
            )
            stub.chmod(0o755)
            env = os.environ.copy()
            env.update(
                {
                    "PATH": f"{bindir}{os.pathsep}{env.get('PATH', '')}",
                    "STATE_PATH": str(state_path),
                    "MUTATION_LOG": str(log_path),
                    "GH_REPO": "example/project",
                    "GH_TOKEN": "fixture-token",
                    "TAG": "v1.2.3",
                    "RUNNER_TEMP": str(root),
                    "GITHUB_WORKSPACE": str(ROOT),
                }
            )

            def run_create() -> subprocess.CompletedProcess[str]:
                return subprocess.run(
                    ["bash", "-c", create_step["run"]], cwd=ROOT, env=env,
                    check=False, capture_output=True, text=True,
                )

            def run_upload(*paths: Path) -> subprocess.CompletedProcess[str]:
                return subprocess.run(
                    ["bash", str(ROOT / ".github/scripts/upload-release-assets.sh"), *(str(path) for path in paths)],
                    cwd=ROOT, env=env, check=False, capture_output=True, text=True,
                )

            (root / "thegn-first.tar.gz").write_bytes(b"first generation")
            (root / "thegn-second.tar.gz").write_bytes(b"second generation")
            (root / "thegn-v1.2.3-release.json").write_bytes(b"run 100")
            state_path.write_text("{}", encoding="utf-8")
            self.assertEqual(0, run_create().returncode)
            self.assertEqual(0, run_upload(root / "thegn-first.tar.gz", root / "thegn-v1.2.3-release.json").returncode)
            # Reordered retry sees the already uploaded bytes and adds only the missing asset.
            self.assertEqual(0, run_upload(root / "thegn-second.tar.gz", root / "thegn-first.tar.gz").returncode)
            mutations = log_path.read_text(encoding="utf-8").splitlines()
            upload_mutations = [entry for entry in mutations if entry.startswith("upload ")]
            self.assertEqual(2, len(upload_mutations))
            self.assertEqual("upload thegn-second.tar.gz", upload_mutations[-1])

            # A different run cannot append assets when its generation record conflicts.
            competitor_record = root / "thegn-v1.2.3-release.json"
            competitor_record.write_bytes(b"run 101")
            extra_asset = root / "thegn-v1.2.3-new.tar.gz"
            extra_asset.write_bytes(b"competitor-only")
            before = log_path.read_text(encoding="utf-8")
            conflict = run_upload(extra_asset, competitor_record)
            self.assertNotEqual(0, conflict.returncode)
            self.assertIn("conflicts with this generation", conflict.stderr)
            self.assertEqual(before, log_path.read_text(encoding="utf-8"))
            uploaded_names = {
                asset["name"] for asset in json.loads(state_path.read_text())["release"]["assets"]
            }
            self.assertNotIn(extra_asset.name, uploaded_names)

            # A new dispatch against a published release is read-only and preserves notes/assets.
            published = {
                "release": {
                    "id": 88, "tag": "v1.2.3", "draft": False,
                    "notes": "owner release notes", "assets": [{"name": "kept.tar.gz", "digest": "sha256:abc"}],
                }
            }
            state_path.write_text(json.dumps(published), encoding="utf-8")
            before = log_path.read_text(encoding="utf-8")
            create = run_create()
            self.assertNotEqual(0, create.returncode)
            upload = run_upload(root / "thegn-first.tar.gz")
            self.assertNotEqual(0, upload.returncode)
            self.assertEqual(before, log_path.read_text(encoding="utf-8"))
            self.assertEqual(published, json.loads(state_path.read_text()))

    def test_break_glass_retirement_is_separate_and_confirmed(self) -> None:
        workflow = read_workflow("retire-release.yml")
        job = workflow["jobs"]["retire-release"]
        triggers = workflow.get("on", workflow.get(True, {}))
        self.assertEqual({"workflow_dispatch"}, set(triggers))
        inputs = triggers["workflow_dispatch"]["inputs"]
        self.assertTrue(inputs["tag"]["required"])
        self.assertTrue(inputs["confirmation"]["required"])
        self.assertEqual("release-retirement", job["environment"])
        self.assertEqual({"contents": "write"}, job["permissions"])
        self.assertEqual("github.ref == 'refs/heads/main'", job["if"])
        self.assertEqual("release-${{ inputs.tag }}", workflow["concurrency"]["group"])
        self.assertFalse(workflow["concurrency"]["cancel-in-progress"])

        script_path = ROOT / ".github/scripts/retract-release.sh"
        script = script_path.read_text(encoding="utf-8")
        self.assertIn("GITHUB_STEP_SUMMARY", script)
        self.assertIn("Break-glass release retraction", script)
        self.assertIn("The Git tag was retained.", script)
        runbook = (ROOT / "RELEASING.md").read_text(encoding="utf-8")
        self.assertIn("Treat the policy as unqualified until the", runbook)
        self.assertIn("records the confirmation and date", runbook)
        self.assertIn("Keep the workflow run URL with that record", runbook)
        self.assertIn(
            'gh api --method DELETE "repos/$repository/releases/$release_id"', script
        )
        self.assertNotIn("--cleanup-tag", script)
        release_workflow = (ROOT / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        self.assertNotIn("retract-release.sh", release_workflow)
        self.assertNotIn("gh release delete", release_workflow)
        self.assertNotIn("api --method DELETE", release_workflow)

        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            log_path = root / "gh.log"
            release_path = root / "release.json"
            stub = bindir / "gh"
            stub.write_text(
                "#!/usr/bin/env bash\n"
                'if [[ "$1 $2" == "release view" ]]; then cat "$RELEASE_PATH"; exit 0; fi\n'
                'if [[ "$1" == "api" && "$2" == "--method" && "$3" == "DELETE" ]]; then\n'
                '  printf \'%s\\n\' "$*" >> "$GH_LOG"; exit 0\n'
                "fi\n"
                "exit 2\n",
                encoding="utf-8",
            )
            stub.chmod(0o755)
            environment = os.environ.copy()
            summary_path = root / "summary.md"
            environment.update(
                {
                    "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                    "GH_REPO": "example/project",
                    "TAG": "v1.2.3",
                    "RELEASE_PATH": str(release_path),
                    "GH_LOG": str(log_path),
                    "GITHUB_STEP_SUMMARY": str(summary_path),
                }
            )
            published = {"databaseId": 123, "tagName": "v1.2.3", "isDraft": False}
            cases = (
                ("RETRACT v1.2.4", "v1.2.3", False, 2, 0),
                ("RETRACT v1.2.3", "v1.2.4", False, 1, 0),
                ("RETRACT v1.2.3", "v1.2.3", True, 1, 0),
                ("RETRACT v1.2.3", "v1.2.3", False, 0, 1),
            )
            for confirmation, release_tag, is_draft, expected_status, expected_deletes in cases:
                with self.subTest(
                    confirmation=confirmation, release_tag=release_tag, is_draft=is_draft
                ):
                    release_path.write_text(
                        json.dumps(
                            published | {"tagName": release_tag, "isDraft": is_draft}
                        ),
                        encoding="utf-8",
                    )
                    environment["CONFIRMATION"] = confirmation
                    log_path.write_text("", encoding="utf-8")
                    summary_path.write_text("", encoding="utf-8")
                    result = subprocess.run(
                        ["bash", str(script_path)],
                        env=environment,
                        check=False,
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(expected_status, result.returncode, result.stderr)
                    operations = log_path.read_text(encoding="utf-8").splitlines()
                    self.assertEqual(expected_deletes, len(operations))
                    summary = summary_path.read_text(encoding="utf-8") if summary_path.exists() else ""
                    if expected_deletes:
                        self.assertIn("Break-glass release retraction", summary)
                        self.assertIn("v1.2.3", summary)
                        self.assertIn("release ID `123`", summary)
                        self.assertIn("The Git tag was retained.", summary)
                    else:
                        self.assertEqual("", summary)
                    if operations:
                        self.assertEqual(
                            "api --method DELETE repos/example/project/releases/123",
                            operations[0],
                        )

            with self.subTest(tag="non-ASCII version character"):
                environment["TAG"] = "v1.2.3-é"
                environment["CONFIRMATION"] = "RETRACT v1.2.3-é"
                environment["LC_ALL"] = "en_US.UTF-8"
                log_path.write_text("", encoding="utf-8")
                summary_path.write_text("", encoding="utf-8")
                result = subprocess.run(
                    ["bash", str(script_path)],
                    env=environment,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(2, result.returncode, result.stderr)
                self.assertEqual([], log_path.read_text(encoding="utf-8").splitlines())
                self.assertEqual("", summary_path.read_text(encoding="utf-8"))

    def test_publish_release_download_gate_rejects_incomplete_stale_and_changed_assets(self) -> None:
        if shutil.which("bash") is None:
            self.skipTest("bash is required for the release publication rehearsal")
        import tomllib

        workflow = read_workflow("release.yml")
        job = workflow["jobs"]["publish-release"]
        step = next(
            item
            for item in job["steps"]
            if item.get("name") == "Download and verify the exact release asset set"
        )
        script = step["run"]
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        tag = "v" + workspace["workspace"]["package"]["version"]
        manifest_config = json.loads(
            (ROOT / "packaging" / "release.json").read_text(encoding="utf-8")
        )
        expected_names = []
        for target, config in manifest_config["targets"].items():
            if config["enabled"]:
                stem = manifest_config["archive"]["stem"].format(tag=tag, target=target)
                suffix = manifest_config["archive"]["formats"][config["platform"]]
                checksum_suffix = manifest_config["archive"]["checksum_suffix"]
                expected_names.extend((f"{stem}.{suffix}", f"{stem}{checksum_suffix}"))
        expected_names.extend(
            (
                f"thegn-{tag}-completions.tar.gz",
                f"thegn-{tag}-completions.tar.gz.sha256",
                f"thegn-{tag}-release.json",
                f"thegn-{tag}-homebrew.rb",
                f"thegn-{tag}-PKGBUILD",
                f"thegn-{tag}-deb.nfpm.yaml",
                f"thegn-{tag}-rpm.nfpm.yaml",
                "SHA256SUMS",
                f"thegn-{tag}-THIRD_PARTY_NOTICES.md",
                f"thegn_{tag[1:]}_amd64.deb",
                f"thegn-{tag[1:]}-1.x86_64.rpm",
            )
        )

        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            fixtures = root / "fixtures"
            fixtures.mkdir()
            assets = {}
            for name in expected_names:
                content = f"release fixture: {name}\n".encode()
                (fixtures / name).write_bytes(content)
                assets[name] = {
                    "name": name,
                    "size": len(content),
                    "sha256": hashlib.sha256(content).hexdigest(),
                }
            manifest_name = f"thegn-{tag}-manifest.json"
            manifest = {
                "schema_version": 1,
                "tag": tag,
                "commit": "a" * 40,
                "tag_object": "b" * 40,
                "workflow_sha": "c" * 40,
                "run_id": "12345",
                "assets": [assets[name] for name in sorted(assets)],
            }
            manifest_bytes = json.dumps(manifest).encode()
            (fixtures / manifest_name).write_bytes(manifest_bytes)
            manifest_asset = {
                "name": manifest_name,
                "size": len(manifest_bytes),
                "sha256": hashlib.sha256(manifest_bytes).hexdigest(),
            }
            inventory = [assets[name] for name in sorted(assets)] + [manifest_asset]
            inventory_path = root / "inventory.json"
            inventory_path.write_text(
                json.dumps({"isDraft": True, "assets": inventory}), encoding="utf-8"
            )
            stub_dir = root / "bin"
            stub_dir.mkdir()
            stub = stub_dir / "gh"
            stub.write_text(
                "#!/usr/bin/env bash\n"
                'if [[ "$1 $2" == "release view" ]]; then cat "$GH_INVENTORY"; exit 0; fi\n'
                'if [[ "$1 $2" == "release download" ]]; then\n'
                '  destination=""; while (($#)); do\n'
                '    if [[ "$1" == "--dir" ]]; then destination="$2"; shift 2; else shift; fi\n'
                '  done\n'
                '  cp "$GH_FIXTURES"/* "$destination/"; exit 0\n'
                "fi\nexit 2\n",
                encoding="utf-8",
            )
            stub.chmod(0o755)
            env = os.environ.copy()
            env.update(
                {
                    "PATH": f"{stub_dir}{os.pathsep}{env.get('PATH', '')}",
                    "RUNNER_TEMP": str(root),
                    "GITHUB_ENV": str(root / "github-env"),
                    "GITHUB_TOKEN": "fixture-token",
                    "TAG": tag,
                    "GH_INVENTORY": str(inventory_path),
                    "GH_FIXTURES": str(fixtures),
                    "GITHUB_WORKSPACE": str(ROOT),
                }
            )

            def run_gate() -> subprocess.CompletedProcess[str]:
                (root / "github-env").write_text("", encoding="utf-8")
                return subprocess.run(
                    ["bash", "-c", script],
                    cwd=ROOT,
                    env=env,
                    check=False,
                    capture_output=True,
                    text=True,
                )

            self.assertEqual(0, run_gate().returncode)

            for missing_name in (
                f"thegn-{tag}-completions.tar.gz",
                f"thegn-{tag}-x86_64-unknown-linux-gnu.tar.gz",
            ):
                with self.subTest(missing=missing_name):
                    (fixtures / missing_name).unlink()
                    incomplete_inventory = [
                        item for item in inventory if item["name"] != missing_name
                    ]
                    inventory_path.write_text(
                        json.dumps({"isDraft": True, "assets": incomplete_inventory}),
                        encoding="utf-8",
                    )
                    result = run_gate()
                    self.assertNotEqual(0, result.returncode)
                    self.assertIn("release asset files do not exactly match the manifest", result.stderr)
                    self.assertIn(missing_name, result.stderr)
                    (fixtures / missing_name).write_bytes(
                        f"release fixture: {missing_name}\n".encode()
                    )
                    inventory_path.write_text(
                        json.dumps({"isDraft": True, "assets": inventory}),
                        encoding="utf-8",
                    )

            stale_name = f"thegn-{tag}-old-x86_64-unknown-linux-gnu.tar.gz"
            with self.subTest(extra=stale_name):
                (fixtures / stale_name).write_bytes(b"stale generation")
                stale_inventory = inventory + [
                    {
                        "name": stale_name,
                        "size": len(b"stale generation"),
                        "digest": {"sha256": hashlib.sha256(b"stale generation").hexdigest()},
                    }
                ]
                inventory_path.write_text(
                    json.dumps({"isDraft": True, "assets": stale_inventory}), encoding="utf-8"
                )
                result = run_gate()
                self.assertNotEqual(0, result.returncode)
                self.assertIn(f"{stale_name} is not in the release manifest", result.stderr)
                (fixtures / stale_name).unlink()
                inventory_path.write_text(
                    json.dumps({"isDraft": True, "assets": inventory}), encoding="utf-8"
                )

            changed_name = expected_names[0]
            with self.subTest(changed_digest=changed_name):
                (fixtures / changed_name).write_bytes(b"x" * assets[changed_name]["size"])
                result = run_gate()
                self.assertNotEqual(0, result.returncode)
                self.assertIn("does not match the release manifest", result.stderr)

    def test_publish_release_rehearsal_keeps_draft_until_all_checks_pass(self) -> None:
        if shutil.which("bash") is None:
            self.skipTest("bash is required for the release publication rehearsal")
        workflow = read_workflow("release.yml")
        steps = workflow["jobs"]["publish-release"]["steps"]
        verify_script = next(
            step["run"] for step in steps
            if step.get("name") == "Download and verify the exact release asset set"
        )
        identity_script = next(
            step["run"] for step in steps
            if step.get("name") == "Reverify signed release identity and live tag"
        )
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            bindir = root / "bin"
            bindir.mkdir()
            fixture_dir = root / "assets"
            fixture_dir.mkdir()
            state_path = root / "release-state.json"
            api_run_path = root / "workflow-run.json"
            verification_path = root / "attestation.json"
            inventory_path = root / "release.json"
            mutation_log = root / "mutations.log"
            tag = "v1.2.3"
            run_id = "12345"
            commit = "a" * 40
            tag_object = "b" * 40
            workflow_sha = "c" * 40
            names = (f"thegn-{tag}-x.tar.gz", f"thegn-{tag}-completions.tar.gz")

            gh = bindir / "gh"
            gh.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, shutil, sys\n"
                "args = sys.argv[1:]\n"
                "def read(name): return json.loads(pathlib.Path(os.environ[name]).read_text())\n"
                "state_path = pathlib.Path(os.environ['STATE_PATH'])\n"
                "state = json.loads(state_path.read_text())\n"
                "if args[:2] == ['release', 'view']:\n"
                "    if '--jq' in args: print(str(state['draft']).lower())\n"
                "    else: print(json.dumps({'isDraft': state['draft'], 'assets': read('INVENTORY_PATH')['assets']}))\n"
                "elif args[:2] == ['release', 'download']:\n"
                "    destination = pathlib.Path(args[args.index('--dir') + 1])\n"
                "    for path in pathlib.Path(os.environ['FIXTURE_DIR']).iterdir(): shutil.copy2(path, destination / path.name)\n"
                "elif args[:2] == ['release', 'edit']:\n"
                "    with open(os.environ['MUTATION_LOG'], 'a') as log: log.write('publish\\n')\n"
                "    state['draft'] = False; state_path.write_text(json.dumps(state))\n"
                "elif args[:2] == ['release', 'delete'] or (args[0] == 'api' and '--method' in args and args[args.index('--method') + 1] in ('DELETE', 'PATCH', 'POST')):\n"
                "    with open(os.environ['MUTATION_LOG'], 'a') as log: log.write('forbidden ' + ' '.join(args) + '\\n')\n"
                "    sys.exit(1)\n"
                "elif args[0] == 'api' and 'actions/runs/' in args[-1]: print(pathlib.Path(os.environ['API_RUN_PATH']).read_text())\n"
                "elif args[:2] == ['attestation', 'verify']:\n"
                "    if os.environ.get('MISSING_ATTESTATION') == '1': sys.exit(1)\n"
                "    print(pathlib.Path(os.environ['VERIFICATION_PATH']).read_text())\n"
                "else: print('unexpected gh invocation: ' + repr(args), file=sys.stderr); sys.exit(2)\n",
                encoding="utf-8",
            )
            gh.chmod(0o755)
            git = bindir / "git"
            git.write_text(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                "args = sys.argv[1:]\n"
                "if args[-3:] == ['rev-parse', '--verify', 'HEAD']: print(os.environ['WORKFLOW_SHA'])\n"
                "elif 'ls-remote' in args:\n"
                "    print(os.environ['LIVE_TAG_OBJECT'] + '\\trefs/tags/v1.2.3')\n"
                "    print(os.environ['LIVE_COMMIT'] + '\\trefs/tags/v1.2.3^{}')\n"
                "else: sys.exit(2)\n",
                encoding="utf-8",
            )
            git.chmod(0o755)

            def prepare(case: str) -> None:
                Path(environment["GITHUB_ENV"]).write_text("", encoding="utf-8")
                for child in fixture_dir.iterdir():
                    child.unlink()
                contents = {name: ("archive bytes" if name.endswith("x.tar.gz") else "completion bytes").encode() for name in names}
                manifest_assets = []
                for name, data in contents.items():
                    (fixture_dir / name).write_bytes(data)
                    manifest_assets.append({"name": name, "size": len(data), "sha256": hashlib.sha256(data).hexdigest()})
                manifest = {
                    "schema_version": 1, "tag": tag, "commit": commit,
                    "tag_object": tag_object, "workflow_sha": workflow_sha,
                    "run_id": run_id, "assets": manifest_assets,
                }
                manifest_path = fixture_dir / f"thegn-{tag}-manifest.json"
                manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
                manifest_asset = {"name": manifest_path.name, "size": manifest_path.stat().st_size, "digest": "sha256:" + hashlib.sha256(manifest_path.read_bytes()).hexdigest()}
                inventory = [{"name": name, "size": (fixture_dir / name).stat().st_size} for name in names] + [manifest_asset]
                if case == "missing_manifest":
                    inventory.pop()
                    manifest_path.unlink()
                elif case == "duplicate_assets":
                    inventory.append(dict(inventory[0]))
                elif case == "missing_completion":
                    inventory = [asset for asset in inventory if asset["name"] != names[1]]
                    (fixture_dir / names[1]).unlink()
                elif case == "extra_asset":
                    extra = f"thegn-{tag}-stale.tar.gz"
                    (fixture_dir / extra).write_bytes(b"stale")
                    inventory.append({"name": extra, "size": 5})
                elif case == "changed_digest":
                    (fixture_dir / names[0]).write_bytes(b"altered bytes")
                inventory_path.write_text(json.dumps({"assets": inventory}), encoding="utf-8")
                state_path.write_text(json.dumps({"draft": True, "notes": "release notes", "assets": inventory}), encoding="utf-8")
                workflow_run = {
                    "id": int(run_id), "run_attempt": 1, "status": "completed",
                    "conclusion": "failure" if case == "failed_matrix" else "success",
                    "path": ".github/workflows/release.yml",
                    "head_repository": {"full_name": "example/project"}, "head_sha": commit,
                }
                api_run_path.write_text(json.dumps(workflow_run), encoding="utf-8")
                verification = [{"verificationResult": {
                    "signature": {"certificate": {
                        "sourceRepositoryURI": "https://github.com/example/project",
                        "buildSignerURI": "https://github.com/example/project/.github/workflows/release.yml@refs/tags/v1.2.3",
                        "sourceRepositoryDigest": commit, "runnerEnvironment": "github-hosted",
                        "runInvocationURI": f"https://github.com/example/project/actions/runs/{run_id}/attempts/1",
                    }},
                    "statement": {"subject": [{"name": manifest_path.name, "digest": {"sha256": hashlib.sha256(manifest_path.read_bytes()).hexdigest() if manifest_path.exists() else "0" * 64}}]},
                }}]
                verification_path.write_text(json.dumps(verification), encoding="utf-8")
                mutation_log.write_text("", encoding="utf-8")

            environment = os.environ.copy()
            environment.update({
                "PATH": f"{bindir}{os.pathsep}{environment.get('PATH', '')}",
                "STATE_PATH": str(state_path), "API_RUN_PATH": str(api_run_path),
                "VERIFICATION_PATH": str(verification_path), "INVENTORY_PATH": str(inventory_path),
                "FIXTURE_DIR": str(fixture_dir), "MUTATION_LOG": str(mutation_log),
                "GITHUB_ENV": str(root / "github-env"),
                "GITHUB_WORKSPACE": str(ROOT), "GITHUB_REPOSITORY": "example/project",
                "GITHUB_SERVER_URL": "https://github.com", "GITHUB_REF": "refs/heads/main",
                "GITHUB_SHA": workflow_sha, "EXPECTED_WORKFLOW_SHA": workflow_sha,
                "WORKFLOW_SHA": workflow_sha, "LIVE_TAG_OBJECT": tag_object,
                "LIVE_COMMIT": commit, "RUNNER_TEMP": str(root),
                "GH_TOKEN": "fixture-token", "GITHUB_TOKEN": "fixture-token", "TAG": tag,
            })

            faults = (
                "missing_manifest", "duplicate_assets", "failed_matrix", "missing_attestation",
                "missing_completion", "extra_asset", "changed_digest", "moved_tag_object", "moved_commit",
            )
            for case in (*faults, "valid"):
                with self.subTest(case=case):
                    prepare(case)
                    environment.pop("MISSING_ATTESTATION", None)
                    environment["LIVE_TAG_OBJECT"] = "d" * 40 if case == "moved_tag_object" else tag_object
                    environment["LIVE_COMMIT"] = "e" * 40 if case == "moved_commit" else commit
                    if case == "missing_attestation":
                        environment["MISSING_ATTESTATION"] = "1"
                    download = subprocess.run(["bash", "-c", verify_script], cwd=ROOT, env=environment, check=False, capture_output=True, text=True)
                    if download.returncode == 0:
                        for setting in Path(environment["GITHUB_ENV"]).read_text(encoding="utf-8").splitlines():
                            key, value = setting.split("=", 1)
                            environment[key] = value
                        identity = subprocess.run(["bash", "-c", identity_script], cwd=ROOT, env=environment, check=False, capture_output=True, text=True)
                    else:
                        identity = None
                    if download.returncode == 0 and identity is not None and identity.returncode == 0:
                        publish = subprocess.run(["bash", str(ROOT / ".github/scripts/finalize-release.sh")], cwd=ROOT, env=environment, check=False, capture_output=True, text=True)
                    else:
                        publish = None
                    mutations = mutation_log.read_text(encoding="utf-8").splitlines()
                    if case == "valid":
                        self.assertIsNotNone(publish)
                        self.assertEqual(0, publish.returncode, publish.stderr)
                        self.assertEqual(["publish"], mutations)
                        final_state = json.loads(state_path.read_text())
                        self.assertFalse(final_state["draft"])
                        self.assertEqual("release notes", final_state["notes"])
                        self.assertEqual(json.loads(inventory_path.read_text())["assets"], final_state["assets"])
                    else:
                        self.assertTrue(
                            download.returncode != 0 or identity is not None and identity.returncode != 0,
                            f"{case} unexpectedly passed verification",
                        )
                        self.assertEqual([], mutations)
                        self.assertEqual(
                            {"draft": True, "notes": "release notes", "assets": json.loads(inventory_path.read_text())["assets"]},
                            json.loads(state_path.read_text()),
                        )

    def test_package_setup_action_comes_from_admitted_workflow_revision(self) -> None:
        steps = read_workflow("release.yml")["jobs"]["package"]["steps"]
        action_index = next(
            index
            for index, step in enumerate(steps)
            if step.get("uses") == "./.github/actions/ci-setup"
        )
        self.assertGreater(action_index, 0)
        preparation = steps[action_index - 1]
        self.assertEqual("Prepare trusted workflow action", preparation.get("name"))
        script = preparation.get("run", "")
        self.assertIn(
            'git archive "$TRUSTED_WORKFLOW_SHA" .github/actions/ci-setup', script
        )
        self.assertIn("rm -rf .github/actions/ci-setup", script)

    def test_every_archive_ships_the_resident_bridge(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        self.assertIn("bridge", jobs["build"]["needs"])
        self.assertEqual({"contents": "read"}, jobs["bridge"].get("permissions"))
        steps = jobs["build"]["steps"]
        action = next(
            step for step in steps
            if step.get("uses", "").startswith("taiki-e/upload-rust-binary-action@")
        )
        self.assertIn("bridge/thegn-musl", action["with"]["include"])
        upload = jobs["bridge"]["steps"][-1]
        # Must not match the upload broker's `release-*` download pattern.
        self.assertFalse(upload["with"]["name"].startswith("release-"))

    def test_build_jobs_are_read_only(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name in ("build", "completions"):
            with self.subTest(job=job_name):
                self.assertEqual({"contents": "read"}, jobs[job_name].get("permissions"))
        build = jobs["build"]
        action = next(
            step for step in build["steps"]
            if step.get("uses", "").startswith("taiki-e/upload-rust-binary-action@")
        )
        self.assertIs(action.get("with", {}).get("dry-run"), True)
        self.assertIs(action.get("with", {}).get("dry-run-intended"), True)
        self.assertNotIn("GITHUB_TOKEN", action.get("env", {}))
        self.assertEqual(
            "refs/tags/${{ needs.admit.outputs.tag }}",
            action.get("with", {}).get("ref"),
        )

    def test_no_privileged_job_builds_release_code(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name, job in jobs.items():
            permissions = job.get("permissions", {})
            privileged = any(
                permissions.get(scope) == "write"
                for scope in ("contents", "id-token", "attestations")
            )
            if privileged:
                with self.subTest(job=job_name):
                    job_text = yaml.safe_dump(job)
                    for forbidden in (
                        "cargo build",
                        "upload-rust-binary-action",
                        "rust-toolchain",
                    ):
                        self.assertNotIn(forbidden, job_text)

    def test_upload_broker_publishes_only_verified_artifacts(self) -> None:
        job = read_workflow("release.yml")["jobs"]["upload"]
        self.assertIn("build", job.get("needs", []))
        self.assertIn("completions", job.get("needs", []))
        steps = job.get("steps", [])
        self.assertTrue(
            any(step.get("uses", "").startswith("actions/download-artifact@") for step in steps)
        )
        self.assertTrue(
            any(step.get("uses", "").startswith("actions/attest-build-provenance@") for step in steps)
        )
        job_text = yaml.safe_dump(job)
        self.assertIn("upload-release-assets.sh", job_text)
        self.assertIn("sha256sum", job_text)

    def test_producer_uploads_use_immutable_draft_planner(self) -> None:
        workflow = read_workflow("release.yml")
        upload_steps = (
            ("upload", "Bind generation and upload verified release assets"),
            ("package", "Upload packages and rendered metadata"),
            ("verify-manifest", "Upload release manifest"),
        )
        helper = (ROOT / ".github/scripts/upload-release-assets.sh").read_text(encoding="utf-8")
        self.assertIn("require-draft", helper)
        self.assertIn("plan-upload", helper)
        self.assertIn("--paginate --slurp", helper)
        self.assertIn('gh release upload "$tag" "${upload_assets[@]}"', helper)
        self.assertNotIn("--clobber", helper)
        # The by-tag REST endpoint 404s for drafts; the helper only uploads to a
        # draft, so it must resolve the release ID through `gh release view`.
        self.assertNotIn("releases/tags/", helper)
        self.assertIn('gh release view "$tag" --json databaseId', helper)
        for job_name, step_name in upload_steps:
            with self.subTest(job=job_name, step=step_name):
                step = next(
                    candidate
                    for candidate in workflow["jobs"][job_name]["steps"]
                    if candidate.get("name") == step_name
                )
                self.assertIn(".github/scripts/upload-release-assets.sh", step["run"])
                self.assertNotIn("gh release upload", step["run"])

    def test_release_record_asset(self) -> None:
        job = read_workflow("release.yml")["jobs"]["upload"]
        scripts = "\n".join(step.get("run", "") for step in job.get("steps", []))
        for expected in ("release.json", "tag_object", "workflow_sha", "jq"):
            with self.subTest(expected=expected):
                self.assertIn(expected, scripts)

    def test_package_verifies_attestations_before_validation(self) -> None:
        job = read_workflow("release.yml")["jobs"]["package"]
        steps = job.get("steps", [])
        names = [step.get("name") for step in steps]
        verify_index = names.index("Verify archive provenance")
        download_index = names.index("Download this tag's source assets")
        validation_index = names.index("Validate all active inputs and render metadata")
        self.assertLess(download_index, verify_index)
        self.assertLess(verify_index, validation_index)
        script = steps[verify_index].get("run", "")
        for expected in (
            "gh attestation verify",
            "--signer-workflow",
            "--source-digest",
            "--deny-self-hosted-runners",
            "--format json",
            "packaging/release.py verify-attestation",
            '--source-digest "$GITHUB_SHA"',
            '--run-id "$GITHUB_RUN_ID"',
        ):
            with self.subTest(expected=expected):
                self.assertIn(expected, script)
        self.assertEqual("read", job.get("permissions", {}).get("attestations"))

    def test_release_downloads_check_asset_sizes_first(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name, step_name in (
            ("package", "Download this tag's source assets"),
            ("verify-manifest", "Download every draft asset"),
        ):
            with self.subTest(job=job_name):
                steps = {s.get("name"): s for s in jobs[job_name]["steps"]}
                script = steps[step_name].get("run", "")
                self.assertIn("gh release view", script)
                self.assertIn("check-asset-sizes", script)
                self.assertLess(
                    script.index("check-asset-sizes"),
                    script.index("download-release-assets.sh"),
                )

    def test_package_provenance_rehearsal(self) -> None:
        if shutil.which("bash") is None:
            self.skipTest("bash is required for the package provenance rehearsal")
        job = read_workflow("release.yml")["jobs"]["package"]
        step = next(
            candidate
            for candidate in job.get("steps", [])
            if candidate.get("name") == "Verify archive provenance"
        )
        script = step["run"]
        admitted_sha = "38ea6674e95abc580c473ed708332cd3d14e97ea"
        signing_sha = "e45b37fb590f7aac8d3580ab22be6cd2b450c43f"
        self.assertNotEqual(admitted_sha, signing_sha)
        with tempfile.TemporaryDirectory() as temporary_directory:
            temporary_path = Path(temporary_directory)
            assets = temporary_path / "assets"
            assets.mkdir()
            for name in ("thegn-v1.2.3-a.tar.gz", "thegn-v1.2.3-b.tar.gz"):
                (assets / name).write_bytes(b"")
            (assets / "thegn-v1.2.3-a.tar.gz.sha256").write_text(
                "not an archive\n", encoding="utf-8"
            )
            stub_dir = temporary_path / "bin"
            stub_dir.mkdir()
            log_path = temporary_path / "gh.log"
            stub = stub_dir / "gh"
            stub.write_text(
                "#!/bin/sh\n"
                'printf \'%s\\n\' "$*" >> "$GH_LOG"\n'
                'if [ -n "$GH_FAIL" ]; then\n'
                '  case "$*" in *"/$GH_FAIL "*) exit 1;; esac\n'
                "fi\n"
                'if [ "$GH_FOREIGN_RUN" = 1 ]; then\n'
                '  run_uri="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/other/attempts/1"\n'
                "else\n"
                '  run_uri="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/attempts/1"\n'
                "fi\n"
                'runner_environment="github-hosted"\n'
                'if [ "$GH_SELF_HOSTED" = 1 ]; then runner_environment="self-hosted"; fi\n'
                'printf \'[{"verificationResult":{"signature":{"certificate":{"sourceRepositoryURI":"%s/%s",'
                '"buildSignerURI":"%s/%s/.github/workflows/release.yml@refs/tags/v1.2.3",'
                '"sourceRepositoryDigest":"%s","runnerEnvironment":"%s","runInvocationURI":"%s"}},'
                '"statement":{"subject":[{"name":"archive","digest":{"sha256":"%s"}}]}}}]\\n\' '
                '"$GITHUB_SERVER_URL" "$GITHUB_REPOSITORY" "$GITHUB_SERVER_URL" "$GITHUB_REPOSITORY" '
                '"$GITHUB_SHA" "$runner_environment" "$run_uri" '
                f'"{hashlib.sha256(bytes()).hexdigest()}"\n',
                encoding="utf-8",
            )
            stub.chmod(0o755)

            def run_case(
                *,
                fail: str = "",
                foreign_run: bool = False,
                self_hosted: bool = False,
                empty: bool = False,
            ) -> subprocess.CompletedProcess[str]:
                log_path.write_text("", encoding="utf-8")
                if empty:
                    for archive in assets.glob("*.tar.gz"):
                        archive.unlink()
                environment = os.environ.copy()
                environment.update(
                    {
                        "PATH": f"{stub_dir}{os.pathsep}{environment.get('PATH', '')}",
                        "PACKAGE_ROOT": str(temporary_path),
                        "TAG": "v1.2.3",
                        "GITHUB_REPOSITORY": "o/r",
                        "ADMITTED_SHA": admitted_sha,
                        "GITHUB_SHA": signing_sha,
                        "GITHUB_SERVER_URL": "https://github.com",
                        "GITHUB_RUN_ID": "12345",
                        "GITHUB_TOKEN": "x",
                        "GH_LOG": str(log_path),
                        "GH_FAIL": fail,
                        "GH_FOREIGN_RUN": "1" if foreign_run else "0",
                        "GH_SELF_HOSTED": "1" if self_hosted else "0",
                    }
                )
                return subprocess.run(
                    ["bash", "-c", script],
                    env=environment,
                    check=False,
                    capture_output=True,
                    text=True,
                    cwd=ROOT,
                )

            result = run_case(fail="")
            self.assertEqual(0, result.returncode, result.stderr)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertEqual(2, len(calls))
            for call in calls:
                self.assertTrue(call.startswith("attestation verify "))
                self.assertIn(f"--source-digest {signing_sha}", call)
                self.assertIn("--repo o/r", call)
                self.assertIn("--format json", call)
            self.assertTrue(any("thegn-v1.2.3-a.tar.gz" in call for call in calls))
            self.assertTrue(any("thegn-v1.2.3-b.tar.gz" in call for call in calls))
            self.assertFalse(any(".sha256" in call for call in calls))

            result = run_case(fail="thegn-v1.2.3-b.tar.gz")
            self.assertNotEqual(0, result.returncode)

            result = run_case(foreign_run=True)
            self.assertNotEqual(0, result.returncode)
            self.assertIn("not bound to this workflow run", result.stdout)
            self.assertIn("not bound to this workflow run", result.stderr)

            result = run_case(self_hosted=True)
            self.assertNotEqual(0, result.returncode)
            self.assertIn("not bound to this workflow run", result.stdout)
            self.assertIn("untrusted runner", result.stderr)

            result = run_case(fail="", empty=True)
            self.assertNotEqual(0, result.returncode)
            self.assertEqual("", log_path.read_text(encoding="utf-8"))

    def test_no_job_holds_both_deploy_keys(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        serialized = {name: yaml.safe_dump(job) for name, job in jobs.items()}
        for name, job_text in serialized.items():
            with self.subTest(job=name):
                self.assertFalse(
                    "HOMEBREW_TAP_DEPLOY_KEY" in job_text
                    and "AUR_DEPLOY_KEY" in job_text
                )
        for key_name in ("HOMEBREW_TAP_DEPLOY_KEY", "AUR_DEPLOY_KEY"):
            containing_jobs = [
                name for name, job_text in serialized.items() if key_name in job_text
            ]
            expected = "publish-homebrew" if key_name.startswith("HOMEBREW") else "publish-aur"
            self.assertEqual([expected], containing_jobs)

    def test_makepkg_runs_only_in_credential_free_job(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        makepkg_jobs = {
            name
            for name, job in jobs.items()
            if "makepkg" in yaml.safe_dump(job)
        }
        self.assertEqual({"aur-srcinfo"}, makepkg_jobs)
        job = jobs["aur-srcinfo"]
        self.assertNotIn("environment", job)
        self.assertEqual({"contents": "read"}, job.get("permissions"))
        self.assertNotIn("secrets.", yaml.safe_dump(job))

    def test_publish_jobs_use_distinct_environments(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        homebrew_environment = jobs["publish-homebrew"].get("environment")
        aur_environment = jobs["publish-aur"].get("environment")
        self.assertTrue(homebrew_environment)
        self.assertTrue(aur_environment)
        self.assertNotEqual(homebrew_environment, aur_environment)

    def test_publish_aur_consumes_srcinfo_artifact(self) -> None:
        job = read_workflow("release.yml")["jobs"]["publish-aur"]
        self.assertIn("aur-srcinfo", job.get("needs", []))
        steps = job.get("steps", [])
        downloads = [
            step for step in steps
            if step.get("uses", "").startswith("actions/download-artifact@")
        ]
        self.assertEqual(1, len(downloads))
        self.assertEqual(
            "${{ needs.aur-srcinfo.outputs.metadata_artifact_id }}",
            downloads[0].get("with", {}).get("artifact-ids"),
        )
        srcinfo_job = read_workflow("release.yml")["jobs"]["aur-srcinfo"]
        self.assertEqual(
            "${{ steps.upload-metadata.outputs.artifact-id }}",
            srcinfo_job.get("outputs", {}).get("metadata_artifact_id"),
        )
        self.assertEqual(
            "${{ steps.metadata-digests.outputs.producer_attempt }}",
            srcinfo_job.get("outputs", {}).get("producer_attempt"),
        )
        self.assertEqual(
            "${{ steps.metadata-digests.outputs.producer_source_sha }}",
            srcinfo_job.get("outputs", {}).get("producer_source_sha"),
        )
        uploads = [
            step for step in srcinfo_job.get("steps", [])
            if step.get("uses", "").startswith("actions/upload-artifact@")
        ]
        self.assertEqual(1, len(uploads))
        self.assertEqual("upload-metadata", uploads[0].get("id"))
        self.assertIn(
            "${{ github.run_attempt }}", uploads[0].get("with", {}).get("name", "")
        )
        self.assertIs(uploads[0].get("with", {}).get("include-hidden-files"), True)
        job_text = yaml.safe_dump(job)
        self.assertNotIn("makepkg", job_text)
        self.assertNotRegex(job_text, r"(?m)\bsource\s+[^\n]*PKGBUILD")
        validation = next(
            step for step in steps
            if step.get("name") == "Require exactly the generated AUR metadata files"
        )
        validation_script = validation.get("run", "")
        self.assertIn("LC_ALL=C sort", validation_script)
        self.assertIn('[ "${#artifact_files[@]}" -ne 3 ]', validation_script)
        self.assertIn('[ "${artifact_files[2]:-}" != metadata-digests.json ]', validation_script)
        self.assertIn('[ -L "$RUNNER_TEMP/aur-metadata/.SRCINFO" ]', validation_script)
        self.assertIn('[ -L "$RUNNER_TEMP/aur-metadata/PKGBUILD" ]', validation_script)
        self.assertIn('[ -L "$RUNNER_TEMP/aur-metadata/metadata-digests.json" ]', validation_script)
        self.assertIn("verify-aur-metadata-digests", validation_script)
        self.assertIn(
            '"${{ needs.aur-srcinfo.outputs.producer_attempt }}"',
            validation_script,
        )
        self.assertIn(
            '"${{ needs.aur-srcinfo.outputs.producer_source_sha }}"',
            validation_script,
        )
        srcinfo_generation = next(
            step for step in srcinfo_job["steps"]
            if step.get("name") == "Generate and bound AUR source metadata"
        )
        self.assertIn("write-aur-metadata-digests", srcinfo_generation.get("run", ""))

    def test_publish_roots_live_under_runner_temp(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for name in ("publish-homebrew", "publish-aur", "aur-srcinfo"):
            job = jobs[name]
            for step in job.get("steps", []):
                script = step.get("run", "")
                if "mktemp -d" in script:
                    with self.subTest(job=name, step=step.get("name")):
                        for match in re.findall(
                            r'mktemp -d(?:\s+("?[^\s)]+))?', script
                        ):
                            self.assertTrue(
                                match.lstrip('"').startswith("$RUNNER_TEMP/"),
                                f"mktemp directory must be under RUNNER_TEMP: {match!r}",
                            )

    def test_publishers_push_with_lease(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name, step_name in (
            ("publish-homebrew", "Publish Homebrew formula"),
            ("publish-aur", "Publish generated AUR metadata"),
        ):
            steps = jobs[job_name]["steps"]
            step = next(item for item in steps if item.get("name") == step_name)
            script = step.get("run", "")
            summary_name = (
                "Summarize Homebrew publication"
                if job_name == "publish-homebrew"
                else "Summarize AUR publication"
            )
            summary = next(item for item in steps if item.get("name") == summary_name)
            summary_script = summary.get("run", "")
            with self.subTest(job=job_name):
                self.assertEqual("publish", step.get("id"))
                self.assertIn("--force-with-lease=", script)
                self.assertIn("ls-remote", script)
                self.assertIn("GITHUB_OUTPUT", script)
                self.assertIn("publication-ledger-intent", script)
                self.assertIn("publication-ledger-ready", script)
                self.assertIn("publication-ledger-outcome", script)
                self.assertIn("--target-repository", script)
                self.assertIn("--target-ref", script)
                self.assertIn("--candidate-bundle", script)
                self.assertIn("prior_old=", script)
                self.assertIn("candidate_bundle", script)
                self.assertIn("resuming=true", script)
                self.assertIn('--force-with-lease="refs/heads/$branch:$approved_old"', script)
                self.assertIn("diverged from the approved old tip and candidate", script)
                self.assertLess(
                    script.index("cat-file blob HEAD:"),
                    script.index("publication-ledger-intent"),
                )
                self.assertIn(
                    "Verify the active publication ledger ruleset",
                    "\n".join(item.get("name", "") for item in steps),
                )
                self.assertNotRegex(script, r"(?m)^\s*git .*push origin HEAD\s*$")
                self.assertIn('[ -z "$BRANCH" ]', summary_script)
                self.assertIn(
                    "before the target was cloned; remote state unknown", summary_script
                )

    def test_reconciliation_has_an_explicit_documented_cli_invocation(self) -> None:
        documentation = (ROOT / "RELEASING.md").read_text(encoding="utf-8")
        self.assertIn("publication-reconcile", documentation)
        self.assertIn("--homebrew-remote", documentation)
        self.assertIn("--aur-remote", documentation)
        self.assertIn("--remote \"$ledger_remote\"", documentation)

    def test_external_publication_receipts_are_pinned_credential_free_artifacts(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name, target, receipt_name, artifact_path in (
            (
                "publish-homebrew",
                "homebrew",
                "Write Homebrew publication receipt",
                "${{ runner.temp }}/release-publication-homebrew.json",
            ),
            (
                "publish-aur",
                "aur",
                "Write AUR publication receipt",
                "${{ runner.temp }}/release-publication-aur.json",
            ),
        ):
            job = jobs[job_name]
            steps = job["steps"]
            names = [step.get("name") for step in steps]
            write_index = names.index(receipt_name)
            key_cleanup_index = names.index(
                "Remove temporary Homebrew deploy key"
                if target == "homebrew"
                else "Remove temporary AUR deploy key"
            )
            workspace_cleanup_index = names.index(
                "Remove Homebrew publication workspace"
                if target == "homebrew"
                else "Remove AUR publication workspace"
            )
            upload = steps[workspace_cleanup_index + 1]
            write_script = steps[write_index].get("run", "")
            with self.subTest(target=target):
                self.assertEqual("read", job["permissions"]["actions"])
                self.assertEqual(
                    "steps.publish.outcome == 'success'", steps[write_index].get("if")
                )
                self.assertLess(key_cleanup_index, write_index)
                self.assertLess(write_index, workspace_cleanup_index)
                upload_action = upload.get("uses", "").split(" #", maxsplit=1)[0]
                self.assertEqual(
                    "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
                    upload_action,
                )
                self.assertEqual("steps.receipt.outcome == 'success'", upload.get("if"))
                self.assertLess(workspace_cleanup_index, steps.index(upload))
                self.assertEqual(artifact_path, upload.get("with", {}).get("path"))
                self.assertEqual(90, upload.get("with", {}).get("retention-days"))
                artifact_prefix = (
                    f"release-publication-{target}-"
                    "${{ inputs.tag }}-${{ github.run_id }}-${{ github.run_attempt }}"
                )
                self.assertIn(artifact_prefix, upload["with"]["name"])
                for required in (
                    "write-publication-receipt",
                    "release-workflow-run.json",
                    "release-manifest-attestation.json",
                    "release-tag-identity.json",
                    "--release-manifest",
                    "--verification",
                    "--tag-identity",
                    "--old-oid",
                    "--new-oid",
                    "--observed-oid",
                    "--publication-run-id",
                    "--publication-run-attempt",
                    "--server-url",
                    "--published-blob",
                    "--publication-source-sha",
                ):
                    self.assertIn(required, write_script)
                self.assertFalse(
                    any("DEPLOY_KEY" in name for name in steps[write_index].get("env", {}))
                )
                self.assertIn("rm -f", steps[key_cleanup_index].get("run", ""))
                self.assertEqual("always()", steps[key_cleanup_index].get("if"))
                self.assertNotIn("DEPLOY_KEY", write_script)
                self.assertNotIn("$PUBLISH_ROOT/keys/", write_script)
                if target == "aur":
                    for required in (
                        "--metadata-sidecar",
                        "--metadata-artifact-id",
                        "--metadata-producer-attempt",
                        "--metadata-producer-source-sha",
                    ):
                        self.assertIn(required, write_script)

    def test_publication_saga_uses_exact_receipts_and_records_partial_state(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        saga = jobs["publication-saga"]
        self.assertEqual(["publish-homebrew", "publish-aur"], saga["needs"])
        self.assertIn("always()", saga["if"])
        self.assertEqual(
            {"actions": "read", "contents": "read"},
            saga["permissions"],
        )
        for target, job_name in (("homebrew", "publish-homebrew"), ("aur", "publish-aur")):
            display = "Homebrew" if target == "homebrew" else "AUR"
            publisher = jobs[job_name]
            steps = publisher["steps"]
            upload = next(step for step in steps if step.get("name") == f"Upload {display} publication receipt")
            self.assertEqual("upload-receipt", upload.get("id"))
            self.assertEqual(
                "${{ steps.upload-receipt.outputs.artifact-id }}",
                publisher["outputs"]["receipt_artifact_id"],
            )
            download = next(
                step
                for step in saga["steps"]
                if step.get("name") == f"Download {display} receipt by immutable artifact ID"
            )
            self.assertEqual(
                "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
                upload["uses"],
            )
            self.assertEqual(
                "actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333",
                download["uses"],
            )
            self.assertEqual("${{ secrets.GITHUB_TOKEN }}", download["with"]["github-token"])
            self.assertIn(
                f"${{{{ needs.{job_name}.outputs.receipt_artifact_id }}}}",
                download["with"]["artifact-ids"],
            )
            self.assertTrue(download["continue-on-error"])
        writer = next(step for step in saga["steps"] if step.get("name") == "Write read-only cross-target saga ledger")
        writer_script = writer["run"]
        for required in (
            "publication-saga",
            "--homebrew-result",
            "--homebrew-ready",
            "--homebrew-outcome",
            "--homebrew-artifact-id",
            "--aur-result",
            "--aur-ready",
            "--aur-outcome",
            "--aur-artifact-id",
            "--output",
            "--summary",
        ):
            self.assertIn(required, writer_script)
        self.assertIn("needs.publish-homebrew.result", str(writer["env"]))
        self.assertIn("needs.publish-aur.result", str(writer["env"]))
        artifact = next(
            step for step in saga["steps"]
            if step.get("name") == "Upload durable cross-target saga ledger"
        )
        self.assertEqual(90, artifact["with"]["retention-days"])
        self.assertIn("always()", artifact["if"])
        fail_closed = next(
            step for step in saga["steps"]
            if step.get("name") == "Fail on incomplete or ambiguous publication state"
        )
        self.assertIn("$state" , fail_closed["run"])
        self.assertIn("state" , fail_closed["run"])
        self.assertNotIn("actions: write", str(saga["permissions"]))
        self.assertNotIn("contents: write", str(saga["permissions"]))

    def test_publish_cas_rehearsal(self) -> None:
        if shutil.which("git") is None or shutil.which("bash") is None:
            self.skipTest("git and bash are required for the local publication rehearsal")
        real_git = shutil.which("git")
        self.assertIsNotNone(real_git)

        jobs = read_workflow("release.yml")["jobs"]
        publishers = (
            ("publish-homebrew", "Publish Homebrew formula", "main"),
            ("publish-aur", "Publish generated AUR metadata", "master"),
        )

        def git(*args: str, env: dict[str, str] | None = None) -> str:
            git_environment = os.environ.copy()
            git_environment.update(
                {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}
            )
            if env is not None:
                git_environment.update(env)
            completed = subprocess.run(
                ["git", "-c", "commit.gpgsign=false", *args],
                check=True,
                capture_output=True,
                text=True,
                env=git_environment,
            )
            return completed.stdout.strip()

        def make_remote(root: Path, branch: str) -> tuple[Path, str]:
            bare = root / "target.git"
            git("init", "--bare", f"--initial-branch={branch}", str(bare))
            seed = root / "seed"
            git("clone", str(bare), str(seed))
            git("-C", str(seed), "config", "user.name", "Fixture")
            git("-C", str(seed), "config", "user.email", "fixture@example.invalid")
            (seed / "README").write_text("initial\n", encoding="utf-8")
            git("-C", str(seed), "add", "README")
            git(
                "-C", str(seed), "-c", "user.name=Fixture",
                "-c", "user.email=fixture@example.invalid", "commit", "-m", "initial",
            )
            git("-C", str(seed), "push", "origin", f"HEAD:refs/heads/{branch}")
            return bare, git("-C", str(seed), "rev-parse", "HEAD")

        def run_publisher(
            parent: Path,
            script: str,
            url: str,
            bare: Path,
            *,
            content: str,
            publication_operation: str = "publish-external",
            seed_companion: bool = True,
            wrapper_path: Path | None = None,
            ledger_path: Path | None = None,
            push_failure: str | None = None,
        ) -> tuple[subprocess.CompletedProcess[str], dict[str, str], dict[str, object]]:
            root = parent / f"run-{len(list(parent.glob('run-*')))}"
            publish_root = root / "root"
            (publish_root / "metadata").mkdir(parents=True)
            (publish_root / "keys").mkdir()
            runner_temp = root / "runner"
            (runner_temp / "aur-metadata").mkdir(parents=True)
            manifest = {
                "tag_object": "c" * 40,
                "commit": "d" * 40,
                "workflow_sha": "e" * 40,
                "run_id": "12345",
            }
            manifest_path = publish_root / "metadata" / "thegn-v1.2.3-manifest.json"
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            (runner_temp / "release-workflow-run.json").write_text(
                '{"run_attempt":1}', encoding="utf-8"
            )
            ledger = ledger_path or root / "ledger.git"
            if not ledger.exists():
                subprocess.run([real_git, "init", "--bare", str(ledger)], check=True, capture_output=True)
            companion = "aur" if "homebrew" in url else "homebrew"
            companion_bundle = root / "companion.bundle"
            companion_bundle.write_bytes(b"companion candidate")
            companion_args = [
                "python3", str(ROOT / "packaging/release.py"), "publication-ledger-intent",
                "--remote", str(ledger), "--tag", "v1.2.3",
                "--manifest-sha256", hashlib.sha256(manifest_path.read_bytes()).hexdigest(),
                "--tag-object", manifest["tag_object"], "--source-commit", manifest["commit"],
                "--workflow-sha", manifest["workflow_sha"], "--release-run-id", "12345",
                "--release-run-attempt", "1", "--repository", "fixture/thegn",
                "--target", companion, "--old-oid", "a" * 40,
                "--candidate-oid", ("1" if companion == "aur" else "2") * 40,
                "--target-repository", ("archlinux/thegn-bin" if companion == "aur" else "o/homebrew-thegn"),
                "--target-ref", ("refs/heads/master" if companion == "aur" else "refs/heads/main"),
                "--candidate-bundle", str(companion_bundle),
            ]
            # THE-423-S2-S1: an intent binds the approved metadata digests.
            for blob in (("PKGBUILD", ".SRCINFO") if companion == "aur" else ("Formula/thegn.rb",)):
                companion_args += ["--approved-blob", f"{blob}={'f' * 64}"]
            if seed_companion:
                subprocess.run(companion_args, check=True, capture_output=True, text=True)
            (publish_root / "metadata" / "thegn-v1.2.3-homebrew.rb").write_text(
                content, encoding="utf-8"
            )
            (runner_temp / "aur-metadata" / "PKGBUILD").write_text(
                content, encoding="utf-8"
            )
            (runner_temp / "aur-metadata" / ".SRCINFO").write_text(
                f"pkgname = thegn-bin\ncontent = {content}", encoding="utf-8"
            )
            # The AUR publish job reads its approved digests from this sidecar.
            subprocess.run(
                [
                    "python3", str(ROOT / "packaging/release.py"), "write-aur-metadata-digests",
                    "--files-dir", str(runner_temp / "aur-metadata"),
                    "--output", str(runner_temp / "aur-metadata" / "metadata-digests.json"),
                    "--tag", "v1.2.3", "--repository", "fixture/thegn",
                    "--run-id", "12345", "--run-attempt", "1",
                    "--source-sha", manifest["commit"],
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            output = root / "github-output"
            output.parent.mkdir(parents=True, exist_ok=True)
            git_config = {
                "GIT_CONFIG_COUNT": "3",
                "GIT_CONFIG_KEY_0": f"url.file://{bare}.insteadOf",
                "GIT_CONFIG_VALUE_0": url,
                "GIT_CONFIG_KEY_1": "commit.gpgsign",
                "GIT_CONFIG_VALUE_1": "false",
                "GIT_CONFIG_KEY_2": f"url.file://{ledger}.insteadOf",
                "GIT_CONFIG_VALUE_2": "https://x-access-token:fixture-token@github.com/fixture/thegn.git",
                "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_CONFIG_NOSYSTEM": "1",
                "PUBLISH_ROOT": str(publish_root),
                "RUNNER_TEMP": str(runner_temp),
                "GITHUB_WORKSPACE": str(ROOT),
                "GITHUB_OUTPUT": str(output),
                "TAG": "v1.2.3",
                "PUBLICATION_OPERATION": publication_operation,
                "TAP_REPOSITORY": "o/homebrew-thegn",
                "GITHUB_TOKEN": "fixture-token",
                "GITHUB_SERVER_URL": "https://github.com",
                "GITHUB_REPOSITORY": "fixture/thegn",
                "GITHUB_TOKEN": "fixture-token",
            }
            environment = os.environ.copy()
            environment.update(git_config)
            if push_failure is not None:
                failure_wrapper = root / "bin" / "git"
                failure_wrapper.parent.mkdir(parents=True)
                failure_wrapper.write_text(
                    "#!/usr/bin/env python3\n"
                    "import os, subprocess, sys\n"
                    "real = os.environ['REAL_GIT']\n"
                    "args = sys.argv[1:]\n"
                    "target_ref = 'refs/heads/' + os.environ['TARGET_BRANCH']\n"
                    "if 'push' in args and any(arg.endswith(target_ref) for arg in args):\n"
                    "    if os.environ['PUSH_FAILURE'] == 'before':\n"
                    "        sys.exit(1)\n"
                    "    result = subprocess.run([real, *args])\n"
                    "    if os.environ['PUSH_FAILURE'] == 'after' and result.returncode == 0:\n"
                    "        sys.exit(1)\n"
                    "    sys.exit(result.returncode)\n"
                    "os.execv(real, [real, *args])\n",
                    encoding="utf-8",
                )
                failure_wrapper.chmod(0o755)
                wrapper_path = failure_wrapper
                environment["PUSH_FAILURE"] = push_failure
            if wrapper_path is not None:
                environment["PATH"] = f"{wrapper_path.parent}:{environment['PATH']}"
                environment["REAL_GIT"] = real_git or "git"
                environment["BARE_REPO"] = str(bare)
                environment["CONCURRENT_CLONE"] = str(parent / "concurrent")
                environment["TARGET_BRANCH"] = "main" if "homebrew" in url else "master"
            completed = subprocess.run(
                ["bash", "-c", script],
                check=False,
                capture_output=True,
                text=True,
                env=environment,
            )
            values = {}
            if output.exists():
                values = dict(
                    line.split("=", 1)
                    for line in output.read_text(encoding="utf-8").splitlines()
                    if "=" in line
                )
            readback = subprocess.run(
                ["python3", str(ROOT / "packaging/release.py"), "publication-ledger-read",
                 "--remote", str(ledger), "--tag", "v1.2.3"],
                check=True, capture_output=True, text=True,
            )
            return completed, values, json.loads(readback.stdout)

        def replace_approved_digest(ledger: Path, target: str, work: Path) -> None:
            clone = work / "ledger-edit"
            ref = "refs/heads/release-publication-ledger/" + hashlib.sha256(
                b"v1.2.3"
            ).hexdigest()
            subprocess.run(
                [real_git, "init", str(clone)],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [real_git, "-C", str(clone), "remote", "add", "origin", str(ledger)],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [real_git, "-C", str(clone), "fetch", "origin", ref],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [real_git, "-C", str(clone), "checkout", "-b", "ledger", "FETCH_HEAD"],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [real_git, "-C", str(clone), "config", "user.name", "Fixture"],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [real_git, "-C", str(clone), "config", "user.email", "fixture@example.invalid"],
                check=True,
                capture_output=True,
                text=True,
            )
            ledger_file = clone / "ledger.json"
            value = json.loads(ledger_file.read_text(encoding="utf-8"))
            for blob in value["targets"][target]["approved_blobs"]:
                value["targets"][target]["approved_blobs"][blob] = "0" * 64
            ledger_file.write_text(
                json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8"
            )
            subprocess.run(
                [real_git, "-C", str(clone), "add", "ledger.json"],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [
                    real_git,
                    "-c",
                    "commit.gpgsign=false",
                    "-C",
                    str(clone),
                    "commit",
                    "-m",
                    "corrupt approved digest",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            subprocess.run(
                [real_git, "-C", str(clone), "push", "origin", f"HEAD:{ref}"],
                check=True,
                capture_output=True,
                text=True,
            )

        def seed_aur_intent(ledger: Path, manifest_path: Path, manifest: dict[str, str]) -> None:
            bundle = ledger.parent / "paired-aur-candidate.bundle"
            bundle.write_bytes(b"paired AUR candidate")
            subprocess.run(
                [
                    "python3", str(ROOT / "packaging/release.py"), "publication-ledger-intent",
                    "--remote", str(ledger), "--tag", "v1.2.3",
                    "--manifest-sha256", hashlib.sha256(manifest_path.read_bytes()).hexdigest(),
                    "--tag-object", manifest["tag_object"], "--source-commit", manifest["commit"],
                    "--workflow-sha", manifest["workflow_sha"], "--release-run-id", "12345",
                    "--release-run-attempt", "1", "--repository", "fixture/thegn",
                    "--target", "aur", "--old-oid", "a" * 40,
                    "--candidate-oid", "1" * 40,
                    "--target-repository", "archlinux/thegn-bin",
                    "--target-ref", "refs/heads/master", "--candidate-bundle", str(bundle),
                    "--approved-blob", f"PKGBUILD={'f' * 64}",
                    "--approved-blob", f".SRCINFO={'f' * 64}",
                ],
                check=True,
                capture_output=True,
                text=True,
            )

        for job_name, step_name, branch in publishers:
            url = (
                "git@github.com:o/homebrew-thegn.git"
                if job_name == "publish-homebrew"
                else "ssh://aur@aur.archlinux.org/thegn-bin.git"
            )
            step = next(
                item for item in jobs[job_name]["steps"]
                if item.get("name") == step_name
            )
            with self.subTest(job=job_name):
                with tempfile.TemporaryDirectory() as temporary:
                    parent = Path(temporary)
                    bare, initial = make_remote(parent, branch)
                    changed, changed_values, changed_ledger = run_publisher(
                        parent, step["run"], url, bare, content="changed\n"
                    )
                    self.assertEqual(0, changed.returncode, changed.stderr)
                    self.assertEqual("committed", changed_values.get("outcome"))
                    own_target = "homebrew" if job_name == "publish-homebrew" else "aur"
                    self.assertEqual("committed", changed_ledger["targets"][own_target]["outcome"])
                    self.assertEqual(initial, changed_values.get("old"))
                    self.assertEqual(
                        changed_values.get("new"),
                        git("--git-dir", str(bare), "rev-parse", f"refs/heads/{branch}"),
                    )

                    unchanged, unchanged_values, unchanged_ledger = run_publisher(
                        parent, step["run"], url, bare, content="changed\n"
                    )
                    self.assertEqual(0, unchanged.returncode, unchanged.stderr)
                    self.assertEqual("unchanged", unchanged_values.get("outcome"))
                    self.assertEqual("unchanged", unchanged_ledger["targets"][own_target]["outcome"])
                    self.assertEqual(
                        changed_values.get("new"),
                        git("--git-dir", str(bare), "rev-parse", f"refs/heads/{branch}"),
                    )

                    wrapper_dir = parent / "wrapper-bin"
                    wrapper_dir.mkdir()
                    wrapper = wrapper_dir / "git"
                    wrapper.write_text(
                        "#!/usr/bin/env python3\n"
                        "import os, pathlib, subprocess, sys\n"
                        "real = os.environ['REAL_GIT']\n"
                        "args = sys.argv[1:]\n"
                        "if 'push' in args and any(arg.endswith(f\":refs/heads/{os.environ['TARGET_BRANCH']}\") for arg in args):\n"
                        "    clone = pathlib.Path(os.environ['CONCURRENT_CLONE'])\n"
                        "    subprocess.run([real, '-c', 'commit.gpgsign=false', 'clone', os.environ['BARE_REPO'], str(clone)], check=True)\n"
                        "    subprocess.run([real, '-c', 'commit.gpgsign=false', '-C', str(clone), 'config', 'user.name', 'Maintainer'], check=True)\n"
                        "    subprocess.run([real, '-c', 'commit.gpgsign=false', '-C', str(clone), 'config', 'user.email', 'maintainer@example.invalid'], check=True)\n"
                        "    (clone / 'maintainer-change').write_text('concurrent\\n')\n"
                        "    subprocess.run([real, '-c', 'commit.gpgsign=false', '-C', str(clone), 'add', 'maintainer-change'], check=True)\n"
                        "    subprocess.run([real, '-c', 'commit.gpgsign=false', '-C', str(clone), '-c', 'user.name=Maintainer', '-c', 'user.email=maintainer@example.invalid', 'commit', '-m', 'concurrent'], check=True)\n"
                        "    subprocess.run([real, '-c', 'commit.gpgsign=false', '-C', str(clone), 'push', 'origin', 'HEAD'], check=True)\n"
                        "os.execv(real, [real, *args])\n",
                        encoding="utf-8",
                    )
                    wrapper.chmod(0o755)
                    concurrent, concurrent_values, concurrent_ledger = run_publisher(
                        parent,
                        step["run"],
                        url,
                        bare,
                        content="candidate after race\n",
                        wrapper_path=wrapper,
                    )
                    remote_tip = git(
                        "--git-dir", str(bare), "rev-parse", f"refs/heads/{branch}"
                    )
                    self.assertNotEqual(0, concurrent.returncode)
                    self.assertEqual(changed_values.get("new"), concurrent_values.get("old"))
                    self.assertEqual(concurrent_values.get("observed"), remote_tip)
                    self.assertEqual(
                        "conflict", concurrent_ledger["targets"][own_target]["outcome"]
                    )
                    self.assertNotEqual(concurrent_values.get("old"), remote_tip)
                    self.assertNotEqual(concurrent_values.get("new"), remote_tip)

                    for failure_mode in ("before", "after"):
                        with self.subTest(job=job_name, push_failure=failure_mode):
                            failure_root = parent / f"push-{failure_mode}"
                            failure_root.mkdir()
                            failure_bare, failure_old = make_remote(failure_root, branch)
                            durable_ledger = failure_root / "ledger.git"
                            failed, failed_values, failed_ledger = run_publisher(
                                failure_root,
                                step["run"],
                                url,
                                failure_bare,
                                content="resumable candidate\n",
                                ledger_path=durable_ledger,
                                push_failure=failure_mode,
                            )
                            self.assertNotEqual(0, failed.returncode)
                            approved_candidate = failed_values.get("new")
                            self.assertTrue(approved_candidate)
                            failure_target = failed_ledger["targets"][own_target]
                            self.assertEqual(failure_old, failure_target["old_oid"])
                            self.assertEqual(approved_candidate, failure_target["candidate_oid"])
                            expected_after_failure = (
                                failure_old if failure_mode == "before" else approved_candidate
                            )
                            self.assertEqual(
                                expected_after_failure,
                                git(
                                    "--git-dir", str(failure_bare), "rev-parse",
                                    f"refs/heads/{branch}",
                                ),
                            )

                            resumed, resumed_values, resumed_ledger = run_publisher(
                                failure_root,
                                step["run"],
                                url,
                                failure_bare,
                                content="resumable candidate\n",
                                ledger_path=durable_ledger,
                            )
                            self.assertEqual(0, resumed.returncode, resumed.stderr)
                            self.assertEqual(approved_candidate, resumed_values.get("new"))
                            self.assertEqual(
                                approved_candidate,
                                git(
                                    "--git-dir", str(failure_bare), "rev-parse",
                                    f"refs/heads/{branch}",
                                ),
                            )
                            self.assertEqual(
                                "committed",
                                resumed_ledger["targets"][own_target]["outcome"],
                            )

                    mismatch_root = parent / "approved-digest-mismatch"
                    mismatch_root.mkdir()
                    mismatch_bare, mismatch_old = make_remote(mismatch_root, branch)
                    mismatch_ledger = mismatch_root / "ledger.git"
                    mismatch_failed, _, _ = run_publisher(
                        mismatch_root,
                        step["run"],
                        url,
                        mismatch_bare,
                        content="mismatched approval candidate\n",
                        ledger_path=mismatch_ledger,
                        push_failure="before",
                    )
                    self.assertNotEqual(0, mismatch_failed.returncode)
                    replace_approved_digest(mismatch_ledger, own_target, mismatch_root)
                    mismatch_retry, _, _ = run_publisher(
                        mismatch_root,
                        step["run"],
                        url,
                        mismatch_bare,
                        content="mismatched approval candidate\n",
                        ledger_path=mismatch_ledger,
                    )
                    self.assertNotEqual(0, mismatch_retry.returncode)
                    self.assertIn(
                        "stored metadata digest", mismatch_retry.stderr + mismatch_retry.stdout
                    )
                    self.assertEqual(
                        mismatch_old,
                        git("--git-dir", str(mismatch_bare), "rev-parse", f"refs/heads/{branch}"),
                    )

        with self.subTest(operation="standalone Homebrew, replay, then paired publication"):
            with tempfile.TemporaryDirectory() as temporary:
                parent = Path(temporary)
                url = "git@github.com:o/homebrew-thegn.git"
                step = next(
                    item for item in jobs["publish-homebrew"]["steps"]
                    if item.get("name") == "Publish Homebrew formula"
                )
                bare, initial = make_remote(parent, "main")
                ledger = parent / "ledger.git"
                git("init", "--bare", str(ledger))

                changed, changed_values, changed_ledger = run_publisher(
                    parent,
                    step["run"],
                    url,
                    bare,
                    content="formula v1.2.3\n",
                    publication_operation="publish-release",
                    seed_companion=False,
                    ledger_path=ledger,
                )
                self.assertEqual(0, changed.returncode, changed.stderr)
                self.assertEqual("committed", changed_values.get("outcome"))
                self.assertEqual(initial, changed_values.get("old"))
                self.assertEqual("committed", changed_ledger["targets"]["homebrew"]["outcome"])
                self.assertIsNone(changed_ledger["targets"]["aur"])
                published_tip = changed_values.get("new")
                self.assertEqual(
                    "formula v1.2.3",
                    git("--git-dir", str(bare), "show", "refs/heads/main:Formula/thegn.rb"),
                )
                self.assertEqual(
                    published_tip, git("--git-dir", str(bare), "rev-parse", "refs/heads/main")
                )

                manifest = {
                    "tag_object": "c" * 40,
                    "commit": "d" * 40,
                    "workflow_sha": "e" * 40,
                    "run_id": "12345",
                }
                manifest_path = (
                    parent / "run-0" / "root" / "metadata" / "thegn-v1.2.3-manifest.json"
                )
                replay, replay_values, replay_ledger = run_publisher(
                    parent,
                    step["run"],
                    url,
                    bare,
                    content="formula v1.2.3\n",
                    publication_operation="publish-release",
                    seed_companion=False,
                    ledger_path=ledger,
                )
                self.assertEqual(0, replay.returncode, replay.stderr)
                self.assertEqual("committed", replay_values.get("outcome"))
                self.assertEqual("committed", replay_ledger["targets"]["homebrew"]["outcome"])
                self.assertEqual(published_tip, replay_values.get("new"))
                self.assertIsNone(replay_ledger["targets"]["aur"])
                self.assertEqual(
                    published_tip, git("--git-dir", str(bare), "rev-parse", "refs/heads/main")
                )

                seed_aur_intent(ledger, manifest_path, manifest)
                paired, paired_values, paired_ledger = run_publisher(
                    parent,
                    step["run"],
                    url,
                    bare,
                    content="formula v1.2.3\n",
                    publication_operation="publish-external",
                    seed_companion=False,
                    ledger_path=ledger,
                )
                self.assertEqual(0, paired.returncode, paired.stderr)
                self.assertEqual("committed", paired_values.get("outcome"))
                self.assertIsInstance(paired_ledger["targets"]["homebrew"], dict)
                self.assertIsInstance(paired_ledger["targets"]["aur"], dict)

    def test_sandbox_publication_is_serialized(self) -> None:
        workflow = read_workflow("sandbox-image.yml")
        self.assertEqual("sandbox-image-publish", workflow.get("concurrency", {}).get("group"))
        self.assertFalse(workflow["concurrency"].get("cancel-in-progress"))

    def test_sandbox_image_builds_only_the_admitted_sha(self) -> None:
        jobs = read_workflow("sandbox-image.yml")["jobs"]
        expected = "${{ needs.admit.outputs.sha }}"
        build = jobs["build"]
        build_needs = build["needs"]
        build_needs = build_needs if isinstance(build_needs, list) else [build_needs]
        self.assertIn("admit", build_needs)
        checkouts = [
            step
            for step in build["steps"]
            if step.get("uses", "").startswith("actions/checkout@")
        ]
        self.assertTrue(checkouts, "build must check out the admitted source")
        for step in checkouts:
            self.assertEqual(expected, step.get("with", {}).get("ref"))
        manifest_needs = jobs["manifest"]["needs"]
        manifest_needs = manifest_needs if isinstance(manifest_needs, list) else [manifest_needs]
        self.assertCountEqual(["admit", "build"], manifest_needs)

    def test_sandbox_image_admit_is_read_only(self) -> None:
        admit = read_workflow("sandbox-image.yml")["jobs"]["admit"]
        self.assertEqual({"contents": "read"}, admit["permissions"])
        scripts = "\n".join(step.get("run", "") for step in admit["steps"])
        self.assertIn("merge-base --is-ancestor", scripts)
        self.assertIn("refs/heads/main", scripts)

    def test_sandbox_image_tag_resolved_once(self) -> None:
        jobs = read_workflow("sandbox-image.yml")["jobs"]
        expected = "${{ needs.admit.outputs.tag }}"
        for job_name in ("manifest",):
            steps = jobs[job_name]["steps"]
            self.assertFalse(
                any(step.get("name") == "resolve tag" for step in steps),
                f"{job_name} must use the admitted tag",
            )
            tag_envs = [
                step.get("env", {})["TAG"]
                for step in steps
                if "TAG" in step.get("env", {})
            ]
            self.assertTrue(tag_envs, f"{job_name} must pass TAG to publication steps")
            self.assertTrue(all(tag == expected for tag in tag_envs), tag_envs)
        self.assertFalse(
            any("TAG" in step.get("env", {}) for step in jobs["build"]["steps"]),
            "builders must not receive the publication tag",
        )

    def test_sandbox_image_manifest_uses_digests_only(self) -> None:
        manifest = read_workflow("sandbox-image.yml")["jobs"]["manifest"]
        script = next(
            step["run"]
            for step in manifest["steps"]
            if step.get("name") == "assemble + push manifest list from frozen digests"
        )
        following_lines = script.replace("\\\n", " ").splitlines()
        create_line = next(
            line for line in following_lines if "podman manifest create" in line
        )
        create_command = create_line
        self.assertIn('--authfile "$HOME/.docker/config.json"', create_command)
        self.assertIn("@$amd64_digest", create_command)
        self.assertIn("@$arm64_digest", create_command)
        self.assertNotIn("$TAG-amd64", create_command)
        self.assertNotIn("$TAG-arm64", create_command)

    def test_sandbox_image_pushes_are_generation_qualified(self) -> None:
        jobs = read_workflow("sandbox-image.yml")["jobs"]
        manifest = jobs["manifest"]
        scripts = "\n".join(step.get("run", "") for step in manifest["steps"])
        self.assertIn("$GITHUB_RUN_ID", scripts)
        self.assertIn("$GITHUB_RUN_ATTEMPT", scripts)
        self.assertIn("skopeo copy", scripts)
        self.assertIn("--digestfile", scripts)
        self.assertIn("docker-archive:", scripts)
        build = jobs["build"]
        artifact = next(
            step
            for step in build["steps"]
            if step.get("uses", "").startswith("actions/upload-artifact@")
        )
        self.assertEqual("image-${{ matrix.oci_arch }}", artifact["with"]["name"])
        self.assertEqual("${{ runner.temp }}/sandbox-image/image.tar", artifact["with"]["path"])
        self.assertEqual("error", artifact["with"]["if-no-files-found"])
        self.assertEqual(1, artifact["with"]["retention-days"])
        self.assertEqual(0, artifact["with"]["compression-level"])

    def test_sandbox_image_packages_write_is_per_job(self) -> None:
        workflow = read_workflow("sandbox-image.yml")
        jobs = workflow["jobs"]
        self.assertEqual({"contents": "read"}, workflow["permissions"])
        self.assertNotIn("packages", jobs["admit"]["permissions"])
        self.assertEqual({"contents": "read"}, jobs["build"]["permissions"])
        self.assertEqual("write", jobs["manifest"]["permissions"]["packages"])
        self.assertEqual("write", jobs["manifest"]["permissions"]["id-token"])
        self.assertEqual("write", jobs["manifest"]["permissions"]["attestations"])

    def test_sandbox_image_list_is_verified_and_attested(self) -> None:
        manifest = read_workflow("sandbox-image.yml")["jobs"]["manifest"]
        steps = manifest["steps"]
        verify_index = next(
            index
            for index, step in enumerate(steps)
            if step.get("name") == "verify pushed manifest by digest"
        )
        verify_script = steps[verify_index]["run"]
        self.assertIn(
            'skopeo inspect --raw --authfile "$HOME/.docker/config.json" \\\n  "docker://$IMAGE@$LIST_DIGEST"',
            verify_script,
        )
        self.assertIn("len(set(expected.values())) != 2", verify_script)
        self.assertIn('item.get("platform", {}).get("architecture")', verify_script)
        self.assertIn('expected.get(item.get("platform", {}).get("architecture"))', verify_script)
        push_script = steps[
            next(
                index
                for index, step in enumerate(steps)
                if step.get("name") == "assemble + push manifest list from frozen digests"
            )
        ]["run"]
        self.assertIn('--authfile "$HOME/.docker/config.json"', push_script)
        attest_index = next(
            index
            for index, step in enumerate(steps)
            if step.get("uses", "").startswith(
                "actions/attest-build-provenance@"
            )
        )
        attestation = steps[attest_index]
        self.assertGreater(attest_index, verify_index)
        self.assertEqual("${{ env.IMAGE }}", attestation["with"]["subject-name"])
        self.assertEqual(
            "${{ steps.push.outputs.digest }}",
            attestation["with"]["subject-digest"],
        )
        self.assertIs(attestation["with"]["push-to-registry"], True)
        print_index = next(
            index
            for index, step in enumerate(steps)
            if step.get("name") == "print the list digest (pin as DEFAULT_BASE_DIGEST)"
        )
        self.assertGreater(print_index, attest_index)
        self.assertGreater(print_index, verify_index)

    def test_sandbox_image_builders_hold_no_registry_credentials(self) -> None:
        build = read_workflow("sandbox-image.yml")["jobs"]["build"]
        self.assertEqual({"contents": "read"}, build["permissions"])
        self.assertFalse(
            any(
                "secrets." in value
                for step in build["steps"]
                for value in step.get("env", {}).values()
            )
        )
        scripts = "\n".join(step.get("run", "") for step in build["steps"])
        for forbidden in ("login", "podman push", "skopeo copy", "GITHUB_TOKEN"):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, scripts)

    def test_sandbox_image_publisher_runs_no_candidate_code(self) -> None:
        manifest = read_workflow("sandbox-image.yml")["jobs"]["manifest"]
        downloads = [
            step["with"]["name"]
            for step in manifest["steps"]
            if step.get("uses", "").startswith("actions/download-artifact@")
        ]
        self.assertEqual({"image-amd64", "image-arm64"}, set(downloads))
        for step in manifest["steps"]:
            uses = step.get("uses", "")
            if uses:
                self.assertTrue(
                    uses.startswith(
                        (
                            "actions/download-artifact@",
                            "actions/attest-build-provenance@",
                            "actions/upload-artifact@",
                        )
                    ),
                    uses,
                )
            self.assertFalse(uses.startswith(("actions/checkout@", "DeterminateSystems/")))
        scripts = "\n".join(step.get("run", "") for step in manifest["steps"])
        for forbidden in ("./result", "nix ", "podman load", "bash images/", "sh images/", "source "):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, scripts)

    def test_sandbox_image_publisher_pushes_downloaded_archives_by_digest(self) -> None:
        manifest = read_workflow("sandbox-image.yml")["jobs"]["manifest"]
        steps = manifest["steps"]
        downloads = [
            step["with"]["name"]
            for step in steps
            if step.get("uses", "").startswith("actions/download-artifact@")
        ]
        self.assertEqual({"image-amd64", "image-arm64"}, set(downloads))
        arch_index = next(
            index for index, step in enumerate(steps)
            if step.get("name") == "push per-arch archives by digest"
        )
        push_index = next(
            index for index, step in enumerate(steps)
            if step.get("name") == "assemble + push manifest list from frozen digests"
        )
        arch = steps[arch_index]
        self.assertEqual("arch", arch["id"])
        for required in (
            "skopeo copy", "--digestfile", "docker-archive:",
            "-g$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT", "! -L",
        ):
            self.assertIn(required, arch["run"])
        self.assertLess(arch_index, push_index)
        push_env = steps[push_index]["env"]
        self.assertEqual("${{ steps.arch.outputs.amd64_digest }}", push_env["AMD64_DIGEST"])
        self.assertEqual("${{ steps.arch.outputs.arm64_digest }}", push_env["ARM64_DIGEST"])

    def test_sandbox_image_children_are_attested(self) -> None:
        steps = read_workflow("sandbox-image.yml")["jobs"]["manifest"]["steps"]
        verify_index = next(
            index for index, step in enumerate(steps)
            if step.get("name") == "verify pushed manifest by digest"
        )
        print_index = next(
            index for index, step in enumerate(steps)
            if step.get("name") == "print the list digest (pin as DEFAULT_BASE_DIGEST)"
        )
        attestations = [
            (index, step)
            for index, step in enumerate(steps)
            if step.get("uses", "").startswith("actions/attest-build-provenance@")
        ]
        # Three registry subjects (list + both children) plus the receipt file.
        self.assertEqual(4, len(attestations))
        image_attestations = [
            (index, step) for index, step in attestations if "subject-digest" in step["with"]
        ]
        self.assertEqual(
            {
                "${{ steps.push.outputs.digest }}",
                "${{ steps.push.outputs.amd64_digest }}",
                "${{ steps.push.outputs.arm64_digest }}",
            },
            {step["with"]["subject-digest"] for _, step in image_attestations},
        )
        for index, step in image_attestations:
            self.assertGreater(index, verify_index)
            self.assertLess(index, print_index)
            self.assertEqual("${{ env.IMAGE }}", step["with"]["subject-name"])
            self.assertIs(step["with"]["push-to-registry"], True)
        receipt = [step for _, step in attestations if "subject-path" in step["with"]]
        self.assertEqual(1, len(receipt))
        self.assertEqual("sandbox-image-receipt.json", receipt[0]["with"]["subject-path"])

    def _sandbox_cas_stubs(self, temporary_path: Path) -> tuple[Path, dict[str, str]]:
        stub_dir = temporary_path / "bin"
        stub_dir.mkdir()
        scratch_dir = temporary_path / "scratch"
        scratch_dir.mkdir()
        (stub_dir / "skopeo").write_text(
            "#!/bin/sh\n"
            'case "$*" in\n'
            '  *"docker://$IMAGE@$LIST_DIGEST"*) cat "$STUB_PUSHED";;\n'
            '  *"docker://$IMAGE@$AMD64_DIGEST"*)\n'
            '    echo \'{"Os":"linux","Architecture":"amd64"}\';;\n'
            '  *"docker://$IMAGE@$ARM64_DIGEST"*)\n'
            '    echo \'{"Os":"linux","Architecture":"arm64"}\';;\n'
            '  *"docker://$IMAGE:$TAG"*)\n'
            '    if [ "${STUB_INSPECT_ERROR:-0}" = 1 ]; then\n'
            '      echo "unauthorized: authentication required" >&2; exit 1\n'
            '    elif [ -f "$STUB_TAG" ]; then cat "$STUB_TAG"\n'
            '    else echo "manifest unknown" >&2; exit 1; fi;;\n'
            '  *) echo "unexpected skopeo request: $*" >&2; exit 2;;\n'
            "esac\n",
            encoding="utf-8",
        )
        (stub_dir / "skopeo").chmod(0o755)
        (stub_dir / "podman").write_text(
            "#!/bin/sh\n"
            'if [ "$1" = login ]; then cat >/dev/null; exit 0; fi\n'
            'if [ "$1" = manifest ] && [ "$2" = create ]; then exit 0; fi\n'
            'if [ "$1" = manifest ] && [ "$2" = push ]; then\n'
            '  for last in "$@"; do :; done\n'
            '  while [ "$#" -gt 0 ]; do\n'
            '    if [ "$1" = --digestfile ]; then digest_file="$2"; shift 2; else shift; fi\n'
            "  done\n"
            '  if [ "$last" = "docker://$IMAGE:$TAG" ]; then\n'
            '    printf "push\\n" >> "$STUB_LOG"\n'
            '    cp "$STUB_PUSHED" "$STUB_TAG"\n'
            '    exit 0\n'
            '  fi\n'
            '  printf "gen\\n" >> "$STUB_LOG"\n'
            '  printf "pushed-list" > "$STUB_PUSHED"\n'
            '  digest="sha256:$(sha256sum "$STUB_PUSHED" | cut -d \' \' -f1)"\n'
            '  printf "%s\\n" "$digest" > "$digest_file"\n'
            '  exit 0\n'
            "fi\n"
            'echo "unexpected podman request: $*" >&2; exit 2\n',
            encoding="utf-8",
        )
        (stub_dir / "podman").chmod(0o755)
        environment = os.environ.copy()
        environment.update(
            {
                "PATH": f"{stub_dir}{os.pathsep}{environment.get('PATH', '')}",
                "IMAGE": "img",
                "TAG": "v1",
                "HOME": str(temporary_path),
                "TMPDIR": str(scratch_dir),
                "GITHUB_OUTPUT": str(temporary_path / "github-output"),
                "REGISTRY_TOKEN": "x",
                "ACTOR": "a",
                "GITHUB_RUN_ID": "1",
                "GITHUB_RUN_ATTEMPT": "1",
                "AMD64_DIGEST": "sha256:" + "1" * 64,
                "ARM64_DIGEST": "sha256:" + "2" * 64,
                "STUB_TAG": str(temporary_path / "tag"),
                "STUB_PUSHED": str(temporary_path / "pushed"),
                "STUB_LOG": str(temporary_path / "calls.log"),
                "STUB_INSPECT_ERROR": "0",
            }
        )
        (temporary_path / "github-output").write_text("", encoding="utf-8")
        (temporary_path / "calls.log").write_text("", encoding="utf-8")
        return stub_dir, environment

    def test_sandbox_image_records_the_destination_tag_first(self) -> None:
        steps = read_workflow("sandbox-image.yml")["jobs"]["manifest"]["steps"]
        arch_index = next(
            index for index, step in enumerate(steps) if step.get("id") == "arch"
        )
        prior_index = arch_index
        push_index = next(
            index for index, step in enumerate(steps) if step.get("id") == "push"
        )
        download_indexes = [
            index for index, step in enumerate(steps)
            if step.get("uses", "").startswith("actions/download-artifact@")
        ]
        # The destination tag is recorded by the "arch" step, before any archive is
        # copied to the registry (THE-502 folded the old "prior" step into it).
        prior = steps[prior_index]
        push = steps[push_index]
        self.assertGreater(prior_index, max(download_indexes))
        self.assertEqual("${{ needs.admit.outputs.tag }}", prior["env"]["TAG"])
        self.assertIn("skopeo inspect --raw", prior["run"])
        self.assertIn('"docker://$IMAGE:$TAG"', prior["run"])
        self.assertLess(
            prior["run"].index('"docker://$IMAGE:$TAG"'), prior["run"].index("skopeo copy")
        )
        self.assertEqual(
            "${{ steps.arch.outputs.prior_digest }}", push["env"]["PRIOR_DIGEST"]
        )
        self.assertLess(
            push["run"].index('"$now" != "$PRIOR_DIGEST"'),
            push["run"].index('"$IMAGE:$manifest_ref" "docker://$IMAGE:$TAG"'),
        )

    def test_sandbox_image_destination_tag_cas_rehearsal(self) -> None:
        if shutil.which("bash") is None or shutil.which("sha256sum") is None:
            self.skipTest("bash and sha256sum are required for the sandbox image CAS rehearsal")
        steps = read_workflow("sandbox-image.yml")["jobs"]["manifest"]["steps"]
        arch_script = next(step["run"] for step in steps if step.get("id") == "arch")
        # Only the destination-tag snapshot half of the step; the archive copy loop
        # needs real registry access and is covered by the structural tests.
        prior_script = arch_script.split("for oci_arch in", 1)[0]
        push_script = next(step["run"] for step in steps if step.get("id") == "push")

        with tempfile.TemporaryDirectory() as temporary_directory:
            temporary_path = Path(temporary_directory)
            _, base_environment = self._sandbox_cas_stubs(temporary_path)

            def run(
                script: str, changes: dict[str, str] | None = None
            ) -> subprocess.CompletedProcess[str]:
                environment = base_environment.copy()
                if changes:
                    environment.update(changes)
                result = subprocess.run(
                    ["bash", "-c", script],
                    env=environment,
                    check=False,
                    capture_output=True,
                    text=True,
                    cwd=temporary_path,
                )
                leftovers = list((temporary_path / "scratch").iterdir())
                self.assertEqual(
                    [], leftovers,
                    f"sandbox tag inspection left temporary files: {leftovers}; {details(result)}",
                )
                return result

            def details(result: subprocess.CompletedProcess[str]) -> str:
                return f"returncode={result.returncode}\nstdout={result.stdout}\nstderr={result.stderr}"

            def record_prior(tag_bytes: bytes | None) -> str:
                tag_path = temporary_path / "tag"
                if tag_bytes is None:
                    tag_path.unlink(missing_ok=True)
                else:
                    tag_path.write_bytes(tag_bytes)
                output_path = temporary_path / "github-output"
                output_path.write_text("", encoding="utf-8")
                result = run(prior_script)
                self.assertEqual(0, result.returncode, details(result))
                output = output_path.read_text(encoding="utf-8")
                return next(
                    line.removeprefix("prior_digest=")
                    for line in output.splitlines()
                    if line.startswith("prior_digest=")
                )

            def run_push(prior_digest: str) -> subprocess.CompletedProcess[str]:
                return run(push_script, {"PRIOR_DIGEST": prior_digest})

            # Unknown tags are recorded as absent, then the push step writes the generation ref and the tag.
            (temporary_path / "calls.log").write_text("", encoding="utf-8")
            prior_digest = record_prior(None)
            unknown = run_push(prior_digest)
            message = details(unknown)
            self.assertEqual("absent", prior_digest, message)
            self.assertEqual(0, unknown.returncode, message)
            calls = (temporary_path / "calls.log").read_text(encoding="utf-8").splitlines()
            self.assertEqual(["gen", "push"], calls, message)

            # An unchanged existing tag is accepted and the publisher advances it.
            (temporary_path / "calls.log").write_text("", encoding="utf-8")
            prior_digest = record_prior(b"old-list")
            unchanged = run_push(prior_digest)
            message = details(unchanged)
            self.assertEqual(
                "sha256:" + hashlib.sha256(b"old-list").hexdigest(), prior_digest, message
            )
            self.assertEqual(0, unchanged.returncode, message)
            calls = (temporary_path / "calls.log").read_text(encoding="utf-8").splitlines()
            self.assertEqual(["gen", "push"], calls, message)

            # A writer moves the tag after the snapshot; the CAS check must stop before push.
            (temporary_path / "calls.log").write_text("", encoding="utf-8")
            prior_digest = record_prior(b"old-list")
            (temporary_path / "tag").write_bytes(b"someone-else")
            moved = run_push(prior_digest)
            message = details(moved)
            self.assertNotEqual(0, moved.returncode, message)
            self.assertIn("moved during this run", moved.stdout + moved.stderr, message)
            self.assertIn(prior_digest, moved.stdout + moved.stderr, message)
            moved_digest = "sha256:" + hashlib.sha256(b"someone-else").hexdigest()
            self.assertIn(moved_digest, moved.stdout + moved.stderr, message)
            calls = (temporary_path / "calls.log").read_text(encoding="utf-8").splitlines()
            # The immutable generation ref is pushed, but the destination tag is not.
            self.assertEqual(["gen"], calls, message)
            self.assertEqual(b"someone-else", (temporary_path / "tag").read_bytes(), message)

            # An authorization failure is not mistaken for an absent tag.
            (temporary_path / "github-output").write_text("", encoding="utf-8")
            denied = run(prior_script, {"STUB_INSPECT_ERROR": "1"})
            message = details(denied)
            self.assertNotEqual(0, denied.returncode, message)
            self.assertIn("unauthorized: authentication required", denied.stderr, message)
            output = (temporary_path / "github-output").read_text(encoding="utf-8")
            self.assertNotIn("prior_digest=", output, message)

    def test_sandbox_image_tag_read_back_after_push(self) -> None:
        if shutil.which("bash") is None or shutil.which("sha256sum") is None:
            self.skipTest("bash and sha256sum are required for the sandbox image read-back rehearsal")
        steps = read_workflow("sandbox-image.yml")["jobs"]["manifest"]["steps"]
        verify = next(step for step in steps if step.get("id") == "verify")
        verify_script = verify["run"]
        amd64_digest = "sha256:" + "1" * 64
        arm64_digest = "sha256:" + "2" * 64
        manifest_bytes = json.dumps(
            {
                "manifests": [
                    {
                        "digest": amd64_digest,
                        "platform": {"os": "linux", "architecture": "amd64"},
                    },
                    {
                        "digest": arm64_digest,
                        "platform": {"os": "linux", "architecture": "arm64"},
                    },
                ]
            },
            separators=(",", ":"),
        ).encode("utf-8")
        list_digest = "sha256:" + hashlib.sha256(manifest_bytes).hexdigest()

        with tempfile.TemporaryDirectory() as temporary_directory:
            temporary_path = Path(temporary_directory)
            _, environment = self._sandbox_cas_stubs(temporary_path)
            (temporary_path / "pushed").write_bytes(manifest_bytes)
            (temporary_path / "tag").write_bytes(manifest_bytes)
            environment.update(
                {
                    "AMD64_DIGEST": amd64_digest,
                    "ARM64_DIGEST": arm64_digest,
                    "LIST_DIGEST": list_digest,
                }
            )
            good = subprocess.run(
                ["bash", "-c", verify_script],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
                cwd=temporary_path,
            )
            good_message = f"returncode={good.returncode}\nstdout={good.stdout}\nstderr={good.stderr}"
            self.assertEqual(0, good.returncode, good_message)

            (temporary_path / "tag").write_bytes(b"other-list")
            overwritten = subprocess.run(
                ["bash", "-c", verify_script],
                env=environment,
                check=False,
                capture_output=True,
                text=True,
                cwd=temporary_path,
            )
            overwritten_message = (
                f"returncode={overwritten.returncode}\nstdout={overwritten.stdout}\nstderr={overwritten.stderr}"
            )
            self.assertNotEqual(0, overwritten.returncode, overwritten_message)
            self.assertIn(
                "overwritten concurrently",
                overwritten.stdout + overwritten.stderr,
                overwritten_message,
            )
            self.assertIn(list_digest, overwritten.stdout + overwritten.stderr, overwritten_message)
            tag_digest = "sha256:" + hashlib.sha256(b"other-list").hexdigest()
            self.assertIn(tag_digest, overwritten.stdout + overwritten.stderr, overwritten_message)

    def test_release_build_enables_the_iroh_feature(self) -> None:
        steps = read_workflow("release.yml")["jobs"]["build"]["steps"]
        action = next(
            step for step in steps
            if step.get("uses", "").startswith("taiki-e/upload-rust-binary-action@")
        )
        self.assertIn("iroh", action["with"]["features"].split(","))

    def test_verify_manifest_job_depends_on_every_producer(self) -> None:
        job = read_workflow("release.yml")["jobs"]["verify-manifest"]
        self.assertEqual(["admit", "upload", "completions", "package"], job["needs"])
        self.assertEqual(
            {"contents": "write", "id-token": "write", "attestations": "write"},
            job["permissions"],
        )
        steps = job["steps"]
        names = [step.get("name", "") for step in steps]
        positions = {
            name: names.index(name)
            for name in (
                "Download every draft asset",
                "Require this workflow's draft generation",
                "Verify archive provenance",
                "Build the release manifest",
                "Verify tag still names the admitted commit",
                "Attest release manifest",
                "Upload release manifest",
            )
        }
        self.assertEqual(sorted(positions.values()), list(positions.values()))
        provenance = steps[positions["Verify archive provenance"]]["run"]
        for expected in (
            "--signer-workflow",
            "--source-digest",
            "--deny-self-hosted-runners",
            "packaging/release.py verify-attestation",
        ):
            self.assertIn(expected, provenance)
        download = steps[positions["Download every draft asset"]]["run"]
        self.assertIn('download-release-assets.sh" "$TAG" "$root/assets"', download)
        self.assertNotIn("--pattern", download)
        generation = steps[positions["Require this workflow's draft generation"]]["run"]
        self.assertIn("release.py verify-generation", generation)
        self.assertIn('--run-id "$RUN_ID"', generation)
        attest = steps[positions["Attest release manifest"]]
        self.assertTrue(attest["uses"].startswith("actions/attest-build-provenance@"))
        self.assertIn("manifest.json", attest["with"]["subject-path"])
        upload = steps[positions["Upload release manifest"]]["run"]
        self.assertIn("upload-release-assets.sh", upload)
        self.assertNotIn('release upload "$TAG" "$VERIFY_ROOT/assets/', upload)

    def test_publishers_require_the_release_manifest(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        for job_name, step_name in (
            ("publish-homebrew", "Download formula from published release"),
            ("publish-aur", "Download release PKGBUILD and compare with generated metadata"),
        ):
            job = jobs[job_name]
            self.assertEqual("read", job["permissions"]["attestations"])
            step = next(item for item in job["steps"] if item.get("name") == step_name)
            key_step = next(
                index
                for index, item in enumerate(job["steps"])
                if item.get("name") == ("Materialize Homebrew deploy key" if job_name == "publish-homebrew" else "Materialize AUR deploy key")
            )
            self.assertLess(job["steps"].index(step), key_step)
            for expected in (
                'thegn-$TAG-manifest.json',
                "gh attestation verify",
                "packaging/release.py verify-assets",
                '--release-manifest "$manifest"',
            ):
                self.assertIn(expected, step["run"])
            self.assertNotIn("jq -r", step["run"])
        self.assertEqual({"contents": "read"}, jobs["aur-srcinfo"]["permissions"])

    def test_publisher_manifest_check_rehearsal(self) -> None:
        if shutil.which("bash") is None:
            self.skipTest("bash is required for the publisher manifest rehearsal")
        publishers = (
            ("publish-homebrew", "Download formula from published release", "thegn-v1.2.3-homebrew.rb"),
            (
                "publish-aur",
                "Download release PKGBUILD and compare with generated metadata",
                "thegn-v1.2.3-PKGBUILD",
            ),
        )
        jobs = read_workflow("release.yml")["jobs"]
        for job_name, step_name, asset_name in publishers:
            with self.subTest(job=job_name), tempfile.TemporaryDirectory() as temporary_directory:
                job = jobs[job_name]
                step = next(
                    candidate for candidate in job["steps"] if candidate.get("name") == step_name
                )
                script = step["run"]
                root = Path(temporary_directory)
                fixtures = root / "fixtures"
                fixtures.mkdir()
                manifest_name = "thegn-v1.2.3-manifest.json"
                asset_bytes = f"fixture for {asset_name}\n".encode()
                (fixtures / asset_name).write_bytes(asset_bytes)
                manifest = {
                    "schema_version": 1,
                    "tag": "v1.2.3",
                    "commit": "fixture-commit",
                    "tag_object": "fixture-tag-object",
                    "workflow_sha": "fixture-workflow-sha",
                    "run_id": "fixture-run-id",
                    "assets": [
                        {
                            "name": asset_name,
                            "sha256": hashlib.sha256(asset_bytes).hexdigest(),
                            "size": len(asset_bytes),
                        }
                    ],
                }
                manifest_path = fixtures / manifest_name
                manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
                stub_dir = root / "bin"
                stub_dir.mkdir()
                (stub_dir / "gh").write_text(
                    "#!/bin/sh\n"
                    'if [ "$1" = release ] && [ "$2" = view ]; then printf false; exit 0; fi\n'
                    'if [ "$1" = release ] && [ "$2" = download ]; then\n'
                    '  shift 2; tag="$1"; shift; destination=""; pattern=""\n'
                    '  while [ "$#" -gt 0 ]; do\n'
                    '    case "$1" in --dir) destination="$2"; shift 2;; --pattern) pattern="$2"; shift 2;; *) shift;; esac\n'
                    '  done\n'
                    '  [ -f "$GH_FIXTURES/$pattern" ] || exit 1\n'
                    '  cp "$GH_FIXTURES/$pattern" "$destination/$pattern"; exit 0\n'
                    'fi\n'
                    'if [ "$1" = attestation ] && [ "$2" = verify ]; then exit "$GH_FAIL_ATTESTATION"; fi\n'
                    'exit 2\n',
                    encoding="utf-8",
                )
                (stub_dir / "gh").chmod(0o755)
                env = os.environ.copy()
                env.update(
                    {
                        "PATH": f"{stub_dir}{os.pathsep}{env.get('PATH', '')}",
                        "RUNNER_TEMP": str(root),
                        "GITHUB_ENV": str(root / "github-env"),
                        "GITHUB_TOKEN": "fixture-token",
                        "GITHUB_REPOSITORY": "owner/repo",
                        "TAG": "v1.2.3",
                        "GH_FIXTURES": str(fixtures),
                        "GH_FAIL_ATTESTATION": "0",
                        "GITHUB_WORKSPACE": str(ROOT),
                    }
                )
                if job_name == "publish-aur":
                    aur_metadata = root / "aur-metadata"
                    aur_metadata.mkdir()
                    (aur_metadata / "PKGBUILD").write_bytes(asset_bytes)

                def run_case(*, fail_attestation: bool = False) -> subprocess.CompletedProcess[str]:
                    (root / "github-env").write_text("", encoding="utf-8")
                    env["GH_FAIL_ATTESTATION"] = "1" if fail_attestation else "0"
                    return subprocess.run(
                        ["bash", "-c", script], cwd=ROOT, env=env, check=False, capture_output=True, text=True
                    )

                result = run_case()
                self.assertEqual(0, result.returncode, result.stderr)

                manifest_path.unlink()
                result = run_case()
                self.assertNotEqual(0, result.returncode)
                self.assertIn(
                    "release manifest missing: run the build to completion (verify-manifest) before publishing",
                    result.stdout,
                )

                manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
                result = run_case(fail_attestation=True)
                self.assertNotEqual(0, result.returncode)
                self.assertIn("release manifest attestation did not verify", result.stdout)

                wrong_tag = dict(manifest, tag="v9.9.9")
                manifest_path.write_text(json.dumps(wrong_tag), encoding="utf-8")
                result = run_case()
                self.assertNotEqual(0, result.returncode)
                self.assertIn("does not match requested tag", result.stderr)

                manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
                (fixtures / asset_name).write_bytes(b"different asset bytes\n")
                result = run_case()
                self.assertNotEqual(0, result.returncode)
                self.assertIn(f"{asset_name} does not match the release manifest", result.stdout)

                (fixtures / asset_name).write_bytes(asset_bytes)
                other_asset = {
                    "name": "thegn-v1.2.3-linux-x86_64.tar.gz",
                    "sha256": hashlib.sha256(b"another release asset").hexdigest(),
                    "size": len(b"another release asset"),
                }
                duplicate_asset_manifest = dict(
                    manifest,
                    assets=[manifest["assets"][0], other_asset, other_asset],
                )
                manifest_path.write_text(json.dumps(duplicate_asset_manifest), encoding="utf-8")
                result = run_case()
                self.assertNotEqual(0, result.returncode)
                self.assertIn("duplicate asset name", result.stderr)

                duplicate_published_asset_manifest = dict(
                    manifest,
                    assets=[manifest["assets"][0], manifest["assets"][0]],
                )
                manifest_path.write_text(json.dumps(duplicate_published_asset_manifest), encoding="utf-8")
                result = run_case()
                self.assertNotEqual(0, result.returncode)
                self.assertIn("duplicate asset name", result.stderr)

                wrong_size_asset = dict(manifest["assets"][0], size=len(asset_bytes) + 1)
                wrong_size_manifest = dict(manifest, assets=[wrong_size_asset])
                manifest_path.write_text(json.dumps(wrong_size_manifest), encoding="utf-8")
                result = run_case()
                self.assertNotEqual(0, result.returncode)
                self.assertIn("size does not match", result.stderr)

    def test_upload_publishes_trusted_asset_digests(self) -> None:
        job = read_workflow("release.yml")["jobs"]["upload"]
        self.assertEqual("${{ steps.record.outputs.asset_digests }}", job["outputs"]["asset_digests"])
        step = next(
            item
            for item in job["steps"]
            if item.get("name") == "Bind generation and upload verified release assets"
        )
        self.assertEqual("record", step["id"])
        self.assertIn('echo "asset_digests=$asset_digests" >> "$GITHUB_OUTPUT"', step["run"])
        self.assertIn('sha256sum "$asset"', step["run"])
        self.assertIn('thegn-$TAG-release.json', step["run"])
        self.assertIn("::error::expected release asset file is missing", step["run"])
        self.assertIn('[ -f "$asset" ] || {', step["run"])

    def test_package_checks_producer_digests_first(self) -> None:
        job = read_workflow("release.yml")["jobs"]["package"]
        names = [item.get("name", "") for item in job["steps"]]
        verify_index = names.index("Verify assets against the upload broker's digests")
        self.assertLess(names.index("Download this tag's source assets"), verify_index)
        self.assertLess(verify_index, names.index("Verify archive provenance"))
        self.assertLess(
            names.index("Verify archive provenance"),
            names.index("Validate all active inputs and render metadata"),
        )
        self.assertLess(
            names.index("Require this workflow's draft generation"),
            names.index("Upload packages and rendered metadata"),
        )
        verify = job["steps"][verify_index]
        self.assertEqual(
            "${{ needs.upload.outputs.asset_digests }}", verify["env"]["TRUSTED_DIGESTS"]
        )
        self.assertIn("release.py verify-digests", verify["run"])
        self.assertEqual(
            "${{ steps.packages.outputs.package_digests }}", job["outputs"]["package_digests"]
        )
        packages = next(
            item
            for item in job["steps"]
            if item.get("name") == "Upload packages and rendered metadata"
        )
        self.assertEqual("packages", packages["id"])
        self.assertIn("::error::expected package asset file is missing", packages["run"])
        self.assertIn('[ -f "$asset" ] || {', packages["run"])
        self.assertLess(
            packages["run"].index('echo "package_digests='),
            packages["run"].index("upload-release-assets.sh"),
        )

    def test_verify_manifest_binds_producer_digests(self) -> None:
        job = read_workflow("release.yml")["jobs"]["verify-manifest"]
        step = next(
            item for item in job["steps"] if item.get("name") == "Build the release manifest"
        )
        self.assertEqual(
            "${{ needs.upload.outputs.asset_digests }}", step["env"]["UPLOAD_DIGESTS"]
        )
        self.assertEqual(
            "${{ needs.package.outputs.package_digests }}", step["env"]["PACKAGE_DIGESTS"]
        )
        self.assertEqual(2, step["run"].count("--trusted-digests"))
        self.assertIn('"$RUNNER_TEMP/manifest-input/', step["run"])
        self.assertNotIn("$VERIFY_ROOT/assets/manifest-input", step["run"])

    def test_trusted_digest_step_rehearsal(self) -> None:
        import tomllib

        if shutil.which("bash") is None:
            self.skipTest("bash is required for the trusted digest rehearsal")
        job = read_workflow("release.yml")["jobs"]["package"]
        step = next(
            candidate
            for candidate in job["steps"]
            if candidate.get("name") == "Verify assets against the upload broker's digests"
        )
        script = step["run"]
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            package_root = root / "package"
            assets = package_root / "assets"
            assets.mkdir(parents=True)
            with (ROOT / "packaging" / "release.json").open(encoding="utf-8") as handle:
                manifest = json.load(handle)
            with (ROOT / "Cargo.toml").open("rb") as handle:
                version = tomllib.load(handle)["workspace"]["package"]["version"]
            tag = f"v{version}"
            names: list[str] = []
            archive = manifest["archive"]
            for target, config in manifest["targets"].items():
                if config["enabled"]:
                    stem = archive["stem"].format(tag=tag, target=target)
                    extension = archive["formats"][config["platform"]]
                    names.extend((f"{stem}.{extension}", f"{stem}{archive['checksum_suffix']}"))
            completions = f"thegn-{tag}-completions.tar.gz"
            names.extend((completions, f"{completions}.sha256"))
            # The package job also downloads the upload broker's generation
            # record (see "Download this tag's source assets").
            names.append(f"thegn-{tag}-release.json")
            trusted: dict[str, str] = {}
            for name in names:
                content = f"fixture:{name}".encode()
                (assets / name).write_bytes(content)
                trusted[name] = hashlib.sha256(content).hexdigest()

            def run_case(digests: dict[str, str] | None) -> subprocess.CompletedProcess[str]:
                env = os.environ.copy()
                env.update(
                    {
                        "PACKAGE_ROOT": str(package_root),
                        "TAG": tag,
                        "TRUSTED_DIGESTS": "" if digests is None else json.dumps(digests),
                    }
                )
                return subprocess.run(
                    ["bash", "-c", script],
                    cwd=ROOT,
                    env=env,
                    check=False,
                    capture_output=True,
                    text=True,
                )

            self.assertEqual(0, run_case(trusted).returncode)
            wrong = dict(trusted)
            wrong[names[0]] = "0" * 64
            self.assertNotEqual(0, run_case(wrong).returncode)
            self.assertNotEqual(0, run_case(None).returncode)

    def test_package_stages_archive_without_system_tar(self) -> None:
        package_steps = read_workflow("release.yml")["jobs"]["package"]["steps"]
        by_name = {step.get("name"): step for step in package_steps}
        resolve = by_name["Resolve release tag"]["run"]
        self.assertNotIn("package/stage", resolve)
        digest_index = next(
            index for index, step in enumerate(package_steps)
            if step.get("name") == "Verify assets against the upload broker's digests"
        )
        for step in package_steps[digest_index + 1 :]:
            script = step.get("run", "")
            with self.subTest(step=step.get("name")):
                self.assertNotRegex(script, r"\btar\s+-x")
        build = by_name["Build standalone deb and rpm packages"]["run"]
        stage_at = build.index("packaging/release.py stage")
        nfpm_at = build.index("nixpkgs#nfpm")
        self.assertLess(stage_at, nfpm_at)
        self.assertIn('--trusted-digests "$PACKAGE_ROOT/trusted-digests.json"', build)
        self.assertIn('--output-dir "$PACKAGE_ROOT/package/stage"', build)

    def test_package_verifies_payload_before_upload(self) -> None:
        steps = read_workflow("release.yml")["jobs"]["package"]["steps"]
        names = [step.get("name") for step in steps]
        build_at = names.index("Build standalone deb and rpm packages")
        verify_at = names.index("Verify packaged payload against staged bytes")
        metadata_at = names.index("Stage rendered metadata")
        upload_at = names.index("Upload packages and rendered metadata")
        self.assertLess(build_at, verify_at)
        self.assertLess(verify_at, metadata_at)
        self.assertLess(metadata_at, upload_at)
        verify = steps[verify_at]["run"]
        self.assertEqual(2, verify.count("packaging/release.py verify-payload"))
        self.assertIn("--label deb", verify)
        self.assertIn("--label rpm", verify)
        self.assertIn('"$PACKAGE_ROOT/payload/deb"', verify)
        self.assertIn('"$PACKAGE_ROOT/payload/rpm"', verify)
        self.assertIn('cd "$PACKAGE_ROOT/payload/rpm"', verify)
        self.assertNotIn('cd "$PACKAGE_ROOT/release-assets"', verify)
        for command in (
            "nixpkgs#dpkg",
            "nixpkgs#rpm",
            "nixpkgs#cpio",
            '"$dpkg_store/bin/dpkg-deb" -x',
            '"$rpm_store/bin/rpm2cpio"',
            '"$cpio_store/bin/cpio" -idm --no-absolute-filenames --quiet',
        ):
            with self.subTest(command=command):
                self.assertIn(command, verify)

    def test_package_writes_sha256sums_and_notices_before_upload(self) -> None:
        steps = read_workflow("release.yml")["jobs"]["package"]["steps"]
        names = [step.get("name") for step in steps]
        name = "Write aggregate SHA256SUMS and the third-party notices asset"
        self.assertIn(name, names)
        self.assertGreater(names.index(name), names.index("Stage rendered metadata"))
        self.assertLess(names.index(name), names.index("Upload packages and rendered metadata"))
        script = steps[names.index(name)]["run"]
        for content in ("SHA256SUMS", "THIRD_PARTY_NOTICES.md", "LC_ALL=C sort"):
            with self.subTest(content=content):
                self.assertIn(content, script)
        self.assertNotIn("${{", script)

    def test_release_checks_third_party_notices_freshness_before_upload(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        steps = jobs["completions"]["steps"]
        names = [step.get("name") for step in steps]
        name = "Check third-party notices are current"
        self.assertIn(name, names)
        toolchain = names.index("Install the pinned Rust toolchain (rust-toolchain.toml)")
        self.assertGreater(names.index(name), toolchain)
        self.assertLess(names.index(name), names.index("Build thegn"))
        step = steps[names.index(name)]
        self.assertNotIn("if", step)
        self.assertNotIn("continue-on-error", step)
        script = step["run"]
        for content in ("cargo fetch --locked", "scripts/third_party_notices.py --check"):
            with self.subTest(content=content):
                self.assertIn(content, script)
        # --from-lock needs extracted registry sources, absent on a fresh runner.
        self.assertNotIn("--from-lock", script)
        self.assertNotIn("${{", script)
        checkout = next(
            step for step in steps if step.get("uses", "").startswith("actions/checkout@")
        )
        self.assertEqual("${{ needs.admit.outputs.sha }}", checkout["with"]["ref"])
        # Upload waits for completions, so stale notices stop the train first.
        self.assertIn("completions", jobs["upload"]["needs"])

    def test_nightly_deps_audit_checks_third_party_notices(self) -> None:
        steps = read_workflow("ci.yml")["jobs"]["deps-audit"]["steps"]
        runs = [step.get("run", "") for step in steps]
        checks = [
            index for index, run in enumerate(runs) if "just third-party-notices-check" in run
        ]
        self.assertEqual(1, len(checks))
        self.assertIn("cargo fetch --locked", runs[checks[0]])
        self.assertNotIn("if", steps[checks[0]])
        self.assertNotIn("continue-on-error", steps[checks[0]])
        self.assertLess(checks[0], runs.index("nix develop --command just deps-audit"))
        self.assertFalse(any("--from-lock" in run for run in runs))

    def test_sha256sums_step_rehearsal(self) -> None:
        if shutil.which("bash") is None or shutil.which("sha256sum") is None:
            self.skipTest("bash and sha256sum are required for the SHA256SUMS rehearsal")
        steps = read_workflow("release.yml")["jobs"]["package"]["steps"]
        step = next(
            candidate
            for candidate in steps
            if candidate.get("name")
            == "Write aggregate SHA256SUMS and the third-party notices asset"
        )
        script = step["run"]
        tag = "v1.2.3"
        with tempfile.TemporaryDirectory() as temporary_directory:
            root = Path(temporary_directory)
            package_root = root / "package"
            assets = package_root / "assets"
            release_assets = package_root / "release-assets"
            assets.mkdir(parents=True)
            release_assets.mkdir(parents=True)
            cwd = root / "cwd"
            cwd.mkdir()
            (cwd / "THIRD_PARTY_NOTICES.md").write_bytes(b"notices fixture\n")
            filenames = [
                f"thegn-{tag}-x86_64-unknown-linux-gnu.tar.gz",
                f"thegn-{tag}-x86_64-unknown-linux-musl.tar.gz",
                f"thegn-{tag}-aarch64-apple-darwin.tar.gz",
                f"thegn-{tag}-completions.tar.gz",
                "thegn_1.2.3_amd64.deb",
                "thegn-1.2.3-1.x86_64.rpm",
            ]
            for filename in filenames[:4]:
                (assets / filename).write_bytes(f"fixture:{filename}".encode())
            for filename in filenames[4:]:
                (release_assets / filename).write_bytes(f"fixture:{filename}".encode())
            env = os.environ.copy()
            env.update({"PACKAGE_ROOT": str(package_root), "TAG": tag})
            result = subprocess.run(
                ["bash", "-c", script],
                cwd=cwd,
                env=env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(0, result.returncode, result.stderr)
            sums_path = release_assets / "SHA256SUMS"
            self.assertTrue(sums_path.is_file())
            lines = sums_path.read_text(encoding="utf-8").splitlines()
            names = [line.split("  ", 1)[1] for line in lines]
            self.assertEqual(sorted(names), names)
            self.assertEqual(7, len(lines))
            for line in lines:
                self.assertRegex(line, r"^[0-9a-f]{64}  [^/ ]+$")
            notices_name = f"thegn-{tag}-THIRD_PARTY_NOTICES.md"
            self.assertTrue((release_assets / notices_name).is_file())
            for line in lines:
                digest, filename = line.split("  ", 1)
                if filename.endswith(".tar.gz"):
                    content = (assets / filename).read_bytes()
                else:
                    content = (release_assets / filename).read_bytes()
                self.assertEqual(hashlib.sha256(content).hexdigest(), digest)
            download_dir = root / "download"
            download_dir.mkdir()
            for filename in names:
                source = assets / filename if filename.endswith(".tar.gz") else release_assets / filename
                shutil.copy2(source, download_dir / filename)
            shutil.copy2(sums_path, download_dir / "SHA256SUMS")
            check = subprocess.run(
                ["sha256sum", "-c", "SHA256SUMS"],
                cwd=download_dir,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(0, check.returncode, check.stderr)

            (cwd / "THIRD_PARTY_NOTICES.md").unlink()
            missing = subprocess.run(
                ["bash", "-c", script],
                cwd=cwd,
                env=env,
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(0, missing.returncode)
            self.assertIn("THIRD_PARTY_NOTICES.md is missing", missing.stdout + missing.stderr)

    def test_release_workflow_archive_include_list_ships_the_bridge(self) -> None:
        steps = read_workflow("release.yml")["jobs"]["build"]["steps"]
        upload = next(
            step
            for step in steps
            if step.get("uses", "").startswith("taiki-e/upload-rust-binary-action@")
        )
        self.assertEqual(
            "LICENSE-MIT,LICENSE-APACHE,README.md,bridge/thegn-musl",
            upload.get("with", {}).get("include"),
        )

    def test_verify_manifest_provenance_rehearsal(self) -> None:
        if shutil.which("bash") is None:
            self.skipTest("bash is required for the verify-manifest provenance rehearsal")
        job = read_workflow("release.yml")["jobs"]["verify-manifest"]
        step = next(
            candidate
            for candidate in job.get("steps", [])
            if candidate.get("name") == "Verify archive provenance"
        )
        with tempfile.TemporaryDirectory() as temporary_directory:
            temporary_path = Path(temporary_directory)
            assets = temporary_path / "assets"
            assets.mkdir()
            (assets / "thegn-v1.2.3-a.tar.gz").write_bytes(b"")
            stub_dir = temporary_path / "bin"
            stub_dir.mkdir()
            log_path = temporary_path / "gh.log"
            stub = stub_dir / "gh"
            stub.write_text(
                "#!/bin/sh\n"
                'printf \'%s\\n\' "$*" >> "$GH_LOG"\n'
                'if [ "$GH_FOREIGN_RUN" = 1 ]; then\n'
                '  run_uri="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/other/attempts/1"\n'
                "else\n"
                '  run_uri="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/attempts/1"\n'
                "fi\n"
                'runner_environment="github-hosted"\n'
                'if [ "$GH_SELF_HOSTED" = 1 ]; then runner_environment="self-hosted"; fi\n'
                'printf \'[{"verificationResult":{"signature":{"certificate":{"sourceRepositoryURI":"%s/%s",'
                '"buildSignerURI":"%s/%s/.github/workflows/release.yml@refs/tags/v1.2.3",'
                '"sourceRepositoryDigest":"%s","runnerEnvironment":"%s","runInvocationURI":"%s"}},'
                '"statement":{"subject":[{"name":"archive","digest":{"sha256":"%s"}}]}}}]\\n\' '
                '"$GITHUB_SERVER_URL" "$GITHUB_REPOSITORY" "$GITHUB_SERVER_URL" "$GITHUB_REPOSITORY" '
                '"$GITHUB_SHA" "$runner_environment" "$run_uri" '
                f'"{hashlib.sha256(bytes()).hexdigest()}"\n',
                encoding="utf-8",
            )
            stub.chmod(0o755)

            def run_case(*, foreign_run: bool = False, self_hosted: bool = False):
                environment = os.environ.copy()
                environment.update(
                    {
                        "PATH": f"{stub_dir}{os.pathsep}{environment.get('PATH', '')}",
                        "VERIFY_ROOT": str(temporary_path),
                        "TAG": "v1.2.3",
                        "GITHUB_REPOSITORY": "o/r",
                        "GITHUB_SHA": "e45b37fb590f7aac8d3580ab22be6cd2b450c43f",
                        "GITHUB_SERVER_URL": "https://github.com",
                        "GITHUB_RUN_ID": "12345",
                        "GITHUB_TOKEN": "x",
                        "GH_LOG": str(log_path),
                        "GH_FOREIGN_RUN": "1" if foreign_run else "0",
                        "GH_SELF_HOSTED": "1" if self_hosted else "0",
                    }
                )
                return subprocess.run(
                    ["bash", "-c", step["run"]],
                    env=environment,
                    check=False,
                    capture_output=True,
                    text=True,
                    cwd=ROOT,
                )

            result = run_case()
            self.assertEqual(0, result.returncode, result.stderr)
            calls = log_path.read_text(encoding="utf-8").splitlines()
            self.assertEqual(1, len(calls))
            self.assertIn("--source-digest e45b37fb590f7aac8d3580ab22be6cd2b450c43f", calls[0])
            self.assertIn("--repo o/r", calls[0])
            self.assertIn("--format json", calls[0])

            result = run_case(foreign_run=True)
            self.assertNotEqual(0, result.returncode)
            self.assertIn("not bound to this workflow run", result.stdout)
            self.assertIn("not bound to this workflow run", result.stderr)

            result = run_case(self_hosted=True)
            self.assertNotEqual(0, result.returncode)
            self.assertIn("not bound to this workflow run", result.stdout)
            self.assertIn("untrusted runner", result.stderr)

    def test_publishers_screen_metadata_before_the_key_exists(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        expected = {
            "publish-homebrew": (
                "Screen Homebrew metadata bytes",
                ("$PUBLISH_ROOT/metadata/thegn-$TAG-homebrew.rb",),
                "Materialize Homebrew deploy key",
            ),
            "publish-aur": (
                "Screen AUR metadata bytes",
                (
                    "$RUNNER_TEMP/aur-metadata/PKGBUILD",
                    "$RUNNER_TEMP/aur-metadata/.SRCINFO",
                ),
                "Materialize AUR deploy key",
            ),
        }
        for job_name, (screen_name, paths, key_name) in expected.items():
            steps = jobs[job_name]["steps"]
            names = [step.get("name", "") for step in steps]
            screen_index = names.index(screen_name)
            key_index = names.index(key_name)
            screen_step = steps[screen_index]
            with self.subTest(job=job_name):
                self.assertLess(screen_index, key_index)
                self.assertEqual("steps.publication.outputs.ready == 'true'", screen_step["if"])
                self.assertEqual("${{ inputs.tag }}", screen_step["env"]["TAG"])
                command = screen_step["run"].replace("\\\n", " ").split(
                    "python3 packaging/screen_metadata.py ", maxsplit=1
                )[1]
                invocation = command.splitlines()[0].partition("; then")[0]
                arguments = shlex.split(invocation)
                self.assertEqual(list(paths), arguments)

    def test_publishers_compare_committed_blobs_before_push(self) -> None:
        jobs = read_workflow("release.yml")["jobs"]
        expectations = {
            "publish-homebrew": ("HEAD:Formula/thegn.rb",),
            "publish-aur": ("HEAD:PKGBUILD", "HEAD:.SRCINFO"),
        }
        for job_name, blobs in expectations.items():
            step_name = (
                "Publish Homebrew formula"
                if job_name == "publish-homebrew"
                else "Publish generated AUR metadata"
            )
            step = next(
                item for item in jobs[job_name]["steps"] if item.get("name") == step_name
            )
            script = step["run"]
            push_position = script.index("push --force-with-lease")
            with self.subTest(job=job_name):
                self.assertIn("cmp -s -", script)
                for blob in blobs:
                    self.assertLess(script.index(f"cat-file blob {blob}"), push_position)

    def test_key_bearing_jobs_never_interpret_metadata(self) -> None:
        # Positive control: this policy already passes at aec345be8e; the new screen/blob tests fail there.
        workflow = read_workflow("release.yml")
        interpreter_patterns = (
            re.compile(
                r"\b(makepkg|source|eval|bash|sh|ruby|brew)\b[^\n]*(PKGBUILD|SRCINFO|homebrew\.rb|Formula/)"
            ),
            re.compile(r"(^|[;&|]\s*)\.\s+[^\n]*PKGBUILD"),
        )
        for job_name, job in workflow["jobs"].items():
            serialized_job = yaml.safe_dump(job)
            if "HOMEBREW_TAP_DEPLOY_KEY" not in serialized_job and "AUR_DEPLOY_KEY" not in serialized_job:
                continue
            for step in job.get("steps", []):
                script = step.get("run", "")
                if not isinstance(script, str):
                    continue
                for line in script.splitlines():
                    for pattern in interpreter_patterns:
                        with self.subTest(job=job_name, step=step.get("name"), line=line):
                            self.assertIsNone(pattern.search(line), f"metadata interpreter: {line}")


    def test_ci_concurrency_cancels_only_pull_request_runs(self) -> None:
        # THE-4125: the nightly schedule must not cancel the extras=true
        # workflow_dispatch candidate gate that release admission requires.
        concurrency = read_workflow("ci.yml")["concurrency"]
        self.assertEqual(
            "ci-${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.ref || github.run_id }}",
            concurrency["group"],
        )
        self.assertEqual(
            "${{ github.event_name == 'pull_request' }}",
            concurrency["cancel-in-progress"],
        )
        self.assertIsNot(True, concurrency["cancel-in-progress"])

    def test_ci_validates_the_fly_server_recipe(self) -> None:
        steps = read_workflow("ci.yml")["jobs"]["lint"]["steps"]
        scripts = "\n".join(step.get("run", "") for step in steps)
        self.assertIn("config validate", scripts)
        self.assertIn("packaging/fly-server/fly.toml", scripts)

if __name__ == "__main__":
    unittest.main()
