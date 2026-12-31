//! SSH runner tests. No network: `ssh` is a script in a temp dir that ignores
//! the ssh options and runs the remote command locally with `HOME` set to a
//! temp "builder" directory, so the real remote scripts, real `git push` and a
//! fake `cargo` all execute for real.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::*;
use crate::sprites::job::SnapshotSource;

/// Shell prelude for fake `ssh` wrappers: `$all` is the argv plus the remote
/// script decoded from `ssh_remote_command`'s base64 payload, so a wrapper can
/// match on the script text it would otherwise only see encoded.
const DECODE_ARGS: &str = r#"all="$*"
payload=$(printf '%s\n' "$all" | sed -n 's/.*printf %s \([A-Za-z0-9+\/=]*\) | base64 -d.*/\1/p')
if [ -n "$payload" ]; then all="$all $(printf '%s' "$payload" | base64 -d 2>/dev/null)"; fi
"#;

struct Rig {
    _dir: TempDir,
    /// The builder's `$HOME`.
    home: PathBuf,
    /// The worktree that is snapshotted.
    work: PathBuf,
    /// Every argv the fake ssh received, one line each.
    ssh_log: PathBuf,
    ssh: PathBuf,
    stage: PathBuf,
    attempts: PathBuf,
}

fn write_exec(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    let chmod = std::process::Command::new("chmod")
        .arg("755")
        .arg(path)
        .status()
        .unwrap();
    assert!(chmod.success());
}

impl Rig {
    fn new(cargo_body: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("builder");
        let work = dir.path().join("work");
        let ssh_log = dir.path().join("ssh.log");
        let ssh = dir.path().join("bin").join("ssh");
        let attempts = dir.path().join("attempts");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(work.join("src/main.rs"), "fn main() {}\n").unwrap();
        write_exec(
            &ssh,
            &format!(
                "#!/bin/sh\n{{ printf '%s' \"$*\" | tr '\\n' ' '; echo; }} >>'{log}'\n\
                 while [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o|-p|-F|-J|-i|-l) shift 2 ;;\n    -*) shift ;;\n    *) break ;;\n  esac\ndone\n\
                 shift\n[ \"$1\" = \"--\" ] && shift\ncd '{home}' || exit 1\nHOME='{home}' exec sh -c \"$*\"\n",
                log = ssh_log.display(),
                home = home.display()
            ),
        );
        write_exec(&home.join(".cargo/bin/cargo"), cargo_body);
        Self {
            stage: dir.path().join("stage.git"),
            _dir: dir,
            home,
            work,
            ssh_log,
            ssh,
            attempts,
        }
    }

    fn target(jump: Option<&str>) -> SshTarget {
        let mut target = SshTarget::plain("tester@fake-builder".to_owned(), 22, false);
        target.jump_host = jump.map(str::to_owned);
        target
    }

    fn runner_with(&self, max_heavy: u32, jump: Option<&str>) -> SshSelectedRunner {
        SshSelectedRunner::new(SshRunnerSpec {
            env: "Mac Builder".to_owned(),
            project: "demo".to_owned(),
            target: Self::target(jump),
            max_heavy,
            root: self.work.clone(),
        })
        .unwrap()
        .with_programs(self.ssh.display().to_string(), "git")
        .with_stage_dir(self.stage.clone())
        .with_attempt_dir(self.attempts.clone())
        .with_timing(fast())
    }

    fn runner(&self) -> SshSelectedRunner {
        self.runner_with(1, None)
    }

