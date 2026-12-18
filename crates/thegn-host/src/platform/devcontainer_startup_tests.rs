//! Private startup workers and inert executables. No production controller reset.
use super::*;
use std::path::Path;
#[cfg(unix)]
use std::sync::Condvar;
use std::sync::atomic::AtomicUsize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Point {
    OwnerStarted,
    BeforeOwnerInstall,
    BeforePrepare,
    BeforeSpawnClaim,
    SpawnClaimed,
    Spawned,
    ReaderStarted,
    BeforeReady,
}

type Callback = dyn Fn(Point) + Send + Sync;
#[derive(Default)]
pub(super) struct Hooks {
    pub owner_failure: AtomicBool,
    pub reader_failure: AtomicBool,
    pub read_failure: AtomicBool,
    pub wait_failure: AtomicBool,
    pub wait_unknown_failure: AtomicBool,
    pub native_wait_calls: AtomicUsize,
    #[cfg(unix)]
    cleanup_wait_calls: AtomicUsize,
    pub panic_after_insert: AtomicBool,
    pub wait_calls: AtomicUsize,
    pub spawn_calls: AtomicUsize,
    callback: Mutex<Option<Arc<Callback>>>,
    #[cfg(unix)]
    gates: Mutex<Vec<Arc<Gate>>>,
    #[cfg(unix)]
    directory: Mutex<Option<Arc<tempfile::TempDir>>>,
    #[cfg(unix)]
    fixture_retention: Mutex<Option<Arc<Operation>>>,
    #[cfg(unix)]
    fixture_wait_uncertain: AtomicBool,
}
impl Hooks {
    pub fn at(&self, point: Point) {
        let callback = self.callback.lock().unwrap().clone();
        if let Some(callback) = callback {
            callback(point);
        }
    }
    #[cfg(unix)]
    fn hold(&self, point: Point) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        self.gates.lock().unwrap().push(gate.clone());
        let retained = gate.clone();
        *self.callback.lock().unwrap() = Some(Arc::new(move |observed| {
            if point == observed {
                retained.wait();
            }
        }));
        gate
    }
    #[cfg(unix)]
    fn release(&self) {
        for gate in self.gates.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            gate.release();
        }
    }
}

#[cfg(unix)]
#[derive(Default)]
struct Gate {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}
#[cfg(unix)]
impl Gate {
    fn wait(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |s| !s.1)
            .unwrap();
        assert!(state.1, "private fixture release was not delivered");
    }
    fn entered(&self) {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            // Generous: the worker probes and prepares before most barriers,
            // which can take seconds on a loaded host. A pass returns at once.
            .wait_timeout_while(state, Duration::from_secs(30), |s| !s.0)
            .unwrap();
        assert!(state.0, "production worker did not reach fixture barrier");
    }
    fn release(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.changed.notify_all();
    }
}

/// Older direct-up tests intentionally did not run a --version probe. Retain
/// that scope while exercising the actual owned startup/capture worker.
#[cfg(unix)]
struct ReadyCli(super::super::CliProvider);
#[cfg(unix)]
impl DevcontainerProvider for ReadyCli {
    fn probe(&self) -> super::super::ProbeReport {
        super::super::ProbeReport {
            state: super::super::ProbeState::Ready,
            executable: None,
            version: None,
            reason: None,
        }
    }
    fn prepare_start(
        &self,
        input: crate::devcontainer_provider::ProviderStartInput<'_>,
    ) -> anyhow::Result<PreparedStartup> {
        self.0.prepare_start(input)
    }
    fn verify_start(
        &self,
        handle: &mut super::super::DevcontainerHandle,
        stdout: &[u8],
        oversized: bool,
        failed_up: bool,
    ) -> super::super::StartupVerification {
        self.0.verify_start(handle, stdout, oversized, failed_up)
    }
    fn exec_argv(
        &self,
        handle: &super::super::DevcontainerHandle,
        command: &str,
    ) -> anyhow::Result<Vec<String>> {
        self.0.exec_argv(handle, command)
    }
}

#[cfg(unix)]
struct RejectedAfterCleanup(super::super::CliProvider);
#[cfg(unix)]
impl DevcontainerProvider for RejectedAfterCleanup {
    fn probe(&self) -> super::super::ProbeReport {
        self.0.probe()
    }
    fn prepare_start(
        &self,
        input: crate::devcontainer_provider::ProviderStartInput<'_>,
    ) -> anyhow::Result<PreparedStartup> {
        self.0.prepare_start(input)
    }
    fn verify_start(
        &self,
        _handle: &mut super::super::DevcontainerHandle,
        _stdout: &[u8],
        _oversized: bool,
        _failed_up: bool,
    ) -> super::super::StartupVerification {
        super::super::StartupVerification::Rejected(
            "fixture mismatch was removed successfully".into(),
        )
    }
    fn exec_argv(
        &self,
        handle: &super::super::DevcontainerHandle,
        command: &str,
    ) -> anyhow::Result<Vec<String>> {
        self.0.exec_argv(handle, command)
    }
}

#[cfg(unix)]
pub(crate) struct OwnedFixture {
    controller: Arc<StartupController>,
    sessions: Arc<SessionMap>,
    workspace: PathBuf,
    config_path: PathBuf,
    config_identity: thegn_core::devcontainer_select::SelectedIdentity,
    digest: [u8; 32],
    content: Vec<u8>,
    env: Vec<(String, String)>,
    endpoint: crate::devcontainer_provider::OciEndpoint,
    releases: Vec<PathBuf>,
    cleanup_timeout: Duration,
}
#[cfg(unix)]
impl OwnedFixture {
    pub(crate) fn up(
        directory: Arc<tempfile::TempDir>,
        executable: PathBuf,
        config_path: &Path,
        digest: [u8; 32],
        content: &[u8],
        env: &[(String, String)],
    ) -> Self {
        let fixture = Self::with_factory(
            directory.path(),
            config_path,
            digest,
            content,
            env,
            Arc::new(move || {
                Arc::new(ReadyCli(super::super::CliProvider::with_executable(
                    &executable,
                )))
            }),
        );
        *fixture.controller.hooks.directory.lock().unwrap() = Some(directory);
        fixture
    }
    fn with_factory(
        workspace: &Path,
        config_path: &Path,
        digest: [u8; 32],
        content: &[u8],
        env: &[(String, String)],
        factory: Arc<Factory>,
    ) -> Self {
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        let mut controller = StartupController::new(factory);
        controller.test_sessions = Some(sessions.clone());
        Self {
            controller: Arc::new(controller),
            sessions,
            workspace: workspace.to_owned(),
            config_path: config_path.to_owned(),
            config_identity: thegn_core::devcontainer_select::capture_selected_identity(
                workspace,
                config_path,
            )
            .unwrap(),
            digest,
            content: content.to_vec(),
            env: env.to_vec(),
            endpoint: crate::devcontainer_provider::OciEndpoint {
                executable: workspace.join("fake-engine"),
                context: crate::devcontainer_provider::OciEndpointContext::Local,
            },
            releases: Vec::new(),
            cleanup_timeout: Duration::from_secs(5),
        }
    }
    fn inputs(&self) -> StartInputs<'_> {
        StartInputs {
            endpoint: &self.endpoint,
            workspace: &self.workspace,
            config_path: &self.config_path,
            config_identity: &self.config_identity,
            digest: &self.digest,
            content: &self.content,
            env: &self.env,
        }
    }
    fn pending(&self, timeout: Duration) -> Result<PendingSession, StartFailure> {
        self.controller.start(self.inputs(), timeout)
    }
    pub(crate) fn start(&self) -> Result<DevcontainerSession, StartFailure> {
        self.pending(Duration::from_secs(3))?
            .publish_into("fixture", &self.sessions)?;
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get("fixture")
            .unwrap()
            .clone())
    }
    fn operation(&self) -> Arc<Operation> {
        self.controller
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .unwrap()
            .clone()
    }
    fn release(&self) -> Result<(), &'static str> {
        self.controller.hooks.release();
        let mut result = Ok(());
        for path in &self.releases {
            if std::fs::write(path, b"released").is_err() {
                result = Err("owned fixture release-file write failed");
            }
        }
        result
    }
    fn finish_inner(&self) -> Result<(), &'static str> {
        let released = self.release();
        let operation = self
            .controller
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(operation) = operation else {
            return released;
        };
        operation.held(StartReason::Abandoned);
        let result = finish_operation(&operation, self.cleanup_timeout).and(released);
        if result.is_err() {
            retain_fixture(&operation);
        }
        result
    }
    fn finish(&self) {
        if let Err(reason) = self.finish_inner() {
            panic!("{reason}; exact fixture custody and directory retained");
        }
    }
}
#[cfg(unix)]
impl Drop for OwnedFixture {
    fn drop(&mut self) {
        // During another assertion's unwind, retain the whole operation
        // without a second panic. Normal cleanup failure still fails test.
        if let Err(reason) = self.finish_inner()
            && !std::thread::panicking()
        {
            panic!("{reason}; exact fixture custody and directory retained");
        }
    }
}

