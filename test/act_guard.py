#!/usr/bin/env python3
"""Fail closed until local act has an independent admission and isolation boundary.

THE-430: the repository has no trusted launcher that approves immutable source,
runner identity, credentials, and disposable engine state together. Do not run
workflow code until that independent admission path exists.
"""

from __future__ import annotations

import os
try:
    import pwd
except ImportError:  # pragma: no cover - pwd is Unix-only
    pwd = None
import re
import subprocess
import sys
import tempfile
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


# act 0.2.89 `act --help`: bool shorthands pflag skips inside a cluster (-h is help),
# and the value-taking shorthands that swallow the rest of the arg.
_SHORT_BOOL = set("bghlnpqrvw")
_SHORT_VALUE = set("aCejPsW") | {"s"}
_REUSE_TRUE = {"1", "t", "T", "true", "TRUE", "True"}


# act long flags that take a value (act --help): the separate next arg is data, not a flag.
_LONG_VALUE = {
    "--container-options",
    "--container-architecture",
    "--env",
    "--env-file",
    "--input",
    "--var",
    "--job",
    "--matrix",
    "--platform",
    "--secret",
    "--secret-file",
    "--workflows",
    "--directory",
    "--local-repository",
    "--action-cache-path",
    "--artifact-server-path",
    "--event",
    "--eventpath",
}


def _scannable(args: list[str]) -> list[str]:
    """`args` minus the separate value token that follows a value-taking flag."""
    out: list[str] = []
    skip = False
    for arg in args:
        if skip:
            skip = False
            continue
        out.append(arg)
        if arg in _LONG_VALUE or _short_value_takes_next(arg):
            skip = True
    return out


def _dangling_value_flag(args: list[str]) -> str | None:
    """The value-taking flag that ends `args` with no value after it, if any.

    act would consume whatever comes next (the appended `--rm`, or for `.actrc` the event
    name) as that flag's value, so the guard cannot tell what the run receives.
    """
    skip = False
    last = None
    for arg in args:
        if skip:
            skip = False
            last = None
            continue
        if arg in _LONG_VALUE or _short_value_takes_next(arg):
            skip = True
            last = arg
        else:
            last = None
    return last if skip else None


def _short_cluster(arg: str) -> tuple[bool, str | None, bool]:
    """Scan one single-dash arg the way pflag does: (reuse, value flag letter, ambiguous).

    Bool shorthands are skipped (`r` records reuse), the first value shorthand takes the
    rest of the arg, and an unknown letter makes the arg ambiguous (callers fail closed).
    """
    if len(arg) < 2 or arg[0] != "-" or arg[1] == "-":
        return False, None, False
    reuse = False
    for i in range(1, len(arg)):
        c = arg[i]
        if c in _SHORT_BOOL:
            glued = arg[i + 1 : i + 2] == "="
            if c == "r":
                reuse = reuse or not glued or arg[i + 2 :] in _REUSE_TRUE
            if glued:
                return reuse, None, False
            continue
        if c in _SHORT_VALUE:
            return reuse, c, False
        return reuse, None, True
    return reuse, None, False


def _short_value_flag(arg: str) -> tuple[str, str] | None:
    """(letter, rest) for the first value shorthand reached after only bool letters, else None."""
    if len(arg) < 2 or arg[0] != "-" or arg[1] == "-":
        return None
    for i in range(1, len(arg)):
        c = arg[i]
        if c in _SHORT_BOOL:
            if arg[i + 1 : i + 2] == "=":
                return None
            continue
        if c in _SHORT_VALUE:
            rest = arg[i + 1 :]
            if rest.startswith("="):
                rest = rest[1:]
            return c, rest
        return None
    return None


def _short_value_takes_next(arg: str) -> bool:
    """Whether a short value shorthand has no glued value and consumes the next token."""
    short = _short_value_flag(arg)
    return short is not None and not short[1] and arg.endswith(short[0])


def has_credentials(args: list[str]) -> bool:
    return any(
        arg.startswith("--secret") or _short_cluster(arg)[1] == "s" for arg in _scannable(args)
    )


def secret_values(args: list[str]) -> list[str]:
    """Return explicit --secret/-s values without interpreting or logging their contents."""
    values: list[str] = []
    i = 0
    while i < len(args):
        arg = args[i]
        if arg in _LONG_VALUE:
            if arg == "--secret" and i + 1 < len(args):
                values.append(args[i + 1])
            i += 2 if i + 1 < len(args) else 1
            continue
        if arg.startswith("--secret="):
            values.append(arg.partition("=")[2])
        else:
            short = _short_value_flag(arg)
            if short and short[0] == "s":
                if short[1]:
                    values.append(short[1])
                elif i + 1 < len(args):
                    values.append(args[i + 1])
                    i += 1
            elif _short_value_takes_next(arg):
                i += 1
        i += 1
    return values


def credential_refusal(args: list[str], actrc_args: list[str]) -> str | None:
    """Admit only an invocation-level NIX_GITHUB_TOKEN; never load secret files."""
    if has_credentials(actrc_args):
        return "act: credentials in actrc are refused; pass the secret explicitly for this invocation"
    tokens = _scannable([*actrc_args, *args])
    if any(arg == "--env-file" or arg.startswith("--env-file=") for arg in tokens):
        return "act: --env-file is refused because it can expose credentials outside explicit admission"
    if any(arg.startswith("--secret-file") for arg in tokens):
        return "act: --secret-file is refused; use the explicit --secret NIX_GITHUB_TOKEN=<token> option"
    if any(arg.startswith("--secret") and arg != "--secret" and not arg.startswith("--secret=") for arg in tokens):
        return "act: unrecognised secret option; use --secret NIX_GITHUB_TOKEN=<token>"
    if env_exposes_nix_token([*actrc_args, *args]):
        return "act: pass NIX_GITHUB_TOKEN with --secret; do not inject it through --env"
    values = secret_values(args)
    if has_credentials(args) and not values and _dangling_value_flag(args) is None:
        return "act: only a non-empty NIX_GITHUB_TOKEN may be supplied with --secret"
    if len(values) > 1:
        return "act: supply only one NIX_GITHUB_TOKEN secret per invocation"
    for value in values:
        name, separator, secret = value.partition("=")
        if name != "NIX_GITHUB_TOKEN" or not separator or not secret:
            return "act: only a non-empty NIX_GITHUB_TOKEN may be supplied with --secret"
    return None