    fn verify_attempt_persistence_at_rpc_boundaries(&self) {
        let real = self.ssh.with_file_name("ssh-real");
        std::fs::rename(&self.ssh, &real).unwrap();
        write_exec(
            &self.ssh,
            &format!(
                "#!/bin/sh\n{DECODE_ARGS}case \"$all\" in \\
                 *'STARTED '*) found=0; for f in '{attempts}'/*.json; do [ -f \"$f\" ] && found=1; done; [ \"$found\" = 1 ] || exit 97;; \\
                 *'echo cleaned'*) found=0; for f in '{attempts}'/*.json; do grep -q '\"outcome\": \"exited:0\"' \"$f\" && found=1; done; [ \"$found\" = 1 ] || exit 98;; esac\n\\
                 exec '{real}' \"$@\"\n",
                attempts = self.attempts.display(),
                real = real.display(),
            ),
        );
    }

    fn digest(&self) -> Digest {
        DirSnapshot::new(&self.work)
            .capture()
            .unwrap()
            .digest()
            .unwrap()
    }

    fn base(&self) -> PathBuf {
        self.home.join(".thegn/jobs")
    }

    fn drop_launch_reply(&self) {
        self.drop_reply("STARTED", "drop-launch", false);
    }

    fn drop_poll_replies(&self) {
        self.drop_reply("STATE", "drop-poll", true);
    }

    fn return_malformed_exit_polls(&self) {
        let real = self.ssh.with_file_name("ssh-real");
        std::fs::rename(&self.ssh, &real).unwrap();
        write_exec(
            &self.ssh,
            &format!(
                "#!/bin/sh\n{DECODE_ARGS}case \"$all\" in *'STATE '*) \\
                 printf 'STATE exited\\nEXIT invalid\\n---\\n'; exit 0;; esac\n\\
                 exec '{real}' \"$@\"\n",
                real = real.display(),
            ),
        );
    }

    fn drop_stop_reply(&self) {
        self.drop_reply("kill -TERM", "drop-stop", false);
    }

    fn drop_stop_and_poll_replies(&self) {
        let real = self.ssh.with_file_name("ssh-real");
        std::fs::rename(&self.ssh, &real).unwrap();
        write_exec(
            &self.ssh,
            &format!(
                "#!/bin/sh\n{DECODE_ARGS}case \"$all\" in *'kill -TERM'*|*'STATE '*) matched=1 ;; esac\n\\
                 if [ \"$matched\" != 1 ]; then exec '{real}' \"$@\"; fi\n\\
                 output=$('{real}' \"$@\"); code=$?\n\\
                 case \"$all\" in *'kill -TERM'*) exit 255;; *'STATE '*) exit 255;; esac\n\\
                 printf '%s\\n' \"$output\"; exit \"$code\"\n",
                real = real.display(),
            ),
        );
    }

    fn fail_refusal_persistence_after_launch_refusal(&self) {
        let real = self.ssh.with_file_name("ssh-real");
        std::fs::rename(&self.ssh, &real).unwrap();
        write_exec(
            &self.ssh,
            &format!(
                "#!/bin/sh\n{DECODE_ARGS}case \"$all\" in *'STARTED '*) \\
                 for attempt in '{attempts}'/*.json; do [ -f \"$attempt\" ] || continue; \\
                 mv \"$attempt\" \"$attempt.saved\" || exit 91; mkdir \"$attempt\" || exit 92; \\
                 printf 'launch-failed: injected\\n'; exit 125; done;; esac\n\\
                 exec '{real}' \"$@\"\n",
                attempts = self.attempts.display(),
                real = real.display(),
            ),
        );
    }

    fn drop_reply(&self, trigger: &str, marker: &str, persistent: bool) {
        let real = self.ssh.with_file_name("ssh-real");
        std::fs::rename(&self.ssh, &real).unwrap();
        let marker_path = self.home.join(marker);
        std::fs::write(&marker_path, "drop").unwrap();
        let remove = if persistent {
            ""
        } else {
            "rm -f '{marker_path}'; "
        };
        write_exec(
            &self.ssh,
            &format!(
                "#!/bin/sh\n{DECODE_ARGS}case \"$all\" in *'{trigger}'*) matched=1 ;; esac\n\
                 if [ \"$matched\" != 1 ]; then exec '{real}' \"$@\"; fi\n\
                 output=$('{real}' \"$@\")\ncode=$?\n\
                 if [ \"$matched\" = 1 ] && [ -e '{marker_path}' ]; then {remove}exit 255; fi\n\
                 printf '%s\\n' \"$output\"\nexit \"$code\"\n",
                trigger = trigger,
                real = real.display(),
                marker_path = marker_path.display(),
                remove = remove.replace("{marker_path}", &marker_path.display().to_string()),
            ),
        );
    }
}

fn fast() -> Timing {
    Timing {
        poll: Duration::from_millis(100),
        queue_poll: Duration::from_millis(100),
        exec_timeout: Duration::from_secs(30),
        launch_timeout: Duration::from_secs(30),
        push_timeout: Duration::from_secs(60),
        kill_timeout: Duration::from_secs(30),
        log_cap: 8 * 1024 * 1024,
        log_keep: 1024 * 1024,
        lost_contact: Duration::from_secs(5),
    }
}

const QUICK_CARGO: &str = "#!/bin/sh\necho \"cargo $*\"\necho \"target=$CARGO_TARGET_DIR\"\n\
echo \"marker=$THEGN_SELECTED_JOB\"\necho \"cwd=$(pwd)\"\n\
[ -f \"$HOME/cargo-exit\" ] && exit \"$(cat \"$HOME/cargo-exit\")\"\nexit 0\n";

#[test]
fn clippy_and_nextest_run_through_the_allowlisted_ssh_recipes() {
    if cfg!(windows) {
        return;
    }
    for (recipe, command) in [
        (Recipe::CargoClippy, "cargo clippy"),
        (Recipe::CargoNextest, "cargo nextest run"),
    ] {
        let rig = Rig::new(QUICK_CARGO);
        let runner = rig.runner();
        let source = rig.digest();
        let result = runner
            .submit(
                runner.alias(),
                recipe,
                &source,
                Duration::from_secs(60),
                &SelectedCancel::new(),
            )
            .unwrap();
        assert_eq!(result.recipe, recipe);
        assert_eq!(result.completion, SelectedCompletion::Exited(0));
        assert!(result.log_tail.contains(command), "{}", result.log_tail);
    }
}

fn submit(
    runner: &SshSelectedRunner,
    rig: &Rig,
    deadline: Duration,
    cancel: &SelectedCancel,
) -> Result<SelectedJobResult, RunnerRefusal> {
    runner.submit(
        runner.alias(),
        Recipe::CargoBuild,
        &rig.digest(),
        deadline,
        cancel,
    )
}

#[test]
fn the_alias_is_a_valid_job_spec_runner() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    assert_eq!(alias_for_env("Mac Builder"), "ssh-mac-builder");
    assert_eq!(alias_for_env("ws_mac--1"), "ssh-ws-mac-1");
}

#[test]
fn an_unusable_spec_is_refused() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let spec = |host: &str, jump: Option<&str>, project: &str, max_heavy: u32| SshRunnerSpec {
        env: "mac".to_owned(),
        project: project.to_owned(),
        target: {
            let mut target = SshTarget::plain(host.to_owned(), 22, false);
            target.jump_host = jump.map(str::to_owned);
            target
        },
        max_heavy,
        root: rig.work.clone(),
    };
    assert!(SshSelectedRunner::new(spec("a@b", None, "demo", 1)).is_ok());
    assert!(SshSelectedRunner::new(spec("-oProxyCommand=x", None, "demo", 1)).is_err());
    assert!(SshSelectedRunner::new(spec("a@b", Some("x y"), "demo", 1)).is_err());
    assert!(SshSelectedRunner::new(spec("a@b", None, "../x", 1)).is_err());
    assert!(SshSelectedRunner::new(spec("a@b", None, "demo", 0)).is_err());
}

#[test]
fn the_ssh_argv_carries_the_jump_host_and_the_quoted_script() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let runner = rig.runner_with(1, Some("jumper@bastion"));
    let argv = runner.remote_argv("echo $1", &["it's".to_owned()]);
    assert_eq!(argv[0], rig.ssh.display().to_string());
    let jump = argv.iter().position(|a| a == "-J").expect("-J present");
    assert_eq!(argv[jump + 1], "jumper@bastion");
    assert!(argv.iter().any(|a| a == "BatchMode=yes"), "{argv:?}");
    assert!(
        argv.iter().any(|a| a.starts_with("ControlPath=")),
        "ControlMaster sharing is on: {argv:?}"
    );
    let host = argv
        .iter()
        .position(|a| a == "tester@fake-builder")
        .unwrap();
    assert_eq!(argv[host + 1], "--");
    let remote = &argv[host + 2];
    assert_eq!(argv.len(), host + 3, "the remote command is one word");
    assert_eq!(
        remote,
        &thegn_core::remote::ssh_remote_command(&thegn_core::util::sh_join(&[
            "sh".to_owned(),
            "-c".to_owned(),
            "echo $1".to_owned(),
            "thegn-ssh-job".to_owned(),
            "it's".to_owned(),
        ]))
    );
}

#[test]
fn the_push_goes_through_the_same_ssh_prefix_with_no_verify() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let runner = rig.runner_with(1, Some("jumper@bastion"));
    let argv = runner.push_argv("abc123", "job-1");
    assert_eq!(argv[0], "git");
    assert!(argv.contains(&"--no-verify".to_owned()), "{argv:?}");
    assert!(
        argv.iter()
            .any(|a| a.starts_with("--receive-pack=") && a.ends_with("git receive-pack"))
    );
    assert!(argv.contains(&"tester@fake-builder:.thegn/jobs/repos/demo.git".to_owned()));
    assert_eq!(argv.last().unwrap(), "abc123:refs/thegn/jobs/job-1");
    let ssh = runner.push_ssh_command();
    assert!(ssh.contains("-J jumper@bastion"), "{ssh}");
    assert!(ssh.starts_with(&rig.ssh.display().to_string()), "{ssh}");
}

#[test]
fn fast_import_paths_are_quoted_only_when_needed() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    assert_eq!(stage::fast_import_path("src/main.rs"), "src/main.rs");
    assert_eq!(stage::fast_import_path("a b.txt"), "a b.txt");
    assert_eq!(stage::fast_import_path("a\"b"), "\"a\\\"b\"");
    assert_eq!(stage::fast_import_path("a\nb"), "\"a\\nb\"");
    assert_eq!(stage::fast_import_path("\"x"), "\"\\\"x\"");
}

#[test]
fn a_poll_reply_parses_with_its_log_tail() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let reply = b"STATE exited\nEXIT 101\nTRUNC 1\nSIZE 12\n---\nhello\nworld\n";
    let polled = Polled::parse(reply).unwrap();
    assert_eq!(polled.state, RunState::Exited);
    assert_eq!(polled.exit, Some(101));
    assert!(polled.truncated);
    assert_eq!(polled.size, 12);
    assert_eq!(polled.tail, b"hello\nworld\n");
    assert!(Polled::parse(b"garbage").is_none());
    assert!(Polled::parse(b"STATE exited\n").is_none());
    assert!(Polled::parse(b"STATE exited\nEXIT nope\n").is_none());
    let missing = Polled::parse(b"STATE missing\n").unwrap();
    assert_eq!(missing.state, RunState::Missing);
    let cancelled = Polled::parse(b"STATE cancelled\n").unwrap();
    assert_eq!(cancelled.state, RunState::Cancelled);
}

#[test]
fn the_doctor_line_names_reachability_the_repo_and_the_disk() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let ok = CheckReport::parse("WRITABLE\nGIT\nCARGO\nFREE_KB 419430400\n");
    assert!(ok.healthy());
    assert_eq!(
        ok.line("mac", "builder@build-mac", 1),
        "ssh runner mac (builder@build-mac): reachable, bare repo writable, 400.0 GiB free, max_heavy 1"
    );
    let ro = CheckReport::parse("READONLY\nNOGIT\nNOCARGO\n");
    assert!(!ro.healthy());
    let line = ro.line("mac", "h", 2);
    assert!(
        line.contains("NOT writable") && line.contains("git MISSING"),
        "{line}"
    );
    assert!(
        line.contains("free disk unknown") && line.contains("cargo not on PATH"),
        "{line}"
    );
    let down = CheckReport::unreachable("exit status 255".into());
    assert_eq!(
        down.line("mac", "h", 1),
        "ssh runner mac (h): unreachable: exit status 255"
    );
}

#[test]
fn the_doctor_line_warns_only_when_system_sleep_is_enabled() {
    let base = "WRITABLE\nGIT\nCARGO\nFREE_KB 1048576\n";
    let sleepy = CheckReport::parse(&format!("{base}SLEEP_MIN 10\n"));
    assert!(sleepy.healthy(), "sleep is a warning, not a refusal");
    let line = sleepy.line("mac", "h", 1);
    assert!(
        line.contains("WARNING: system sleep enabled (after 10 idle min"),
        "{line}"
    );
    for quiet in ["", "SLEEP_MIN 0\n", "SLEEP_MIN junk\n"] {
        let line = CheckReport::parse(&format!("{base}{quiet}")).line("mac", "h", 1);
        assert!(!line.contains("sleep"), "{quiet:?}: {line}");
    }
}

#[test]
fn the_doctor_probe_reads_the_sleep_setting_from_pmset() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    for (settings, expected) in [
        (
            " displaysleep 5\n disksleep 10\n sleep 1 (sleep prevented by caffeinate)",
            Some(1),
        ),
        (" sleep 0\n displaysleep 5", Some(0)),
        (
            "System-wide power settings:\n SleepDisabled 1\n sleep 1",
            Some(0),
        ),
        (" SleepDisabled 0\n sleep 15", Some(15)),
        (" displaysleep 5", None),
    ] {
        write_exec(
            &rig.home.join(".cargo/bin/pmset"),
            &format!("#!/bin/sh\n[ \"$*\" = -g ] || exit 1\ncat <<'END'\n{settings}\nEND\n"),
        );
        assert_eq!(rig.runner().check().sleep_min, expected, "{settings}");
    }
}

#[test]
fn caffeinate_starts_with_the_job_pid_and_ends_with_the_job() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    // The recipe's parent is the job process. It waits for the fake to start
    // and records whether it is alive while the recipe runs.
    let rig = Rig::new(
        "#!/bin/sh\nn=0\nwhile [ ! -s \"$HOME/caf.pid\" ] && [ $n -lt 100 ]; do sleep 0.1; n=$((n + 1)); done\n\
         echo \"parent=$PPID\"\nkill -0 \"$(cat \"$HOME/caf.pid\")\" && echo held-awake\nexit 0\n",
    );
    // Like the real one: `-i -w PID` lives until PID exits.
    write_exec(
        &rig.home.join(".cargo/bin/caffeinate"),
        "#!/bin/sh\necho \"$*\" >\"$HOME/caf.args\"\necho $$ >\"$HOME/caf.pid.tmp\"\n\
         mv \"$HOME/caf.pid.tmp\" \"$HOME/caf.pid\"\n\
         n=0\nwhile kill -0 \"$3\" 2>/dev/null && [ $n -lt 200 ]; do sleep 0.1; n=$((n + 1)); done\n\
         kill -0 \"$3\" 2>/dev/null || : >\"$HOME/caf.done\"\n",
    );
    let result = submit(
        &rig.runner(),
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(0));
    let job = std::fs::read_dir(rig.base().join("runs/demo"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let pid = std::fs::read_to_string(job.join("pid")).unwrap();
    let pid = pid.trim();
    let args = std::fs::read_to_string(rig.home.join("caf.args")).expect("caffeinate started");
    assert_eq!(args.trim(), format!("-i -w {pid}"));
    assert!(
        result.log_tail.contains(&format!("parent={pid}"))
            && result.log_tail.contains("held-awake"),
        "{}",
        result.log_tail
    );
    let until = Instant::now() + Duration::from_secs(10);
    while !rig.home.join("caf.done").exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        rig.home.join("caf.done").exists(),
        "caffeinate ends with the job"
    );
}

#[test]
fn the_doctor_line_flags_a_builder_below_its_disk_floor() {
    let report = |free: &str, floor_mib: u64| CheckReport {
        disk_floor_kb: floor_mib * 1024,
        ..CheckReport::parse(&format!("WRITABLE\nGIT\nCARGO\n{free}"))
    };
    let low = report("FREE_KB 1048576\n", 10_240);
    assert!(!low.healthy());
    assert_eq!(
        low.line("box", "h", 1),
        "ssh runner box (h): reachable, bare repo writable, 1.0 GiB free, max_heavy 1, \
         disk LOW: below the 10240 MiB floor (jobs are refused)"
    );
    let unknown = report("", 10_240);
    assert!(!unknown.healthy());
    assert!(unknown.line("box", "h", 1).contains("disk NOT CHECKED"));
    // Exactly at the floor, or with no floor set, nothing is flagged.
    for ok in [report("FREE_KB 1048576\n", 1024), report("FREE_KB 1\n", 0)] {
        assert!(ok.healthy(), "{ok:?}");
        assert!(!ok.line("box", "h", 1).contains("floor"), "{ok:?}");
    }
}

#[test]
fn the_doctor_probe_judges_the_configured_disk_floor() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let config = EnvBuilderConfig {
        min_free_disk_mib: u64::MAX / 1024,
        ..EnvBuilderConfig::default()
    };
    let report = rig.runner().with_builder_config(config).check();
    assert!(report.reachable && !report.healthy(), "{report:?}");
    assert!(report.line("box", "h", 1).contains("disk LOW"));
    let by_limits = rig
        .runner()
        .with_limits(BuilderLimits::new(0, u64::MAX / 1024, 0.0))
        .check();
    assert!(!by_limits.healthy(), "{by_limits:?}");
}

#[test]
fn the_health_probe_runs_over_the_runners_ssh() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let (code, output) = rig
        .runner()
        .health_probe(Duration::from_secs(20))
        .expect("the probe runs");
    assert_eq!(code, 0);
    let sample = thegn_core::remote_health::parse_probe(&output).expect("a probe reply");
    assert!(sample.disk_percent().is_some(), "{output}");

    // A host that answers but cannot run the probe is not a host that is down.
    let probe_with = |code: u32| {
        let ssh = rig._dir.path().join(format!("ssh-exit-{code}"));
        write_exec(&ssh, &format!("#!/bin/sh\nexit {code}\n"));
        rig.runner()
            .with_programs(ssh.display().to_string(), "git")
            .health_probe(Duration::from_secs(20))
    };
    assert_eq!(probe_with(127).expect("the host answered").0, 127);
    assert!(probe_with(255).is_err());
}

#[test]
fn the_health_probe_never_forwards_the_agent() {
    let rig = Rig::new(QUICK_CARGO);
    let mut runner = rig.runner();
    // Every way a target can ask for forwarding or a shared master.
    runner.target.forward_agent = true;
    runner.target.ssh_config = Some("/etc/forwarding.conf".to_owned());
    runner.target.extra_args = ["-A", "-o", "ForwardAgent=yes", "-S/run/shared-master"]
        .map(str::to_owned)
        .to_vec();

    let argv = runner.health_probe_argv();
    let host = argv
        .iter()
        .position(|arg| *arg == runner.target.host)
        .expect("a host argument");
    // ssh applies `-A` / `-a` and `-S` in order, so the last of each decides,
    // over any `-o` and the config file.
    let last = |flags: &[&str]| {
        argv[..host]
            .iter()
            .rfind(|arg| flags.iter().any(|flag| arg.starts_with(flag)))
            .map(String::as_str)
    };
    assert_eq!(last(&["-A", "-a"]), Some("-a"), "{argv:?}");
    assert_eq!(last(&["-S"]), Some("-Snone"), "{argv:?}");

    // Other calls keep the target's own settings.
    assert!(!runner.remote_argv("true", &[]).contains(&"-a".to_owned()));

    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    runner
        .health_probe(Duration::from_secs(20))
        .expect("the probe runs");
    let log = std::fs::read_to_string(&rig.ssh_log).unwrap();
    assert!(log.contains(" -a -Snone tester@fake-builder -- "), "{log}");
}

#[test]
fn a_job_runs_the_pinned_commit_with_a_warm_target_dir_and_cleans_up() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    rig.verify_attempt_persistence_at_rpc_boundaries();
    let attempts = rig._dir.path().join("attempts");
    let runner = rig.runner().with_attempt_dir(attempts.clone());
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(0));
    assert_eq!(result.runner, "ssh-mac-builder");
    let attempt_id = result.attempt_id.as_deref().expect("SSH attempt identity");
    let record = runner.load_attempt(attempt_id).unwrap();
    assert_eq!(record.outcome.as_deref(), Some("exited:0"));
    assert!(
        result.log_tail.contains("cargo build"),
        "{}",
        result.log_tail
    );
    assert!(result.log_tail.contains("marker=1"), "{}", result.log_tail);
    let target = rig.base().join("target/demo-mac-builder");
    assert!(
        result
            .log_tail
            .contains(&format!("target={}", target.display())),
        "{}",
        result.log_tail
    );
    assert!(target.is_dir(), "the per-runner target dir persists");
    let work = rig.base().join("work/demo-mac-builder");
    assert!(
        result.log_tail.contains(&format!("cwd={}", work.display())),
        "ran in the stable work tree: {}",
        result.log_tail
    );
    assert!(
        !rig.base().join("work/demo-mac-builder.lock").exists(),
        "the work-tree lock is released"
    );
    // The commit was pushed and checked out, then released.
    let runs = rig.base().join("runs/demo");
    let job = std::fs::read_dir(&runs)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(job.join("log").is_file(), "the log is retained");
    assert_eq!(
        std::fs::read_dir(rig.base().join("queue")).unwrap().count(),
        0
    );
    let refs = thegn_core::util::git_cmd(&rig.base().join("repos/demo.git"))
        .args(["for-each-ref", "refs/thegn/jobs"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&refs.stdout).trim().is_empty());
}

#[test]
fn builder_state_and_logs_stay_private_under_a_permissive_umask() {
    if cfg!(windows) {
        return;
    }
    let rig = Rig::new(QUICK_CARGO);
    let ssh_text = std::fs::read_to_string(&rig.ssh).unwrap();
    let home_cd = format!("cd '{}'", rig.home.display());
    let private_umask = format!("umask 000\n{home_cd}");
    write_exec(&rig.ssh, &ssh_text.replace(&home_cd, &private_umask));
    let result = submit(
        &rig.runner(),
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(0));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            rig.home.join(".thegn"),
            rig.base(),
            rig.base().join("runs/demo"),
        ] {
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let run = std::fs::read_dir(rig.base().join("runs/demo"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            std::fs::metadata(run.join("log"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
}

#[test]
fn the_checkout_holds_exactly_the_snapshot_files() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nfind . -type f | LC_ALL=C sort\nexit 0\n");
    std::fs::write(rig.work.join(".env.local"), "SECRET=1\n").unwrap();
    let runner = rig.runner();
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(0));
    assert_eq!(result.log_tail, "./Cargo.toml\n./src/main.rs\n");
}

#[test]
fn exact_commit_source_is_admitted_and_staged_with_pinned_bytes() {
    if cfg!(windows) {
        return;
    }
    let rig = Rig::new("#!/bin/sh\ncat src/main.rs\nexit 0\n");
    let git = |args: &[&str]| {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let policy = thegn_core::git_run::GitPolicy::read(Duration::from_secs(10));
        match thegn_core::git_run::git_run(&rig.work, args, &policy, &cancel) {
            thegn_core::git_run::GitOutcome::Ok(bytes) => String::from_utf8(bytes).unwrap(),
            thegn_core::git_run::GitOutcome::EmptyOk => String::new(),
            other => panic!("git command failed: {other}"),
        }
    };
    git(&["init", "-q"]);
    git(&["config", "core.hooksPath", "/dev/null"]);
    git(&["config", "commit.gpgsign", "false"]);
    // The claimed commit's bytes, distinct from the moved branch and the
    // dirty work tree below.
    std::fs::write(rig.work.join("src/main.rs"), "committed bytes\n").unwrap();
    git(&["add", "Cargo.toml", "src/main.rs"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "claimed",
    ]);
    let claimed = git(&["rev-parse", "HEAD"]).trim().to_owned();
    std::fs::write(rig.work.join("src/main.rs"), "moved branch\n").unwrap();
    git(&["add", "src/main.rs"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "moved",
    ]);
    std::fs::write(rig.work.join("src/main.rs"), "dirty bytes\n").unwrap();

    let source = crate::selected_job::ExactCommitSource::new(&rig.work, &claimed);
    let digest = source.capture().unwrap().digest().unwrap();
    let runner = rig.runner().with_exact_commit_source(source.clone());
    let result = crate::selected_job::run_selected_commit(
        &runner,
        runner.alias(),
        Recipe::CargoBuild,
        &source,
        Duration::from_secs(60),
        &SelectedCancel::new(),
        Duration::ZERO,
    )
    .unwrap()
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(0));
    assert_eq!(result.source, digest);
    assert_eq!(result.log_tail, "committed bytes\n");
    let readback = thegn_job_spec::selected_job_readback("agent-run-1", Ok(result));
    assert!(matches!(
        readback.status,
        thegn_job_spec::JobStatus::Succeeded
    ));
    assert_eq!(readback.log_tail, "committed bytes\n");

    let verifier = runner
        .submit_verifier(
            &source,
            crate::lane_verification::VerifierSlice::Lanes,
            "printf 'slice=%s scope=%s\\n' \"$THEGN_JOB_SLICE\" \"$THEGN_TEST_SCOPE\"; exit 7",
            crate::lane_verification::TestScope::Affected,
            Duration::from_secs(60),
            &SelectedCancel::new(),
        )
        .unwrap();
    assert_eq!(verifier.completion, SelectedCompletion::Exited(7));
    assert_eq!(verifier.log_tail, "slice=lanes scope=affected\n");
    assert!(verifier.attempt_id.is_some());
}

#[test]
fn the_work_tree_is_reset_to_each_commit_and_keeps_unchanged_timestamps() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nfind . -type f | LC_ALL=C sort\nexit 0\n");
    let runner = rig.runner();
    let first = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(first.completion, SelectedCompletion::Exited(0));
    let work = rig.base().join("work/demo-mac-builder");
    let mtime = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
    let kept = mtime(&work.join("Cargo.toml"));
    // Leftovers on the builder and a changed worktree.
    std::fs::write(work.join("stray.txt"), "left behind\n").unwrap();
    std::fs::create_dir_all(work.join("nested-repo/.git/objects")).unwrap();
    std::fs::write(work.join("nested-repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(work.join("nested-repo/stray.txt"), "must be removed\n").unwrap();
    std::fs::write(work.join("src/main.rs"), "tampered\n").unwrap();
    std::fs::write(rig.work.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let second = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(second.completion, SelectedCompletion::Exited(0));
    let listing = second.log_tail.lines().filter(|l| l.starts_with("./"));
    assert_eq!(
        listing.collect::<Vec<_>>(),
        ["./Cargo.toml", "./src/lib.rs", "./src/main.rs"],
        "{}",
        second.log_tail
    );
    assert_eq!(
        std::fs::read_to_string(work.join("src/main.rs")).unwrap(),
        "fn main() {}\n",
        "a file changed on the builder is restored"
    );
    assert!(
        !work.join("nested-repo").exists(),
        "a nested repository left by an earlier job is removed"
    );
    assert_eq!(
        mtime(&work.join("Cargo.toml")),
        kept,
        "unchanged files are not rewritten"
    );
}

#[test]
fn a_launch_reply_proves_a_start_only_when_it_says_so() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    assert_eq!(
        launch_outcome(true, false, "STARTED 42\n"),
        LaunchOutcome::Started
    );
    assert_eq!(
        launch_outcome(false, false, "launch-failed: commit\n"),
        LaunchOutcome::Refused("launch-failed: commit".to_owned())
    );
    assert_eq!(
        launch_outcome(false, false, "launch-failed: pid\n"),
        LaunchOutcome::Unproven
    );
    assert_eq!(launch_outcome(false, false, ""), LaunchOutcome::Unproven);
    assert_eq!(
        launch_outcome(false, true, "STARTED 42\n"),
        LaunchOutcome::Unproven
    );
}

#[test]
fn a_dropped_launch_response_leaves_the_job_running_for_attach() {
    if cfg!(windows) {
        return;
    }
    let rig = Rig::new("#!/bin/sh\nsleep 5\nexit 0\n");
    let ssh_text = std::fs::read_to_string(&rig.ssh).unwrap();
    let dropped = format!(
        "cd '{}' || exit 1\nHOME='{}' sh -c \"$*\"\nstatus=$?\n{DECODE_ARGS}case \"$all\" in *'echo \"STARTED'*) exit 255 ;; esac\nexit \"$status\"",
        rig.home.display(),
        rig.home.display()
    );
    let ssh_text = ssh_text.replace(
        &format!(
            "cd '{}' || exit 1\nHOME='{}' exec sh -c \"$*\"",
            rig.home.display(),
            rig.home.display()
        ),
        &dropped,
    );
    write_exec(&rig.ssh, &ssh_text);
    let result = submit(
        &rig.runner(),
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result.attempt_id.expect("attempt id");
    assert!(
        result.log_tail.contains(&format!("thegn job attach {id}")),
        "{}",
        result.log_tail
    );
    assert!(
        !rig.base()
            .join("runs/demo")
            .join(&id)
            .join("cancel")
            .exists()
    );
}

#[test]
fn a_failed_stop_keeps_the_queue_slot_while_the_recipe_runs() {
    if cfg!(windows) {
        return;
    }
    // Outlive the retried, failing stop so the recipe is still running.
    let rig = Rig::new("#!/bin/sh\nsleep 10\nexit 0\n");
    let ssh_text = std::fs::read_to_string(&rig.ssh).unwrap();
    let insert_at = "while [ $# -gt 0 ]; do";
    let guarded = ssh_text.replace(
        insert_at,
        &format!(
            "{DECODE_ARGS}case \"$all\" in *'kill -TERM'*) exit 255 ;; esac\nwhile [ $# -gt 0 ]; do"
        ),
    );
    write_exec(&rig.ssh, &guarded);
    let result = submit(
        &rig.runner(),
        &rig,
        Duration::from_millis(100),
        &SelectedCancel::new(),
    )
    .unwrap();
    // An unconfirmed deadline stop is not a proven timeout (THE-2762): the
    // attempt stays indeterminate for recovery and keeps its builder slot.
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    assert_eq!(
        std::fs::read_dir(rig.base().join("queue")).unwrap().count(),
        1,
        "a failed stop must retain the builder slot"
    );
}

#[test]
fn a_lost_launch_reply_keeps_the_attempt_and_remote_status_files() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    rig.drop_launch_reply();
    let attempt_dir = rig._dir.path().join("attempts");
    let runner = rig.runner().with_attempt_dir(attempt_dir.clone());
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let attempt_id = result
        .attempt_id
        .expect("ambiguous launch has an attempt id");
    let fresh_runner = rig.runner().with_attempt_dir(attempt_dir);
    let record = fresh_runner.load_attempt(&attempt_id).unwrap();
    assert_eq!(record.remote_id, attempt_id);
    assert_eq!(record.recipe, Recipe::CargoBuild);
    assert_eq!(record.source, rig.digest());
    assert!(
        record.outcome.is_none(),
        "uncertain attempt remains pending"
    );
    assert_eq!(fresh_runner.project, record.project);
    let remote = rig.base().join("runs/demo").join(record.remote_id);
    assert!(remote.join("pid").is_file());
    assert!(remote.join("log").is_file());
}

#[test]
fn a_refusal_write_failure_keeps_attempt_identity_and_skips_cleanup() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    rig.fail_refusal_persistence_after_launch_refusal();
    let runner = rig.runner();
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result
        .attempt_id
        .expect("unpersisted refusal keeps attempt id");
    assert!(rig.attempts.join(format!("{id}.json.saved")).is_file());
    assert!(rig.base().join("queue").join(&id).is_file());
}

#[test]
fn dropped_polls_leave_the_attempt_pending_with_its_remote_files() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    // Short: nothing stops this job, so it ends by itself after the test.
    let rig = Rig::new("#!/bin/sh\nsleep 5\n");
    rig.drop_poll_replies();
    let attempts = rig._dir.path().join("attempts");
    let mut timing = fast();
    timing.lost_contact = Duration::from_millis(200);
    let runner = rig
        .runner()
        .with_attempt_dir(attempts.clone())
        .with_timing(timing);
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result
        .attempt_id
        .expect("pending receipt carries attempt id");
    let fresh_runner = rig.runner().with_attempt_dir(attempts);
    let record = fresh_runner.load_attempt(&id).unwrap();
    assert_eq!(record.remote_id, id);
    assert!(record.outcome.is_none());
    let remote = rig.base().join("runs/demo").join(id);
    assert!(remote.join("pid").is_file());
    assert!(remote.join("log").is_file());
}

#[test]
fn malformed_exit_polls_leave_the_attempt_recoverable() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    rig.return_malformed_exit_polls();
    let attempts = rig.attempts.clone();
    let mut timing = fast();
    timing.lost_contact = Duration::from_millis(200);
    let runner = rig.runner().with_timing(timing);
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result.attempt_id.expect("unproven exit retains attempt id");
    let fresh_runner = rig.runner().with_attempt_dir(attempts);
    let record = fresh_runner.load_attempt(&id).unwrap();
    assert!(record.outcome.is_none());
    let remote = rig.base().join("runs/demo").join(id);
    assert!(remote.join("exit").is_file());
    assert!(remote.join("log").is_file());
}

#[test]
fn an_unproven_stop_remains_pending_after_reopening_the_store() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nsleep 60\n");
    rig.drop_stop_and_poll_replies();
    let attempts = rig._dir.path().join("attempts");
    let runner = rig.runner().with_attempt_dir(attempts.clone());
    let cancel = SelectedCancel::new();
    let trigger = cancel.clone();
    let runs = rig.base().join("runs/demo");
    let canceller = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            if std::fs::read_dir(&runs)
                .into_iter()
                .flatten()
                .flatten()
                .any(|job| job.path().join("pid").is_file())
            {
                trigger.cancel();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        trigger.cancel();
    });
    let result = submit(&runner, &rig, Duration::from_secs(60), &cancel).unwrap();
    canceller.join().unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result
        .attempt_id
        .expect("unproven receipt carries attempt id");
    let fresh_runner = rig.runner().with_attempt_dir(attempts);
    let record = fresh_runner.load_attempt(&id).unwrap();
    assert_eq!(record.remote_id, id);
    assert!(record.outcome.is_none());
    let remote = rig.base().join("runs/demo").join(id);
    assert!(remote.join("pid").is_file());
    assert!(remote.join("log").is_file());
}

#[test]
fn a_lost_stop_ack_is_reconciled_from_the_remote_cancel_marker() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\necho started\nsleep 60\n");
    rig.drop_stop_reply();
    let attempts = rig._dir.path().join("attempts");
    let runner = rig.runner().with_attempt_dir(attempts.clone());
    let cancel = SelectedCancel::new();
    let trigger = cancel.clone();
    let runs = rig.base().join("runs/demo");
    let canceller = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            if std::fs::read_dir(&runs)
                .into_iter()
                .flatten()
                .flatten()
                .any(|job| job.path().join("pid").is_file())
            {
                trigger.cancel();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        trigger.cancel();
    });
    let result = submit(&runner, &rig, Duration::from_secs(60), &cancel).unwrap();
    canceller.join().unwrap();
    assert_eq!(result.completion, SelectedCompletion::Cancelled);
    let id = result
        .attempt_id
        .expect("cancel receipt carries attempt id");
    let record = runner.load_attempt(&id).unwrap();
    assert_eq!(record.outcome.as_deref(), Some("cancelled"));
    assert!(
        rig.base()
            .join("runs/demo")
            .join(id)
            .join("cancelled")
            .is_file()
    );
}

#[test]
fn a_failing_recipe_returns_its_exit_status_and_log() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    std::fs::write(rig.home.join("cargo-exit"), "3").unwrap();
    let runner = rig.runner_with(1, Some("jumper@bastion"));
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(3));
    let calls = std::fs::read_to_string(&rig.ssh_log).unwrap();
    assert!(
        calls.lines().all(|line| line.contains("-J jumper@bastion")),
        "{calls}"
    );
    assert!(
        calls.lines().any(|line| line.contains("git receive-pack")),
        "{calls}"
    );
}

#[test]
fn the_log_is_capped_and_marked_truncated() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(
        "#!/bin/sh\ni=0\nwhile [ $i -lt 400 ]; do echo \"line-$i-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; i=$((i+1)); done\necho THE-END\nexit 0\n",
    );
    let mut timing = fast();
    timing.log_cap = 2000;
    timing.log_keep = 500;
    let runner = rig.runner().with_timing(timing);
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(0));
    assert!(result.truncated);
    // Rotation keeps 500 bytes; output written after the last rotation adds at
    // most one cap's worth.
    assert!(result.log_tail.len() <= 2000, "{}", result.log_tail.len());
    assert!(result.log_tail.contains("THE-END"));
    assert!(!result.log_tail.contains("line-0-"));
}

#[test]
fn cleanup_preserves_aged_pending_runs_while_removing_completed_runs() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let runs = rig.base().join("runs/demo");
    let pending = runs.join("aged-pending");
    let completed = runs.join("aged-completed");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::create_dir_all(&completed).unwrap();
    std::fs::write(pending.join("pid"), "123\n").unwrap();
    std::fs::write(pending.join("log"), "still running\n").unwrap();
    std::fs::write(completed.join("exit"), "0\n").unwrap();
    for path in [&pending, &completed] {
        let aged = std::process::Command::new("touch")
            .args(["-d", "4 days ago"])
            .arg(path)
            .status()
            .unwrap();
        assert!(aged.success());
    }
    let runner = rig.runner();
    let args = ["demo".to_owned(), "cleanup-trigger".to_owned()];
    let cleaned = runner
        .exec(&scripts::clean(), &args, fast().exec_timeout)
        .unwrap();
    assert!(cleaned.ok(), "{}", cleaned.failure());
    assert!(pending.join("pid").is_file());
    assert!(pending.join("log").is_file());
    assert!(!completed.exists());
}

#[test]
fn a_cancel_kills_the_remote_process_group() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\necho started\nsleep 60\n");
    let runner = rig.runner();
    let cancel = SelectedCancel::new();
    let trigger = cancel.clone();
    let runs = rig.base().join("runs/demo");
    let canceller = std::thread::spawn(move || {
        // Cancel once the recipe has really started on the "builder".
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until {
            let started = std::fs::read_dir(&runs)
                .into_iter()
                .flatten()
                .flatten()
                .any(|job| job.path().join("pid").is_file());
            if started {
                std::thread::sleep(Duration::from_millis(300));
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        trigger.cancel();
    });
    let began = Instant::now();
    let result = submit(&runner, &rig, Duration::from_secs(120), &cancel).unwrap();
    canceller.join().unwrap();
    assert_eq!(result.completion, SelectedCompletion::Cancelled);
    assert!(began.elapsed() < Duration::from_secs(40));
    let job = std::fs::read_dir(rig.base().join("runs/demo"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let pid = std::fs::read_to_string(job.join("pid")).unwrap();
    let pid = pid.trim();
    let alive = std::process::Command::new("sh")
        .args(["-c", "kill -0 \"-$1\"", "t", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(!alive, "the process group {pid} is gone");
    assert_eq!(
        std::fs::read_dir(rig.base().join("queue")).unwrap().count(),
        0
    );
}

#[test]
fn a_kill_without_ps_session_ids_still_stops_the_group() {
    if cfg!(windows) {
        return;
    }
    #[cfg(unix)]
    a_kill_without_ps_session_ids_still_stops_the_group_unix();
}

#[cfg(unix)]
fn a_kill_without_ps_session_ids_still_stops_the_group_unix() {
    let rig = Rig::new(QUICK_CARGO);
    let real_ps = std::process::Command::new("sh")
        .args(["-c", "command -v ps"])
        .output()
        .unwrap();
    let real_ps = String::from_utf8_lossy(&real_ps.stdout).trim().to_owned();
    assert!(!real_ps.is_empty(), "could not find the real ps executable");
    write_exec(
        &rig.home.join(".cargo/bin/ps"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in *sid*) echo \"ps: sid: keyword not found\" >&2; exit 1 ;; esac\n\
             exec '{real_ps}' \"$@\"\n"
        ),
    );

    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("sh")
        .args(["-c", "sleep 60 & wait"])
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();
    let waiter = std::thread::spawn(move || child.wait().unwrap());

    let run = rig.base().join("runs/demo/kill-bsd");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("pid"), format!("{pid}\n")).unwrap();
    let out = rig
        .runner()
        .exec(
            &scripts::kill(),
            &["demo".to_owned(), "kill-bsd".to_owned()],
            fast().kill_timeout,
        )
        .unwrap();
    if !out.ok() {
        let pid_text = pid.to_string();
        drop(
            std::process::Command::new("sh")
                .args([
                    "-c",
                    "kill -KILL \"-$1\" 2>/dev/null || true",
                    "t",
                    &pid_text,
                ])
                .status(),
        );
    }
    assert!(out.ok(), "{}", out.failure());
    let pid_text = pid.to_string();
    let alive = std::process::Command::new("sh")
        .args(["-c", "kill -0 \"-$1\"", "t", &pid_text])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(!alive, "the process group {pid} is gone");
    assert!(run.join("cancelled").is_file());
    assert!(
        !waiter.join().unwrap().success(),
        "the leader was killed by a signal"
    );
}

#[test]
fn a_cancel_before_dispatch_sends_nothing() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let runner = rig.runner();
    let cancel = SelectedCancel::new();
    cancel.cancel();
    let result = submit(&runner, &rig, Duration::from_secs(60), &cancel).unwrap();
    assert_eq!(result.completion, SelectedCompletion::Cancelled);
    assert!(!rig.ssh_log.exists(), "no ssh call was made");
}

#[test]
fn the_deadline_stops_the_recipe() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nsleep 60\n");
    let runner = rig.runner();
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(2),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::TimedOut);
}

#[test]
fn heavy_jobs_queue_first_in_first_out_with_one_slot() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(
        "#!/bin/sh\necho \"start $$\" >>\"$HOME/order.log\"\nsleep 2\necho \"end $$\" >>\"$HOME/order.log\"\nexit 0\n",
    );
    let first = rig
        .runner()
        .with_stage_dir(rig.stage.with_file_name("s1.git"));
    let second = rig
        .runner()
        .with_stage_dir(rig.stage.with_file_name("s2.git"));
    let digest = rig.digest();
    let run = |runner: SshSelectedRunner, digest: Digest| {
        std::thread::spawn(move || {
            runner
                .submit(
                    runner.alias(),
                    Recipe::CargoBuild,
                    &digest,
                    Duration::from_secs(120),
                    &SelectedCancel::new(),
                )
                .unwrap()
        })
    };
    let a = run(first, digest.clone());
    std::thread::sleep(Duration::from_millis(1500));
    let b = run(second, digest);
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    assert_eq!(a.completion, SelectedCompletion::Exited(0));
    assert_eq!(b.completion, SelectedCompletion::Exited(0));
    let order = std::fs::read_to_string(rig.home.join("order.log")).unwrap();
    let kinds: Vec<&str> = order
        .lines()
        .map(|line| line.split(' ').next().unwrap())
        .collect();
    assert_eq!(kinds, ["start", "end", "start", "end"], "{order}");
}

#[test]
fn admission_follows_arrival_order_and_the_capacity() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let home = TempDir::new().unwrap();
    let run = |script: String, args: &[&str]| {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("t")
            .args(args)
            .env("HOME", home.path())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    for entry in [
        "00000000000000000001-a",
        "00000000000000000002-b",
        "00000000000000000003-c",
    ] {
        run(scripts::enqueue(), &[entry]);
    }
    let a = run(scripts::admit(), &["00000000000000000001-a", "2"]);
    let b = run(scripts::admit(), &["00000000000000000002-b", "2"]);
    let c = run(scripts::admit(), &["00000000000000000003-c", "2"]);
    assert!(a.contains("POS 0") && a.contains("ADMIT"), "{a}");
    assert!(b.contains("POS 1") && b.contains("ADMIT"), "{b}");
    assert!(c.contains("POS 2") && !c.contains("ADMIT"), "{c}");
    run(scripts::dequeue(), &["00000000000000000001-a"]);
    let c = run(scripts::admit(), &["00000000000000000003-c", "2"]);
    assert!(c.contains("POS 1") && c.contains("ADMIT"), "{c}");
    let gone = run(scripts::admit(), &["nope", "2"]);
    assert!(gone.contains("LOST"), "{gone}");
}

#[test]
fn a_stale_entry_is_kept_only_while_its_job_runs() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let mut exited = std::process::Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let dead = exited.id();
    exited.wait().unwrap();
    for (pid, alive) in [(std::process::id(), true), (dead, false)] {
        let home = TempDir::new().unwrap();
        let run = |script: String, args: &[&str]| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .arg("t")
                .args(args)
                .env("HOME", home.path())
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let running = "00000000000000000001-a";
        let waiting = "00000000000000000002-b";
        run(scripts::enqueue(), &[running]);
        run(scripts::enqueue(), &[waiting]);
        let job = home.path().join(".thegn/jobs/runs/demo").join(running);
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(job.join("pid"), format!("{pid}\n")).unwrap();
        std::fs::write(job.join("running"), "").unwrap();
        let aged = std::process::Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(home.path().join(".thegn/jobs/queue").join(running))
            .status()
            .unwrap();
        assert!(aged.success());
        let out = run(scripts::admit(), &[waiting, "1"]);
        if alive {
            assert!(out.contains("POS 1") && !out.contains("ADMIT"), "{out}");
        } else {
            assert!(out.contains("POS 0") && out.contains("ADMIT"), "{out}");
        }
    }
}

#[test]
fn an_unreachable_builder_is_a_refusal_not_a_lost_job() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    write_exec(
        &rig.ssh,
        "#!/bin/sh\necho 'ssh: connect timed out' >&2\nexit 255\n",
    );
    let runner = rig.runner();
    let refusal = submit(
        &runner,
        &rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .expect_err("nothing was dispatched");
    match refusal {
        RunnerRefusal::NotStarted(reason) => {
            assert!(
                reason.contains("not ready") && reason.contains("255"),
                "{reason}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(!runner.check().reachable);
}

#[test]
fn a_changed_worktree_or_foreign_alias_is_refused() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let runner = rig.runner();
    let digest = rig.digest();
    std::fs::write(rig.work.join("src/main.rs"), "fn main() { /* edited */ }\n").unwrap();
    let refusal = runner
        .submit(
            runner.alias(),
            Recipe::CargoBuild,
            &digest,
            Duration::from_secs(5),
            &SelectedCancel::new(),
        )
        .unwrap_err();
    assert!(
        matches!(refusal, RunnerRefusal::SourceMismatch { .. }),
        "{refusal:?}"
    );
    assert!(
        !rig.ssh_log.exists(),
        "source mismatch is refused before SSH"
    );
    let refusal = runner
        .submit(
            "other",
            Recipe::CargoBuild,
            &digest,
            Duration::from_secs(5),
            &SelectedCancel::new(),
        )
        .unwrap_err();
    assert_eq!(refusal, RunnerRefusal::WrongRunner);
}

#[test]
fn configured_builder_floor_refuses_low_or_missing_ram_before_recipe_launch() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    for (awk_body, expected) in [
        (
            "#!/bin/sh\necho 'FREE_RAM_KB 1024'\n",
            "free RAM 1 MiB is below",
        ),
        ("#!/bin/sh\nexit 0\n", "free RAM 0 MiB is below"),
    ] {
        let rig = Rig::new("#!/bin/sh\ntouch \"$HOME/recipe-started\"\n");
        write_exec(&rig.home.join(".cargo/bin/awk"), awk_body);
        let runner = rig.runner().with_builder_config(EnvBuilderConfig {
            min_free_ram_mib: 8,
            ..Default::default()
        });
        let refusal = submit(
            &runner,
            &rig,
            Duration::from_secs(60),
            &SelectedCancel::new(),
        )
        .expect_err("the enabled RAM floor must fail closed");
        let RunnerRefusal::NotStarted(reason) = refusal else {
            panic!("expected a pre-launch refusal, got {refusal:?}");
        };
        assert!(reason.contains(expected), "{reason}");
        assert!(!rig.home.join("recipe-started").exists());
    }
}

