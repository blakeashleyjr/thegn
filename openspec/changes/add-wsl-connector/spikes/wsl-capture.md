# WSL device capture decision record

Status: **blocked on Windows device evidence**. This record contains no measured WSL behavior. The capture script
has not run: this worktree is on a Linux host, the configured thegn runner is unavailable, and no Windows device
session was provided. The owner of the Windows device (E6) must run `test/windows-device/wsl-capture.ps1` in
Windows Terminal and attach reviewed evidence here. Do not treat the conservative choices below as observations.

## Device identity

- Windows build and UBR: **blocked**; owner: Windows device owner (E6).
- `wsl --version`: **blocked**; owner: Windows device owner (E6).
- Distro and `uname -r`: **blocked**; owner: Windows device owner (E6).
- Capture date and Windows Terminal/ConPTY host: **blocked**; owner: Windows device owner (E6).

## Checks

| Check | Result | Owner / follow-up |
| --- | --- | --- |
| C1 list and status bytes, encoding, BOM, columns, default marker, localization, not-installed text, WSL1 distro | **blocked:** no Windows WSL session. No raw bytes are committed. | Windows device owner (E6): run the default and `WSL_UTF8=1` captures; repeat with WSL1 if available, otherwise record unavailable. |
| C2 `Lxss` registry layout and values | **blocked:** no Windows registry. The raw export has not been captured or reviewed. | Windows device owner (E6): export, inspect, redact user paths and GUIDs, and record redactions before sharing. |
| C3 `--cd`, `-e`, `-u`, PTY size/resize, SIGWINCH and Ctrl+C relay | **blocked:** no ConPTY session. | Windows device owner (E6): perform the interactive checks and record whether `wsl.exe` survives one Ctrl+C. |
| C4 vim, claude and codex TUI rendering/input | **blocked:** no Windows WSL session. | Windows device owner (E6): test installed TUIs and record each result. |
| C5 kernel, Landlock ABI, user namespace, `bwrap` and AppArmor | **blocked:** no WSL distro available here. | Windows device owner (E6): run the capture probes and record exact results. |
| C6 held-process and idle-stop behavior | **blocked:** no WSL distro available here. | Windows device owner (E6), with WS09-P0-03 in the same session: record held and control state transitions and elapsed time. |
| C7 inherited fd/handle 3 | **blocked:** no Windows parent process or WSL distro. | Windows device owner (E6): run the parent-process check and inspect `/proc/self/fd`. |
| C8 `WSLENV` with interop and Windows path append disabled | **blocked:** no WSL distro available here. | Windows device owner (E6): back up and restore `/etc/wsl.conf`, terminate the distro, then record whether the value arrives without argv exposure. |
| C9 policy-disabled detection | **deferred:** this host is not a policy-managed Windows VM. | Windows device owner (E6): inspect policy and `wsl --status`; otherwise retain “deferred to device check W11.” |
| C10 export-to-stdout/import-from-stdin streaming | **blocked:** no disposable Windows WSL distro. | Windows device owner (E6): use a credential-free disposable distro; record hashes, sizes and elapsed time. |
| C11 `wsl.exe -e` argument length | **blocked:** no Windows WSL session. | Windows device owner (E6): try generated 4, 8, 16 and 32 KiB arguments and record the largest accepted size. |

## Decisions pending evidence

- **C1/C2 fixtures and parser:** pending. No `.bin` or registry fixture is checked in because no authentic capture
  exists to review or redact. The fixture set must include default and `WSL_UTF8=1` list output, both without and
  with a WSL1 distro when that distro can be created, plus a reviewed `lxss-dump.reg`.
- **C3/C4 dependent work:** pending. The capture cannot establish whether ConPTY resize and Ctrl+C relay work, so
  this record does not unblock WS06-P2-01, P2-02 or P2-05a.
- **C6 keepalive:** emit `keepalive.hold` as the conservative provisional choice until the held-process test
  determines whether it is needed. This is not evidence that the hold works.
- **C7 intent transport:** keep `--intent-b64` as the planned argv element; fd 3 survival is unverified.
- **C8 environment transport:** refuse secret-bearing passthrough environment for WSL panes until verified. Use
  distro-local credentials; allowlist transport remains undecided.
- **C10 provisioning transport:** use a temporary tarball until export/import streaming is verified.
- **C11 intent size:** keep the 16 KiB default until a Windows capture supports a different bound.
- **C5 composition/docs:** no Landlock, namespace or AppArmor claim is established. Do not treat expected kernel
  properties as verified evidence.
- **THE-791 gate 4:** WSL remains refused for secure policies until WS06-P2-10 seal evidence; this spike does not
  change that refusal.

## Fixture handling

The script writes raw captures under its output directory. `lxss-dump.reg` can contain personal paths and GUIDs;
inspect and redact it before copying it into `crates/thegn-core/tests/fixtures/wsl/`. Preserve raw command bytes
for list fixtures and do not pass them through a PowerShell text pipeline. No capture artifacts are included in
this change because this worktree has no Windows device evidence.
