#!/usr/bin/env python3
"""`just update`: move the STABLE or DEV thegn instance to a release or a source build.

  just update                                  status: stable, dev and latest release versions
  just update stable [VERSION|latest]          install a verified GitHub release as the stable binary
  just update stable --rollback                swap the previous stable binary back in
  just update dev [release[=VERSION]|main|checkout|<branch>] [--yes] [--no-launch] [dev_live args]

Stable's managed binary path is `stable_binary` in `instance-layout.txt`; Home
Manager installations are found through PATH. The managed file is replaced by
an atomic rename, so a running stable daemon and open panes keep the old inode
until the user restarts thegn; this script never stops or signals any process.
The dev instance is installed by scripts/dev_live.py (`--prebuilt`), which
validates the dev config first. Both scripts consume the shared layout file.

Source builds prefer the remote Mac builder (THEGN_REMOTE_BUILD, default
~/.local/share/thegn-devbox/rbuild.sh) and only compile locally after an explicit yes.
Standard library only; every side effect goes through `Ctx` so tests inject fakes."""

import argparse
import errno
import hashlib
import http.client
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dev_live  # noqa: E402
import instance_procs  # noqa: E402

REPO = "blakeashleyjr/thegn"
WORKFLOW = "release.yml"
TARGET = "x86_64-unknown-linux-gnu"
DEFAULT_REMOTE_BUILD = "/home/user/.local/share/thegn-devbox/rbuild.sh"
ROOT = Path(__file__).resolve().parent.parent
INSTANCE_LAYOUT_FILE = ROOT / "instance-layout.txt"
DEV_LIVE_VALUE_FLAGS = ("--level", "--size-mb", "--files", "--prebuilt")
LOG_NAME = "update-restart.log"


class Refusal(Exception):
    """A visible refusal; the message says what to do instead."""


def instance_layout_path(name: str) -> Path:
    for line in INSTANCE_LAYOUT_FILE.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            key, value = line.split("=", 1)
            if key == name:
                return Path(value)
    raise Refusal(f"instance layout is missing {name!r}")


# ---------------------------------------------------------------- versions
def parse_version(text: str):
    """Semver-ish sort key for `0.1.0-alpha.130` (a leading `v` is accepted)."""
    match = re.fullmatch(r"v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?", text.strip())
    if not match:
        raise Refusal(f"not a version: {text!r}")
    core = tuple(int(part) for part in match.group(1, 2, 3))
    pre = match.group(4)
    if pre is None:
        return core, 1, ()
    parts = tuple((0, int(p), "") if p.isdigit() else (1, 0, p) for p in pre.split("."))
    return core, 0, parts


def normalize_tag(text: str) -> str:
    text = text.strip()
    parse_version(text)
    return text if text.startswith("v") else f"v{text}"


def version_of_tag(tag: str) -> str:
    return tag[1:] if tag.startswith("v") else tag


# ---------------------------------------------------------------- side effects
class Ctx:
    """Every side effect lives here; unit tests replace the attributes."""

    def __init__(self, home: Path | None = None):
        # The account home, as scripts/dev_live.py does: $HOME can be a per-profile dir.
        self.home = home or Path(pwd.getpwuid(os.getuid()).pw_dir)
        self.environ = dict(os.environ)
        self.out = sys.stdout
        self.err = sys.stderr
        self.fetch = self._fetch
        self.run = self._run
        self.run_inherit = self._run_inherit
        self.download = self._download
        self.open_url = urllib.request.urlopen
        self.which = shutil.which
        self.isatty = lambda: sys.stdin.isatty() and sys.stdout.isatty()
        self.ask = input
        self.root = ROOT
        self.procs = lambda state, binary, unset_ok=False: instance_procs.thegn_processes(state, binary, unset_state_ok=unset_ok)
        self.stop = instance_procs.stop_instance
        self.spawn = self._spawn
        self.state_of_env = lambda: self.environ

    # -- paths
    @property
    def stable_bin(self) -> Path:
        return self.home / instance_layout_path("stable_binary")

    @property
    def dev_bin(self) -> Path:
        return self.home / instance_layout_path("dev_binary")

    @property
    def dev_record(self) -> Path:
        return self.dev_bin.with_name("thegn.build.json")

    @property
    def remote_build(self) -> Path:
        return Path(self.environ.get("THEGN_REMOTE_BUILD") or DEFAULT_REMOTE_BUILD)

    @property
    def stable_state(self) -> Path:
        return self.home / instance_layout_path("stable_state")

    @property
    def dev_state(self) -> Path:
        return dev_live.dev_paths(self.home)["state"]

    def _spawn(self, argv, env, log: Path | None = None, cwd=None) -> None:
        """Start a detached process (new session, no stdin); stdout/stderr go to `log` or nowhere."""
        out = subprocess.DEVNULL
        if log is not None:
            log.parent.mkdir(parents=True, exist_ok=True)
            out = open(log, "ab")
        subprocess.Popen(argv, env=env, cwd=cwd, start_new_session=True, stdin=subprocess.DEVNULL,
                         stdout=out, stderr=subprocess.STDOUT if log is not None else subprocess.DEVNULL)

    def say(self, message: str = "") -> None:
        print(message, file=self.out)

    def warn(self, message: str) -> None:
        print(message, file=self.err)

    # -- defaults
    def _fetch(self, url: str) -> bytes:
        request = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json",
                                                       "User-Agent": "thegn-update"})
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.read()

    def _run(self, argv, **kwargs):
        kwargs.setdefault("stdout", subprocess.PIPE)
        kwargs.setdefault("stderr", subprocess.STDOUT)
        kwargs.setdefault("timeout", 600)
        return subprocess.run(argv, **kwargs)

    def _run_inherit(self, argv, **kwargs):
        return subprocess.run(argv, check=False, **kwargs)

    def _download(self, tag: str, names: list[str], dest: Path) -> None:
        for name in names:
            url = f"https://github.com/{REPO}/releases/download/{tag}/{name}"
            received = 0
            total = None
            started = time.monotonic()
            try:
                with self.open_url(url, timeout=600) as response, (dest / name).open("wb") as handle:
                    length_header = response.headers.get("Content-Length")
                    total = int(length_header) if length_header and length_header.isdigit() else None
                    read_chunk = getattr(response, "read1", response.read)
                    while True:
                        try:
                            # The socket timeout applies to each read, so steady progress may
                            # continue indefinitely while a stalled connection fails promptly.
                            chunk = read_chunk(1 << 16)
                        except http.client.IncompleteRead as error:
                            chunk = error.partial
                            if chunk:
                                handle.write(chunk)
                                received += len(chunk)
                            raise
                        if not chunk:
                            break
                        handle.write(chunk)
                        received += len(chunk)
                    if total is not None and received != total:
                        raise Refusal(f"download ended after {received}/{total} bytes")
            except (
                OSError,
                TimeoutError,
                urllib.error.URLError,
                http.client.HTTPException,
                Refusal,
            ) as error:
                size = f"{received}/{total} bytes" if total else f"{received} bytes"
                elapsed = int(time.monotonic() - started)
                raise Refusal(
                    f"download of {name} failed after {elapsed}s ({size} received): {error}; "
                    "save the complete archive and checksum sidecar, then retry the same update "
                    # --from-file takes this tag's release archive, whichever
                    # file (archive or sidecar) failed to download.
                    f"target with `--from-file /path/to/{asset_names(tag)[0]}`"
                ) from error