#[test]
fn configured_builder_disk_and_load_floors_refuse_before_recipe_launch() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    for (awk_body, config, expected) in [
        (
            "#!/bin/sh\ncase \"$*\" in *NR==2*) echo 'FREE_KB 1';; *) exit 0;; esac\n",
            EnvBuilderConfig {
                min_free_disk_mib: 8,
                ..Default::default()
            },
            "free disk 0 MiB is below",
        ),
        (
            "#!/bin/sh\ncase \"$*\" in *LOAD1*) echo 'LOAD1 6.0';; *) exit 0;; esac\n",
            EnvBuilderConfig {
                min_free_disk_mib: 0,
                max_load: 6.0,
                ..Default::default()
            },
            "one-minute load 6.000 is at or above the 6.000 limit",
        ),
    ] {
        let rig = Rig::new("#!/bin/sh\ntouch \"$HOME/recipe-started\"\n");
        write_exec(&rig.home.join(".cargo/bin/awk"), awk_body);
        let runner = rig.runner().with_builder_config(config);
        let refusal = submit(
            &runner,
            &rig,
            Duration::from_secs(60),
            &SelectedCancel::new(),
        )
        .expect_err("the enabled builder floor must fail closed");
        let RunnerRefusal::NotStarted(reason) = refusal else {
            panic!("expected a pre-launch refusal, got {refusal:?}");
        };
        assert!(reason.contains(expected), "{reason}");
        assert!(!rig.home.join("recipe-started").exists());
    }
}

