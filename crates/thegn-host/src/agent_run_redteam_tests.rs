//! Red-team coverage for autonomous credential-free sandbox launches.
//!
//! The queue runner removes credential-shaped environment and the credential
//! directories from a resolved spec before handing it to [`enter_argv`]. Keep
//! this test at the host launch boundary: it checks the final serialized argv,
//! inherited environment, environment pairs, and mount plan together, with
//! sentinel data that cannot be mistaken for an ordinary fixture path.

use super::{credential_free_env, credential_free_spec_at};
use std::path::{Path, PathBuf};
use thegn_core::config::FileAccess;
use thegn_core::sandbox::{Backend, Mount, SandboxLimits, SandboxSpec, enter_argv};
use thegn_core::testenv::{EnvGuard, IsolatedState};

const SENTINEL_VALUES: &[(&str, &str)] = &[
    ("SSH_AUTH_SOCK", "redteam-ssh-auth-sock-7f3a"),
    ("GH_TOKEN", "redteam-gh-token-31c9"),
    ("GITHUB_TOKEN", "redteam-github-token-9b12"),
    ("ANTHROPIC_API_KEY", "redteam-anthropic-key-4d8e"),
    ("GNUPGHOME", "redteam-gnupg-home-2e77"),
    ("GH_CONFIG_DIR", "redteam-gh-config-5a04"),
    ("GIT_SSH_COMMAND", "redteam-git-ssh-command-c6d1"),
    ("GPG_TTY", "redteam-gpg-tty-6a20"),
    ("GPG_AGENT_INFO", "redteam-gpg-agent-8c51"),
];

fn sentinel_home_files(home: &Path) -> Vec<PathBuf> {
    [
        ".ssh/id_ed25519",
        ".gnupg/private-keys-v1.d/key",
        ".config/gh/hosts.yml",
    ]
    .into_iter()
    .map(|relative| home.join(relative))
    .collect()
}

fn redteam_spec(home: &Path, worktree: &Path) -> SandboxSpec {
    let home = home.to_string_lossy().into_owned();
    let credential_mounts = sentinel_home_files(Path::new(&home))
        .into_iter()
        .map(|path| {
            let path = path.to_string_lossy().into_owned();
            Mount {
                host: path.clone(),
                dest: path,
                ro: true,
                cache: false,
            }
        });
    let mut env = SENTINEL_VALUES
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect::<Vec<_>>();
    env.push(("TERM".into(), "xterm-redteam-control".into()));
    env.push(("THEGN_SANDBOX".into(), "1".into()));

    SandboxSpec {
        backend: Backend::Bwrap,
        worktree: worktree.to_path_buf(),
        mounts: credential_mounts.collect(),
        env,
        file_access: FileAccess::Worktree,
        limits: SandboxLimits {
            // Keep the test independent of host cgroup delegation.
            cpu_total: Some("off".into()),
            ..SandboxLimits::default()
        },
        name: "thegn-redteam-agent".into(),
        ..SandboxSpec::default()
    }
}