# ---------------------------------------------------------------- releases
def list_tags(ctx: Ctx) -> list[str]:
    """Published (non-draft) release tags. Releases are all pre-releases, so GitHub's
    `/releases/latest` 404s; the newest is chosen by version instead."""
    if ctx.which("gh"):
        result = ctx.run(["gh", "release", "list", "-R", REPO, "-L", "100", "--json", "tagName,isDraft"], text=True)
        if result.returncode == 0:
            try:
                return [r["tagName"] for r in json.loads(result.stdout) if not r.get("isDraft")]
            except (ValueError, KeyError, TypeError):
                pass
        ctx.warn("gh release list failed; falling back to the GitHub API")
    try:
        data = json.loads(ctx.fetch(f"https://api.github.com/repos/{REPO}/releases?per_page=100"))
    except (OSError, ValueError) as error:
        raise Refusal(f"could not list releases ({error}); check the network or pass an explicit VERSION") from error
    return [r["tag_name"] for r in data if not r.get("draft")]


def resolve_tag(ctx: Ctx, want: str | None) -> str:
    if want in (None, "", "latest"):
        tags = []
        for tag in list_tags(ctx):
            try:
                parse_version(tag)
                tags.append(tag)
            except Refusal:
                continue
        if not tags:
            raise Refusal(f"no published releases found for {REPO}")
        return max(tags, key=parse_version)
    return normalize_tag(want)


def asset_names(tag: str) -> tuple[str, str]:
    stem = f"thegn-{tag}-{TARGET}"
    return f"{stem}.tar.gz", f"{stem}.sha256"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_sha256(archive: Path, sha_file: Path) -> None:
    fields = sha_file.read_text(errors="replace").split()
    if not fields or not re.fullmatch(r"[0-9a-fA-F]{64}", fields[0]):
        raise Refusal(f"{sha_file.name} does not hold a sha256 digest; refusing to install")
    if len(fields) > 1 and Path(fields[1].lstrip("*")).name != archive.name:
        raise Refusal(f"{sha_file.name} is for {fields[1]}, not {archive.name}; refusing to install")
    actual = sha256_file(archive)
    if actual != fields[0].lower():
        raise Refusal(f"sha256 mismatch for {archive.name}: expected {fields[0].lower()}, got {actual}; nothing was installed")


def verify_attestation(ctx: Ctx, archive: Path, no_attest: bool) -> None:
    if no_attest:
        ctx.warn("WARNING: --no-attest: the build-provenance attestation was NOT verified")
        return
    if not ctx.which("gh"):
        raise Refusal("gh is not installed, so the build-provenance attestation cannot be verified; "
                      "install gh, or pass --no-attest to accept the sha256 check alone")
    result = ctx.run(["gh", "attestation", "verify", str(archive), "--repo", REPO,
                      "--signer-workflow", f"{REPO}/.github/workflows/{WORKFLOW}"], text=True)
    if result.returncode != 0:
        raise Refusal(f"attestation verification failed; nothing was installed:\n{(result.stdout or '')[-800:]}")
    ctx.say("attestation: verified (signer workflow release.yml)")