#[test]
fn an_unconfigured_builder_refuses_on_low_disk_and_an_explicit_zero_admits() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\ntouch \"$HOME/recipe-started\"\n");
    // 1 GiB free, below the default floor.
    write_exec(
        &rig.home.join(".cargo/bin/awk"),
        "#!/bin/sh\ncase \"$*\" in *NR==2*) echo 'FREE_KB 1048576';; *) exit 0;; esac\n",
    );
    let run = |config: EnvBuilderConfig| {
        submit(
            &rig.runner().with_builder_config(config),
            &rig,
            Duration::from_secs(60),
            &SelectedCancel::new(),
        )
    };

    let refusal = run(EnvBuilderConfig::default()).expect_err("the default disk floor refuses");
    let RunnerRefusal::NotStarted(reason) = refusal else {
        panic!("expected a pre-launch refusal, got {refusal:?}");
    };
    assert!(
        reason.contains("free disk 1024 MiB is below the 10240 MiB floor"),
        "{reason}"
    );
    assert!(reason.contains(EnvBuilderConfig::DISK_REMEDY), "{reason}");
    assert!(!rig.home.join("recipe-started").exists());

    let admitted = run(EnvBuilderConfig {
        min_free_disk_mib: 0,
        ..Default::default()
    })
    .expect("an explicit zero disables the floor");
    assert_eq!(admitted.completion, SelectedCompletion::Exited(0));
    assert!(rig.home.join("recipe-started").exists());
}

