//! The interactive-pane login-shell snippet — split out of the pinned `agent.rs`
//! (god-file ratchet). Builds the POSIX `sh` program a container/native pane runs
//! to land the user in their real login shell *with the project toolchain loaded*.

/// The `in_oci` program string for `crate::agent::shell_inner`: a POSIX `sh`
/// snippet that (1) primes PATH with the nix profile dirs, (2) loads the project
/// toolchain (direnv `.envrc`, else a pure `devenv.nix`, else the flake
/// devShell), and — crucially — (3) selects and execs the login shell
/// (host-preferred → zsh → bash → sh) **from INSIDE that loaded toolchain**.
///
/// Selecting inside the toolchain is what recreates the host's login shell on a
/// remote/minimal image: the reproduced `zsh` typically lives in the flake
/// devShell (see `flake.nix`), NOT on the bare base `PATH`. Probing before the
/// devShell loaded picked `bash` and then entered the devShell as bash — the
/// host `$SHELL=zsh` preference was silently dropped. So the same first-match
/// selector runs as the `--command` of each toolchain entry, after its env is
/// applied. The host's absolute `$SHELL` path is meaningless in a container, so
/// only its basename seeds the preference; the runtime probe + `/bin/sh`
/// last-resort keep it safe when the image lacks that shell.
pub(crate) fn oci_login_snippet() -> String {
    // Preference order: honour the host shell name if it's a known shell, then try
    // zsh/bash/fish/sh. The outer `/bin/sh -lc` already gives a POSIX context.
    let host_shell = std::env::var("SHELL").unwrap_or_default();
    oci_login_snippet_for(&host_shell)
}