#[cfg(unix)]
fn retain_fixture(operation: &Arc<Operation>) {
    // Deliberate TEST-ONLY fixed self-retention: no global leak list. It also
    // holds Hooks' real Arc<TempDir>. Only proved settlement below clears it.
    let mut retained = operation
        .hooks
        .fixture_retention
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if retained.is_none() {
        *retained = Some(operation.clone());
    }
}
#[cfg(unix)]
fn finish_operation(operation: &Arc<Operation>, timeout: Duration) -> Result<(), &'static str> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("invalid fixture cleanup deadline")?;
    loop {
        if operation
            .hooks
            .fixture_wait_uncertain
            .load(Ordering::Acquire)
        {
            return Err("fixture wait identity uncertain; no retry");
        }
        let owner_done = operation
            .owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(JoinHandle::is_finished);
        if owner_done {
            let mut parked = operation.parked.lock().unwrap_or_else(|e| e.into_inner());
            let mut settled = true;
            if let Some(resources) = parked.as_mut() {
                if resources.wait_uncertain && !operation.hooks.wait_failure.load(Ordering::Acquire)
                {
                    operation
                        .hooks
                        .fixture_wait_uncertain
                        .store(true, Ordering::Release);
                    return Err(
                        "native wait identity uncertain; fixture must retain without another wait",
                    );
                }
                if let Some(child) = resources.child.as_mut() {
                    // Synthetic wait-failure fixtures still own the exact Child.
                    // This fixture cleanup is separate from production's sole wait.
                    operation
                        .hooks
                        .cleanup_wait_calls
                        .fetch_add(1, Ordering::AcqRel);
                    match child.try_wait() {
                        Ok(Some(_)) => {}
                        Ok(None) => settled = false,
                        Err(_) => {
                            operation
                                .hooks
                                .fixture_wait_uncertain
                                .store(true, Ordering::Release);
                            return Err("fixture child cleanup wait failed");
                        }
                    }
                }
                if let Some(reader) = resources.reader.as_ref() {
                    settled &= reader.is_finished();
                }
                if settled && let Some(reader) = resources.reader.take() {
                    match reader.join() {
                        Ok(completion) => resources.read = Some(completion),
                        Err(payload) => {
                            *operation
                                .unexpected_panic
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(payload);
                            operation
                                .hooks
                                .fixture_wait_uncertain
                                .store(true, Ordering::Release);
                            return Err("fixture reader unexpectedly panicked");
                        }
                    }
                }
            }
            drop(parked);
            if settled {
                if let Some(owner) = operation
                    .owner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    && let Err(payload) = owner.join()
                {
                    *operation
                        .unexpected_panic
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(payload);
                    operation
                        .hooks
                        .fixture_wait_uncertain
                        .store(true, Ordering::Release);
                    return Err("fixture owner unexpectedly panicked");
                }
                // No unfinished handle/resource was taken while polling. Leave
                // settled resources in their fixed cell until ordinary owned
                // fixture disposal, after its registered Drop gates are released.
                drop(
                    operation
                        .hooks
                        .fixture_retention
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take(),
                );
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err("owned fixture cleanup deadline expired");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

thread_local! {
    static ACTIVE: std::cell::RefCell<Option<(PathBuf, Arc<StartupController>, Duration)>> = const { std::cell::RefCell::new(None) };
}
pub(super) fn override_for(workspace: &Path) -> Option<(Arc<StartupController>, Duration)> {
    ACTIVE.with(|active| {
        active
            .borrow()
            .as_ref()
            .filter(|(path, _, _)| path == workspace)
            .map(|(_, controller, timeout)| (controller.clone(), *timeout))
    })
}
#[cfg(unix)]
struct AgentScope(Option<(PathBuf, Arc<StartupController>, Duration)>);
#[cfg(unix)]
impl Drop for AgentScope {
    fn drop(&mut self) {
        ACTIVE.with(|active| *active.borrow_mut() = self.0.take());
    }
}
#[cfg(unix)]
impl OwnedFixture {
    fn agent_scope(&self, timeout: Duration) -> AgentScope {
        AgentScope(ACTIVE.with(|active| {
            active.replace(Some((
                self.workspace.clone(),
                self.controller.clone(),
                timeout,
            )))
        }))
    }
    // This invokes the actual shipping helper. The counter is an inert test
    // continuation, paired with source proof that prepare_sandbox_env uses ?
    // on this result before any OCI path; it is not a full-agent/DB fixture.
    fn agent_decision(
        &self,
        timeout: Duration,
        fallback: &AtomicUsize,
        warnings: &mut Vec<String>,
    ) -> Result<bool, StartFailure> {
        let _scope = self.agent_scope(timeout);
        let started = crate::agent::prepare_devcontainer(
            self.inputs(),
            self.workspace.to_str().unwrap(),
            warnings,
        )?;
        if !started {
            fallback.fetch_add(1, Ordering::AcqRel);
        }
        Ok(started)
    }
}

#[test]
fn zero_timeout_refuses_before_provider_factory() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("devcontainer.json");
    std::fs::write(&config_path, b"{}").unwrap();
    let identity =
        thegn_core::devcontainer_select::capture_selected_identity(dir.path(), &config_path)
            .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let controller = StartupController::new(Arc::new(move || {
        counted.fetch_add(1, Ordering::AcqRel);
        panic!("refused request constructed a provider")
    }));
    let result = controller.start(
        StartInputs {
            endpoint: &crate::devcontainer_provider::OciEndpoint {
                executable: "fake-engine".into(),
                context: crate::devcontainer_provider::OciEndpointContext::Local,
            },
            workspace: Path::new("unused"),
            config_path: &config_path,
            config_identity: &identity,
            digest: &[0; 32],
            content: b"{}",
            env: &[],
        },
        Duration::ZERO,
    );
    assert!(matches!(
        result,
        Err(StartFailure::NotStarted(StartReason::Deadline))
    ));
    assert_eq!(calls.load(Ordering::Acquire), 0);
    assert!(controller.slot.lock().unwrap().is_none());
}

fn summary(stderr: &[u8]) -> String {
    let mut diagnostic = Diagnostic::default();
    diagnostic.summarize(stderr);
    String::from_utf8(diagnostic.bytes[..diagnostic.len].to_vec()).unwrap()
}

#[test]
fn diagnostic_skips_banner_and_blank_lines_and_strips_control_bytes() {
    // Previously only the first line was kept: a banner hid the error and a
    // leading blank line produced no diagnostic at all.
    assert_eq!(
        summary(b"[1 ms] @devcontainers/cli 0.70.0\nError: image not found\n"),
        "Error: image not found"
    );
    assert_eq!(summary(b"\n\nprovider broke\n"), "provider broke");
    assert_eq!(
        summary(b"warming up\nERROR pull denied\ncleanup done\n"),
        "ERROR pull denied"
    );
    assert_eq!(summary(b"step one\nstep two\n\n"), "step two");
    assert_eq!(summary(b"provider broke\n\x1b[0m\n"), "provider broke");
    assert_eq!(
        summary(b"\x1b[31mError:\x1b[0m bad\tconfig\r\n"),
        "Error: badconfig"
    );
    assert_eq!(
        summary("\u{009b}31mprovider\u{0085} broke\u{009d}0;hidden title\u{0007}".as_bytes()),
        "provider broke"
    );
    assert_eq!(
        summary(b"provider broke\x1b]0;hidden title\x07"),
        "provider broke"
    );
    assert_eq!(summary(b"\r\n \x1b[0m\n"), "");
    let long = [b'x'; 2048];
    assert_eq!(summary(&long).len(), 512);
}

#[test]
fn nonzero_display_prints_exit_integer_or_signal_not_debug_option() {
    let mut diagnostic = Diagnostic {
        exit_code: Some(23),
        ..Diagnostic::default()
    };
    let text = StartFailure::HeldUnknown(StartReason::Nonzero, Arc::new(diagnostic)).to_string();
    assert!(text.contains("up failed with exit code 23"), "{text}");
    assert!(!text.contains("Some("), "{text}");
    diagnostic.exit_code = None;
    let text = StartFailure::HeldUnknown(StartReason::Nonzero, Arc::new(diagnostic)).to_string();
    assert!(text.contains("up was terminated by a signal"), "{text}");
    assert!(!text.contains("None"), "{text}");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A short caller deadline can return while the owned worker is still
    /// probing or spawning (slow on a loaded macOS host). Wait for the fixture's
    /// observable side effect instead of assuming it already happened.
    fn eventually_exists(path: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.exists() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    struct Harness {
        fixture: OwnedFixture,
        directory: Arc<tempfile::TempDir>,
    }
    fn tool(name: &str) -> PathBuf {
        let path = PathBuf::from(
            thegn_core::util::which_path(name)
                .unwrap_or_else(|| panic!("Unix fixture requires {name}")),
        );
        let lexical = if path.is_absolute() {
            path
        } else {
            std::env::current_dir().unwrap().join(path)
        };
        assert!(lexical.canonicalize().unwrap().is_file());
        lexical
    }
    fn harness(body: &str) -> Harness {
        let directory = Arc::new(tempfile::tempdir().unwrap());
        let workspace = directory.path();
        let script = workspace.join("devcontainer");
        let config = workspace.join("devcontainer.json");
        let release = workspace.join("release");
        let content = b"{\"image\":\"fixture\"}";
        std::fs::write(&config, content).unwrap();
        std::fs::write(
            workspace.join("merged.json"),
            r#"{"configuration":{"image":"fixture"},"mergedConfiguration":{"image":"fixture","init":true}}"#,
        )
        .unwrap();
        let digest = super::super::super::config_digest(&config).unwrap();
        std::fs::write(
            &script,
            format!(
                "#!{}\nif [ \"$1\" = --version ]; then printf '0.70.0\\n'; exit 0; fi\nif [ \"$1\" = read-configuration ]; then [ \"$2\" = --include-merged-configuration ] && [ \"$3\" = --docker-path ] && [ \"$4\" = \"{}\" ] && [ \"$5\" = --workspace-folder ] && [ \"$7\" = --config ] || exit 90; printf 'preflight %s %s\\n' \"$HOME\" \"$XDG_RUNTIME_DIR\" >> \"$6/env-values\"; if [ -f \"$6/unsupported\" ]; then printf 'unknown option\\n' >&2; exit 2; fi; if [ -f \"$6/oversized\" ]; then head -c 1048577 /dev/zero; exit 0; fi; cat \"$6/merged.json\"; exit 0; fi\n[ \"$#\" = 9 ] && [ \"$1\" = up ] && [ \"$2\" = --docker-path ] && [ \"$3\" = \"{}\" ] && [ \"$4\" = --workspace-folder ] && [ \"$6\" = --config ] && [ \"$8\" = --id-label ] || exit 91\n[ -f \"$7\" ] || exit 92\nprintf 'up\\n' >> \"$5/starts\"\nprintf 'up %s %s\\n' \"$HOME\" \"$XDG_RUNTIME_DIR\" >> \"$5/env-values\"\n( {body} ); result=$?; if [ \"$result\" = 0 ]; then printf '{{\"containerId\":\"{}\"}}'; fi; exit \"$result\"\n",
                tool("sh").display(),
                workspace.join("fake-engine").display(),
                workspace.join("fake-engine").display(),
                "0123456789abcdef".repeat(4)
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let engine = workspace.join("fake-engine");
        let id = "0123456789abcdef".repeat(4);
        let engine_script = format!(
            r#"#!{}
if [ "$1" = info ]; then exit 0; fi
if [ "$1" = ps ]; then printf 'ps %s\n' "$*" >> "{}/engine.log"; printf 'inspect-owner %s %s\n' "$HOME" "$XDG_RUNTIME_DIR" >> "{}/env-values"; echo {}; exit 0; fi
if [ "$1" = container ]; then
  printf 'container %s\n' "$*" >> "{}/engine.log"
  printf 'inspect %s %s\n' "$HOME" "$XDG_RUNTIME_DIR" >> "{}/env-values"
  if [ -f "{}/mismatch" ]; then
    printf '%s' '[{{"Id":"{}","HostConfig":{{"Privileged":true,"CapAdd":[],"SecurityOpt":[],"Devices":[],"DeviceRequests":[],"DeviceCgroupRules":[],"Init":null,"PidMode":"","IpcMode":"private","NetworkMode":"bridge","UsernsMode":"","UTSMode":""}},"Mounts":[]}}]'
  else
    printf '%s' '[{{"Id":"{}","HostConfig":{{"Privileged":false,"CapAdd":[],"SecurityOpt":[],"Devices":[],"DeviceRequests":[],"DeviceCgroupRules":[],"Init":null,"PidMode":"","IpcMode":"private","NetworkMode":"bridge","UsernsMode":"","UTSMode":""}},"Mounts":[]}}]'
  fi
  exit 0
fi
if [ "$1" = rm ]; then printf '%s\n' "$*" >> "{}/engine.log"; printf 'remove %s %s\n' "$HOME" "$XDG_RUNTIME_DIR" >> "{}/env-values"; if [ -f "{}/rm-fails" ]; then exit 37; fi; exit 0; fi
exit 1
"#,
            tool("sh").display(),
            workspace.display(),
            workspace.display(),
            id,
            workspace.display(),
            workspace.display(),
            workspace.display(),
            id,
            id,
            workspace.display(),
            workspace.display(),
            workspace.display()
        );
        std::fs::write(&engine, engine_script).unwrap();
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Pay the first exec of the freshly written script (slow on macOS) before any
        // caller deadline starts.
        #[expect(
            clippy::disallowed_methods,
            reason = "test-only warm-up of a local fixture script, never on the event loop"
        )]
        let warm = || {
            std::process::Command::new(&script)
                .arg("--version")
                .output()
        };
        // A sibling test thread's fork can inherit this script's just-closed
        // write descriptor until that child execs, so the first exec may see
        // ETXTBSY under parallel `cargo test`. Retry briefly; that window is
        // over before any caller deadline below starts.
        let busy_deadline = Instant::now() + Duration::from_secs(10);
        let warmed = loop {
            match warm() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && Instant::now() < busy_deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => break result.unwrap(),
            }
        };
        assert!(warmed.status.success());
        let env = vec![
            ("FIXTURE_RELEASE".into(), release.display().to_string()),
            ("FIXTURE_SLEEP".into(), tool("sleep").display().to_string()),
        ];
        let executable = script.clone();
        let mut fixture = OwnedFixture::with_factory(
            workspace,
            &config,
            digest,
            content,
            &env,
            Arc::new(move || {
                Arc::new(super::super::super::CliProvider::with_executable(
                    &executable,
                ))
            }),
        );
        fixture.releases.push(release);
        *fixture.controller.hooks.directory.lock().unwrap() = Some(directory.clone());
        Harness { fixture, directory }
    }
    fn assert_exact_inspect_then_remove(directory: &Path, id: &str) {
        let log = std::fs::read_to_string(directory.join("engine.log")).unwrap();
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 3, "{log}");
        assert!(lines[0].starts_with("ps -aq --filter label=thegn.owner="));
        assert_eq!(lines[1], format!("container inspect {id}"));
        assert_eq!(lines[2], format!("rm -f {id}"));
    }
    struct CountedCli {
        inner: super::super::super::CliProvider,
        dropped: Arc<Mutex<Vec<std::thread::ThreadId>>>,
        gate: Arc<Gate>,
    }
    impl Drop for CountedCli {
        fn drop(&mut self) {
            self.dropped
                .lock()
                .unwrap()
                .push(std::thread::current().id());
            self.gate.wait();
        }
    }
    impl DevcontainerProvider for CountedCli {
        fn probe(&self) -> super::super::super::ProbeReport {
            self.inner.probe()
        }
        fn prepare_start(
            &self,
            input: crate::devcontainer_provider::ProviderStartInput<'_>,
        ) -> anyhow::Result<PreparedStartup> {
            self.inner.prepare_start(input)
        }
        fn verify_start(
            &self,
            handle: &mut super::super::super::DevcontainerHandle,
            stdout: &[u8],
            oversized: bool,
            failed_up: bool,
        ) -> super::super::super::StartupVerification {
            self.inner
                .verify_start(handle, stdout, oversized, failed_up)
        }
        fn exec_argv(
            &self,
            handle: &super::super::super::DevcontainerHandle,
            command: &str,
        ) -> anyhow::Result<Vec<String>> {
            self.inner.exec_argv(handle, command)
        }
    }
    struct DropEvidence {
        calls: Arc<AtomicUsize>,
        dropped: Arc<Mutex<Vec<std::thread::ThreadId>>>,
        gate: Arc<Gate>,
    }
    fn count_provider(h: &mut Harness) -> DropEvidence {
        let calls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        h.fixture
            .controller
            .hooks
            .gates
            .lock()
            .unwrap()
            .push(gate.clone());
        let counted = calls.clone();
        let drops = dropped.clone();
        let release = gate.clone();
        let executable = h.directory.path().join("devcontainer");
        Arc::get_mut(&mut h.fixture.controller).unwrap().factory = Arc::new(move || {
            counted.fetch_add(1, Ordering::AcqRel);
            Arc::new(CountedCli {
                inner: super::super::super::CliProvider::with_executable(&executable),
                dropped: drops.clone(),
                gate: release.clone(),
            })
        });
        DropEvidence {
            calls,
            dropped,
            gate,
        }
    }

    /// Caller deadline for fixtures whose child (or barrier) is held until
    /// release, so the deadline always expires. It must outlast the worker's
    /// startup path (owner thread at Utility QoS, `--version` probe, config
    /// snapshot): production refuses a spawn claimed after the deadline, and on
    /// a loaded macOS host that path alone exceeded the old 150-400 ms values.
    const HELD_DEADLINE: Duration = Duration::from_secs(3);
    const HOLD: &str = "while [ ! -f \"$FIXTURE_RELEASE\" ]; do \"$FIXTURE_SLEEP\" 0.01; done";
    fn assert_held(
        result: Result<PendingSession, StartFailure>,
        reason: StartReason,
    ) -> StartFailure {
        match result {
            Err(error @ StartFailure::HeldUnknown(actual, _)) => {
                assert_eq!(actual, reason);
                error
            }
            Err(other) => panic!("unexpected failure: {other}"),
            Ok(_) => panic!("unresolved fixture produced success"),
        }
    }

    #[test]
    fn real_startup_captures_valid_stdout_and_exact_stderr_bound() {
        for stderr in [0, STDERR_LIMIT] {
            let h = harness(&format!(
                "i=0; while [ $i -lt {} ]; do printf '%0512d' 0 >&2; i=$((i+1)); done",
                stderr / 512
            ));
            let session = h.fixture.start().unwrap();
            let argv = session.exec_argv("printf fixture").unwrap();
            assert!(argv.contains(&"exec".to_string()));
            assert_eq!(
                session.handle.endpoint.executable,
                h.directory.path().join("fake-engine")
            );
            assert_eq!(
                session.handle.endpoint.context,
                crate::devcontainer_provider::OciEndpointContext::Local
            );
            assert!(session.handle.config_snapshot.path().exists());
            assert_eq!(
                std::fs::read_to_string(session.handle.config_snapshot.path()).unwrap(),
                r#"{"image":"fixture"}"#
            );
            assert_eq!(
                std::fs::read_to_string(h.directory.path().join("starts")).unwrap(),
                "up\n"
            );
            h.fixture.finish();
            assert!(h.fixture.operation().clean.load(Ordering::Acquire));
        }
    }

    #[test]
    fn merged_privilege_preflight_refuses_before_up() {
        let h = harness("exit 0");
        std::fs::write(
            h.directory.path().join("merged.json"),
            r#"{"configuration":{"features":{"example/feature:1":{}}},"mergedConfiguration":{"privileged":true}}"#,
        )
        .unwrap();
        assert!(matches!(
            h.fixture.pending(Duration::from_secs(3)),
            Err(StartFailure::NotStarted(StartReason::Preparation))
        ));
        assert!(!h.directory.path().join("starts").exists());
    }

    #[test]
    fn malformed_or_incomplete_merged_preflight_refuses_before_up() {
        for response in ["not-json", r#"{"configuration":{}}"#] {
            let h = harness("exit 0");
            std::fs::write(h.directory.path().join("merged.json"), response).unwrap();
            assert!(matches!(
                h.fixture.pending(Duration::from_secs(3)),
                Err(StartFailure::NotStarted(StartReason::Preparation))
            ));
            assert!(!h.directory.path().join("starts").exists());
        }
    }

    #[test]
    fn unsupported_merge_flag_and_oversized_output_refuse_before_up() {
        for marker in ["unsupported", "oversized"] {
            let h = harness("exit 0");
            std::fs::write(h.directory.path().join(marker), "").unwrap();
            assert!(matches!(
                h.fixture.pending(Duration::from_secs(3)),
                Err(StartFailure::NotStarted(StartReason::Preparation))
            ));
            assert!(!h.directory.path().join("starts").exists());
        }
    }

    #[test]
    fn stderr_overflow_is_held_and_does_not_admit_a_second_start() {
        let h = harness("i=0; while [ $i -lt 4097 ]; do printf '%0512d' 0 >&2; i=$((i+1)); done");
        assert_held(
            h.fixture.pending(Duration::from_secs(3)),
            StartReason::Overflow,
        );
        assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
        h.fixture.finish();
        let operation = h.fixture.operation();
        assert_eq!(operation.state.load(Ordering::Acquire), HELD);
        assert_eq!(
            std::fs::read_to_string(h.directory.path().join("starts")).unwrap(),
            "up\n"
        );
    }

    #[test]
    fn nonzero_exit_keeps_bounded_stderr_diagnostic_and_resource_marker() {
        let h =
            harness("printf created > \"$5/resource\"; printf 'provider broke\\n' >&2; exit 23");
        let error = assert_held(
            h.fixture.pending(Duration::from_secs(3)),
            StartReason::Nonzero,
        );
        assert!(error.to_string().contains("provider broke"));
        assert!(error.to_string().contains("failed with exit code 23"));
        assert!(!error.to_string().contains("Some("));
        assert!(h.directory.path().join("resource").exists());
        assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
    }

    #[test]
    fn hung_leader_and_nonzero_inherited_stderr_respect_the_caller_deadline() {
        for inherited in [false, true] {
            let body = if inherited {
                format!("({HOLD}) &\nprintf 'created\\n' > \"$5/resource\"; exit 23")
            } else {
                format!("printf 'created\\n' > \"$5/resource\"; {HOLD}")
            };
            let h = harness(&body);
            let before = Instant::now();
            assert_held(h.fixture.pending(HELD_DEADLINE), StartReason::Deadline);
            assert!(before.elapsed() < HELD_DEADLINE + Duration::from_secs(2));
            assert!(
                eventually_exists(&h.directory.path().join("resource")),
                "deadline fixture never actually spawned"
            );
            let operation = h.fixture.operation();
            assert!(
                operation
                    .retained
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .handle
                    .config_snapshot
                    .path()
                    .exists()
            );
            assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
            h.fixture.finish();
            assert_eq!(operation.state.load(Ordering::Acquire), HELD);
            assert!(!operation.clean.load(Ordering::Acquire));
        }
    }

    #[test]
    fn dropped_success_and_immediate_post_insert_unwind_keep_custody() {
        let h = harness("exit 0");
        let pending = h.fixture.pending(Duration::from_secs(3)).unwrap();
        let operation = h.fixture.operation();
        drop(pending);
        assert_eq!(operation.state.load(Ordering::Acquire), HELD);
        assert!(h.fixture.sessions.lock().unwrap().is_empty());
        h.fixture.finish();

        let mut previous = harness("exit 0");
        let evidence = count_provider(&mut previous);
        let old = previous.fixture.start().unwrap();
        previous.fixture.finish();
        // Stop retaining the old session in its original registry. The value
        // below is now the last provider/snapshot owner to be displaced.
        drop(previous.fixture.sessions.lock().unwrap().remove("fixture"));
        let old_snapshot = old.handle.config_snapshot.path().to_owned();
        let h = harness("exit 0");
        h.fixture
            .controller
            .hooks
            .gates
            .lock()
            .unwrap()
            .push(evidence.gate.clone());
        let pending = h.fixture.pending(Duration::from_secs(3)).unwrap();
        let operation = h.fixture.operation();
        h.fixture
            .sessions
            .lock()
            .unwrap()
            .insert("fixture".into(), old);
        h.fixture
            .controller
            .hooks
            .panic_after_insert
            .store(true, Ordering::Release);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || pending.publish_into("fixture", &h.fixture.sessions)
            ))
            .is_err()
        );
        assert_eq!(operation.state.load(Ordering::Acquire), HELD);
        assert!(operation.retired.is_poisoned());
        assert!(operation.retired.lock().unwrap_err().into_inner().is_some());
        assert!(
            h.fixture
                .sessions
                .lock()
                .unwrap_err()
                .into_inner()
                .contains_key("fixture")
        );
        assert!(old_snapshot.exists());
        assert!(
            evidence.dropped.lock().unwrap().is_empty(),
            "displaced provider destructor ran on publisher"
        );
        assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
    }

    #[test]
    fn reader_and_wait_failures_after_spawn_never_fall_back_or_repeat_wait() {
        for kind in [
            StartReason::ReaderUnavailable,
            StartReason::Read,
            StartReason::Wait,
        ] {
            let h = harness(HOLD);
            match kind {
                StartReason::ReaderUnavailable => h
                    .fixture
                    .controller
                    .hooks
                    .reader_failure
                    .store(true, Ordering::Release),
                StartReason::Read => h
                    .fixture
                    .controller
                    .hooks
                    .read_failure
                    .store(true, Ordering::Release),
                StartReason::Wait => h
                    .fixture
                    .controller
                    .hooks
                    .wait_failure
                    .store(true, Ordering::Release),
                _ => unreachable!(),
            }
            assert_held(h.fixture.pending(Duration::from_secs(2)), kind);
            let operation = h.fixture.operation();
            assert!(
                operation
                    .retained
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .handle
                    .config_snapshot
                    .path()
                    .exists()
            );
            assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
            if kind == StartReason::Wait {
                assert_eq!(
                    h.fixture
                        .controller
                        .hooks
                        .wait_calls
                        .load(Ordering::Acquire),
                    1
                );
            }
            h.fixture.finish();
            if kind == StartReason::Wait {
                assert_eq!(
                    h.fixture
                        .controller
                        .hooks
                        .wait_calls
                        .load(Ordering::Acquire),
                    1
                );
            }
        }
    }

    #[test]
    fn reservation_and_owner_launch_refuse_before_provider_construction() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let h = harness("exit 0");
        let fixture = OwnedFixture::with_factory(
            &h.fixture.workspace,
            &h.fixture.config_path,
            h.fixture.digest,
            &h.fixture.content,
            &[],
            Arc::new(move || {
                observed.fetch_add(1, Ordering::AcqRel);
                panic!("unexpected provider construction")
            }),
        );
        *fixture.controller.hooks.directory.lock().unwrap() = Some(h.directory.clone());
        fixture
            .controller
            .hooks
            .owner_failure
            .store(true, Ordering::Release);
        assert!(matches!(
            fixture.pending(Duration::from_secs(1)),
            Err(StartFailure::NotStarted(StartReason::OwnerUnavailable))
        ));
        // No owner ever ran, so nothing was started: refuse without claiming
        // that work may still be running (callers may use their fallback).
        assert!(matches!(
            fixture.pending(Duration::from_secs(1)),
            Err(StartFailure::NotStarted(StartReason::Busy))
        ));
        assert_eq!(calls.load(Ordering::Acquire), 0);
        let controller = fixture.controller.clone();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = controller.slot.lock().unwrap();
                panic!("fixture poison");
            }))
            .is_err()
        );
        assert_held(fixture.pending(Duration::from_secs(1)), StartReason::Busy);
        assert_eq!(calls.load(Ordering::Acquire), 0);
    }

    /// Probe-unavailable provider whose destructor blocks on a gate, holding
    /// the NotStarted owner between publishing NOT_STARTED and `clean`.
    struct UnreadySlowDrop(Arc<Gate>);
    impl Drop for UnreadySlowDrop {
        fn drop(&mut self) {
            self.0.wait();
        }
    }
    impl DevcontainerProvider for UnreadySlowDrop {
        fn probe(&self) -> super::super::super::ProbeReport {
            super::super::super::ProbeReport {
                state: super::super::super::ProbeState::Unavailable,
                executable: None,
                version: None,
                reason: Some("fixture unavailable".into()),
            }
        }
        fn prepare_start(
            &self,
            _: crate::devcontainer_provider::ProviderStartInput<'_>,
        ) -> anyhow::Result<PreparedStartup> {
            anyhow::bail!("unready fixture never prepares")
        }
        fn exec_argv(
            &self,
            _: &super::super::super::DevcontainerHandle,
            _: &str,
        ) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("unready fixture never executes")
        }
    }

    #[test]
    fn retry_while_not_started_owner_disposes_is_not_reported_as_held_work() {
        let mut h = harness("exit 0");
        let gate = Arc::new(Gate::default());
        h.fixture
            .controller
            .hooks
            .gates
            .lock()
            .unwrap()
            .push(gate.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let drop_gate = gate.clone();
        Arc::get_mut(&mut h.fixture.controller).unwrap().factory = Arc::new(move || {
            counted.fetch_add(1, Ordering::AcqRel);
            Arc::new(UnreadySlowDrop(drop_gate.clone()))
        });
        assert!(matches!(
            h.fixture.pending(Duration::from_secs(3)),
            Err(StartFailure::NotStarted(StartReason::ProbeUnavailable))
        ));
        // The owner now sits in provider disposal: NOT_STARTED, not yet clean.
        gate.entered();
        assert!(!h.fixture.operation().clean.load(Ordering::Acquire));
        let controller = h.fixture.controller.clone();
        let workspace = h.fixture.workspace.clone();
        let config_path = h.fixture.config_path.clone();
        let config_identity = h.fixture.config_identity.clone();
        let digest = h.fixture.digest;
        let content = h.fixture.content.clone();
        let env = h.fixture.env.clone();
        let endpoint = h.fixture.endpoint.clone();
        let retry = std::thread::spawn(move || {
            controller.start(
                StartInputs {
                    endpoint: &endpoint,
                    workspace: &workspace,
                    config_path: &config_path,
                    config_identity: &config_identity,
                    digest: &digest,
                    content: &content,
                    env: &env,
                },
                Duration::from_secs(3),
            )
        });
        match retry.join().unwrap() {
            Err(StartFailure::NotStarted(StartReason::Busy)) => {}
            Err(other) => panic!("NotStarted owner reported as: {other}"),
            Ok(_) => panic!("unready fixture produced success"),
        }
        assert_eq!(calls.load(Ordering::Acquire), 1);

        // Disposal finishing inside the bounded wait admits a fresh start.
        let releaser = gate.clone();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            releaser.release();
        });
        assert!(matches!(
            h.fixture.pending(Duration::from_secs(3)),
            Err(StartFailure::NotStarted(StartReason::ProbeUnavailable))
        ));
        release.join().unwrap();
        assert_eq!(calls.load(Ordering::Acquire), 2);
        assert!(!h.directory.path().join("starts").exists());
    }

    #[test]
    fn caller_timeout_during_preparation_prevents_late_spawn() {
        let h = harness("exit 0");
        let gate = h.fixture.controller.hooks.hold(Point::BeforePrepare);
        let result = h.fixture.pending(Duration::from_millis(100));
        gate.entered();
        assert_held(result, StartReason::Deadline);
        h.fixture.finish();
        assert!(!h.directory.path().join("starts").exists());
        assert!(h.fixture.operation().clean.load(Ordering::Acquire));
    }
    #[test]
    fn shipping_agent_startup_decision_holds_nonzero_and_inherited_pipe_without_fallback() {
        for body in [
            "printf created > \"$5/resource\"; printf 'failure\\n' >&2; exit 23".to_string(),
            format!("({HOLD}) & printf created > \"$5/resource\"; exit 23"),
        ] {
            let h = harness(&body);
            let fallback = AtomicUsize::new(0);
            let mut warnings = Vec::new();
            let result = h
                .fixture
                .agent_decision(HELD_DEADLINE, &fallback, &mut warnings);
            assert!(matches!(result, Err(StartFailure::HeldUnknown(_, _))));
            assert_eq!(fallback.load(Ordering::Acquire), 0);
            assert!(warnings.is_empty());
            assert!(eventually_exists(&h.directory.path().join("resource")));
            assert!(h.fixture.sessions.lock().unwrap().is_empty());
            let second = h
                .fixture
                .agent_decision(Duration::from_secs(1), &fallback, &mut warnings);
            assert!(matches!(
                second,
                Err(StartFailure::HeldUnknown(StartReason::Busy, _))
            ));
            assert_eq!(fallback.load(Ordering::Acquire), 0);
            assert_eq!(
                std::fs::read_to_string(h.directory.path().join("starts")).unwrap(),
                "up\n"
            );
        }
        let h = harness("exit 0");
        let missing = h.directory.path().join("absent-executable");
        let fixture = OwnedFixture::up(
            h.directory.clone(),
            missing,
            &h.fixture.config_path,
            h.fixture.digest,
            &h.fixture.content,
            &[],
        );
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !fixture
                .agent_decision(Duration::from_secs(1), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert_eq!(warnings.len(), 1);
        assert!(!h.directory.path().join("starts").exists());
    }
    #[test]
    fn shipping_agent_success_and_unavailable_probe_preserve_existing_fallback_behavior() {
        let h = harness("exit 0");
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            h.fixture
                .agent_decision(Duration::from_secs(3), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 0);
        assert!(warnings.is_empty());
        assert!(
            h.fixture
                .sessions
                .lock()
                .unwrap()
                .contains_key(h.fixture.workspace.to_str().unwrap())
        );

        let mut h = harness("exit 0");
        let missing = h.directory.path().join("missing-capability");
        Arc::get_mut(&mut h.fixture.controller).unwrap().factory =
            Arc::new(move || Arc::new(super::super::super::CliProvider::with_executable(&missing)));
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(2), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert!(
            warnings.is_empty(),
            "unavailable optional CLI previously fell through silently"
        );
        assert!(!h.directory.path().join("starts").exists());
    }

    #[test]
    fn removed_post_up_mismatch_uses_native_fallback() {
        let mut h = harness("exit 0");
        let executable = h.directory.path().join("devcontainer");
        Arc::get_mut(&mut h.fixture.controller).unwrap().factory = Arc::new(move || {
            Arc::new(RejectedAfterCleanup(
                super::super::super::CliProvider::with_executable(&executable),
            ))
        });
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(3), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Verification"));
    }

    #[test]
    fn verification_disposition_keeps_cleanup_reason_with_delayed_stderr() {
        let sleep = tool("sleep").display().to_string();
        let body =
            format!("({sleep} 0.2; printf 'late stderr failure\\n' >&2) >/dev/null & exit 0");
        let mut h = harness(&body);
        let executable = h.directory.path().join("devcontainer");
        Arc::get_mut(&mut h.fixture.controller).unwrap().factory = Arc::new(move || {
            Arc::new(RejectedAfterCleanup(
                super::super::super::CliProvider::with_executable(&executable),
            ))
        });
        assert!(matches!(
            h.fixture.pending(Duration::from_secs(3)),
            Err(StartFailure::NotStarted(StartReason::Verification))
        ));
        let operation = h.fixture.operation();
        let diagnostic = operation.diagnostic.lock().unwrap();
        let text = String::from_utf8_lossy(&diagnostic.bytes[..diagnostic.len]);
        assert!(text.contains("fixture mismatch"), "{text}");
        assert!(text.contains("late stderr failure"), "{text}");
    }

    #[test]
    fn nonzero_up_with_attributable_id_is_removed_before_native_fallback() {
        let id = "0123456789abcdef".repeat(4);
        let body = format!("printf '{{\"containerId\":\"{id}\"}}'; exit 23");
        let h = harness(&body);
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(3), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert_exact_inspect_then_remove(h.directory.path(), &id);
    }

    #[test]
    fn malformed_up_report_is_attributed_and_removed_before_fallback() {
        let h = harness("printf '%s' '{broken'; exit 0");
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(3), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert_exact_inspect_then_remove(h.directory.path(), &"0123456789abcdef".repeat(4));
    }

    #[test]
    fn inspected_privilege_mismatch_is_removed_before_native_fallback() {
        let h = harness("exit 0");
        std::fs::write(h.directory.path().join("mismatch"), "").unwrap();
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(3), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert_exact_inspect_then_remove(h.directory.path(), &"0123456789abcdef".repeat(4));
    }

    #[test]
    fn endpoint_environment_is_preserved_through_preflight_up_inspect_and_cleanup() {
        let mut h = harness("exit 0");
        let home = h.directory.path().join("fixture-home");
        let runtime = h.directory.path().join("fixture-runtime");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(h.directory.path().join("mismatch"), "").unwrap();
        h.fixture.env.extend([
            ("HOME".into(), home.display().to_string()),
            ("XDG_RUNTIME_DIR".into(), runtime.display().to_string()),
        ]);
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(3), &fallback, &mut warnings)
                .unwrap()
        );
        let expected = format!(
            "preflight {} {}\nup {} {}\ninspect-owner {} {}\ninspect {} {}\nremove {} {}\n",
            home.display(),
            runtime.display(),
            home.display(),
            runtime.display(),
            home.display(),
            runtime.display(),
            home.display(),
            runtime.display(),
            home.display(),
            runtime.display()
        );
        assert_eq!(
            std::fs::read_to_string(h.directory.path().join("env-values")).unwrap(),
            expected
        );
    }

    #[test]
    fn real_stdout_overflow_is_attributed_and_removed_before_fallback() {
        let h = harness("head -c 1048577 /dev/zero; exit 0");
        let fallback = AtomicUsize::new(0);
        let mut warnings = Vec::new();
        assert!(
            !h.fixture
                .agent_decision(Duration::from_secs(5), &fallback, &mut warnings)
                .unwrap()
        );
        assert_eq!(fallback.load(Ordering::Acquire), 1);
        assert_exact_inspect_then_remove(h.directory.path(), &"0123456789abcdef".repeat(4));
    }

    #[test]
    fn failed_cleanup_after_malformed_report_keeps_startup_held() {
        let h = harness("printf '%s' '{broken'; exit 0");
        std::fs::write(h.directory.path().join("rm-fails"), "").unwrap();
        assert_held(
            h.fixture.pending(Duration::from_secs(3)),
            StartReason::Verification,
        );
        assert_exact_inspect_then_remove(h.directory.path(), &"0123456789abcdef".repeat(4));
    }

    #[test]
    fn busy_refusal_does_not_construct_or_drop_another_provider() {
        let mut h = harness(HOLD);
        let evidence = count_provider(&mut h);
        assert_held(
            h.fixture.pending(Duration::from_millis(300)),
            StartReason::Deadline,
        );
        assert_eq!(evidence.calls.load(Ordering::Acquire), 1);
        for _ in 0..3 {
            assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
        }
        assert_eq!(evidence.calls.load(Ordering::Acquire), 1);
        assert!(evidence.dropped.lock().unwrap().is_empty());
    }

    #[test]
    fn accepted_replacement_disposes_old_provider_on_owner_before_admission_reopens() {
        let mut previous = harness("exit 0");
        let evidence = count_provider(&mut previous);
        let old = previous.fixture.start().unwrap();
        previous.fixture.finish();
        drop(previous.fixture.sessions.lock().unwrap().remove("fixture"));
        // finish releases fixture gates; close this one again before handing
        // the sole old-session owner into the new controller's private map.
        evidence.gate.state.lock().unwrap().1 = false;
        let h = harness("exit 0");
        h.fixture
            .controller
            .hooks
            .gates
            .lock()
            .unwrap()
            .push(evidence.gate.clone());
        h.fixture
            .sessions
            .lock()
            .unwrap()
            .insert("fixture".into(), old);
        let pending = h.fixture.pending(Duration::from_secs(3)).unwrap();
        pending
            .publish_into("fixture", &h.fixture.sessions)
            .unwrap();
        evidence.gate.entered();
        assert_eq!(evidence.dropped.lock().unwrap().len(), 1);
        assert_ne!(
            evidence.dropped.lock().unwrap()[0],
            std::thread::current().id()
        );
        assert!(!h.fixture.operation().clean.load(Ordering::Acquire));
        assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
        evidence.gate.release();
        let operation = h.fixture.operation();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !operation
            .owner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_finished()
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(operation.clean.load(Ordering::Acquire));
        // Actual successful completion, not just publication notification,
        // allows the same controller to perform another start.
        h.fixture
            .pending(Duration::from_secs(3))
            .unwrap()
            .publish_into("fixture", &h.fixture.sessions)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(h.directory.path().join("starts")).unwrap(),
            "up\nup\n"
        );
    }

    struct BlockingPayload {
        gate: Arc<Gate>,
        dropped: Arc<AtomicUsize>,
    }
    impl Drop for BlockingPayload {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::AcqRel);
            self.gate.wait();
        }
    }
    #[test]
    fn producer_panic_retains_child_and_payload_without_running_its_destructor_on_caller() {
        let h = harness(HOLD);
        let gate = Arc::new(Gate::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        h.fixture
            .controller
            .hooks
            .gates
            .lock()
            .unwrap()
            .push(gate.clone());
        let retained_gate = gate.clone();
        let observed = dropped.clone();
        *h.fixture.controller.hooks.callback.lock().unwrap() = Some(Arc::new(move |point| {
            if point == Point::Spawned {
                std::panic::panic_any(BlockingPayload {
                    gate: retained_gate.clone(),
                    dropped: observed.clone(),
                });
            }
        }));
        let before = Instant::now();
        assert_held(
            h.fixture.pending(Duration::from_secs(2)),
            StartReason::Panic,
        );
        assert!(before.elapsed() < Duration::from_secs(2));
        assert_eq!(dropped.load(Ordering::Acquire), 0);
        assert_held(h.fixture.pending(Duration::from_secs(1)), StartReason::Busy);
        h.fixture.finish();
        drop(h);
        assert_eq!(dropped.load(Ordering::Acquire), 1);
    }

    #[test]
    fn held_startup_does_not_occupy_git_or_capability_capture_lanes() {
        let h = harness(HOLD);
        assert_held(h.fixture.pending(HELD_DEADLINE), StartReason::Deadline);
        // `starts` is written by the held `up` child, which is spawned only
        // after the worker's `--version` probe (the capability slot) returned.
        assert!(eventually_exists(&h.directory.path().join("starts")));
        let git_path = tool("git");
        let mut git = std::process::Command::new(git_path);
        git.arg("--version")
            .env_clear()
            .current_dir(h.directory.path());
        let output =
            crate::bounded_git_probe::capture(git, None, "owned startup independence").unwrap();
        assert!(output.starts_with(b"git version "));
        let mut capability = std::process::Command::new(tool("sh"));
        capability
            .args(["-c", "printf capability"])
            .env_clear()
            .current_dir(h.directory.path());
        let output = crate::bounded_git_probe::capture_capability(
            capability,
            Duration::from_secs(2),
            16 * 1024,
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"capability");
        assert_eq!(h.fixture.operation().state.load(Ordering::Acquire), HELD);
    }
    #[test]
    fn cancellation_before_spawn_claim_refuses_child_but_after_claim_remains_unknown() {
        for (point, expected_spawns) in [(Point::BeforeSpawnClaim, 0), (Point::SpawnClaimed, 1)] {
            let h = harness("exit 0");
            let gate = h.fixture.controller.hooks.hold(point);
            assert_held(h.fixture.pending(HELD_DEADLINE), StartReason::Deadline);
            gate.entered();
            h.fixture.finish();
            assert_eq!(
                h.fixture
                    .controller
                    .hooks
                    .spawn_calls
                    .load(Ordering::Acquire),
                expected_spawns
            );
            assert_eq!(
                h.directory.path().join("starts").exists(),
                expected_spawns == 1
            );
            if expected_spawns == 0 {
                assert!(h.fixture.operation().clean.load(Ordering::Acquire));
            } else {
                assert_eq!(h.fixture.operation().state.load(Ordering::Acquire), HELD);
            }
        }
    }

    #[test]
    fn same_content_config_replacement_before_spawn_claim_refuses_child() {
        let h = harness("exit 0");
        let config_path = h.fixture.config_path.clone();
        let retired = config_path.with_extension("retired");
        let retired_in_hook = retired.clone();
        let content = h.fixture.content.clone();
        *h.fixture.controller.hooks.callback.lock().unwrap() = Some(Arc::new(move |point| {
            if point == Point::BeforeSpawnClaim {
                std::fs::rename(&config_path, &retired_in_hook).unwrap();
                std::fs::write(&config_path, &content).unwrap();
            }
        }));

        assert!(matches!(
            h.fixture.pending(Duration::from_secs(3)),
            Err(StartFailure::NotStarted(StartReason::Preparation))
        ));
        assert!(!h.directory.path().join("starts").exists());
        assert!(retired.exists());
        std::fs::remove_file(retired).unwrap();
    }

    #[test]
    fn fixture_timeout_retains_real_directory_and_unfinished_handles_until_explicit_settlement() {
        let mut h = harness("exit 0");
        let path = h.directory.path().to_owned();
        // This barrier represents blocked owned IO, deliberately outside the
        // normal release list so zero-budget cleanup cannot settle it.
        let gate = Arc::new(Gate::default());
        let retained = gate.clone();
        *h.fixture.controller.hooks.callback.lock().unwrap() = Some(Arc::new(move |point| {
            if point == Point::BeforeSpawnClaim {
                retained.wait();
            }
        }));
        assert_held(
            h.fixture.pending(Duration::from_millis(100)),
            StartReason::Deadline,
        );
        gate.entered();
        let weak = Arc::downgrade(&h.fixture.operation());
        h.fixture.cleanup_timeout = Duration::ZERO;
        let failed_cleanup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(h)));
        assert!(
            failed_cleanup.is_err(),
            "cleanup failure must not become a passing test"
        );
        let operation = weak
            .upgrade()
            .expect("unfinished operation lost fixture custody");
        assert!(operation.hooks.fixture_retention.lock().unwrap().is_some());
        assert!(
            path.exists(),
            "TempDir was removed under unfinished owned work"
        );
        assert!(
            !operation
                .owner
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .is_finished()
        );
        gate.release();
        finish_operation(&operation, Duration::from_secs(3)).unwrap();
        assert!(operation.hooks.fixture_retention.lock().unwrap().is_none());
        drop(operation);
        assert!(
            !path.exists(),
            "settled private fixture directory was not released"
        );
    }

    #[test]
    fn fixture_assertion_unwind_releases_owned_work_without_double_panic() {
        let path = Mutex::new(None);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let h = harness(HOLD);
            *path.lock().unwrap() = Some(h.directory.path().to_owned());
            let gate = h.fixture.controller.hooks.hold(Point::Spawned);
            assert_held(
                h.fixture.pending(Duration::from_millis(100)),
                StartReason::Deadline,
            );
            gate.entered();
            panic!("owned fixture assertion unwind");
        }));
        assert!(failed.is_err());
        assert!(
            !path.lock().unwrap().as_ref().unwrap().exists(),
            "cooperatively settled fixture retained its directory"
        );
    }
    #[test]
    fn unwind_after_owner_spawn_installs_handle_before_abandoning_start_gate() {
        let h = harness("exit 0");
        *h.fixture.controller.hooks.callback.lock().unwrap() = Some(Arc::new(|point| {
            if point == Point::BeforeOwnerInstall {
                panic!("owned installation unwind");
            }
        }));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            h.fixture.pending(Duration::from_secs(1))
        }));
        assert!(result.is_err());
        let operation = h.fixture.operation();
        assert!(
            operation.owner.lock().unwrap().is_some(),
            "successfully spawned owner handle was detached"
        );
        h.fixture.finish();
        assert!(!h.directory.path().join("starts").exists());
        assert_eq!(
            h.fixture
                .controller
                .hooks
                .spawn_calls
                .load(Ordering::Acquire),
            0
        );
    }
    #[test]
    fn uncertain_wait_outcome_forbids_fixture_retry_even_when_public_reason_changed() {
        let h = harness(HOLD);
        h.fixture
            .controller
            .hooks
            .wait_unknown_failure
            .store(true, Ordering::Release);
        assert_held(h.fixture.pending(Duration::from_secs(2)), StartReason::Wait);
        let operation = h.fixture.operation();
        // Current display reason is not authority to repeat a failed wait.
        *operation.reason.lock().unwrap() = StartReason::Deadline;
        assert!(h.fixture.finish_inner().is_err());
        assert!(operation.hooks.fixture_retention.lock().unwrap().is_some());
        assert!(h.directory.path().exists());
        assert!(h.fixture.finish_inner().is_err());
        assert_eq!(
            operation.hooks.cleanup_wait_calls.load(Ordering::Acquire),
            0
        );
        assert_eq!(operation.hooks.native_wait_calls.load(Ordering::Acquire), 0);
        // Only this fixture knows the supposed native error was injected
        // before any OS wait. Explicitly prove that premise before allowing
        // the exact owned fake Child to be reaped for test teardown.
        operation.hooks.wait_failure.store(true, Ordering::Release);
        operation
            .hooks
            .fixture_wait_uncertain
            .store(false, Ordering::Release);
        h.fixture.finish();
        assert!(operation.hooks.cleanup_wait_calls.load(Ordering::Acquire) > 0);
        assert!(operation.hooks.fixture_retention.lock().unwrap().is_none());
    }
}