#[test]
fn the_doctor_probe_reads_the_builder() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(QUICK_CARGO);
    let report = rig.runner().check();
    assert!(
        report.reachable && report.writable && report.git && report.cargo,
        "{report:?}"
    );
    assert!(report.free_kb.is_some_and(|kb| kb > 0), "{report:?}");
}

#[allow(dead_code)]
fn _arc_is_send(runner: Arc<SshSelectedRunner>) -> Arc<dyn SelectedRunner> {
    runner
}

#[test]
fn builder_floors_default_off_and_check_nothing() {
    let limits = BuilderLimits::default();
    assert!(!limits.is_active());
    assert_eq!(limits.refusal(&GateReading::default()), None);
    assert!(!BuilderLimits::new(0, 0, 0.0).is_active());
}

#[test]
fn a_builder_below_a_floor_refuses_and_one_above_passes() {
    // 4 GiB free RAM, 10 GiB free disk, load ceiling 6.0.
    let limits = BuilderLimits::new(4096, 10240, 6.0);
    assert!(limits.is_active());
    let good = GateReading {
        free_ram_kib: Some(8 * 1024 * 1024),
        free_disk_kib: Some(20 * 1024 * 1024),
        load1: Some(1.5),
    };
    assert_eq!(limits.refusal(&good), None);

    let low_ram = GateReading {
        free_ram_kib: Some(2048 * 1024),
        ..good.clone()
    };
    let why = limits.refusal(&low_ram).expect("low RAM refuses");
    assert!(why.contains("free RAM 2048 MiB"), "{why}");

    let low_disk = GateReading {
        free_disk_kib: Some(1024 * 1024),
        ..good.clone()
    };
    assert!(limits.refusal(&low_disk).unwrap().contains("free disk"));

    let busy = GateReading {
        load1: Some(6.0),
        ..good.clone()
    };
    assert!(limits.refusal(&busy).unwrap().contains("load average"));
}