def env_exposes_nix_token(args: list[str]) -> bool:
    """Whether act's env flags inject NIX_GITHUB_TOKEN into a job."""
    i = 0
    while i < len(args):
        arg = args[i]
        value: str | None = None
        if arg == "--env" and i + 1 < len(args):
            value = args[i + 1]
            i += 1
        elif arg.startswith("--env="):
            value = arg.partition("=")[2]
        else:
            short = _short_value_flag(arg)
            if short and short[0] == "e":
                if short[1]:
                    value = short[1]
                elif i + 1 < len(args):
                    value = args[i + 1]
                    i += 1
            elif _short_value_takes_next(arg):
                i += 1
        if value is not None and value.partition("=")[0] == "NIX_GITHUB_TOKEN":
            return True
        i += 1
    return False


def has_reuse(args: list[str]) -> bool:
    return any(
        arg == "--reuse"
        or (arg.startswith("--reuse=") and arg.partition("=")[2] in _REUSE_TRUE)
        or _short_cluster(arg)[0]
        for arg in _scannable(args)
    )


def ambiguous_short_args(args: list[str]) -> list[str]:
    """Single-dash args with a letter outside act's known short flags."""
    return [arg for arg in _scannable(args) if _short_cluster(arg)[2]]


_REDIRECT_LONG = (
    "--workflows",
    "--directory",
    "--local-repository",
    "--action-cache-path",
    "--action-offline-mode",
)


def redirect_flags(args: list[str]) -> list[str]:
    """Flags that point act at workflow/action code outside the checked `.github/` tree (in args order)."""
    found: list[str] = []
    for arg in _scannable(args):
        for flag in _REDIRECT_LONG:
            if arg == flag or arg.startswith(flag + "="):
                found.append(flag)
        letter = _short_cluster(arg)[1]
        if letter in {"W", "C"}:
            found.append("-" + letter)
    return found


_DIGEST = re.compile(r"@sha256:[0-9a-f]{64}$")


def platform_mappings(tokens: list[str]) -> list[tuple[str, str]]:
    """`label=image` pairs from `-P x=y`, `-Px=y`, `--platform x=y`, `--platform=x=y` (token list order)."""
    out: list[tuple[str, str]] = []
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        value: str | None = None
        if tok in {"-P", "--platform"}:
            value = tokens[i + 1] if i + 1 < len(tokens) else ""
            i += 1
        elif tok.startswith("--platform="):
            value = tok[len("--platform="):]
        else:
            short = _short_value_flag(tok)
            if short and short[0] == "P":
                if short[1]:
                    value = short[1]
                else:
                    value = tokens[i + 1] if i + 1 < len(tokens) else ""
                    i += 1
        if value is not None:
            label, _, image = value.partition("=")
            out.append((label, image))
        i += 1
    return out


def _expand_actrc_vars(line: str, env: dict[str, str]) -> str:
    """Expand variables with the same forms and unset behavior as Go."""
    special = set("*#$@!?-0123456789")

    def is_ascii_alnum(char: str) -> bool:
        return (
            char == "_"
            or "0" <= char <= "9"
            or "a" <= char <= "z"
            or "A" <= char <= "Z"
        )

    expanded: list[str] = []
    i = 0
    while i < len(line):
        if line[i] != "$" or i + 1 == len(line):
            expanded.append(line[i])
            i += 1
            continue
        if line[i + 1] == "{":
            if i + 3 < len(line) and line[i + 2] in special and line[i + 3] == "}":
                name = line[i + 2]
                i += 4
                expanded.append(env.get(name, ""))
                continue
            end = line.find("}", i + 2)
            if end < 0:
                i += 2
                continue
            if end == i + 2:
                i = end + 1
                continue
            name = line[i + 2 : end]
            i = end + 1
        else:
            if line[i + 1] in special:
                name = line[i + 1]
                i += 2
            elif is_ascii_alnum(line[i + 1]):
                end = i + 2
                while end < len(line) and is_ascii_alnum(line[end]):
                    end += 1
                name = line[i + 1 : end]
                i = end
            else:
                expanded.append(line[i])
                i += 1
                continue
        expanded.append(env.get(name, ""))
    return "".join(expanded)


def actrc_tokens(actrc: str, env: dict[str, str] | None = None) -> list[str]:
    """Parse act's readArgsFile lines into one flag and one value per line."""
    tokens: list[str] = []
    for line in actrc.splitlines():
        # Mirrors act cmd/root.go readArgsFile: apply os.ExpandEnv, trim, keep
        # '-' lines, then split each line into at most two fields.
        expanded = _expand_actrc_vars(line, os.environ if env is None else env)
        stripped = expanded.strip()
        if not stripped.startswith("-"):
            continue
        tokens.extend(stripped.split(None, 1))
    return tokens


def user_actrc_paths(env: dict[str, str], platform_name: str = sys.platform) -> list[Path]:
    """Return act's XDG and home config paths, in its token-prepend order."""
    home = env.get("HOME")
    if not home and pwd is not None:
        try:
            home = pwd.getpwuid(os.getuid()).pw_dir
        except (KeyError, OSError):
            pass
    xdg_config = env.get("XDG_CONFIG_HOME")
    if not xdg_config and home:
        if platform_name == "darwin":
            xdg_config = str(Path(home) / "Library" / "Application Support")
        else:
            xdg_config = str(Path(home) / ".config")

    paths: list[Path] = []
    if xdg_config:
        paths.append(Path(xdg_config) / "act" / "actrc")
    if home:
        paths.append(Path(home) / ".actrc")
    return paths


def user_actrc_tokens(env: dict[str, str]) -> list[str]:
    """Read existing user actrc files, failing closed for non-ENOENT errors."""
    tokens: list[str] = []
    for path in user_actrc_paths(env):
        try:
            text = path.read_text()
        except FileNotFoundError:
            continue
        except (OSError, UnicodeError) as error:
            raise OSError(
                getattr(error, "errno", None),
                getattr(error, "strerror", None) or "cannot decode file",
                str(path),
            ) from error
        tokens.extend(actrc_tokens(text, env))
    return tokens