fn oci_login_snippet_for(host_shell: &str) -> String {
    let preferred = std::path::Path::new(host_shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut chain: Vec<&str> = Vec::new();
    if matches!(preferred, "zsh" | "bash" | "fish" | "dash" | "ksh" | "mksh") {
        chain.push(preferred);
    }
    for s in &["zsh", "bash", "sh"] {
        if !chain.contains(s) {
            chain.push(s);
        }
    }
    // Put the nix profile dirs on PATH FIRST so a `nix profile install`ed shell
    // (zsh from nixpkgs) is found by `command -v` — covers single-user
    // (`~/.nix-profile`), daemon/system (Determinate `--init none`,
    // `/nix/var/nix/profiles/default`), the Determinate per-user profile
    // (`~/.local/state/nix/profile/bin`), and `~/.local/bin`. Without these the
    // checks miss the installed zsh/starship and drop to `/bin/sh`.
    let path_export = "export PATH=\"$HOME/.nix-profile/bin:/nix/var/nix/profiles/default/bin:\
         $HOME/.local/state/nix/profile/bin:$HOME/.local/bin:$PATH\"; ";
    // The first-match selector (host-preferred → zsh → bash → sh, else
    // `/bin/sh`), ending in `exec "$tgsh" -l`. It is run as the `--command` of
    // each toolchain entry below so the probe sees the entry's applied env — the
    // reproduced zsh lives in the flake devShell, not the bare base PATH, so
    // selecting before the devShell loaded picked bash and entered the devShell
    // as bash. Handing the whole entry to a tool (`direnv exec` / `devenv shell`
    // / `nix develop --command`) also keeps this POSIX-`sh` wrapper — dash on
    // Debian sprites — free of `eval "$(direnv export bash)"`, which detonated
    // the moment a provisioned sprite's flake devShell evaluated (bash-only
    // quoting in nix stdenv vars ⇒ `export: …: bad variable name` ⇒ exit 2 ⇒
    // pane crash-loop).
    let probe: String = chain
        .iter()
        .map(|s| format!("[ -z \"$tgsh\" ] && command -v {s} >/dev/null 2>&1 && tgsh={s}; "))
        .collect();
    let sel = format!(
        "tgsh=\"\"; {probe}: \"${{tgsh:=/bin/sh}}\"; \
         if [ -n \"$1\" ]; then : > \"$1/ran\" 2>/dev/null || :; fi; exec \"$tgsh\" -l"
    );
    // Toolchain entries, most-specific first; each runs the selector `$sel` WITH
    // the project env loaded, so the login shell is chosen from inside it, and
    // The positional marker closes the pane after any selected-shell exit. A toolchain
    // load failure leaves it absent and falls through to the next entry:
    //  - `.envrc` ⇒ `direnv exec . sh -c "$sel"` (covers `use flake`, `use
    //    devenv`, …): direnv applies the env itself — flavor-proof, no eval.
    //    Build progress (stderr) still shows in the pane.
    //  - else `devenv.nix` with the `devenv` CLI ⇒ `devenv shell -- sh -c "$sel"`.
    //  - else a flake ⇒ `nix develop .#$THEGN_DEVSHELL --command sh -c "$sel"`
    //    (`sandbox` in-sandbox, else `default`), guarded on `IN_NIX_SHELL` so an
    //    already-active devShell isn't re-entered.
    // `$sel` carries a `"` (`exec "$tgsh" -l`), so it is single-quoted for the
    // `-c` argument; the selector itself uses no single quotes. The selector's
    // `sh` is deliberately NOT a login shell: a login `sh` re-sources
    // `/etc/profile` + `~/.profile`, and Debian's `/etc/profile` assigns PATH
    // outright — wiping the nix profile dirs exported above and the toolchain
    // entry's applied env before `command -v` probes them. The outer
    // `/bin/sh -lc` already ran the profile once, and the selected shell is
    // itself exec'd with `-l`.
    let devshell = "tg_marker=$(mktemp -d \"${TMPDIR:-/tmp}/thegn-shell.XXXXXX\" 2>/dev/null) || tg_marker=; \
         if [ -n \"$tg_marker\" ] && command -v direnv >/dev/null 2>&1 && [ -e .envrc ]; then \
             direnv exec . sh -c \"$sel\" thegn-shell \"$tg_marker\"; \
             if [ -e \"$tg_marker/ran\" ]; then rm -rf \"$tg_marker\"; exit; fi; \
         fi; \
         if [ -n \"$tg_marker\" ] && [ -e devenv.nix ] && command -v devenv >/dev/null 2>&1; then \
             devenv shell -- sh -c \"$sel\" thegn-shell \"$tg_marker\"; \
             if [ -e \"$tg_marker/ran\" ]; then rm -rf \"$tg_marker\"; exit; fi; \
         fi; \
         if [ -n \"$tg_marker\" ] && [ -z \"$IN_NIX_SHELL\" ] && [ -e flake.nix ] && command -v nix >/dev/null 2>&1; then \
             nix develop \".#${THEGN_DEVSHELL:-default}\" --command sh -c \"$sel\" thegn-shell \"$tg_marker\"; \
             if [ -e \"$tg_marker/ran\" ]; then rm -rf \"$tg_marker\"; exit; fi; \
         fi; ";
    format!(
        "# thegn-oci-login-snippet\n{path_export}sel='{sel}'; {devshell}sh -c \"$sel\" thegn-shell \"$tg_marker\"; status=$?; [ -z \"$tg_marker\" ] || rm -rf \"$tg_marker\"; exit \"$status\""
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn write_tool(dir: &std::path::Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, body).expect("write shell stub");
        let mut permissions = std::fs::metadata(&path)
            .expect("stat shell stub")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).expect("make shell stub executable");
    }

    #[test]
    fn oci_snippet_falls_through_only_before_the_selected_shell_runs() {
        let s = oci_login_snippet();
        // The selector is defined ONCE into `$sel` and re-runs the first-match
        // probe (host-preferred → zsh → bash → sh, else /bin/sh) then execs the
        // login shell — so selection can happen INSIDE each toolchain entry.
        assert!(
            s.contains("sel='tgsh=\"\";")
                && s.contains("[ -z \"$tgsh\" ] && command -v zsh")
                && s.contains("${tgsh:=/bin/sh}"),
            "selector defines the first-match probe into $sel: {s}"
        );
        assert!(s.contains("command -v bash"), "bash in the chain: {s}");
        // The selector — not the toolchain wrapper — is what execs the shell.
        assert!(
            s.contains("exec \"$tgsh\" -l'"),
            "the $sel selector execs the probed shell: {s}"
        );
        // Ends by running the selector in the base env when no toolchain loaded.
        assert!(
            s.ends_with("sh -c \"$sel\" thegn-shell \"$tg_marker\"; status=$?; [ -z \"$tg_marker\" ] || rm -rf \"$tg_marker\"; exit \"$status\""),
            "base-env fallback runs the selector: {s}"
        );
        // Each toolchain entry runs the SELECTOR as its `--command`, so the shell
        // is chosen from inside the applied env (where the flake devShell's zsh
        // lives). direnv still applies the env ITSELF (`direnv exec`) — never an
        // `eval "$(direnv export bash)"` in this POSIX wrapper: dash (Debian
        // sprites' /bin/sh) chokes on bash-flavored export dumps the moment the
        // flake devShell evaluates (`export: …: bad variable name` → exit 2 →
        // pane crash-loop).
        assert!(
            s.contains("[ -e .envrc ]")
                && s.contains("direnv exec . sh -c \"$sel\" thegn-shell \"$tg_marker\";")
                && s.contains("if [ -e \"$tg_marker/ran\" ]; then rm -rf \"$tg_marker\"; exit; fi"),
            "direnv entry runs the selector: {s}"
        );
        assert!(
            !s.contains("direnv allow"),
            "generated shells never approve direnv: {s}"
        );
        assert!(
            !s.contains("eval \"$("),
            "no shell-flavored eval in the wrapper: {s}"
        );
        // Pure-devenv fallback, guarded so any failure falls through.
        assert!(
            s.contains("[ -n \"$tg_marker\" ] && [ -e devenv.nix ] && command -v devenv")
                && s.contains("devenv shell -- sh -c \"$sel\" thegn-shell \"$tg_marker\";")
                && s.contains("sh -c \"$sel\" thegn-shell \"$tg_marker\""),
            "devenv fallback runs the selector: {s}"
        );
        // Direct flake-devShell fallback when there's no .envrc: `nix develop
        // --command`, guarded on IN_NIX_SHELL so it no-ops when already active.
        assert!(
            s.contains("[ -n \"$tg_marker\" ] && [ -z \"$IN_NIX_SHELL\" ]")
                && s.contains(
                    "nix develop \".#${THEGN_DEVSHELL:-default}\" --command sh -c \"$sel\" thegn-shell \"$tg_marker\";"
                ),
            "flake nix-develop fallback runs the selector: {s}"
        );
        assert!(s.contains(
            "if [ -n \"$1\" ]; then : > \"$1/ran\" 2>/dev/null || :; fi; exec \"$tgsh\" -l"
        ));
        assert!(
            !s.contains("&& exit"),
            "shell exit status must not control fallback: {s}"
        );
        // Entry order: direnv → devenv → flake → bare selector.
        let pos = |needle: &str| s.find(needle).unwrap();
        assert!(pos(".envrc") < pos("devenv.nix"));
        assert!(pos("devenv.nix") < pos("flake.nix"));
        assert!(pos("flake.nix") < pos("sh -c \"$sel\" thegn-shell \"$tg_marker\"; status=$?"));
        // The selector never runs as a login `sh` (it would re-source the profile).
        assert!(
            !s.contains("sh -lc"),
            "selector must not be a login sh: {s}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs the generated shell script"
    )]
    fn generated_script_launches_once_after_toolchain_entry_and_failure() {
        let root = tempfile::tempdir().expect("temporary shell fixture");
        let bin = root.path().join(".nix-profile/bin");
        std::fs::create_dir_all(&bin).expect("create fixture bin");
        let launched = root.path().join("launches");
        std::fs::write(root.path().join(".envrc"), "").expect("create envrc");
        write_tool(
            &bin,
            "fish",
            "#!/bin/sh\nprintf x >> \"$THEGN_TEST_LAUNCH_COUNT\"\nexit 23\n",
        );
        write_tool(
            &bin,
            "direnv",
            "#!/bin/sh\nunset THEGN_SHELL_MARKER\nshift 2\nexec \"$@\"\n",
        );
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(oci_login_snippet_for("fish"))
            .current_dir(root.path())
            .env("HOME", root.path())
            .env("PATH", format!("{}:/bin", bin.display()))
            .env("SHELL", "/bin/sh")
            .env("THEGN_TEST_LAUNCH_COUNT", &launched)
            .status()
            .expect("run generated shell script");
        assert!(status.success());
        assert_eq!(
            std::fs::read(&launched).expect("read launch count").len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs the generated shell script"
    )]
    fn generated_script_falls_back_when_loader_fails() {
        let root = tempfile::tempdir().expect("temporary shell fixture");
        let bin = root.path().join(".nix-profile/bin");
        std::fs::create_dir_all(&bin).expect("create fixture bin");
        let launched = root.path().join("launches");
        std::fs::write(root.path().join(".envrc"), "").expect("create envrc");
        write_tool(
            &bin,
            "fish",
            "#!/bin/sh\nprintf x >> \"$THEGN_TEST_LAUNCH_COUNT\"\nexit 23\n",
        );
        write_tool(&bin, "direnv", "#!/bin/sh\nexit 19\n");
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(oci_login_snippet_for("fish"))
            .current_dir(root.path())
            .env("HOME", root.path())
            .env("PATH", format!("{}:/bin", bin.display()))
            .env("SHELL", "/bin/sh")
            .env("THEGN_TEST_LAUNCH_COUNT", &launched)
            .status()
            .expect("run generated shell script");
        assert!(!status.success());
        assert_eq!(
            std::fs::read(&launched).expect("read launch count").len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs the generated shell script"
    )]
    fn generated_script_launches_bare_shell_when_marker_creation_fails() {
        let root = tempfile::tempdir().expect("temporary shell fixture");
        let bin = root.path().join(".nix-profile/bin");
        std::fs::create_dir_all(&bin).expect("create fixture bin");
        let launched = root.path().join("launches");
        std::fs::write(root.path().join(".envrc"), "").expect("create envrc");
        write_tool(
            &bin,
            "fish",
            "#!/bin/sh\nprintf x >> \"$THEGN_TEST_LAUNCH_COUNT\"\nexit 23\n",
        );
        write_tool(&bin, "mktemp", "#!/bin/sh\nexit 1\n");
        write_tool(&bin, "direnv", "#!/bin/sh\nexit 19\n");
        let status = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(oci_login_snippet_for("fish"))
            .current_dir(root.path())
            .env("HOME", root.path())
            .env("PATH", format!("{}:/bin", bin.display()))
            .env("SHELL", "/bin/sh")
            .env("THEGN_TEST_LAUNCH_COUNT", &launched)
            .status()
            .expect("run generated shell script");
        assert!(!status.success());
        assert_eq!(
            std::fs::read(&launched).expect("read launch count").len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs the generated shell script"
    )]
    fn oci_login_snippet_falls_back_after_one_failed_devenv_activation() {
        use std::os::unix::fs::PermissionsExt;

        fn executable(path: &std::path::Path, body: &str) {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let root = tempfile::tempdir().unwrap();
        let tools = root.path().join("tools with spaces");
        std::fs::create_dir(&tools).unwrap();
        let count = root.path().join("activation-count");
        let reached = root.path().join("login-shell-reached");
        executable(
            &tools.join("devenv"),
            &format!(
                "#!/bin/sh\necho activation >> '{}'\nif [ \"$ACTIVATION_FAIL\" = 1 ]; then exit 1; fi\nshift 2\nTHEGN_ACTIVATED=1 exec \"$@\"\n",
                count.display()
            ),
        );
        executable(
            &tools.join("bash"),
            &format!(
                "#!/bin/sh\necho \"$THEGN_ACTIVATED\" >> '{}'\nexit 0\n",
                reached.display()
            ),
        );
        // `-lc CMD NAME MARKER`: keep the positional marker so the snippet sees
        // that the selected shell ran.
        executable(
            &tools.join("sh"),
            "#!/bin/sh\nif [ \"$1\" = -lc ]; then shift; c=$1; shift; exec /bin/sh -c \"$c\" \"$@\"; fi\nexec /bin/sh \"$@\"\n",
        );
        // The snippet's run marker needs the real `mktemp` and `rm`.
        for name in ["mktemp", "rm"] {
            let source = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join(name))
                .find(|path| path.is_file())
                .expect("required system command");
            std::os::unix::fs::symlink(source, tools.join(name)).unwrap();
        }
        std::fs::write(root.path().join("devenv.nix"), "{}").unwrap();

        let snippet = oci_login_snippet();
        assert!(snippet.starts_with("# thegn-oci-login-snippet\n"));
        for fail in [false, true] {
            if count.exists() {
                std::fs::remove_file(&count).unwrap();
            }
            if reached.exists() {
                std::fs::remove_file(&reached).unwrap();
            }
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&snippet)
                .current_dir(root.path())
                .env("HOME", root.path())
                .env("PATH", &tools)
                .env("ACTIVATION_FAIL", if fail { "1" } else { "0" })
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "failed={fail}, stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
            let selected_env = std::fs::read_to_string(&reached).unwrap();
            assert_eq!(selected_env.trim(), if fail { "" } else { "1" });
        }
    }
}