#[test]
fn an_unreadable_figure_under_a_floor_fails_closed() {
    let limits = BuilderLimits::new(4096, 0, 0.0);
    let unknown = GateReading {
        free_ram_kib: None,
        ..GateReading::default()
    };
    assert!(limits.refusal(&unknown).unwrap().contains("unknown"));
    // A floor that is not set does not need its figure.
    assert_eq!(
        limits.refusal(&GateReading {
            free_ram_kib: Some(8 * 1024 * 1024),
            ..GateReading::default()
        }),
        None
    );
}

#[test]
fn the_gate_reply_parses_each_figure_and_drops_garbage() {
    let parsed = GateReading::parse("FREE_RAM_KB 8388608\nFREE_KB 1048576\nLOAD1 2.5\n");
    assert_eq!(
        parsed,
        GateReading {
            free_ram_kib: Some(8_388_608),
            free_disk_kib: Some(1_048_576),
            load1: Some(2.5),
        }
    );
    let junk = GateReading::parse("FREE_RAM_KB many\nFREE_KB\nLOAD1 nan\n");
    assert_eq!(junk, GateReading::default());
}

/// The runner a new process gets for `thegn job attach`.
fn reopened(rig: &Rig, id: &str) -> SshSelectedRunner {
    SshSelectedRunner::from_attempt(&rig.attempts, id)
        .unwrap()
        .with_programs(rig.ssh.display().to_string(), "git")
        .with_timing(fast())
}

