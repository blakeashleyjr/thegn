from __future__ import annotations

import json
import re
import unittest
from pathlib import Path

import yaml


ROOT = Path(__file__).resolve().parents[2]


def read_workflow() -> dict:
    with (ROOT / ".github" / "workflows" / "ci.yml").open(encoding="utf-8") as handle:
        workflow = yaml.safe_load(handle)
    if not isinstance(workflow, dict):
        raise AssertionError("ci.yml is not a YAML mapping")
    return workflow


def variable_runner_expressions() -> list[str]:
    jobs = read_workflow()["jobs"]
    return [
        runner
        for job in jobs.values()
        if isinstance((runner := job.get("runs-on")), str) and "CI_RUNS_ON" in runner
    ]


class CiRunnerPolicyTests(unittest.TestCase):
    def test_security_e2e_job_runs_required_on_github_hosted_runners(self) -> None:
        job = read_workflow()["jobs"]["security-e2e"]
        self.assertEqual("ubuntu-latest", job["runs-on"])
        self.assertEqual({"contents": "read"}, job["permissions"])
        steps = job["steps"]
        self.assertTrue(
            any("just security-e2e" in step.get("run", "") for step in steps),
            "security-e2e must run just security-e2e in required mode",
        )
        self.assertTrue(
            any("bubblewrap" in step.get("run", "") for step in steps),
            "security-e2e must provision bubblewrap",
        )
        self.assertFalse(
            any("|| true" in step.get("run", "") for step in steps),
            "security-e2e provisioning must fail closed",
        )

    def test_security_e2e_job_never_uses_the_self_hosted_toggle(self) -> None:
        runner = read_workflow()["jobs"]["security-e2e"]["runs-on"]
        for forbidden in ("CI_RUNS_ON", "self-hosted", "ageless"):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, runner)

    def test_every_variable_runner_uses_the_trusted_event_gate(self) -> None:
        variable_runners = variable_runner_expressions()
        self.assertEqual(
            16,
            len(variable_runners),
            f"expected 16 Linux jobs using CI_RUNS_ON, found {len(variable_runners)}",
        )
        self.assertEqual(1, len(set(variable_runners)), "all variable runner expressions must match")

    def test_no_job_names_self_hosted_directly(self) -> None:
        # Positive control: this policy already passes on the current workflow.
        for job_name, job in read_workflow()["jobs"].items():
            runner = job.get("runs-on", "")
            values = runner if isinstance(runner, list) else [runner]
            with self.subTest(job=job_name):
                for value in values:
                    label = str(value).lower()
                    self.assertNotIn("self-hosted", label)
                    self.assertNotIn("ageless", label)

    def test_untrusted_triggers_are_absent(self) -> None:
        # Positive control: this passes today and guards future trigger restoration.
        workflow = read_workflow()
        triggers = workflow.get("on", workflow.get(True, {}))
        self.assertIsInstance(triggers, dict)
        for trigger in ("pull_request_target", "workflow_run", "workflow_call"):
            with self.subTest(trigger=trigger):
                self.assertNotIn(trigger, triggers)

    def test_runner_selection_matrix(self) -> None:
        runner_expressions = variable_runner_expressions()
        self.assertTrue(runner_expressions, "ci.yml must have a CI_RUNS_ON runner expression")
        self.assertEqual(1, len(set(runner_expressions)), "all variable runner expressions must match")
        runner_expr = runner_expressions[0]
        match = re.fullmatch(
            r"\$\{\{\s*fromJSON\(\((?P<condition>.*?)\)\s*\|\|\s*'(?P<fallback>[^']+)'\)\s*\}\}",
            runner_expr,
        )
        self.assertIsNotNone(match, "ci.yml runner must use the supported gated fromJSON form")
        assert match is not None
        conjuncts = [part.strip() for part in match.group("condition").split("&&")]
        gate = (
            "github.event_name == 'workflow_dispatch'",
            "github.repository == 'blakeashleyjr/thegn'",
            "github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main'",
            "github.ref == 'refs/heads/main'",
            "github.workflow_sha == github.sha",
            "vars.CI_RUNNER_ISOLATION_READY == 'true'",
            "vars.CI_RUNNER_APPROVED_ACTOR != ''",
            "github.actor == vars.CI_RUNNER_APPROVED_ACTOR",
            "github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR",
            "vars.CI_RUNS_ON",
        )
        self.assertEqual(gate, tuple(conjuncts), "runner selection gate must be exact and ordered")
        environment_expression = "${{ " + " && ".join(gate[:-1])
        environment_expression += " && 'self-hosted-ci' || 'github-hosted-ci' }}"
        fallback = json.loads(match.group("fallback"))

        def select(context: dict[str, str]) -> list[str]:
            values: dict[str, bool | str] = {
                "github.event_name == 'workflow_dispatch'": (
                    context["event"] == "workflow_dispatch"
                ),
                "github.repository == 'blakeashleyjr/thegn'": (
                    context["repository"] == "blakeashleyjr/thegn"
                ),
                "github.workflow_ref == 'blakeashleyjr/thegn/.github/workflows/ci.yml@refs/heads/main'": (
                    context["workflow_ref"] == "main_workflow"
                ),
                "github.ref == 'refs/heads/main'": context["ref"] == "main",
                "github.workflow_sha == github.sha": context["sha_match"] == "yes",
                "vars.CI_RUNNER_ISOLATION_READY == 'true'": context["ready"] == "true",
                "vars.CI_RUNNER_APPROVED_ACTOR != ''": bool(context["approved_actor"]),
                "github.actor == vars.CI_RUNNER_APPROVED_ACTOR": (
                    context["actor"] == context["approved_actor"]
                ),
                "github.triggering_actor == vars.CI_RUNNER_APPROVED_ACTOR": (
                    context["triggering_actor"] == context["approved_actor"]
                ),
                "vars.CI_RUNS_ON": context["runners"],
            }
            operands = [values[conjunct] for conjunct in conjuncts]
            selected: bool | str = operands[0]
            for operand in operands[1:]:
                if not selected:
                    break
                selected = operand
            return json.loads(selected) if selected else fallback

        common = {
            "event": "workflow_dispatch",
            "repository": "blakeashleyjr/thegn",
            "workflow_ref": "main_workflow",
            "ref": "main",
            "sha_match": "yes",
            "ready": "true",
            "approved_actor": "release-owner",
            "actor": "release-owner",
            "triggering_actor": "release-owner",
            "runners": '["self-hosted","ageless"]',
        }
        cases = (
            ("approved main dispatch", {}, ["self-hosted", "ageless"]),
            ("pull request", {"event": "pull_request"}, ["ubuntu-latest"]),
            ("pull request target", {"event": "pull_request_target"}, ["ubuntu-latest"]),
            ("push", {"event": "push"}, ["ubuntu-latest"]),
            ("schedule", {"event": "schedule"}, ["ubuntu-latest"]),
            ("reusable workflow", {"event": "workflow_call"}, ["ubuntu-latest"]),
            ("fork repository", {"repository": "contributor/thegn"}, ["ubuntu-latest"]),
            (
                "selected feature ref",
                {"ref": "refs/heads/feature", "workflow_ref": "feature_workflow"},
                ["ubuntu-latest"],
            ),
            ("mismatched SHA", {"sha_match": "no"}, ["ubuntu-latest"]),
            ("readiness unset", {"ready": "false"}, ["ubuntu-latest"]),
            ("unapproved actor", {"actor": "contributor"}, ["ubuntu-latest"]),
            ("rerun by another actor", {"triggering_actor": "contributor"}, ["ubuntu-latest"]),
            (
                "approved actor unset",
                {"approved_actor": "", "actor": "", "triggering_actor": ""},
                ["ubuntu-latest"],
            ),
            ("self-hosted runners unset", {"runners": ""}, ["ubuntu-latest"]),
        )
        for name, overrides, expected in cases:
            with self.subTest(case=name):
                self.assertEqual(expected, select({**common, **overrides}))

        for name, job in read_workflow()["jobs"].items():
            runner = job.get("runs-on", "")
            if isinstance(runner, str) and "CI_RUNS_ON" in runner:
                with self.subTest(job=name):
                    self.assertEqual(environment_expression, job["environment"])

    def test_ci_jobs_never_receive_the_optional_nix_token(self) -> None:
        workflow_text = (ROOT / ".github" / "workflows" / "ci.yml").read_text(
            encoding="utf-8"
        )
        self.assertNotIn("secrets.NIX_GITHUB_TOKEN", workflow_text)
        self.assertNotIn("nix-token:", workflow_text)

    def test_pull_request_trigger_is_lean_and_unprivileged(self) -> None:
        workflow = read_workflow()
        triggers = workflow.get("on", workflow.get(True, {}))
        self.assertIn("pull_request", triggers)
        self.assertEqual(["main"], triggers["pull_request"]["branches"])
        self.assertIn("schedule", triggers)
        self.assertIn("workflow_dispatch", triggers)
        self.assertNotIn("pull_request_target", triggers)

    def test_workflow_token_is_read_only(self) -> None:
        self.assertEqual({"contents": "read"}, read_workflow()["permissions"])

    def test_pull_request_runs_exactly_the_lean_jobs(self) -> None:
        jobs = read_workflow()["jobs"]
        ran = {
            name
            for name, job in jobs.items()
            if "inputs.extras" not in str(job.get("if", ""))
            and "github.event_name != 'pull_request'" not in str(job.get("if", ""))
        }
        self.assertEqual({"fmt", "lint", "test", "smoke"}, ran)

    def test_heavy_jobs_never_run_on_pull_requests(self) -> None:
        jobs = read_workflow()["jobs"]
        heavy_jobs = {
            "deps-audit",
            "doc",
            "check-features",
            "check-msrv",
            "term-check",
            "check-cross",
            "check-host-darwin",
            "openspec",
            "coverage",
            "sandbox-e2e",
            "security-e2e",
            "api-client",
            "nix-build",
        }
        for name in heavy_jobs:
            with self.subTest(job=name):
                self.assertIn("github.event_name != 'pull_request'", jobs[name]["if"])

    def test_push_trigger_is_main_only(self) -> None:
        triggers = read_workflow().get("on", read_workflow().get(True, {}))
        self.assertIn("push", triggers)
        self.assertEqual({"branches": ["main"]}, triggers["push"])

    def test_push_runs_exactly_the_lean_jobs(self) -> None:
        jobs = read_workflow()["jobs"]
        ran = {
            name
            for name, job in jobs.items()
            if not any(
                marker in str(job.get("if", ""))
                for marker in (
                    "github.event_name != 'push'",
                    "inputs.extras",
                    "github.event_name == ",
                )
            )
        }
        self.assertEqual({"fmt", "lint", "test", "smoke"}, ran)

    def test_heavy_jobs_never_run_on_push(self) -> None:
        jobs = read_workflow()["jobs"]
        heavy_jobs = {
            "deps-audit",
            "doc",
            "check-features",
            "check-msrv",
            "term-check",
            "check-cross",
            "check-host-darwin",
            "openspec",
            "coverage",
            "sandbox-e2e",
            "security-e2e",
            "api-client",
            "nix-build",
            "web-client-smoke",
        }
        for name in heavy_jobs:
            with self.subTest(job=name):
                self.assertIn("github.event_name != 'push'", jobs[name]["if"])

    def test_push_runs_never_cancel_scheduled_or_dispatched_runs(self) -> None:
        concurrency = read_workflow()["concurrency"]
        self.assertIn("github.event_name", concurrency["group"])
        self.assertEqual(
            "${{ github.event_name == 'pull_request' }}",
            concurrency["cancel-in-progress"],
        )

    def test_extras_jobs_stay_opt_in(self) -> None:
        jobs = read_workflow()["jobs"]
        for name in ("e2e", "macos", "windows", "windows-artifact-smoke"):
            with self.subTest(job=name):
                self.assertEqual("${{ inputs.extras }}", jobs[name]["if"])

    def test_header_requires_owner_approval_of_the_spend(self) -> None:
        workflow_text = (ROOT / ".github" / "workflows" / "ci.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn("OWNER MUST APPROVE THE CI SPEND BEFORE THIS MERGES.", workflow_text)
        self.assertNotIn("TEMPORARILY DISABLED", workflow_text)

    def test_pull_request_jobs_use_github_hosted_runners_only(self) -> None:
        for name, job in read_workflow()["jobs"].items():
            runner = job.get("runs-on", "")
            if isinstance(runner, str) and "CI_RUNS_ON" in runner:
                with self.subTest(job=name):
                    self.assertIn("github.event_name == 'workflow_dispatch'", runner)

    def test_registration_denies_external_workflow_even_when_readiness_is_unset(self) -> None:
        setup = (ROOT / "scripts" / "ci" / "ageless-runner-setup.sh").read_text(
            encoding="utf-8"
        )
        admission = re.search(
            r"runner_admission_preflight\(\) \{(?P<body>.*?)\n\}", setup, re.DOTALL
        )
        self.assertIsNotNone(admission, "runner registration must have an admission gate")
        assert admission is not None
        self.assertIn("return 1", admission.group("body"))
        self.assertIn("workflow admission is not verified", admission.group("body"))
        self.assertIn("runner_admission_preflight || return 1", setup)

        # Runner-group admission applies before workflow readiness or the
        # workflow's own runs-on expression can route a job to a runner.
        main_body = setup.split("main() {", maxsplit=1)[1]
        admission_index = main_body.index("runner_admission_preflight || return 1")
        token_index = main_body.index("prepare_registration_token")
        install_index = main_body.index("install_runner_loop")
        admission_blocks_registration = (
            admission_index < token_index < install_index
            and "workflow admission is not verified" in admission.group("body")
        )
        for workflow, readiness in (("ci.yml", "unset"), ("unapproved.yml", "true")):
            with self.subTest(workflow=workflow, readiness=readiness):
                self.assertTrue(
                    admission_blocks_registration,
                    "setup must refuse registration before any workflow can route to it",
                )