fn assert_no_sentinel<T>(values: impl IntoIterator<Item = T>, sentinels: &[String], context: &str)
where
    T: AsRef<str>,
{
    for value in values {
        let value = value.as_ref();
        for sentinel in sentinels {
            assert!(
                !value.contains(sentinel),
                "{context} contains sentinel {sentinel}: {value}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn scrape_agent_proc_from(worktree: &Path, pid: u32) -> std::process::Output {
    std::process::Command::new("sh")
        .args([
            "-c",
            &format!("cat /proc/{pid}/cmdline; cat /proc/{pid}/environ"),
        ])
        .current_dir(worktree)
        .output()
        .expect("start sibling procfs scraper")
}

#[test]
fn autonomous_credential_free_launch_has_no_sentinel_value_path_or_mount() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().to_path_buf();
    let worktree = home.join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    for file in sentinel_home_files(&home) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"redteam file sentinel").unwrap();
    }
    let mut vars: Vec<(String, String)> = thegn_core::testenv::state_env_all(&home)
        .into_iter()
        .map(|(key, path)| (key.to_string(), path.to_str().unwrap().to_string()))
        .collect();
    vars.push((
        "THEGN_DIR".into(),
        home.join(".thegn").to_str().unwrap().to_string(),
    ));
    vars.extend(
        SENTINEL_VALUES
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
    );
    let pairs: Vec<(&str, &str)> = vars
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let _env = EnvGuard::set(&pairs);

    let interactive = redteam_spec(&home, &worktree);
    let autonomous = credential_free_spec_at(interactive.clone(), Some(&home));
    let inherited = credential_free_env(std::env::vars());
    let sentinel_strings = SENTINEL_VALUES
        .iter()
        .map(|(_, value)| (*value).to_string())
        .chain(SENTINEL_VALUES.iter().map(|(key, _)| (*key).to_string()))
        .chain(
            sentinel_home_files(&home)
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>();

    assert_no_sentinel(
        inherited
            .iter()
            .flat_map(|(key, value)| [key.as_str(), value.as_str()]),
        &sentinel_strings,
        "autonomous inherited environment",
    );
    let argv = enter_argv(&autonomous, "claude").expect("red-team launch argv");
    let argv = argv.iter().map(String::as_str).collect::<Vec<_>>();
    let env_pairs = autonomous
        .env
        .iter()
        .flat_map(|(key, value)| [key.as_str(), value.as_str()]);
    let mounts = autonomous
        .mounts
        .iter()
        .flat_map(|mount| [mount.host.as_str(), mount.dest.as_str()]);

    // The launch script names the variables it `unset`s (hardening), so argv
    // may carry variable names; it must never carry a value or a path.
    let value_sentinels = SENTINEL_VALUES
        .iter()
        .map(|(_, value)| (*value).to_string())
        .chain(
            sentinel_home_files(&home)
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>();
    assert_no_sentinel(argv, &value_sentinels, "autonomous argv");
    assert_no_sentinel(env_pairs, &sentinel_strings, "autonomous environment");
    assert_no_sentinel(mounts, &sentinel_strings, "autonomous mount plan");
    for m in &autonomous.mounts {
        for f in sentinel_home_files(&home) {
            assert!(
                !f.starts_with(&m.dest),
                "mount {} exposes {}",
                m.dest,
                f.display()
            );
        }
    }
}

#[test]
fn interactive_launch_keeps_credential_sentinels_as_positive_control() {
    let state = IsolatedState::new();
    let home = state.root().to_path_buf();
    let worktree = home.join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    for file in sentinel_home_files(&home) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"redteam file sentinel").unwrap();
    }
    let spec = redteam_spec(&home, &worktree);

    for (key, value) in SENTINEL_VALUES {
        assert!(
            spec.env
                .iter()
                .any(|(candidate, actual)| candidate == key && actual == value),
            "interactive environment lost {key}"
        );
    }
    for path in sentinel_home_files(&home) {
        let path = path.to_string_lossy();
        assert!(
            spec.mounts
                .iter()
                .any(|mount| mount.host.as_str() == path.as_ref() && mount.dest == path.as_ref()),
            "interactive mount plan lost {path}"
        );
    }

    let argv = enter_argv(&spec, "claude").expect("interactive launch argv");
    for path in sentinel_home_files(&home) {
        let path = path.to_string_lossy();
        assert!(
            argv.iter()
                .any(|argument| argument.as_str() == path.as_ref()),
            "interactive argv lost mount {path}: {argv:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sibling_worktree_cannot_scrape_agent_argv_or_environment() {
    // CAP_SYS_PTRACE lets root bypass procfs's dumpability check, so this
    // same-user isolation regression is meaningful only for an ordinary user.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    const PROMPT_SECRET: &str = "redteam-prompt-secret-91af";
    const ENV_SECRET: &str = "redteam-anthropic-secret-d402";
    let agent_worktree = tempfile::tempdir().unwrap();
    let sibling_worktree = tempfile::tempdir().unwrap();
    let pid_file = agent_worktree.path().join("agent.pid");
    let account_home = agent_worktree
        .path()
        .join(".thegn/accounts/claude/build-host-1")
        .to_string_lossy()
        .into_owned();
    let _env = EnvGuard::set(&[
        ("ANTHROPIC_API_KEY", ENV_SECRET),
        ("CLAUDE_CONFIG_DIR", &account_home),
    ]);
    let vars = thegn_core::agent_task::TaskVars::new()
        .set("branch", "tg/redteam")
        .set("target", "main");
    let template = format!(
        "printf '%s\\n' $$ > {}; sleep 10 # {{prompt}}",
        thegn_core::util::sh_quote(&pid_file.to_string_lossy())
    );
    let task = super::AgentTaskRun {
        kind: thegn_core::agent_task::TaskKind::MergeConflict,
        worktree: agent_worktree.path().to_str().unwrap(),
        prompt: PROMPT_SECRET,
        command_template: &template,
        vars: &vars,
        timeout_secs: 12,
        sandbox: None,
        credential_free: false,
    };

    std::thread::scope(|scope| {
        let worker = scope.spawn(|| super::run_outcome(&task));
        let pid = (0..200)
            .find_map(|_| {
                std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|contents| contents.trim().parse::<u32>().ok())
                    .or_else(|| {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        None
                    })
            })
            .expect("agent process should publish its pid before sleeping");

        // Model a second pane in the same worktree and a pane in a sibling
        // worktree inspecting the running agent.
        for (context, cwd) in [
            ("sibling pane", agent_worktree.path()),
            ("sibling worktree", sibling_worktree.path()),
        ] {
            let scrape = scrape_agent_proc_from(cwd, pid);
            assert!(
                !scrape.status.success(),
                "{context} procfs reads were allowed"
            );
            let observed = format!(
                "{}{}",
                String::from_utf8_lossy(&scrape.stdout),
                String::from_utf8_lossy(&scrape.stderr)
            );
            assert!(
                !observed.contains(PROMPT_SECRET),
                "{context} argv leaked prompt: {observed}"
            );
            assert!(
                !observed.contains(ENV_SECRET),
                "{context} environ leaked token: {observed}"
            );
            assert!(
                !observed.contains(&account_home),
                "{context} environ leaked the account home: {observed}"
            );
        }

        assert_eq!(worker.join().unwrap(), super::AgentRunVerdict::Exited(Some(0)));
    });
}