/// Submit with every poll dropped until contact is lost, then restore contact
/// and return the attempt id.
fn lose_contact(rig: &Rig) -> String {
    rig.drop_poll_replies();
    let mut timing = fast();
    timing.lost_contact = Duration::from_millis(200);
    let runner = rig
        .runner()
        .with_attempt_dir(rig.attempts.join("demo"))
        .with_timing(timing);
    let result = submit(
        &runner,
        rig,
        Duration::from_secs(60),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result.attempt_id.expect("attempt id");
    assert!(
        result.log_tail.contains(&format!("thegn job attach {id}")),
        "{}",
        result.log_tail
    );
    std::fs::remove_file(rig.home.join("drop-poll")).unwrap();
    id
}

#[test]
fn lost_contact_leaves_the_job_running_and_attach_returns_its_result() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new(
        "#!/bin/sh\necho before\nwhile [ ! -e \"$HOME/go\" ]; do sleep 0.1; done\n\
         echo after-reconnect\nexit 7\n",
    );
    let id = lose_contact(&rig);
    let remote = rig.base().join("runs/demo").join(&id);
    assert!(!remote.join("cancel").exists(), "the job was not stopped");
    assert!(!remote.join("exit").exists(), "the job is still running");
    std::fs::write(rig.home.join("go"), "").unwrap();
    let (result, deadline_secs) = reopened(&rig, &id)
        .attach(&id, &SelectedCancel::new())
        .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(7));
    assert!(
        result.log_tail.contains("after-reconnect"),
        "{}",
        result.log_tail
    );
    assert_eq!(deadline_secs, 60);
}

