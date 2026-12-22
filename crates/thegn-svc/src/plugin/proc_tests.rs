use super::*;

fn sh(script: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), script.into()]
}

fn run(script: &str) -> Result<PluginRun, PluginError> {
    spawn_ndjson(&sh(script), &BTreeMap::new(), None, Duration::from_secs(10))
}

#[test]
fn reads_newline_delimited_messages_in_order() {
    let out = run(
        r#"echo '{"method":"manifest","params":{"id":"x"}}'; echo '{"method":"events","params":{"events":[]}}'"#,
    )
    .unwrap();
    assert_eq!(out.messages.len(), 2);
    assert_eq!(out.messages[0].method, "manifest");
    assert_eq!(out.messages[1].method, "events");
    assert!(out.junk.is_empty());
    assert!(!out.truncated);
    assert!(out.outcome.reaped);
    assert!(out.outcome.drained);
    assert!(!out.outcome.abandoned);
}

#[test]
fn a_verb_with_no_params_is_accepted() {
    // A plugin author shouldn't have to type `"params":{}`.
    let out = run(r#"echo '{"method":"ping"}'"#).unwrap();
    assert_eq!(out.messages.len(), 1);
    assert!(out.messages[0].params.is_null());
}

#[test]
fn strict_frame_decoder_accepts_only_canonical_rpc_frames() {
    use thegn_core::plugin_api::{Frame, RpcErrorCode};

    let valid_message = decode_frame(r#"{"id":7,"method":"ping","params":{"x":1}}"#).unwrap();
    assert!(matches!(valid_message, Frame::Message(message) if message.id == Some(7)));
    let bare_message = decode_frame(r#"{"method":"ping"}"#).unwrap();
    assert!(matches!(bare_message, Frame::Message(message) if message.params.is_null()));
    let valid_response = decode_frame(r#"{"id":7,"result":null}"#).unwrap();
    assert!(
        matches!(valid_response, Frame::Response(response) if response.result == Some(serde_json::Value::Null))
    );
    let valid_error =
        decode_frame(r#"{"id":7,"error":{"code":"invalid","message":"bad"}}"#).unwrap();
    assert!(
        matches!(valid_error, Frame::Response(response) if response.error.as_ref().is_some_and(|error| error.code == RpcErrorCode::Invalid))
    );

    let overlong_method = format!(r#"{{"method":"{}"}}"#, "m".repeat(MAX_METHOD_BYTES + 1));
    let rejected = [
        (
            r#"{"id":7,"result":1,"error":{"code":"invalid","message":"bad"}}"#,
            FrameReject::ResponseArms,
        ),
        (r#"{"id":7}"#, FrameReject::ResponseArms),
        (r#"{"method":"x","result":1}"#, FrameReject::Mixed),
        (r#"{"method":"x","error":{}}"#, FrameReject::Mixed),
        (r#"{"method":"x","bogus":1}"#, FrameReject::Member),
        (r#"{"method":"x","method":"y"}"#, FrameReject::Member),
        (
            r#"{"method":"x","params":{"a":1,"a":2}}"#,
            FrameReject::Member,
        ),
        (r#"{"id":1,"id":2,"result":0}"#, FrameReject::Member),
        (
            r#"{"id":7,"result":1,"params":{}}"#,
            FrameReject::Member,
        ),
        (
            r#"{"id":7,"error":{"code":"invalid","message":"bad"},"params":null}"#,
            FrameReject::Member,
        ),
        (r#"{"id":7,"error":null}"#, FrameReject::ResponseArms),
        (r#"{"method":"x","id":null}"#, FrameReject::Id),
        (r#"{"method":"x","id":-1}"#, FrameReject::Id),
        (r#"{"method":"x","id":"1"}"#, FrameReject::Id),
        (r#"{"method":""}"#, FrameReject::Method),
        (overlong_method.as_str(), FrameReject::Method),
        ("[]", FrameReject::NotObject),
    ];
    for (text, expected) in rejected {
        assert_eq!(decode_frame(text).unwrap_err(), expected, "frame {text:?}");
    }
}

#[test]
fn canonical_message_and_result_frames_avoid_a_second_deserialization() {
    use thegn_core::plugin_api::Frame;

    reset_second_pass_decodes_for_test();
    let message = decode_frame(r#"{"id":9,"method":"x","params":{"a":1}}"#).unwrap();
    assert!(matches!(message, Frame::Message(_)));
    let response = decode_frame(r#"{"id":10,"result":{"a":1}}"#).unwrap();
    assert!(matches!(response, Frame::Response(_)));
    assert_eq!(
        second_pass_decodes_for_test(),
        0,
        "a message or result must be built without re-deserializing the Value tree"
    );
    let error = decode_frame(r#"{"id":11,"error":{"code":"invalid","message":"bad"}}"#).unwrap();
    assert!(matches!(error, Frame::Response(_)));
    assert_eq!(
        second_pass_decodes_for_test(),
        1,
        "only an error member still uses the derived deserializer"
    );
}

#[test]
fn frame_depth_is_bounded_before_json_materialization() {
    let at_limit = format!(
        "{{\"method\":\"x\",\"params\":{}0{}}}",
        "[".repeat(MAX_FRAME_DEPTH - 1),
        "]".repeat(MAX_FRAME_DEPTH - 1)
    );
    assert!(!json_depth_exceeds(&at_limit, MAX_FRAME_DEPTH));
    assert!(decode_frame(&at_limit).is_ok());

    let over_limit = format!(
        "{{\"method\":\"x\",\"params\":{}0{}}}",
        "[".repeat(MAX_FRAME_DEPTH),
        "]".repeat(MAX_FRAME_DEPTH)
    );
    assert!(json_depth_exceeds(&over_limit, MAX_FRAME_DEPTH));
    assert!(matches!(decode_frame(&over_limit), Err(FrameReject::Depth)));
}

/// The deepest widget tree `AppView::validate` accepts, as the SDK frames it.
fn deepest_valid_app_update() -> String {
    use thegn_core::plugin_app::{AppView, SplitChild, Widget};

    let mut root = Widget::Text {
        id: "leaf".into(),
        title: String::new(),
        text: "valid".into(),
    };
    for n in 0..12 {
        root = Widget::WeightedSplit {
            id: format!("split-{n}"),
            vertical: false,
            children: vec![SplitChild {
                widget: Box::new(root),
                weight: 1,
                min_size: 1,
            }],
        };
    }
    let view = AppView {
        state_scope: "test".into(),
        revision: 1,
        status: String::new(),
        root,
    };
    view.validate().unwrap();
    serde_json::json!({"method":"update","params":{"surface":"test.workspace","app":view}})
        .to_string()
}

#[test]
fn deepest_valid_app_view_passes_the_host_frame_decoder() {
    use thegn_core::plugin_app::AppView;

    let text = deepest_valid_app_update();
    // Envelope, params, app, then three containers per weighted split, then the leaf.
    assert!(json_depth_exceeds(&text, 39));
    assert!(!json_depth_exceeds(&text, 40));

    let Ok(Frame::Message(message)) = decode_frame(&text) else {
        panic!("host rejected the deepest valid app update");
    };
    assert_eq!(message.method, "update");
    let view: AppView = serde_json::from_value(message.params["app"].clone()).unwrap();
    view.validate().unwrap();
}

#[test]
fn host_frame_depth_matches_the_plugin_sdk() {
    // The SDK is deliberately not a dependency of any workspace member, so pin
    // its literal here: a frame it can write must be one the host can read.
    let sdk = include_str!("../../../thegn-plugin-sdk/src/canonical.rs");
    assert!(
        sdk.contains(&format!("json_depth_exceeds(text, {MAX_FRAME_DEPTH})")),
        "plugin SDK frame depth no longer matches MAX_FRAME_DEPTH"
    );
}

#[test]
fn frame_depth_prescan_stops_early_and_ignores_string_brackets() {
    let excessive = "[".repeat(10_000);
    assert!(json_depth_exceeds(&excessive, MAX_FRAME_DEPTH));
    assert!(matches!(decode_frame(&excessive), Err(FrameReject::Depth)));

    assert!(!json_depth_exceeds(r#"{"text":"[[[["}"#, MAX_FRAME_DEPTH));
    assert!(!json_depth_exceeds(r#"{"text":"\"[[[["}"#, MAX_FRAME_DEPTH));
}

#[test]
fn malformed_frames_are_junk_and_do_not_stop_later_messages() {
    for malformed in [
        r#"printf '%s\n' '{"method":"x","result":1}'"#,
        r#"printf '%s\n' '{"method":"x","bogus":1}'"#,
        r#"printf '{"method":"\377"}\n'"#,
    ] {
        let script = format!("{malformed}; printf '%s\\n' '{{\"method\":\"after\"}}'");
        let out = run(&script).unwrap();
        assert_eq!(out.messages.len(), 1, "script: {script}");
        assert_eq!(out.messages[0].method, "after");
        assert_eq!(out.junk.len(), 1, "script: {script}");
    }
}

#[test]
fn one_shot_response_frames_are_junk() {
    let out = run(r#"printf '%s\n' '{"id":1,"result":null}'"#).unwrap();
    assert!(out.messages.is_empty());
    assert_eq!(out.junk, vec![r#"{"id":1,"result":null}"#.to_string()]);
}

#[test]
fn stray_non_json_output_is_kept_as_junk_not_silently_dropped() {
    // A leftover `echo debugging` is the most common plugin mistake; surfacing
    // it is the difference between a two-minute fix and a mystery.
    let out = run(r#"echo hello; echo '{"method":"events","params":{}}'"#).unwrap();
    assert_eq!(out.messages.len(), 1);
    assert_eq!(out.junk, vec!["hello".to_string()]);
}

#[test]
fn blank_lines_are_ignored() {
    let out = run(r#"echo ''; echo '{"method":"a","params":{}}'; echo ''"#).unwrap();
    assert_eq!(out.messages.len(), 1);
    assert!(out.junk.is_empty());
}

#[test]
fn a_nonzero_exit_carries_the_stderr_tail() {
    // The detail `agent_run`'s discard-the-pipes approach throws away.
    let err = run("echo 'boom' >&2; exit 3").unwrap_err();
    match err {
        PluginError::Exit { code, stderr } => {
            assert_eq!(code, Some(3));
            assert!(stderr.contains("boom"), "got {stderr:?}");
        }
        other => panic!("expected Exit, got {other:?}"),
    }
}

#[test]
fn a_missing_program_is_a_spawn_error() {
    let err = spawn_ndjson(
        &["definitely-not-a-real-binary-xyz".into()],
        &BTreeMap::new(),
        None,
        Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(matches!(err, PluginError::Spawn(_)), "got {err:?}");
}

#[test]
fn a_missing_cwd_is_a_spawn_error_not_the_daemon_directory() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-dir");
    let err = spawn_ndjson(
        &sh(r#"echo '{"method":"v","params":{}}'"#),
        &BTreeMap::new(),
        Some(&missing),
        Duration::from_secs(5),
    )
    .unwrap_err();
    match err {
        PluginError::Spawn(why) => assert!(why.contains("cwd not found"), "got {why:?}"),
        other => panic!("expected Spawn, got {other:?}"),
    }
    // A file is not a directory either.
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let err = spawn_ndjson(
        &sh("true"),
        &BTreeMap::new(),
        Some(&file),
        Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(matches!(err, PluginError::Spawn(_)), "got {err:?}");
    // An existing cwd is where the command runs.
    let out = spawn_ndjson(
        &sh(r#"printf '{"method":"v","params":{"pwd":"%s"}}\n' "$(pwd -P)""#),
        &BTreeMap::new(),
        Some(dir.path()),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        out.messages[0].params["pwd"],
        dir.path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
}

#[test]
fn a_hung_plugin_is_killed_at_its_timeout() {
    let start = std::time::Instant::now();
    let err = spawn_ndjson(
        &sh("sleep 30"),
        &BTreeMap::new(),
        None,
        Duration::from_millis(300),
    )
    .unwrap_err();
    assert!(matches!(err, PluginError::Timeout(_)), "got {err:?}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "must not wait out the child"
    );
}

#[test]
fn the_environment_is_passed_through() {
    let mut env = BTreeMap::new();
    env.insert("THEGN_TEST_VALUE".into(), "42".into());
    let out = spawn_ndjson(
        &sh(r#"echo "{\"method\":\"v\",\"params\":{\"n\":$THEGN_TEST_VALUE}}""#),
        &env,
        None,
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(out.messages[0].params["n"], 42);
}

#[test]
fn one_shot_child_sees_allowlist_but_not_ambient_secrets() {
    let _env = thegn_core::testenv::EnvGuard::set(&[
        ("THEGN_B53_PLUGIN_SECRET", "s3cr3t"),
        ("THEGN_B53_PLUGIN_GH_TOKEN", "b53-token"),
    ]);
    let mut env = BTreeMap::new();
    env.insert("X".into(), "configured".into());
    let out = spawn_ndjson(
        &sh(r#"printf '{"method":"probe","params":{"secret":"%s","gh":"%s","path_set":"%s","x":"%s"}}\n' "${THEGN_B53_PLUGIN_SECRET:-}" "${THEGN_B53_PLUGIN_GH_TOKEN:-}" "${PATH:+yes}" "${X:-}""#),
        &env,
        None,
        Duration::from_secs(10),
    )
    .unwrap();

    let params = &out.messages[0].params;
    assert_eq!(params["secret"], "");
    assert_eq!(params["gh"], "");
    assert_eq!(params["path_set"], "yes");
    assert_eq!(params["x"], "configured");
}

#[test]
fn inherited_git_state_is_scrubbed() {
    // A plugin that shells out to git must not operate on whatever repo thegn
    // happened to be looking at.
    unsafe { std::env::set_var("GIT_DIR", "/nonexistent/.git") };
    let out = run(r#"echo "{\"method\":\"v\",\"params\":{\"g\":\"${GIT_DIR:-unset}\"}}""#).unwrap();
    unsafe { std::env::remove_var("GIT_DIR") };
    assert_eq!(out.messages[0].params["g"], "unset");
}

#[test]
fn every_repo_targeting_git_env_var_is_scrubbed() {
    // Configured env entries reach the child through `env`, bypassing the
    // untrusted ambient allowlist; every repo-targeting variable must still be
    // removed so a plugin's git cannot be aimed at thegn's repo.
    let mut env = BTreeMap::new();
    for var in thegn_core::util::GIT_ENV_VARS {
        env.insert(var.to_string(), "/nonexistent/git-state".to_string());
    }
    let out = spawn_ndjson(
        &sh(
            r#"printf '{"method":"v","params":{"dir":"%s","index":"%s","work":"%s","common":"%s","ns":"%s","objects":"%s","alternates":"%s"}}\n' "${GIT_DIR:-unset}" "${GIT_INDEX_FILE:-unset}" "${GIT_WORK_TREE:-unset}" "${GIT_COMMON_DIR:-unset}" "${GIT_NAMESPACE:-unset}" "${GIT_OBJECT_DIRECTORY:-unset}" "${GIT_ALTERNATE_OBJECT_DIRECTORIES:-unset}""#,
        ),
        &env,
        None,
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(out.messages.len(), 1, "junk: {:?}", out.junk);
    let params = out.messages[0].params.as_object().expect("object params");
    assert_eq!(params.len(), 7);
    for (name, value) in params {
        assert_eq!(
            value.as_str(),
            Some("unset"),
            "{name} leaked into the plugin environment"
        );
    }
}

#[test]
fn stdin_is_closed_so_a_reading_plugin_gets_eof() {
    // Otherwise a plugin that reads stdin would hang until its timeout.
    let out = run(r#"cat > /dev/null; echo '{"method":"done","params":{}}'"#).unwrap();
    assert_eq!(out.messages[0].method, "done");
}

#[test]
fn output_is_capped_rather_than_buffered_without_limit() {
    let script = format!(
        r#"i=0; while [ $i -lt {} ]; do echo '{{"method":"e","params":{{}}}}'; i=$((i+1)); done"#,
        MAX_LINES + 50
    );
    let out = run(&script).unwrap();
    assert!(out.truncated, "must report that it stopped early");
    assert!(out.messages.len() <= MAX_LINES);
}

#[test]
fn collected_output_has_a_total_retained_byte_cap() {
    let line = format!(r#"{{"method":"x","params":"{}"}}"#, "a".repeat(64 * 1024));
    let mut collect = Collect {
        run: PluginRun::default(),
        retained_bytes: 0,
    };
    let mut accepted = 0usize;
    loop {
        if !collect.line(&line) {
            break;
        }
        accepted += 1;
    }

    assert!(
        collect.run.truncated,
        "byte-cap rejection must be observable"
    );
    assert!(accepted > 0);
    assert!(collect.retained_bytes <= MAX_RUN_BYTES + line.len());
}

#[test]
fn an_oversized_frame_is_discarded_as_one_frame() {
    let oversized_bytes = MAX_LINE_BYTES * 5 / 2;
    let script = format!(
        r#"head -c {oversized_bytes} /dev/zero | tr '\000' x; printf '\n{{"method":"ok","params":{{}}}}\n'"#
    );
    let out = run(&script).unwrap();
    assert!(out.truncated, "oversized frame must be reported");
    assert_eq!(out.messages.len(), 1, "the following frame must survive");
    assert_eq!(out.messages[0].method, "ok");
    assert!(
        out.junk.is_empty(),
        "oversized fragments are not pseudo-lines"
    );
}

#[test]
fn an_exited_leader_cannot_hold_pipe_reader_joins_open() {
    let start = std::time::Instant::now();
    let out = spawn_ndjson(
        &sh(r#"sleep 30 & printf '{"method":"ok","params":{}}\n'"#),
        &BTreeMap::new(),
        None,
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(out.messages.len(), 1);
    assert_eq!(out.messages[0].method, "ok");
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "inherited pipe handles must be closed within the bounded drain grace"
    );
}

#[test]
fn a_plugin_that_writes_a_lot_of_stderr_does_not_deadlock() {
    // Both pipes are drained concurrently; reading only stdout would block once
    // the stderr pipe filled.
    let out = run(
        r#"i=0; while [ $i -lt 2000 ]; do echo "noise line $i" >&2; i=$((i+1)); done; echo '{"method":"ok","params":{}}'"#,
    )
    .unwrap();
    assert_eq!(out.messages[0].method, "ok");
    assert!(out.stderr.len() <= MAX_STDERR);
}

#[test]
fn an_empty_command_is_rejected() {
    let err = spawn_ndjson(&[], &BTreeMap::new(), None, Duration::from_secs(1)).unwrap_err();
    assert!(matches!(err, PluginError::Spawn(_)));
}

#[test]
fn missing_executable_is_classified_before_spawn() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing-plugin");
    let err = spawn_ndjson(
        &[missing.display().to_string()],
        &BTreeMap::new(),
        None,
        Duration::from_secs(1),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        PluginError::Spawn(message) if message.starts_with(MISSING_EXECUTABLE_PREFIX)
    ));
}

#[test]
fn missing_path_program_is_classified_from_spawn_enoent() {
    let program = format!("thegn-missing-plugin-{}", std::process::id());
    let err = spawn_ndjson(&[program], &BTreeMap::new(), None, Duration::from_secs(1)).unwrap_err();
    assert!(matches!(
        err,
        PluginError::Spawn(message) if message.starts_with(MISSING_EXECUTABLE_PREFIX)
    ));
}

#[test]
fn errors_render_readably() {
    assert!(PluginError::Timeout(20).to_string().contains("20s"));
    assert!(
        PluginError::Exit {
            code: Some(1),
            stderr: "bad\n".into()
        }
        .to_string()
        .contains("bad")
    );
    assert!(
        PluginError::Spawn("nope".into())
            .to_string()
            .contains("nope")
    );
    assert!(
        PluginError::Protocol("x".into())
            .to_string()
            .contains("protocol")
    );
}

/// THE-3341: a configured cwd that no longer exists is refused. Falling back
/// to thegn's own cwd would let a relative program resolve somewhere else.
#[test]
fn a_missing_cwd_is_a_spawn_error_not_a_fallback_to_the_host_cwd() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    let err = spawn_ndjson(
        &sh(r#"echo '{"method":"ran","params":{}}'"#),
        &BTreeMap::new(),
        Some(&gone),
        Duration::from_secs(5),
    )
    .unwrap_err();
    match err {
        PluginError::Spawn(why) => {
            assert!(why.contains("does not exist"), "{why}");
            assert!(why.contains("gone"), "{why}");
        }
        other => panic!("expected Spawn, got {other:?}"),
    }
    // A file is not a working directory either.
    let file = root.path().join("file");
    std::fs::write(&file, "").unwrap();
    let err = spawn_ndjson(
        &sh("true"),
        &BTreeMap::new(),
        Some(&file),
        Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(matches!(err, PluginError::Spawn(_)), "got {err:?}");
    // An existing cwd is still honoured.
    let out = spawn_ndjson(
        &sh(r#"printf '{"method":"%s","params":{}}\n' "$(basename "$PWD")""#),
        &BTreeMap::new(),
        Some(root.path()),
        Duration::from_secs(5),
    )
    .unwrap();
    let name = root.path().file_name().unwrap().to_str().unwrap();
    assert_eq!(out.messages[0].method, name);
}

/// THE-3341: an exit status that could not be read without the run's deadline
/// expiring is not a timeout.
#[test]
fn an_unobservable_exit_is_not_reported_as_a_timeout() {
    let err = unobserved_exit_error(Some("No child processes (os error 10)"));
    match &err {
        PluginError::Protocol(why) => {
            assert!(why.contains("could not observe plugin exit"), "{why}");
            assert!(why.contains("os error 10"), "{why}");
        }
        other => panic!("expected Protocol, got {other:?}"),
    }
    assert!(!err.to_string().contains("timed out"), "{err}");
    assert!(matches!(
        unobserved_exit_error(None),
        PluginError::Protocol(_)
    ));
}

#[cfg(unix)]
#[test]
fn runner_reports_an_exit_observation_error_as_protocol() {
    inject_test_run_fault(TestRunFault::ObserveExit);
    let err = run("exit 0").unwrap_err();
    match err {
        PluginError::Protocol(why) => {
            assert!(why.contains("could not observe plugin exit"), "{why}");
            assert!(why.contains("injected exit observation failure"), "{why}");
        }
        other => panic!("expected Protocol, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn leader_exit_observation_retries_after_eintr() {
    let mut child = Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !leader_exited_nowait(pid).unwrap() {
        assert!(std::time::Instant::now() < deadline, "child did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    inject_test_run_fault(TestRunFault::LeaderExitInterrupted);
    let observed = leader_exited_nowait(pid);
    child.wait().unwrap();
    assert!(observed.unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn live_group_scan_tolerates_non_utf8_process_names() {
    let root = tempfile::tempdir().unwrap();
    let pid_dir = root.path().join("4242");
    std::fs::create_dir_all(&pid_dir).unwrap();
    let mut stat = b"4242 (bad".to_vec();
    stat.push(0xff);
    stat.extend_from_slice(
        b"name) S 1 4242 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 123 0 0\n",
    );
    std::fs::write(pid_dir.join("stat"), stat).unwrap();
    assert!(process_group_has_live_members_in(root.path(), 4242).unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn live_group_scan_ignores_malformed_stat_without_closing_parenthesis() {
    let root = tempfile::tempdir().unwrap();
    let pid_dir = root.path().join("4242");
    std::fs::create_dir_all(&pid_dir).unwrap();
    std::fs::write(pid_dir.join("stat"), b"4242 S 1 1 0 0 0\n").unwrap();
    assert!(!process_group_has_live_members_in(root.path(), 1).unwrap());
}

/// THE-3341: a pipe reader that misses its receive margin is a timeout only
/// when the run's own deadline expired.
#[test]
fn a_late_pipe_reader_is_a_timeout_only_after_a_real_deadline() {
    use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};
    let outcome = RunOutcome::default();
    assert_eq!(
        unfinished_reader_error(Timeout, false, true, 7, outcome, "pipe"),
        PluginError::Timeout(7)
    );
    match unfinished_reader_error(Timeout, false, false, 7, outcome, "pipe") {
        PluginError::Protocol(why) => assert!(why.contains("pipe reader"), "{why}"),
        other => panic!("expected Protocol, got {other:?}"),
    }
    assert_eq!(
        unfinished_reader_error(Disconnected, false, false, 7, outcome, "stderr"),
        PluginError::Protocol("plugin stderr reader failed".into())
    );
    for (error, timed_out) in [(Timeout, false), (Timeout, true), (Disconnected, false)] {
        assert_eq!(
            unfinished_reader_error(error, true, timed_out, 7, outcome, "pipe"),
            PluginError::Cancelled
        );
    }
}

#[cfg(unix)]
#[test]
fn runner_reports_a_missed_pipe_receive_margin_as_protocol() {
    inject_test_run_fault(TestRunFault::PipeReceive);
    let err = run("exit 0").unwrap_err();
    match err {
        PluginError::Protocol(why) => assert!(why.contains("pipe reader"), "{why}"),
        other => panic!("expected Protocol, got {other:?}"),
    }
}

/// THE-3341: the documented stderr *tail* — a plugin that logs more than
/// `MAX_STDERR` of progress and prints its fatal error last must surface it.
#[test]
fn a_nonzero_exit_keeps_the_last_stderr_bytes_not_the_first() {
    let err = run(
        r#"i=0; while [ $i -lt 2000 ]; do echo "progress line $i" >&2; i=$((i+1)); done; echo 'FATAL: the real reason' >&2; exit 4"#,
    )
    .unwrap_err();
    match err {
        PluginError::Exit { code, stderr } => {
            assert_eq!(code, Some(4));
            assert!(stderr.len() <= MAX_STDERR, "{}", stderr.len());
            assert!(
                stderr.trim_end().ends_with("FATAL: the real reason"),
                "{stderr:?}"
            );
            assert!(!stderr.contains("progress line 0\n"), "head was kept");
        }
        other => panic!("expected Exit, got {other:?}"),
    }
}

#[test]
fn stderr_tail_is_bounded_and_starts_on_a_character_boundary() {
    let mut tail = StderrTail::default();
    tail.push(b"short");
    assert_eq!(tail.into_string(), "short");

    // Exactly MAX_STDERR in one chunk drops nothing.
    let mut tail = StderrTail::default();
    tail.push(&vec![b'a'; MAX_STDERR]);
    assert!(!tail.dropped);
    assert_eq!(tail.into_string().len(), MAX_STDERR);

    // Many small chunks keep only the newest bytes.
    let mut tail = StderrTail::default();
    for i in 0..5000 {
        tail.push(format!("{i:05}\n").as_bytes());
    }
    let text = tail.into_string();
    assert_eq!(text.len(), MAX_STDERR);
    assert!(text.ends_with("04999\n"), "{:?}", &text[text.len() - 12..]);

    // A cut through a multi-byte character skips its continuation bytes.
    let mut tail = StderrTail::default();
    let mut bytes = "é".repeat(MAX_STDERR / 2).into_bytes();
    bytes.push(b'!');
    tail.push(&bytes);
    let text = tail.into_string();
    assert!(!text.starts_with('\u{fffd}'), "{:?}", &text[..8]);
    assert!(text.starts_with('é'));
    assert!(text.ends_with('!'));
    assert!(text.len() < MAX_STDERR);
}

#[test]
fn a_frame_of_exactly_max_line_bytes_is_accepted_with_its_newline() {
    // The documented limit is 1 MiB per line; the `\n` terminator is not part
    // of the line and must not push a maximal frame over it.
    let prefix = r#"{"method":"ok","params":""#;
    let suffix = r#""}"#;
    let pad = MAX_LINE_BYTES - prefix.len() - suffix.len();
    let script = format!(
        r#"printf '%s' '{prefix}'; head -c {pad} /dev/zero | tr '\000' a; printf '%s\n' '{suffix}'"#
    );
    let out = run(&script).unwrap();
    assert!(!out.truncated, "a maximal frame is not truncation");
    assert_eq!(out.messages.len(), 1, "junk: {}", out.junk.len());
    assert_eq!(out.messages[0].method, "ok");

    // One byte more is still rejected as oversized.
    let script = format!(
        r#"printf '%s' '{prefix}'; head -c {} /dev/zero | tr '\000' a; printf '%s\n' '{suffix}'"#,
        pad + 1
    );
    let out = run(&script).unwrap();
    assert!(out.truncated);
    assert!(out.messages.is_empty());
}

#[test]
fn shared_framer_accepts_exact_crlf_limit_across_chunks_and_rejects_one_over() {
    #[derive(Default)]
    struct Lines(Vec<String>);

    impl NdjsonSink for Lines {
        fn line(&mut self, text: &str) -> bool {
            self.0.push(text.to_owned());
            true
        }
    }

    let exact = vec![b'x'; MAX_LINE_BYTES];
    let oversized = vec![b'y'; MAX_LINE_BYTES + 1];
    let mut framer = OutputFramer::new(Lines::default());
    framer.push(&exact);
    framer.push(b"\r");
    framer.push(b"\n");
    assert!(
        framer.line.capacity() <= MAX_LINE_BYTES,
        "the CRLF delimiter must not grow retained line capacity"
    );
    framer.push(&oversized);
    framer.push(b"\r");
    framer.push(b"\n");
    framer.push(b"after\r");
    framer.push(b"\n");

    let (lines, truncated) = framer.finish(true);
    assert_eq!(lines.0.len(), 2);
    assert_eq!(lines.0[0], "x".repeat(MAX_LINE_BYTES));
    assert_eq!(lines.0[1], "after");
    assert!(truncated, "the one-byte-over CRLF record is truncated");
}

#[cfg(target_os = "linux")]
#[test]
fn absent_process_group_skips_the_proc_scan() {
    // Linux caps PIDs below this value, so no live process group can use it.
    let absent_pgid = 1_000_000_000u32;
    // SAFETY: signal 0 only checks whether the process group exists.
    assert_eq!(unsafe { libc::kill(-(absent_pgid as i32), 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );

    reset_group_proc_scans_for_test();
    assert!(!process_group_has_live_members(absent_pgid).unwrap());
    assert_eq!(
        group_proc_scans_for_test(),
        0,
        "an absent process group must not scan /proc"
    );
}

#[test]
fn blank_lines_at_the_line_limit_are_not_truncation() {
    #[derive(Default)]
    struct Count(usize);

    impl NdjsonSink for Count {
        fn line(&mut self, _text: &str) -> bool {
            self.0 += 1;
            true
        }
    }

    let line = "{\"method\":\"x\"}\n";
    let messages = line.repeat(MAX_LINES);
    let mut framer = OutputFramer::new(Count::default());
    framer.push(messages.as_bytes());
    framer.push(b"\n   \n");
    let (sink, truncated) = framer.finish(true);
    assert_eq!(sink.0, MAX_LINES);
    assert!(!truncated, "ignored blank lines are not extra output");

    let mut framer = OutputFramer::new(Count::default());
    framer.push(messages.as_bytes());
    framer.push(b"{\"method\":\"y\"}\n");
    let (sink, truncated) = framer.finish(true);
    assert_eq!(sink.0, MAX_LINES);
    assert!(truncated, "a real line past the limit is truncation");

    let mut framer = OutputFramer::new(Count::default());
    framer.push(messages.as_bytes());
    framer.push(b"   ");
    let (sink, truncated) = framer.finish(true);
    assert_eq!(sink.0, MAX_LINES);
    assert!(!truncated, "trailing whitespace at EOF is not a record");
}

#[test]
fn an_unbounded_timeout_does_not_overflow_the_deadline() {
    // `Duration::MAX` is the conventional "no limit"; adding it to an
    // `Instant` used to panic before the plugin was even observed.
    let out = spawn_ndjson(
        &sh(r#"echo '{"method":"ok","params":{}}'"#),
        &BTreeMap::new(),
        None,
        Duration::MAX,
    )
    .unwrap();
    assert_eq!(out.messages.len(), 1);
}