def extract_binary(archive: Path, dest_dir: Path) -> Path:
    """Write only the root `thegn` member (never extractall: archive paths are untrusted)."""
    target = dest_dir / "thegn"
    with tarfile.open(archive) as bundle:
        try:
            member = bundle.getmember("thegn")
        except KeyError as error:
            raise Refusal(f"{archive.name} has no root `thegn` binary") from error
        if not member.isfile():
            raise Refusal(f"`thegn` in {archive.name} is not a regular file")
        source = bundle.extractfile(member)
        if source is None:
            raise Refusal(f"cannot read `thegn` from {archive.name}")
        with source, target.open("wb") as handle:
            shutil.copyfileobj(source, handle)
    target.chmod(0o755)
    return target


def binary_version(ctx: Ctx, binary: Path) -> str | None:
    """`thegn 0.1.0-alpha.100` -> `0.1.0-alpha.100`; None when absent or not runnable."""
    if not binary.is_file():
        return None
    env = dict(scrubbed_base(ctx), THEGN_NO_MIGRATE="1")
    try:
        result = ctx.run([str(binary), "--version"], text=True, env=env, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return None
    if result.returncode != 0:
        return None
    match = re.search(r"(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)", result.stdout or "")
    return match.group(1) if match else None


def fetch_release_binary(
    ctx: Ctx, tag: str, workdir: Path, no_attest: bool, from_file: Path | None = None
) -> Path:
    """Download, verify and sanity-run a release binary inside `workdir`; return its path."""
    archive_name, sha_name = asset_names(tag)
    archive = workdir / archive_name
    sha_file = workdir / sha_name
    cache = ctx.home / ".cache" / "thegn" / "update-artifacts" / tag
    cached = None
    if from_file is not None:
        from_file = Path(from_file).expanduser()
        if from_file.name != archive_name:
            raise Refusal(f"--from-file must name {archive_name}, got {from_file.name}")
        source_sha = from_file.with_name(sha_name)
        if not source_sha.is_file():
            raise Refusal(f"--from-file needs the matching checksum sidecar {source_sha}")
        shutil.copyfile(from_file, archive)
        shutil.copyfile(source_sha, sha_file)
    elif cache.is_dir() and private_cache_directory(cache, ctx.home):
        for candidate in sorted(cache.iterdir()):
            if cached_entry_valid(candidate, archive_name, sha_name):
                cached_archive, cached_sha = candidate / archive_name, candidate / sha_name
                cached = (cached_archive, cached_sha)
                break
    if from_file is not None:
        ctx.say(f"using release archive from {from_file}")
    elif cached is not None:
        ctx.say(f"reusing cached verified release {tag} ({cached[0].stat().st_size} bytes)")
        shutil.copyfile(cached[0], archive)
        shutil.copyfile(cached[1], sha_file)
    elif from_file is None:
        ctx.say(f"downloading {archive_name} + .sha256 into {workdir}")
        ctx.download(tag, [archive_name, sha_name], workdir)
    verify_sha256(archive, sha_file)
    ctx.say("sha256: ok")
    verify_attestation(ctx, archive, no_attest)
    extracted = workdir / "extracted"
    extracted.mkdir()
    binary = extract_binary(archive, extracted)
    found = binary_version(ctx, binary)
    want = version_of_tag(tag)
    if found != want:
        raise Refusal(f"the extracted binary reports version {found!r}, expected {want!r}; refusing to install")
    ctx.say(f"binary: reports thegn {found}")
    if cached is None:
        publish_cache_entry(
            cache, sha_file_digest(sha_file), archive, sha_file, archive_name, sha_name, ctx.home
        )
    return binary


def sha_file_digest(path: Path) -> str:
    fields = path.read_text(errors="replace").split()
    if not fields or not re.fullmatch(r"[0-9a-fA-F]{64}", fields[0]):
        raise Refusal(f"{path.name} does not hold a sha256 digest; refusing to install")
    return fields[0].lower()


def private_cache_directory(path: Path, home: Path) -> bool:
    """Require a real, user-owned path with no group/world write access."""
    uid = os.getuid()
    current = path
    while True:
        try:
            info = current.lstat()
        except FileNotFoundError:
            pass
        else:
            if current.is_symlink() or info.st_uid != uid or info.st_mode & 0o022:
                return False
        if current == home:
            return True
        if current == current.parent:
            return False
        current = current.parent


def cached_entry_valid(entry: Path, archive_name: str, sha_name: str) -> bool:
    try:
        if entry.is_symlink() or not entry.is_dir():
            return False
        archive, sidecar = entry / archive_name, entry / sha_name
        if (
            archive.is_symlink()
            or sidecar.is_symlink()
            or not archive.is_file()
            or not sidecar.is_file()
        ):
            return False
        if any(
            path.lstat().st_uid != os.getuid() or path.lstat().st_mode & 0o022
            for path in (entry, archive, sidecar)
        ):
            return False
        verify_sha256(archive, sidecar)
        return sha_file_digest(sidecar) == entry.name
    except (OSError, Refusal):
        return False


def publish_cache_entry(
    cache: Path,
    digest: str,
    archive: Path,
    sha_file: Path,
    archive_name: str,
    sha_name: str,
    home: Path,
) -> None:
    """Best-effort publication; an unavailable cache never blocks installation."""
    try:
        cache.mkdir(parents=True, exist_ok=True, mode=0o700)
        if not private_cache_directory(cache, home):
            return
        entry = cache / digest
        if cached_entry_valid(entry, archive_name, sha_name):
            return
        staging = Path(tempfile.mkdtemp(prefix=".download-", dir=cache))
        try:
            shutil.copyfile(archive, staging / archive_name)
            shutil.copyfile(sha_file, staging / sha_name)
            try:
                os.replace(staging, entry)
            except OSError as error:
                if error.errno not in (errno.EEXIST, errno.ENOTEMPTY):
                    raise
                if cached_entry_valid(entry, archive_name, sha_name):
                    return
                if entry.is_symlink() or not entry.is_dir():
                    entry.unlink(missing_ok=True)
                else:
                    shutil.rmtree(entry)
                os.replace(staging, entry)
        finally:
            if staging.exists():
                shutil.rmtree(staging)
    except OSError:
        return


# ---------------------------------------------------------------- restart
SCRUB_KEEP = ("PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "TERM", "TMPDIR", "DISPLAY",
              "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR", "XDG_SESSION_TYPE", "DBUS_SESSION_BUS_ADDRESS",
              "SSH_AUTH_SOCK")


def scrubbed_base(ctx: Ctx) -> dict:
    """The caller's env cut down to PATH and display vars, with HOME the account home.

    No THEGN_* or XDG_STATE_HOME leaks through, and a pane's or profile's redirected HOME never
    reaches an instance's config and state lookup."""
    base = {k: v for k, v in ctx.environ.items() if k in SCRUB_KEEP}
    base["HOME"] = str(ctx.home)
    if base.get("XDG_RUNTIME_DIR") == str(dev_live.dev_paths(ctx.home)["runfile"]):
        base["XDG_RUNTIME_DIR"] = f"/run/user/{os.getuid()}"
    return base


def instance_binary(ctx: Ctx, name: str) -> Path:
    return dev_live.dev_paths(ctx.home)["bin"] if name == "dev" else ctx.stable_bin


def expected_routing(ctx: Ctx, name: str) -> dict:
    """Roots an instance's resolver answer must report; the daemon is found and stopped through them."""
    if name == "dev":
        paths = dev_live.dev_paths(ctx.home)
        return {"HOME": str(ctx.home), "XDG_STATE_HOME": str(paths["state"]), "THEGN_STATE_DIR": str(paths["state"]), "THEGN_DIR": str(paths["thegn_dir"]),
                "THEGN_CONFIG_DIR": str(paths["config"]), "THEGN_CHANNEL": "dev"}
    return {"HOME": str(ctx.home), "XDG_STATE_HOME": str(ctx.stable_state), "THEGN_STATE_DIR": str(ctx.stable_state),
            "THEGN_CONFIG_DIR": str(ctx.home / instance_layout_path("stable_config"))}


# Routing variables an instance must not carry beyond its own roots (see expected_routing).
FORBIDDEN_ROUTING = {
    "stable": ("THEGN_CHANNEL", "THEGN_DIR", "THEGN_PROFILE", "THEGN_DEVEL_BIN", "THEGN_NO_MIGRATE", "XDG_CONFIG_HOME"),
    "dev": ("THEGN_PROFILE", "XDG_CONFIG_HOME"),
}
KNOWN_INSTANCES = ("stable", "dev")


def ask_resolver(ctx: Ctx, binary: Path, name: str, base: dict) -> tuple[dict | None, str]:
    """`thegn instance env <name> --json` applied over `base`; (None, reason) when it cannot answer."""
    try:
        result = ctx.run([str(binary), "instance", "env", name, "--json"], text=True, env=base, timeout=20)
        data = json.loads(result.stdout or "")
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        return None, f"{type(error).__name__}: {error}"
    if result.returncode != 0 or not isinstance(data, dict) or not isinstance(data.get("set"), dict):
        return None, f"exit {result.returncode}, no usable `set` map"
    # The resolver redacts secret-looking values; never hand a placeholder to a child.
    values = {k: v for k, v in data["set"].items() if isinstance(v, str) and v != "[REDACTED]"}
    return {**base, **values}, ""


def routing_errors(env: dict, name: str, expected: dict) -> list[str]:
    errors = []
    for key, want in expected.items():
        if key not in env:
            errors.append(f"{key} missing")
        elif str(Path(env[key])) != want:
            errors.append(f"{key}={env[key]!r}, expected {want!r}")
    errors += [f"{key} must not be set for {name}" for key in FORBIDDEN_ROUTING[name] if key in env and key not in expected]
    return errors


def resolve_env(ctx: Ctx, name: str) -> dict:
    """The complete routing environment of one instance, from the resolver on a scrubbed base.

    The target binary answers first; an older target without `instance env` (a rollback) is
    resolved by the other instance's binary. The answer must name the instance's own roots, or
    nothing is stopped or launched: there is no fallback to the caller's environment."""
    base = scrubbed_base(ctx)
    expected = expected_routing(ctx, name)
    other = "dev" if name == "stable" else "stable"
    failures = []
    for binary in (instance_binary(ctx, name), instance_binary(ctx, other)):
        env, why = ask_resolver(ctx, binary, name, base)
        if env is None:
            failures.append(f"{binary}: {why}")
            continue
        errors = routing_errors(env, name, expected)
        if errors:
            raise Refusal(f"`{binary} instance env {name}` reported the wrong routing ({'; '.join(errors)}); nothing was stopped or started")
        env["THEGN_INSTANCE"] = name
        if name == "dev":
            # The resolver names the roots; the explicit logging/profiling settings stay dev_live's.
            env = dev_live.dev_env(env, dev_live.dev_paths(ctx.home), "info", 20, 5)
        return env
    raise Refusal(f"cannot resolve the {name} instance environment ({' | '.join(failures)}); nothing was stopped or started")


def instance(ctx: Ctx, name: str) -> dict:
    """Binary and state dir of one instance. `env` stays None until bind_env() resolves it."""
    if name == "dev":
        paths = dev_live.dev_paths(ctx.home)
        return {"name": name, "binary": paths["bin"], "state": paths["state"], "env": None, "unset_ok": False}
    return {"name": name, "binary": ctx.stable_bin, "state": ctx.stable_state, "env": None, "unset_ok": True}


def bind_env(ctx: Ctx, inst: dict) -> dict:
    """Attach the resolved environment before any session query, stop or relaunch; Refusal when it cannot."""
    inst["env"] = resolve_env(ctx, inst["name"])
    return inst


def instance_procs_of(ctx: Ctx, inst: dict):
    return ctx.procs(inst["state"], inst["binary"], inst["unset_ok"])


def stale_report(ctx: Ctx, inst: dict) -> list:
    """Say which daemon/client pids run the instance's binary; return the processes."""
    procs = instance_procs_of(ctx, inst)
    daemons = [p for p in procs if p.kind == "daemon"]
    clients = [p for p in procs if p.kind == "client"]
    if procs:
        ctx.say(f"{inst['name']} processes: daemon pid(s) {[p.pid for p in daemons] or 'none'}, "
                f"client pid(s) {[p.pid for p in clients] or 'none'}"
                + ("; run a replaced binary" if any(p.replaced for p in procs) else ""))
    return procs


def in_own_pane(ctx: Ctx, inst: dict) -> bool:
    """True when this command runs inside a pane of the instance about to be restarted."""
    if not ctx.environ.get("THEGN_SESSION_ID"):
        return False
    # Only the pane's THEGN_INSTANCE marker counts: the channel and state-root variables are runtime
    # overrides that a pane may carry for another instance. This script exports the marker on
    # every instance it launches and `just live` exports it for dev. A pane without a known
    # marker (launched by an older launcher) has an unknown identity, so it takes the detached
    # helper, which is correct for either instance, instead of stopping its own daemon inline.
    marker = ctx.environ.get("THEGN_INSTANCE")
    if marker in KNOWN_INSTANCES:
        return marker == inst["name"]
    return True


def count_panes(ctx: Ctx, inst: dict) -> int | None:
    """Open panes per `thegn session list --json`; None when the daemon cannot say."""
    try:
        result = ctx.run([str(inst["binary"]), "session", "list", "--json"], text=True, env=inst["env"], timeout=20)
        data = json.loads(result.stdout or "")
    except (OSError, subprocess.SubprocessError, ValueError):
        return None
    if result.returncode != 0:
        return None
    if isinstance(data, dict):
        data = next((v for v in data.values() if isinstance(v, list)), None)
    return len(data) if isinstance(data, list) else None


def manual_commands(ctx: Ctx, inst: dict) -> list[str]:
    # Each command selects the instance explicitly through its own binary: a bare `thegn` or `tg`
    # would use the PATH and environment of whichever pane the operator pastes them into.
    binary = shlex.quote(str(inst["binary"]))
    select = f"{binary} instance exec {inst['name']} --"
    if inst["name"] == "dev":
        return [f"{select} thegn daemon stop", "just live"]
    return [f"{select} thegn daemon stop", f"{select} tg"]


def launch_instance(ctx: Ctx, inst: dict) -> None:
    if not ctx.which("alacritty"):
        ctx.say("no terminal window available (alacritty not found): " + ("run `just live`" if inst["name"] == "dev" else "run tg") + " to start it")
        return
    if inst["name"] == "dev":
        launcher = ctx.root / "scripts" / "devel-launch.sh"
        ctx.spawn([str(launcher), "--standalone"], inst["env"], cwd=str(ctx.root))
        ctx.say("dev instance opened in a new window")
        return
    tg = ctx.home / ".local" / "bin" / "tg"
    if not tg.exists():
        ctx.say("stable launcher ~/.local/bin/tg not found: run tg to start")
        return
    ctx.spawn([str(tg), "--standalone"], inst["env"])
    ctx.say("stable instance opened in a new window")


def do_restart(ctx: Ctx, inst: dict, launch: bool) -> int:
    stopped = ctx.stop(inst["binary"], inst["env"], lambda: instance_procs_of(ctx, inst), say=ctx.say)
    if not stopped:
        ctx.warn(f"the {inst['name']} instance did not stop; nothing was relaunched")
        return 1
    ctx.say(f"{inst['name']} daemon stopped")
    if launch:
        launch_instance(ctx, inst)
    else:
        ctx.say("--no-launch: not starting it again")
    return 0


def restart_after_update(ctx: Ctx, name: str, yes: bool, no_launch: bool) -> int:
    """Restart `name` so its daemon runs the installed binary. 0 also when nothing needed restarting."""
    inst = instance(ctx, name)
    procs = stale_report(ctx, inst)
    if not any(p.replaced for p in procs):
        return 0
    for p in procs:
        if p.replaced:
            ctx.say(f"{name} {p.kind} pid {p.pid} runs a replaced binary")
    try:
        bind_env(ctx, inst)
    except Refusal as error:
        ctx.warn(f"the {name} daemon was NOT restarted and still runs the old binary: {error}")
        ctx.warn("restart it by hand, selecting the instance explicitly:")
        for line in manual_commands(ctx, inst):
            ctx.warn(f"  {line}")
        return 1
    panes = count_panes(ctx, inst)
    what = f"{panes} open panes" if panes is not None else f"all open {name} panes"
    question = f"Restart the {name} daemon now? This closes {what} (shells, agent workers). [Y/n] "
    if not yes:
        if not ctx.isatty():
            ctx.warn(f"non-interactive: the {name} daemon was NOT restarted and still runs the old binary. Restart it with --yes, or run:")
            for line in manual_commands(ctx, inst):
                ctx.warn(f"  {line}")
            return 1
        if ctx.ask(question).strip().lower() not in ("", "y", "yes"):
            ctx.say("not restarting; the new schema cannot migrate until the old daemon stops. Commands: "
                    + "; ".join(manual_commands(ctx, inst)))
            return 0
    if in_own_pane(ctx, inst):
        log = inst["state"] / LOG_NAME
        argv = [sys.executable, "-B", str(Path(__file__).resolve()), "_restart", name] + (["--no-launch"] if no_launch else [])
        ctx.say(f"this shell is a pane of the {name} instance and will end with the daemon; the stop and relaunch run from a detached helper, log: {log}")
        ctx.spawn(argv, scrubbed_base(ctx), log=log)
        return 0
    return do_restart(ctx, inst, not no_launch)


# ---------------------------------------------------------------- stable
def _atomic_copy(source: Path, destination: Path) -> None:
    temporary = destination.with_name(f".{destination.name}.new.{os.getpid()}")
    try:
        shutil.copyfile(source, temporary)
        temporary.chmod(0o755)
        with temporary.open("rb") as handle:
            os.fsync(handle.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary.exists():
            temporary.unlink()


def _keep_previous(current: Path, prev: Path) -> None:
    """Hardlink (same dir, atomic, no 139 MB copy) the current binary to thegn.prev."""
    temporary = prev.with_name(f".{prev.name}.keep.{os.getpid()}")
    try:
        try:
            os.link(current, temporary)
        except OSError:
            shutil.copyfile(current, temporary)
            temporary.chmod(0o755)
        os.replace(temporary, prev)
    finally:
        if temporary.exists():
            temporary.unlink()


def cmd_stable(ctx: Ctx, version: str | None, dry_run: bool, force: bool, no_attest: bool, rollback: bool,
               yes: bool = False, no_launch: bool = False, from_file: Path | None = None) -> int:
    current = ctx.stable_bin
    prev = current.with_name("thegn.prev")
    current_version = binary_version(ctx, current)
    ctx.say(f"stable binary: {current} ({'thegn ' + current_version if current_version else 'not installed'})")

    if rollback:
        previous_version = binary_version(ctx, prev)
        if previous_version is None:
            raise Refusal(f"nothing to roll back to: {prev} is missing or does not run")
        ctx.say(f"rollback: {current_version or '(none)'} -> {previous_version} (the current binary becomes thegn.prev)")
        if dry_run:
            ctx.say("dry-run: nothing changed")
            return 0
        swap = current.with_name(f".thegn.rollback.{os.getpid()}")
        try:
            if current.exists():
                os.link(current, swap)
            _atomic_copy(prev, current)
            if swap.exists():
                os.replace(swap, prev)
        finally:
            if swap.exists():
                swap.unlink()
        dev_live.mark_root(ctx.stable_state, "stable")
        ctx.say(f"stable is now thegn {previous_version}")
        return restart_after_update(ctx, "stable", yes, no_launch)

    tag = resolve_tag(ctx, version)
    target_version = version_of_tag(tag)
    if current_version:
        order = (parse_version(target_version) > parse_version(current_version)) - (parse_version(target_version) < parse_version(current_version))
        if order < 0 and not force:
            raise Refusal(f"{tag} is older than the installed {current_version}; refusing to downgrade (use --force, or --rollback for the previous binary)")
        if order == 0 and not force:
            ctx.say(f"stable is already at {current_version}; nothing to install (--force reinstalls)")
            if not dry_run:
                dev_live.mark_root(ctx.stable_state, "stable")
            return 0 if dry_run else restart_after_update(ctx, "stable", yes, no_launch)
    archive_name, _ = asset_names(tag)
    source = f"local archive {from_file}" if from_file is not None else f"GitHub ({REPO})"
    plan = [
        f"resolve:  {tag}",
        f"archive:  {archive_name} (+ .sha256) from {source} (verified cache reuse when available)",
        "verify:   sha256" + ("" if no_attest else " + gh attestation"),
        f"install:  {current}  (previous kept as {prev.name})",
        "restart:  afterwards, ask before restarting the stable daemon (--yes skips, --no-launch skips relaunch)",
    ]
    for line in plan:
        ctx.say(("plan  " if dry_run else "step  ") + line)
    if dry_run:
        ctx.say("dry-run: nothing downloaded or changed")
        return 0
    with tempfile.TemporaryDirectory(prefix="thegn-update-") as scratch:
        binary = fetch_release_binary(ctx, tag, Path(scratch), no_attest, from_file)
        current.parent.mkdir(parents=True, exist_ok=True)
        if current.exists():
            _keep_previous(current, prev)
        _atomic_copy(binary, current)
    dev_live.mark_root(ctx.stable_state, "stable")
    ctx.say(f"stable is now thegn {target_version} at {current}")
    return restart_after_update(ctx, "stable", yes, no_launch)


# ---------------------------------------------------------------- dev
def dev_live_argv(ctx: Ctx, prebuilt: Path | None, passthrough: list[str]) -> list[str]:
    argv = [sys.executable, "-B", str(ctx.root / "scripts" / "dev_live.py"), "--install-only"]
    if prebuilt is not None:
        argv += ["--prebuilt", str(prebuilt)]
    return argv + passthrough


def split_dev_args(args: list[str]):
    """Return (target, dry_run, no_attest, passthrough); flag values never become the target."""
    target, dry_run, no_attest, passthrough = None, False, False, []
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "--dry-run":
            dry_run = True
        elif arg == "--no-attest":
            no_attest = True
        elif arg in DEV_LIVE_VALUE_FLAGS and index + 1 < len(args):
            passthrough += [arg, args[index + 1]]
            index += 1
        elif arg.startswith("-"):
            passthrough.append(arg)
        elif target is None:
            target = arg
        else:
            passthrough.append(arg)
        index += 1
    return target or "release", dry_run, no_attest, passthrough


def git_out(ctx: Ctx, *args: str) -> str:
    result = ctx.run(["git", "-C", str(ctx.root), *args], text=True)
    if result.returncode != 0:
        raise Refusal(f"git {' '.join(args)} failed: {(result.stdout or '').strip()}")
    return (result.stdout or "").strip()


def mac_build(ctx: Ctx, branch: str, out: Path) -> str | None:
    """Run the remote builder; return None on success or the failure reason."""
    builder = ctx.remote_build
    if not (builder.is_file() and os.access(builder, os.X_OK)):
        return f"remote builder not found at {builder} (set THEGN_REMOTE_BUILD)"
    ctx.say(f"building {branch} on the remote Mac builder: {builder}")
    try:
        result = ctx.run_inherit([str(builder), branch, str(out)])
    except OSError as error:
        return f"could not start the remote builder: {error}"
    if result.returncode != 0:
        return f"remote builder exited {result.returncode}"
    if not out.is_file():
        return "remote builder reported success but produced no binary"
    return None


def confirm_local_build(ctx: Ctx, reason: str) -> bool:
    prompt = f"Mac build failed ({reason}). Build locally instead? This compiles on this machine. [y/N] "
    if not ctx.isatty():
        ctx.warn(prompt.strip())
        ctx.warn("non-interactive: refusing to compile locally. Fix the Mac builder, or rerun interactively.")
        return False
    return ctx.ask(prompt).strip().lower() in ("y", "yes")


def cmd_dev(ctx: Ctx, args: list[str]) -> int:
    args = list(args)
    from_file = None
    if "--from-file" in args:
        index = args.index("--from-file")
        if args.count("--from-file") > 1 or index + 1 >= len(args) or args[index + 1].startswith("-"):
            raise Refusal("--from-file requires a release archive path before other flags")
        from_file = Path(args[index + 1])
        del args[index:index + 2]
    if any(arg.startswith("--from-file=") for arg in args):
        raise Refusal("use --from-file PATH with a release target")
    yes, no_launch, force = False, False, False
    for flag in ("--yes", "-y", "--no-launch", "--restart-daemon", "--force"):
        while flag in args:
            args.remove(flag)
            yes |= flag in ("--yes", "-y", "--restart-daemon")
            no_launch |= flag == "--no-launch"
            force |= flag == "--force"
    if "--here" in args:
        args.remove("--here")
        ctx.warn("--here is ignored: just update dev relaunches the dev instance in its own window")
    target, dry_run, no_attest, passthrough = split_dev_args(args)
    if from_file is not None and not (target == "release" or target.startswith("release=")):
        raise Refusal("--from-file is only valid with a dev release target")
    code = _install_dev(ctx, target, dry_run, no_attest, passthrough, force, from_file)
    if code != 0 or dry_run:
        return code
    return restart_after_update(ctx, "dev", yes, no_launch)


def _install_dev(ctx: Ctx, target: str, dry_run: bool, no_attest: bool, passthrough: list[str],
                 force: bool = False, from_file: Path | None = None) -> int:
    if target == "release" or target.startswith("release="):
        want = target.partition("=")[2] or None
        tag = resolve_tag(ctx, want)
        installed = binary_version(ctx, ctx.dev_bin)
        target_version = version_of_tag(tag)
        if installed is not None:
            target_key, installed_key = parse_version(target_version), parse_version(installed)
            order = (target_key > installed_key) - (target_key < installed_key)
            if order < 0 and not force:
                raise Refusal(
                    f"{tag} is older than the installed dev version {installed}; refusing to "
                    "downgrade (use --force to reinstall an older release)"
                )
            if order == 0 and not force:
                ctx.say(f"dev is already at {installed}; nothing to install (--force reinstalls)")
                if not dry_run:
                    dev_live.mark_root(ctx.dev_state, "dev")
                    dev_live.install_launchers(ctx.home, dev_live.dev_paths(ctx.home))
                return 0
        source = (
            f"local archive {from_file}"
            if from_file is not None
            else "GitHub (verified cache reuse when available)"
        )
        ctx.say(f"dev <- release {tag} from {source}: verify, then scripts/dev_live.py --prebuilt")
        if dry_run:
            marker = "<local-archive>" if from_file is not None else "<verified-binary>"
            ctx.say("dry-run: " + " ".join(dev_live_argv(ctx, Path(marker), passthrough)))
            return 0
        with tempfile.TemporaryDirectory(prefix="thegn-update-") as scratch:
            binary = fetch_release_binary(ctx, tag, Path(scratch), no_attest, from_file)
            return ctx.run_inherit(dev_live_argv(ctx, binary, passthrough), cwd=str(ctx.root)).returncode

    current_branch = git_out(ctx, "rev-parse", "--abbrev-ref", "HEAD")
    if target == "checkout":
        if current_branch == "HEAD":
            raise Refusal("detached HEAD: check out a branch (or pass the branch name) first")
        if git_out(ctx, "status", "--porcelain", "--untracked-files=normal"):
            raise Refusal("the worktree has uncommitted changes; commit first so the build is of a real revision")
        branch = current_branch
    else:
        branch = "main" if target == "main" else target
    ctx.say(f"dev <- source build of branch {branch}: remote Mac builder first")
    if dry_run:
        ctx.say(f"dry-run: {ctx.remote_build} {branch} <tmp>/thegn, then "
                + " ".join(dev_live_argv(ctx, Path("<tmp>/thegn"), passthrough))
                + " (local `dev_live.py` build only after an explicit yes)")
        return 0
    with tempfile.TemporaryDirectory(prefix="thegn-update-") as scratch:
        out = Path(scratch) / "thegn"
        reason = mac_build(ctx, branch, out)
        if reason is None:
            version = binary_version(ctx, out)
            ctx.say(f"built binary reports thegn {version or '(unknown)'}")
            return ctx.run_inherit(dev_live_argv(ctx, out, passthrough), cwd=str(ctx.root)).returncode
        if not confirm_local_build(ctx, reason):
            return 1
    if branch != current_branch:
        raise Refusal(f"a local build compiles THIS checkout (branch {current_branch}), not {branch}; check out {branch} first")
    ctx.say("building locally via scripts/dev_live.py (release build, private target/live-cache)")
    return ctx.run_inherit(dev_live_argv(ctx, None, passthrough), cwd=str(ctx.root)).returncode


# ---------------------------------------------------------------- status
def cmd_status(ctx: Ctx) -> int:
    try:
        latest = resolve_tag(ctx, "latest")
    except Refusal as error:
        ctx.warn(f"latest release: unknown ({error})")
        latest = None
    latest_version = version_of_tag(latest) if latest else None
    ctx.say(f"latest release: {latest or 'unknown'}")
    rows = [("stable", ctx.stable_bin, None), ("dev", ctx.dev_bin, ctx.dev_record)]
    for name, binary, record in rows:
        version = binary_version(ctx, binary)
        if version is None:
            ctx.say(f"{name:7} not installed ({binary})")
            continue
        note = ""
        if latest_version:
            behind = parse_version(version) < parse_version(latest_version)
            note = "  BEHIND latest" if behind else "  up to date"
        extra = ""
        if record is not None and record.is_file() and record.stat().st_size < 65536:
            try:
                info = json.loads(record.read_text())
                extra = f"  (revision {str(info.get('revision') or '?')[:12]}, " \
                        f"{'prebuilt' if info.get('prebuilt') else 'local build'}, built {info.get('built_at', '?')})"
            except ValueError:
                pass
        ctx.say(f"{name:7} thegn {version}{note}{extra}")
        for p in instance_procs_of(ctx, instance(ctx, name)):
            if p.replaced:
                ctx.say(f"{name} {p.kind} pid {p.pid} runs a replaced binary; run just update {name} to restart it")
    ctx.say("update with: just update stable | just update dev [release|main|checkout|<branch>]")
    return 0


# ---------------------------------------------------------------- entry
def main(argv: list[str] | None = None, ctx: Ctx | None = None) -> int:
    ctx = ctx or Ctx()
    args = [a for a in (sys.argv[1:] if argv is None else list(argv)) if a != ""]  # just passes "" for an unset target
    if not args or args == ["status"]:
        return cmd_status(ctx)
    command, rest = args[0], args[1:]
    if command == "_restart":  # detached helper spawned by restart_after_update from inside a pane
        if rest[0] not in KNOWN_INSTANCES:
            raise Refusal(f"unknown instance {rest[0]!r}")
        inst = bind_env(ctx, instance(ctx, rest[0]))
        ctx.say(f"restart helper for the {rest[0]} instance")
        return do_restart(ctx, inst, "--no-launch" not in rest)
    if command == "stable":
        parser = argparse.ArgumentParser(prog="just update stable", description="Install a verified release as the stable binary.")
        parser.add_argument("version", nargs="?", default="latest", help="tag/version or 'latest' (default)")
        parser.add_argument("--dry-run", action="store_true")
        parser.add_argument("--force", action="store_true", help="allow downgrade / reinstall of the same version")
        parser.add_argument("--no-attest", action="store_true", help="skip gh attestation verification")
        parser.add_argument("--rollback", action="store_true", help="swap thegn.prev back in")
        parser.add_argument("--yes", "-y", action="store_true", help="restart the stable daemon without asking")
        parser.add_argument("--no-launch", action="store_true", help="do not open thegn again after the restart")
        parser.add_argument(
            "--from-file", type=Path,
            help="use a local release archive and matching .sha256 sidecar",
        )
        options = parser.parse_args(rest)
        if options.rollback and options.from_file is not None:
            raise Refusal("--from-file cannot be combined with --rollback")
        return cmd_stable(ctx, options.version, options.dry_run, options.force, options.no_attest, options.rollback,
                          options.yes, options.no_launch, options.from_file)
    if command == "dev":
        return cmd_dev(ctx, rest)
    raise Refusal(f"unknown target {command!r}: use `just update` (status), `just update stable` or `just update dev`")


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except (Refusal, OSError, subprocess.SubprocessError) as error:
        print(f"just update refused/failed: {error}", file=sys.stderr)
        sys.exit(1)