#[test]
fn attach_reads_an_exit_file_and_then_the_recorded_outcome() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nexit 3\n");
    let id = lose_contact(&rig);
    let exit = rig.base().join("runs/demo").join(&id).join("exit");
    let until = Instant::now() + Duration::from_secs(30);
    while !exit.is_file() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (result, _) = reopened(&rig, &id)
        .attach(&id, &SelectedCancel::new())
        .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Exited(3));
    // The builder is gone; the recorded outcome still answers.
    write_exec(&rig.ssh, "#!/bin/sh\nexit 255\n");
    let (again, _) = reopened(&rig, &id)
        .attach(&id, &SelectedCancel::new())
        .unwrap();
    assert_eq!(again.completion, SelectedCompletion::Exited(3));
}

#[test]
fn attach_refuses_an_unknown_or_path_like_attempt_id() {
    let dir = TempDir::new().unwrap();
    for id in ["", "../x", "-1", "0001-a-0"] {
        assert!(
            SshSelectedRunner::from_attempt(dir.path(), id).is_err(),
            "{id:?}"
        );
    }
}

#[test]
fn old_attempt_files_are_pruned_and_recent_ones_kept() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("0001-a-0.json");
    let other = dir.path().join("notes.txt");
    std::fs::write(&file, "{}").unwrap();
    std::fs::write(&other, "keep").unwrap();
    let day = Duration::from_secs(86_400);
    let now = std::time::SystemTime::now();
    // Unreadable as an attempt, so it counts as pending.
    prune_attempts(dir.path(), now + day * 8);
    assert!(file.is_file());
    prune_attempts(dir.path(), now + day * 31);
    assert!(!file.exists());
    assert!(other.is_file());

    // A recorded outcome expires sooner.
    let rig = Rig::new(QUICK_CARGO);
    let attempt = SshAttempt {
        attempt_id: "0002-a-0".to_owned(),
        runner: "ssh-mac-builder".to_owned(),
        project: "demo".to_owned(),
        target: Rig::target(None),
        target_key: "demo-mac-builder".to_owned(),
        remote_id: "0002-a-0".to_owned(),
        recipe: Recipe::CargoBuild,
        source: rig.digest(),
        outcome: Some("exited:0".to_owned()),
        deadline_secs: None,
        deadline_at_ms: None,
        stop_reason: None,
    };
    rig.runner().save_attempt(&attempt).unwrap();
    let recorded = rig.attempts.join("0002-a-0.json");
    let now = std::time::SystemTime::now();
    prune_attempts(&rig.attempts, now + day * 6);
    assert!(recorded.is_file());
    prune_attempts(&rig.attempts, now + day * 8);
    assert!(!recorded.exists());
}

#[test]
fn attaching_to_a_dead_job_stays_indeterminate() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nsleep 60\n");
    let id = lose_contact(&rig);
    let run = rig.base().join("runs/demo").join(&id);
    let pid = std::fs::read_to_string(run.join("pid")).unwrap();
    let signal = |script: &str| {
        std::process::Command::new("sh")
            .args(["-c", script, "t", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(signal("kill -KILL \"-$1\""));
    let until = Instant::now() + Duration::from_secs(30);
    while signal("kill -0 \"$1\"") && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!run.join("exit").exists());
    for _ in 0..2 {
        let (result, _) = reopened(&rig, &id)
            .attach(&id, &SelectedCancel::new())
            .unwrap();
        assert_eq!(result.completion, SelectedCompletion::Indeterminate);
        let record = reopened(&rig, &id).load_attempt(&id).unwrap();
        assert!(record.outcome.is_none());
    }
    assert!(run.join("cancelled").is_file(), "the sweep left its marker");
}

#[test]
fn attach_reports_a_lost_deadline_stop_as_a_timeout() {
    if cfg!(windows) {
        return; // the fake builder is a POSIX sh script
    }
    let rig = Rig::new("#!/bin/sh\nsleep 60\n");
    rig.drop_stop_and_poll_replies();
    let runner = rig.runner().with_attempt_dir(rig.attempts.join("demo"));
    let result = submit(
        &runner,
        &rig,
        Duration::from_secs(2),
        &SelectedCancel::new(),
    )
    .unwrap();
    assert_eq!(result.completion, SelectedCompletion::Indeterminate);
    let id = result.attempt_id.expect("attempt id");
    std::fs::rename(rig.ssh.with_file_name("ssh-real"), &rig.ssh).unwrap();
    let (result, deadline_secs) = reopened(&rig, &id)
        .attach(&id, &SelectedCancel::new())
        .unwrap();
    assert_eq!(result.completion, SelectedCompletion::TimedOut);
    assert_eq!(deadline_secs, 2);
}