def image_refusal(actrc: str | None, args: list[str]) -> str | None:
    """A refusal message when the effective runner image is not digest-pinned or an override changes the pinned one."""
    if actrc is None:
        return "act: .actrc is missing; the runner image must be pinned by digest there"
    pinned = dict(platform_mappings(actrc_tokens(actrc)))
    if not pinned:
        return "act: .actrc maps no runner image (-P label=image@sha256:...); not running"
    for label, image in pinned.items():
        if not _DIGEST.search(image):
            return f"act: .actrc runner image for {label} is not pinned by digest: {image}"
    for label, image in platform_mappings(args):
        if not _DIGEST.search(image):
            return f"act: the {label} runner image override is not pinned by digest: {image}"
        if label not in pinned or pinned[label] != image:
            return (
                f"act: the {label} runner image override is not admitted by the pin in .actrc "
                f"({pinned.get(label, 'no repository pin')}); change .actrc in a reviewed commit instead"
            )
    return None


def effective_image_refusal(
    actrc: str | None, args: list[str], user_actrc_args: list[str]
) -> str | None:
    """Reject user-actrc mappings that replace or add runner images."""
    refusal = image_refusal(actrc, args)
    if refusal:
        return refusal
    pinned = dict(platform_mappings(actrc_tokens(actrc or "")))
    for label, image in platform_mappings(user_actrc_args):
        if not _DIGEST.search(image):
            return f"act: user actrc runner image override for {label} is not pinned by digest"
        if label not in pinned or pinned[label] != image:
            return (
                f"act: user actrc runner image override for {label} is not admitted by .actrc; "
                "remove the override or update the repository pin"
            )
    return None


def plan(
    event: str,
    args: list[str],
    dirty: list[str] | None,
    head: str | None,
    actrc_args: list[str] | None = None,
) -> tuple[list[str] | None, str]:
    """Build guarded act argv, or return a refusal message.

    act prepends user and repository `.actrc` tokens to argv, so `actrc_args` count for
    the credential, reuse and redirect checks but are not added to the built command.
    The checks scan exactly what act parses, `[*actrc_args, event, *args]`: a dangling
    value flag at the end of the combined config consumes the next token.
    """
    effective = [*(actrc_args or []), event, *args]
    configured_args = actrc_args or []
    credentialed = has_credentials(effective)
    reuse = has_reuse(effective)

    refusal = credential_refusal(args, configured_args)
    if refusal:
        return None, refusal

    if reuse:
        return None, (
            "act: --reuse is disabled for local CI because it retains mutable job state "
            "across runs; each run must use a disposable container"
        )
    caches = [
        flag
        for flag in _scannable(effective)
        if flag.startswith("--action-cache-path")
        or flag == "--action-offline-mode"
        or (
            flag.startswith("--action-offline-mode=")
            and flag.partition("=")[2] in _REUSE_TRUE
        )
    ]
    if caches:
        return None, (
            f"act: {', '.join(sorted(set(caches)))} is refused because local CI runs "
            "must not share an action cache across revisions"
        )
    dangling = _dangling_value_flag(effective)
    if credentialed and dangling:
        return None, (
            f"act: credentialed runs cannot end on {dangling} without a value: "
            "act would take the next token as its value"
        )
    ambiguous = ambiguous_short_args(effective)
    if credentialed and ambiguous:
        return None, (
            f"act: credentialed runs cannot use unrecognised short flags "
            f"{', '.join(ambiguous)}: cannot tell what they enable"
        )
    redirects = redirect_flags(effective)
    if credentialed and redirects:
        flags = ", ".join(sorted(set(redirects)))
        return None, (
            f"act: credentialed runs cannot use {flags}: "
            "the clean-HEAD check only covers .github/ and .actrc of this checkout"
        )
    if credentialed and (dirty is None or head is None):
        return None, (
            "act: credentialed runs need git to bind the run to HEAD; not running"
        )
    if credentialed and dirty:
        paths = ", ".join(dirty[:10])
        if len(dirty) > 10:
            paths += ", ..."
        return None, (
            f"act: credentialed runs require .github/ and .actrc to match HEAD {head}"
            "; "
            f"uncommitted: {paths}. Commit or stash them, or run without credentials."
        )

    command = ["act", event, *args]
    if "--rm" not in _scannable(args):
        command.append("--rm")
    # Suppress act's implicit `.secrets` discovery on every run. A caller may
    # still pass the one admitted token via --secret for this invocation.
    command.extend(["--secret-file", os.devnull])
    message = (
        f"act: credentialed run bound to HEAD {head}"
        if credentialed
        else ""
    )
    return command, message


def dirty_paths() -> list[str] | None:
    """Return changed or untracked workflow/act config paths; None on git failure."""
    try:
        result = subprocess.run(
            [
                "git",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--",
                ".github",
                ".actrc",
            ],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, UnicodeError, subprocess.SubprocessError):
        return None
    if result.returncode != 0:
        return None
    return result.stdout.splitlines()


def head_sha() -> str | None:
    """Return the checked-out commit, or None when git cannot verify HEAD."""
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--verify", "HEAD"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, UnicodeError, subprocess.SubprocessError):
        return None
    if result.returncode != 0:
        return None
    sha = result.stdout.strip()
    return sha or None


def self_test() -> int:
    """Check plan behavior without git, act, or a container engine."""

    def check(label: str, condition: bool) -> bool:
        if condition:
            return True
        print(f"SELF-TEST FAIL: {label}", file=sys.stderr)
        return False

    cases: list[tuple[str, bool]] = []

    argv, _ = plan("push", [], None, None)
    cases.append(
        (
            "anonymous-adds-rm-and-masks-default-secrets",
            argv == ["act", "push", "--rm", "--secret-file", os.devnull],
        )
    )

    argv, _ = plan("push", ["--rm"], None, None)
    cases.append(
        (
            "anonymous-keeps-existing-rm-and-masks-default-secrets",
            argv == ["act", "push", "--rm", "--secret-file", os.devnull],
        )
    )

    argv, message = plan("push", ["--reuse"], None, None)
    cases.append(("anonymous-reuse-refused", argv is None and "disposable container" in message))
    revision_reuse = [plan("push", ["--reuse"], [], revision)[0] for revision in ("rev-a", "rev-b")]
    cases.append(("cross-revision-container-reuse-refused", revision_reuse == [None, None]))
    configured_reuse, configured_reuse_message = plan("push", [], None, None, ["--reuse"])
    cases.append(("actrc-container-reuse-refused", configured_reuse is None and "disposable container" in configured_reuse_message))

    argv, message = plan("push", ["--secret-file", ".secrets"], [], "abc123")
    cases.append(("secret-file-opt-in-refused", argv is None and "--secret-file is refused" in message))

    argv, message = plan("push", ["--secret-file=.secrets"], [], "abc123")
    cases.append(("secret-file-equals-form-refused", argv is None and "--secret-file is refused" in message))

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc"], [], "abc123")
    cases.append(
        (
            "credential-clean-binds-head",
            argv
            == ["act", "push", "--secret", "NIX_GITHUB_TOKEN=abc", "--rm", "--secret-file", os.devnull]
            and "abc123" in message,
        )
    )

    argv, message = plan("push", ["-s", "NIX_GITHUB_TOKEN=abc"], [], "abc123")
    cases.append(("credential-short-flag", argv is not None and "abc123" in message))

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc"], [" M .github/workflows/ci.yml"], "abc123")
    cases.append(("credential-dirty-refused", argv is None and ".github/workflows/ci.yml" in message and "abc123" in message))

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc"], ["?? .github/actions/evil/action.yml"], "abc123")
    cases.append(("credential-untracked-action-refused", argv is None and ".github/actions/evil/action.yml" in message))

    argv, message = plan(
        "push",
        ["--secret", "NIX_GITHUB_TOKEN=abc"],
        [" M .github/actions/ci-setup/action.yml"],
        "abc123",
    )
    cases.append(
        (
            "credential-modified-local-action-refused",
            argv is None and ".github/actions/ci-setup/action.yml" in message,
        )
    )

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc"], None, "abc123")
    cases.append(("credential-without-git-refused", argv is None and "need git" in message))

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "-r"], [], "abc123")
    cases.append(("credential-with-reuse-refused", argv is None and "disposable container" in message))

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN="], [], "abc123")
    cases.append(("blank-token-refused", argv is None and "non-empty NIX_GITHUB_TOKEN" in message))
    argv, message = plan("push", ["-s="], [], "abc123")
    cases.append(("empty-short-token-refused", argv is None and "non-empty NIX_GITHUB_TOKEN" in message))

    argv, message = plan("push", ["--secret", "OTHER_TOKEN=abc"], [], "abc123")
    cases.append(("non-minimum-secret-refused", argv is None and "only a non-empty NIX_GITHUB_TOKEN" in message))
    argv, message = plan("push", ["--env", "NIX_GITHUB_TOKEN"], [], "abc123")
    cases.append(("host-token-env-injection-refused", argv is None and "with --secret" in message))
    argv, message = plan("push", ["--env-file", ".env"], [], "abc123")
    cases.append(("env-file-refused", argv is None and "--env-file is refused" in message))

    dirty_argv, dirty_message = plan("push", [], [" M .github/workflows/ci.yml"], "abc123")
    reuse_argv, reuse_message = plan("push", ["--reuse"], [], "abc123")
    clean_argv, clean_message = plan("push", [], [], "abc123")
    cases.append(
        (
            "default-secret-file-is-masked",
            dirty_argv == ["act", "push", "--rm", "--secret-file", os.devnull]
            and dirty_message == ""
            and reuse_argv is None
            and "disposable container" in reuse_message
            and clean_argv == ["act", "push", "--rm", "--secret-file", os.devnull]
            and clean_message == "",
        )
    )

    with tempfile.TemporaryDirectory() as temp_dir:
        temp_root = Path(temp_dir)
        (temp_root / ".actrc").write_text(
            "-P ubuntu-latest=img/x@sha256:" + "a" * 64 + "\n"
        )
        saved_root = ROOT
        saved_user_actrc_tokens = user_actrc_tokens
        saved_execvp = os.execvp
        executions: list[list[str]] = []
        try:
            globals()["ROOT"] = temp_root
            globals()["user_actrc_tokens"] = lambda _env: []
            os.execvp = lambda _program, command: executions.append(command)
            secret_file_results: list[tuple[int, list[str]]] = []
            for secret_contents in (None, "", "NIX_GITHUB_TOKEN=legacy\n"):
                secret_file = temp_root / ".secrets"
                if secret_contents is None:
                    secret_file.unlink(missing_ok=True)
                else:
                    secret_file.write_text(secret_contents)
                executions.clear()
                secret_file_results.append((main(["push"]), list(executions)))
        finally:
            globals()["ROOT"] = saved_root
            globals()["user_actrc_tokens"] = saved_user_actrc_tokens
            os.execvp = saved_execvp
        cases.append(
            (
                "missing-blank-and-populated-secrets-files-stop-before-runner",
                secret_file_results == [(1, [])] * 3,
            )
        )

    with tempfile.TemporaryDirectory() as temp_dir:
        fixture = Path(temp_dir) / "checkout"
        gh_bin = Path(temp_dir) / "bin"
        (fixture / ".github" / "workflows").mkdir(parents=True)
        (fixture / ".github" / "actions" / "ci-setup").mkdir(parents=True)
        gh_bin.mkdir()
        (fixture / ".github" / "workflows" / "ci.yml").write_text("name: CI\n")
        (fixture / ".github" / "actions" / "ci-setup" / "action.yml").write_text("name: setup\n")
        (fixture / ".actrc").write_text(
            "-P ubuntu-latest=img/x@sha256:" + "a" * 64 + "\n"
        )
        gh_marker = Path(temp_dir) / "gh-called"
        gh_stub = gh_bin / "gh"
        gh_stub.write_text(f"#!/bin/sh\nprintf called > {gh_marker}\n")
        gh_stub.chmod(0o700)
        saved_root = ROOT
        saved_cwd = Path.cwd()
        saved_path = os.environ.get("PATH")
        saved_user_actrc_tokens = user_actrc_tokens
        saved_execvp = os.execvp
        executions: list[list[str]] = []
        entrypoint_results: list[tuple[int, list[str]]] = []
        try:
            globals()["ROOT"] = fixture
            globals()["user_actrc_tokens"] = lambda _env: []
            os.chdir(fixture)
            os.environ["PATH"] = str(gh_bin)
            os.execvp = lambda _program, command: executions.append(command)
            for secret_contents in (None, "", "NIX_GITHUB_TOKEN=dummy\n"):
                secret_file = fixture / ".secrets"
                if secret_contents is None:
                    secret_file.unlink(missing_ok=True)
                else:
                    secret_file.write_text(secret_contents)
                (fixture / ".env").write_text("GITHUB_TOKEN=env-dummy\n")
                result = main(["pull_request", "-W", ".github/workflows/ci.yml", "-j", "lint"])
                entrypoint_results.append((result, list(executions)))
            # Changed workflow/action and uncommitted source are refused at the
            # runner boundary, regardless of the checkout's commit state.
            (fixture / ".github" / "workflows" / "ci.yml").write_text("name: altered\n")
            (fixture / ".github" / "actions" / "ci-setup" / "action.yml").write_text("name: altered\n")
            (fixture / "source.rs").write_text("uncommitted source\n")
            result = main(
                ["pull_request", "-W", ".github/workflows/ci.yml", "-j", "lint", "--secret", "NIX_GITHUB_TOKEN=dummy"]
            )
            entrypoint_results.append((result, list(executions)))
            missing_admission = main(
                ["pull_request", "-W", ".github/workflows/ci.yml", "-j", "lint"]
            )
            (fixture / ".actrc").write_text(
                "-P ubuntu-latest=img/changed@sha256:" + "b" * 64 + "\n"
            )
            changed_pin = main(
                ["pull_request", "-W", ".github/workflows/ci.yml", "-j", "lint"]
            )
            (fixture / ".github" / "workflows" / "ci.yml").write_text(
                "name: CI\njobs:\n  lint:\n    container: unadmitted/image:latest\n"
            )
            unadmitted_job_image = main(
                ["pull_request", "-W", ".github/workflows/ci.yml", "-j", "lint"]
            )
            marker = fixture / "runner-marker"
            revision_results = []
            for revision in ("revision-a", "revision-b"):
                (fixture / "revision.txt").write_text(revision)
                revision_results.append(
                    main(["pull_request", "-W", ".github/workflows/ci.yml", "-j", "lint"])
                )
        finally:
            globals()["ROOT"] = saved_root
            globals()["user_actrc_tokens"] = saved_user_actrc_tokens
            os.execvp = saved_execvp
            os.chdir(saved_cwd)
            if saved_path is None:
                os.environ.pop("PATH", None)
            else:
                os.environ["PATH"] = saved_path
        cases.append(
            (
                "runner-entrypoint-refuses-secret-env-gh-and-source-state",
                entrypoint_results == [(1, [])] * 4
                and not gh_marker.exists(),
            )
        )
        cases.append(
            (
                "missing-independent-oci-admission-refused",
                missing_admission == 1 and not executions and not gh_marker.exists(),
            )
        )
        cases.append(
            (
                "checkout-pin-without-independent-match-refused",
                changed_pin == 1 and not executions,
            )
        )
        cases.append(
            (
                "workflow-defined-unadmitted-job-image-refused",
                unadmitted_job_image == 1 and not executions,
            )
        )
        cases.append(
            (
                "two-revisions-never-create-shared-runner-state",
                revision_results == [1, 1] and not marker.exists() and not gh_marker.exists(),
            )
        )

    argv, _ = plan("push", ["-j", "lint"], None, None)
    cases.append(("job-flag-passthrough", argv == ["act", "push", "-j", "lint", "--rm", "--secret-file", os.devnull]))

    documented_plan = plan(
        "pull_request", ["-W", ".github/workflows/ci.yml", "-j", "lint"], None, None
    )[0]
    cases.append(
        (
            "documented-ci-job-planner-selects-workflow-event-and-job",
            documented_plan
            == [
                "act",
                "pull_request",
                "-W",
                ".github/workflows/ci.yml",
                "-j",
                "lint",
                "--rm",
                "--secret-file",
                os.devnull,
            ]
            and "pull_request -W .github/workflows/ci.yml -j {{name}}" in (ROOT / "justfile").read_text(),
        )
    )

    good = "-P ubuntu-latest=img/x:t@sha256:" + "a" * 64 + "\n"
    cases.append(("image-pin-accepts-pinned-actrc", image_refusal(good, []) is None))
    cases.append(
        (
            "user-actrc-image-must-match-repository-pin",
            effective_image_refusal(good, [], actrc_tokens(good)) is None
            and "not admitted"
            in (
                effective_image_refusal(
                    good, [], ["-P", "ubuntu-latest=img/y:t@sha256:" + "b" * 64]
                )
                or ""
            ),
        )
    )
    cases.append(
        (
            "image-pin-ignores-comments-and-blank-lines",
            image_refusal("# c\n\n" + good, []) is None,
        )
    )
    cases.append(
        (
            "image-pin-refuses-tag-only-actrc",
            "not pinned by digest"
            in (image_refusal("-P ubuntu-latest=img/x:latest\n", []) or ""),
        )
    )
    cases.append(
        (
            "image-pin-refuses-truncated-digest",
            "not pinned by digest"
            in (
                image_refusal(
                    "-P ubuntu-latest=img/x:t@sha256:" + "a" * 63 + "\n", []
                )
                or ""
            ),
        )
    )
    cases.append(
        (
            "image-pin-refuses-missing-or-empty-actrc",
            "missing" in (image_refusal(None, []) or "")
            and "maps no runner image"
            in (image_refusal("--container-architecture linux/amd64\n", []) or ""),
        )
    )
    override_forms = [
        ["-P", "ubuntu-latest=img/x:latest"],
        ["-Pubuntu-latest=img/x:latest"],
        ["--platform", "ubuntu-latest=img/x:latest"],
        ["--platform=ubuntu-latest=img/x:latest"],
    ]
    cases.append(
        (
            "image-pin-refuses-tag-override-in-all-forms",
            all(
                "override is not pinned by digest" in (image_refusal(good, form) or "")
                for form in override_forms
            ),
        )
    )
    cases.append(
        (
            "image-pin-refuses-a-different-digest-for-a-pinned-label",
            "not admitted by the pin"
            in (
                image_refusal(
                    good, ["-P", "ubuntu-latest=img/y:t@sha256:" + "b" * 64]
                )
                or ""
            ),
        )
    )
    cases.append(
        (
            "image-pin-allows-only-identical-admitted-mappings",
            image_refusal(good, ["-P", "ubuntu-latest=img/x:t@sha256:" + "a" * 64])
            is None
            and "not admitted" in (image_refusal(good, ["-P", "ubuntu-22.04=img/z:t@sha256:" + "c" * 64]) or ""),
        )
    )
    cases.append(
        (
            "image-pin-ignores-non-platform-flags",
            image_refusal(good, ["-j", "lint", "--rm", "-W", "x"]) is None,
        )
    )

    argv, message = plan("push", ["-sNIX_GITHUB_TOKEN=abc"], [], "abc123")
    cases.append(
        (
            "credential-glued-short-flag",
            argv is not None and "abc123" in message,
        )
    )

    argv, message = plan(
        "push", ["-sNIX_GITHUB_TOKEN=abc"], [" M .github/workflows/ci.yml"], "abc123"
    )
    cases.append(
        (
            "credential-glued-short-flag-dirty-refused",
            argv is None and ".github/workflows/ci.yml" in message,
        )
    )

    redirect_forms = [
        (["-W", "/tmp/w"], "-W"),
        (["-W/tmp/w"], "-W"),
        (["--workflows", "/tmp/w"], "--workflows"),
        (["--workflows=/tmp/w"], "--workflows"),
        (["-C", "/tmp/c"], "-C"),
        (["-C/tmp/c"], "-C"),
        (["--directory=/tmp/c"], "--directory"),
        (["--local-repository", "o/r@main=/tmp/r"], "--local-repository"),
    ]
    redirect_ok = True
    for form, flag in redirect_forms:
        argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", *form], [], "abc123")
        redirect_ok = redirect_ok and argv is None and flag in message
    cases.append(("credential-redirect-refused-in-all-forms", redirect_ok))

    argv, message = plan("push", ["-W", "/tmp/w"], [], "abc123")
    cases.append(
        (
            "anonymous-redirect-is-allowed",
            argv == ["act", "push", "-W", "/tmp/w", "--rm", "--secret-file", os.devnull]
            and message == "",
        )
    )

    # positive control: also passes before this lane's fix
    cases.append(
        (
            "anonymous-redirect-allowed",
            plan("push", ["-W", "/tmp/w"], None, None)
            == (["act", "push", "-W", "/tmp/w", "--rm", "--secret-file", os.devnull], ""),
        )
    )

    reuse_ok = True
    for form in (["--reuse=1"], ["--reuse=TRUE"], ["-r=true"], ["-r=t"]):
        argv, message = plan("push", form, None, None)
        reuse_ok = reuse_ok and argv is None and "disposable container" in message
        argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", form[0]], [], "abc123")
        reuse_ok = reuse_ok and argv is None and "disposable container" in message
    cases.append(("reuse-truthy-equals-forms", reuse_ok))

    # positive control: also passes before this lane's fix
    argv, _ = plan("push", ["--reuse=false"], None, None)
    cases.append(
        (
            "reuse-false-equals-keeps-rm",
            argv is not None and argv[-3:] == ["--rm", "--secret-file", os.devnull],
        )
    )

    cases.append(
        (
            "credential-clustered-short-flag",
            all(has_credentials([f]) for f in ("-vsNIX_GITHUB_TOKEN=abc", "-bsX=y", "-qsX"))
            and not has_credentials(["-vq", "-vr"]),
        )
    )

    argv, message = plan("push", ["-vr"], None, None)
    argv2, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "-vr"], [], "abc123")
    cases.append(
        (
            "reuse-clustered-short-flag-refused",
            argv is None and "disposable container" in message
            and argv2 is None and "disposable container" in message,
        )
    )

    clustered_ok = True
    for form, flag in ((["-vW/tmp/w"], "-W"), (["-bC/tmp/c"], "-C")):
        argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", *form], [], "abc123")
        clustered_ok = clustered_ok and argv is None and flag in message
    cases.append(("redirect-clustered-short-flag", clustered_ok))

    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "-vZ"], [], "abc123")
    argv2, _ = plan("push", ["-vZ"], None, None)
    cases.append(
        (
            "credentialed-unknown-cluster-letter-refused",
            argv is None and "unrecognised" in message and argv2 is not None,
        )
    )

    actrc_ok = True
    for tokens in (["-s", "NIX_GITHUB_TOKEN=abc"], ["--secret-file", "x"]):
        argv, message = plan("push", [], ["?? .actrc"], "abc123", tokens)
        actrc_ok = actrc_ok and argv is None and "actrc are refused" in message
    argv, message = plan("push", [], [], "abc123", ["--reuse", "-s", "NIX_GITHUB_TOKEN=abc"])
    actrc_ok = actrc_ok and argv is None and "actrc are refused" in message
    argv, message = plan("push", ["-W", "/tmp/w"], [], "abc123", ["-s", "NIX_GITHUB_TOKEN=abc"])
    actrc_ok = actrc_ok and argv is None and "actrc are refused" in message
    argv, _ = plan("push", [], None, None, ["-P", "ubuntu-latest=img@sha256:" + "0" * 64])
    actrc_ok = actrc_ok and argv == ["act", "push", "--rm", "--secret-file", os.devnull]
    cases.append(("actrc-tokens-feed-guard-checks", actrc_ok))

    with tempfile.TemporaryDirectory() as temp_dir:
        temp_root = Path(temp_dir)
        home = temp_root / "home"
        xdg = temp_root / "xdg"
        (xdg / "act").mkdir(parents=True)
        home.mkdir()
        user_env = {"HOME": str(home), "XDG_CONFIG_HOME": str(xdg)}
        baseline = plan("push", [], None, None)
        passwd_home = None
        if pwd is not None:
            try:
                passwd_home = Path(pwd.getpwuid(os.getuid()).pw_dir)
            except (KeyError, OSError):
                pass
        native_config = (
            Path("Library") / "Application Support"
            if sys.platform == "darwin"
            else Path(".config")
        )
        cases.append(
            (
                "user-actrc-absent-is-unchanged",
                user_actrc_paths(user_env)
                == [xdg / "act" / "actrc", home / ".actrc"]
                and user_actrc_paths({"HOME": str(home)})
                == [home / native_config / "act" / "actrc", home / ".actrc"]
                and user_actrc_paths({})
                == (
                    [passwd_home / native_config / "act" / "actrc", passwd_home / ".actrc"]
                    if passwd_home is not None
                    else []
                )
                and not any(path.exists() for path in user_actrc_paths({"HOME": str(home)}))
                and user_actrc_tokens(user_env) == []
                and plan("push", [], None, None) == baseline,
            )
        )
        linux_home = temp_root / "linux-home"
        cases.append(
            (
                "user-actrc-linux-config-path",
                user_actrc_paths({"HOME": str(linux_home)}, "linux")
                == [linux_home / ".config" / "act" / "actrc", linux_home / ".actrc"],
            )
        )
        darwin_home = temp_root / "darwin-home"
        cases.append(
            (
                "user-actrc-darwin-config-path",
                user_actrc_paths({"HOME": str(darwin_home)}, "darwin")
                == [
                    darwin_home / "Library" / "Application Support" / "act" / "actrc",
                    darwin_home / ".actrc",
                ],
            )
        )

        user_actrc = xdg / "act" / "actrc"
        user_actrc.write_text("--secret NIX_GITHUB_TOKEN=abc\n")
        user_tokens = user_actrc_tokens(user_env)
        argv, message = plan(
            "push", [], [" M .github/workflows/ci.yml"], "abc123", user_tokens
        )
        cases.append(
            (
                "user-actrc-credential-dirty-refused",
                user_tokens == ["--secret", "NIX_GITHUB_TOKEN=abc"]
                and argv is None
                and "actrc are refused" in message,
            )
        )
        identical_argv, identical_message = plan(
            "push",
            ["--secret", "NIX_GITHUB_TOKEN=abc"],
            [" M .github/workflows/ci.yml"],
            "abc123",
            user_tokens,
        )
        cases.append(
            (
                "identical-user-and-cli-credential-flags-are-refused",
                user_tokens == ["--secret", "NIX_GITHUB_TOKEN=abc"]
                and has_credentials([*user_tokens, "--secret", "NIX_GITHUB_TOKEN=abc"])
                and identical_argv is None
                and "actrc are refused" in identical_message,
            )
        )

        user_actrc.write_text("--env A=1 --env\n-s NIX_GITHUB_TOKEN=abc\n")
        two_line_tokens = user_actrc_tokens(user_env)
        argv, message = plan(
            "push", [], [" M .github/workflows/ci.yml"], "abc123", two_line_tokens
        )
        cases.append(
            (
                "user-actrc-matches-act-two-field-tokenizer",
                two_line_tokens == ["--env", "A=1 --env", "-s", "NIX_GITHUB_TOKEN=abc"]
                and argv is None
                and "actrc are refused" in message,
            )
        )

        expanded_env = {**user_env, "ACT_SECRET_VALUE": "NIX_GITHUB_TOKEN=abc"}
        user_actrc.write_text("--secret $ACT_SECRET_VALUE\n")
        cases.append(
            (
                "user-actrc-expands-environment-values",
                user_actrc_tokens(expanded_env) == ["--secret", "NIX_GITHUB_TOKEN=abc"],
            )
        )

        flag_env = {**user_env, "ACT_SECRET_FLAG": "-s"}
        unset_tokens = actrc_tokens("$NOPE-s NIX_GITHUB_TOKEN=abc\n", user_env)
        direct_tokens = actrc_tokens("-s NIX_GITHUB_TOKEN=abc\n", user_env)
        set_tokens = actrc_tokens("$ACT_SECRET_FLAG NIX_GITHUB_TOKEN=abc\n", flag_env)
        unset_argv, unset_message = plan(
            "push", [], [" M .github/workflows/ci.yml"], "abc123", unset_tokens
        )
        direct_argv, direct_message = plan(
            "push", [], [" M .github/workflows/ci.yml"], "abc123", direct_tokens
        )
        cases.append(
            (
                "actrc-expands-before-flag-check-with-unset-and-set-vars",
                unset_tokens == ["-s", "NIX_GITHUB_TOKEN=abc"]
                and direct_tokens == ["-s", "NIX_GITHUB_TOKEN=abc"]
                and set_tokens == ["-s", "NIX_GITHUB_TOKEN=abc"]
                and unset_argv is None
                and direct_argv is None
                and "actrc are refused" in unset_message
                and "actrc are refused" in direct_message,
            )
        )

        user_actrc.write_text("-P ubuntu-latest=img/x:latest\n")
        executed: list[tuple[str, list[str]]] = []
        saved_env = os.environ.copy()
        saved_execvp = os.execvp
        try:
            os.environ.clear()
            os.environ.update(user_env)
            os.execvp = lambda program, command: executed.append((program, command))
            image_result = main(["push"])
        finally:
            os.execvp = saved_execvp
            os.environ.clear()
            os.environ.update(saved_env)
        cases.append(
            (
                "user-actrc-unadmitted-image-is-refused",
                user_actrc_tokens(user_env) == ["-P", "ubuntu-latest=img/x:latest"]
                and image_result == 1
                and executed == [],
            )
        )

        user_actrc.unlink()
        home_actrc = home / ".actrc"
        home_actrc.mkdir()
        saved_env = os.environ.copy()
        unreadable_stderr = StringIO()
        try:
            os.environ.clear()
            os.environ.update(user_env)
            with redirect_stderr(unreadable_stderr):
                unreadable_result = main(["push"])
        finally:
            os.environ.clear()
            os.environ.update(saved_env)
        unreadable_message = unreadable_stderr.getvalue().strip()
        cases.append(
            (
                "act-entrypoint-holds-before-reading-user-actrc",
                unreadable_result == 1
                and "independent source" in unreadable_message
                and str(home_actrc) not in unreadable_message
                and "TOKEN" not in unreadable_message,
            )
        )
        home_actrc.rmdir()

        user_actrc.write_text("--env\n")
        repo_tokens = ["--secret", "NIX_GITHUB_TOKEN=abc"]
        combined_tokens = [*user_actrc_tokens(user_env), *repo_tokens]
        cases.append(
            (
                "user-actrc-tokens-precede-repo-actrc",
                combined_tokens == ["--env", "--secret", "NIX_GITHUB_TOKEN=abc"]
                and not has_credentials([*combined_tokens, "push"]),
            )
        )

    argv, message = plan(
        "push", ["--secret", "NIX_GITHUB_TOKEN=abc", "--container-options", "-v /a:/b"], [], "abc123"
    )
    argv2, _ = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "--env", "-r"], [], "abc123")
    cases.append(
        (
            "long-flag-value-is-not-scanned-as-a-cluster",
            argv is not None and "abc123" in message and argv2 is not None,
        )
    )
    argv, _ = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "-e", "-vr"], [], "abc123")
    cases.append(("separate-short-value-is-not-scanned", argv is not None))
    argv, message = plan("push", ["-vj", "-s"], [], "abc123")
    cases.append(
        (
            "clustered-short-value-skips-next-token",
            argv == ["act", "push", "-vj", "-s", "--rm", "--secret-file", os.devnull]
            and message == ""
            and not has_credentials(["-vj", "-s"]),
        )
    )
    argv, message = plan("push", ["-vs", "NIX_GITHUB_TOKEN=abc"], [], "abc123")
    cases.append(
        (
            "clustered-credential-flag-keeps-separate-value",
            argv is not None and has_credentials(["-vs", "NIX_GITHUB_TOKEN=abc"]) and "abc123" in message,
        )
    )
    argv, message = plan("push", ["-vsNIX_GITHUB_TOKEN=abc", "--secret"], [], "abc123")
    cases.append(
        (
            "clustered-glued-value-does-not-skip-next-flag",
            argv is None and "--secret without a value" in message,
        )
    )
    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "-vj"], [], "abc123")
    cases.append(
        (
            "clustered-trailing-value-flag-is-refused",
            _dangling_value_flag(["-vj"]) == "-vj"
            and argv is None
            and "-vj without a value" in message,
        )
    )
    cases.append(
        (
            "credential-flag-still-detected-with-separate-value",
            has_credentials(["--secret", "NIX_GITHUB_TOKEN=abc"])
            and has_credentials(["-s", "T"])
            and not has_credentials(["--env", "--secret-file"])
            and not has_credentials(["--container-options", "-s"]),
        )
    )
    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc"], [" M .actrc"], "abc123", ["--env"])
    cases.append(
        (
            "actrc-trailing-value-flag-does-not-hide-cli-credentials",
            argv is None and ".actrc" in message,
        )
    )
    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "--env"], [], "abc123")
    cases.append(
        (
            "credentialed-trailing-value-flag-refused",
            argv is None and "--env without a value" in message,
        )
    )
    argv, _ = plan("push", ["--env", "--rm"], None, None)
    cases.append(("value-rm-is-not-the-rm-flag", argv == ["act", "push", "--env", "--rm", "--rm", "--secret-file", os.devnull]))
    argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", "--env", "A=b", "-r"], [], "abc123")
    cases.append(
        (
            "real-flag-after-a-value-is-still-scanned",
            argv is None and "disposable container" in message,
        )
    )
    pinned = "img/x@sha256:" + "a" * 64
    clustered_ok = all(
        "override is not pinned by digest" in (image_refusal(good, form) or "")
        for form in (
            ["-vPubuntu-latest=img/x:latest"],
            ["-vP", "ubuntu-latest=img/x:latest"],
            ["-P=ubuntu-latest=img/x:latest"],
        )
    )
    cases.append(
        (
            "platform-override-clustered-forms-refused",
            clustered_ok
            and platform_mappings(["-vPubuntu-latest=" + pinned]) == [("ubuntu-latest", pinned)],
        )
    )
    cache_ok = True
    for flag, form in (
        ("--action-cache-path", ["--action-cache-path", "/tmp/c"]),
        ("--action-cache-path", ["--action-cache-path=/tmp/c"]),
        ("--action-offline-mode", ["--action-offline-mode"]),
    ):
        argv, message = plan("push", ["--secret", "NIX_GITHUB_TOKEN=abc", *form], [], "abc123")
        cache_ok = cache_ok and argv is None and flag in message
    anon = plan("push", ["--action-offline-mode"], None, None)
    cache_path = plan("push", ["--action-cache-path", "/tmp/cache"], None, None)
    cache_equals = plan("push", ["--action-offline-mode=true"], None, None)
    cache_ok = cache_ok and anon[0] is None and "action cache" in anon[1]
    cache_ok = cache_ok and cache_path[0] is None and "action cache" in cache_path[1]
    cache_ok = cache_ok and cache_equals[0] is None and "action cache" in cache_equals[1]
    cases.append(("action-cache-flags-always-refused", cache_ok))

    for label, passed in cases:
        if not check(label, passed):
            return 1
    print(f"OK: {len(cases)} act guard self-tests passed")
    return 0


def main(argv: list[str]) -> int:
    if argv and argv[0] == "--self-test":
        return self_test()
    if not argv:
        print("usage: act_guard.py EVENT [ACT_ARGS...]", file=sys.stderr)
        return 2

    # A clean HEAD and this checkout's own .actrc are not independent approval.
    # THE-413 authenticates bootstrap artifacts, but currently supplies no local
    # act OCI admission record or disposable engine/workspace launcher. Refuse
    # before act can load .env, query `gh auth token`, mount host state, or execute
    # workflow and local-action code.
    print(
        "act: local workflow execution is disabled until an independent source, "
        "OCI image, credential, and disposable-state admission launcher is available",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
