use super::*;
use clap::Parser;

fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
    crate::Cli::try_parse_from(std::iter::once("thegn").chain(args.iter().copied()))
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn routes(line: &str) -> Vec<(&'static str, Option<&'static str>)> {
    classify_line(line)
        .stages
        .iter()
        .map(|stage| (stage.route, stage.recipe))
        .collect()
}

fn ready() -> ShimContext {
    ShimContext {
        inside_job: false,
        force_local: false,
        mode: RouteMode::Auto,
        runner_env: "sp".into(),
        at_project_root: true,
        blocking_env: Vec::new(),
    }
}

#[test]
fn a_direct_recipe_is_remote() {
    let verdict = classify_line("cargo build");
    assert_eq!(verdict.form, "direct");
    assert_eq!(routes("cargo build"), [("remote", Some("cargo-build"))]);
    assert_eq!(routes("  cargo   test "), [("remote", Some("cargo-test"))]);
    assert_eq!(routes("'cargo' \"test\""), [("remote", Some("cargo-test"))]);
}

#[test]
fn a_compound_line_routes_each_qualified_command() {
    let verdict = classify_line("cargo build && cargo test && git status");
    assert_eq!(verdict.form, "compound");
    assert_eq!(
        routes("cargo build && cargo test && git status"),
        [
            ("remote", Some("cargo-build")),
            ("remote", Some("cargo-test")),
            ("local", None)
        ]
    );
}

#[test]
fn a_piped_recipe_routes_only_the_producer() {
    let verdict = classify_line("cargo test | tail -n 20");
    assert_eq!(verdict.form, "piped");
    assert_eq!(
        routes("cargo test | tail -n 20"),
        [("remote", Some("cargo-test")), ("local", None)]
    );
    // A recipe that reads a pipe would need stdin remotely.
    let consumer = classify_line("yes | cargo build");
    assert_eq!(consumer.stages[1].route, "local");
    assert!(consumer.stages[1].reason.contains("stdin"));
    assert_eq!(
        classify_line("cargo build && cargo test | tail").form,
        "compound+piped"
    );
}

#[test]
fn arguments_the_closed_recipe_cannot_forward_stay_local() {
    for line in [
        "cargo build --release",
        "cargo test -p thegn-core",
        "cargo test foo",
    ] {
        let verdict = classify_line(line);
        assert_eq!(verdict.stages[0].route, "local", "{line}");
        assert!(verdict.stages[0].near_miss, "{line}");
        assert!(verdict.stages[0].reason.contains("closed"), "{line}");
    }
    for line in [
        "cargo fmt",
        "cargo +nightly build",
        "cargo",
        "ls",
        "make test",
    ] {
        let verdict = classify_line(line);
        assert_eq!(verdict.stages[0].route, "local", "{line}");
        assert!(!verdict.stages[0].near_miss, "{line}");
    }
}

#[test]
fn syntax_outside_coverage_is_named_not_guessed() {
    for line in [
        "cargo build; cargo test",
        "cargo build || true",
        "cargo build &",
        "cargo build > out.log",
        "cargo build 2>&1",
        "(cargo build)",
        "cargo build $(echo)",
        "cargo \"$X\"",
        "cargo build `x`",
        "cargo build\ncargo test",
        "&& cargo build",
        "cargo build |",
        "cargo 'build",
        "",
        "FOO=1 cargo build",
    ] {
        let verdict = classify_line(line);
        assert!(
            verdict.stages.iter().all(|stage| stage.route == "local"),
            "{line:?}: {verdict:?}"
        );
    }
    let verdict = classify_line("cargo build; cargo test");
    assert_eq!(verdict.form, "unsupported");
    assert!(
        verdict.stages[0]
            .reason
            .contains("outside selective coverage")
    );
    assert!(
        classify_line("FOO=1 cargo build").stages[0]
            .reason
            .contains("environment assignment")
    );
}

#[test]
fn quoted_operators_are_data_not_syntax() {
    let verdict = classify_line("echo 'a && b | c'");
    assert_eq!(verdict.form, "direct");
    assert_eq!(verdict.stages.len(), 1);
}

#[test]
fn the_decision_is_remote_only_for_an_opted_in_project() {
    let build = argv(&["cargo", "build"]);
    assert_eq!(
        decide(&build, &ready()),
        Decision::Remote(RecipeArg::CargoBuild)
    );
    let off = ShimContext {
        mode: RouteMode::Off,
        ..ready()
    };
    assert_eq!(decide(&build, &off), Decision::Local { notice: None });
    let no_runner = ShimContext {
        runner_env: String::new(),
        ..ready()
    };
    assert_eq!(decide(&build, &no_runner), Decision::Local { notice: None });
}

#[test]
fn unrelated_commands_stay_local_without_noise() {
    for words in [&["cargo", "fmt"][..], &["cargo", "--version"][..]] {
        assert_eq!(
            decide(&argv(words), &ready()),
            Decision::Local { notice: None }
        );
    }
}

#[test]
fn a_disqualified_recipe_runs_locally_and_says_why() {
    let build = argv(&["cargo", "build"]);
    let cases = [
        (
            ShimContext {
                at_project_root: false,
                ..ready()
            },
            "project root",
        ),
        (
            ShimContext {
                blocking_env: vec!["RUSTFLAGS".into()],
                ..ready()
            },
            "RUSTFLAGS",
        ),
        (
            ShimContext {
                force_local: true,
                ..ready()
            },
            LOCAL_ENV,
        ),
    ];
    for (ctx, needle) in cases {
        match decide(&build, &ctx) {
            Decision::Local {
                notice: Some(text), ..
            } => assert!(text.contains(needle), "{text}"),
            other => panic!("expected a local notice, got {other:?}"),
        }
    }
    match decide(&argv(&["cargo", "build", "--release"]), &ready()) {
        Decision::Local {
            notice: Some(text), ..
        } => assert!(text.contains("closed"), "{text}"),
        other => panic!("expected a local notice, got {other:?}"),
    }
}

#[test]
fn a_recipe_never_recurses_inside_a_selected_job() {
    let inside = ShimContext {
        inside_job: true,
        ..ready()
    };
    assert_eq!(
        decide(&argv(&["cargo", "build"]), &inside),
        Decision::Local { notice: None }
    );
}

#[test]
fn blocking_environment_names_are_recognised() {
    for name in [
        "RUSTFLAGS",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_PROFILE_DEV_DEBUG",
    ] {
        assert!(is_blocking_env(name), "{name}");
    }
    for name in ["PATH", "HOME", "CARGO_HOME", "RUST_BACKTRACE"] {
        assert!(!is_blocking_env(name), "{name}");
    }
}

#[test]
fn the_real_tool_is_found_outside_the_shim_directory() {
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let shim = tempfile::tempdir().unwrap();
    let real = tempfile::tempdir().unwrap();
    for dir in [shim.path(), real.path()] {
        let file = dir.join("cargo");
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        crate::platform::make_shim_executable(&file).unwrap();
    }
    let entries: Vec<PathBuf> = [shim.path(), real.path()]
        .into_iter()
        .map(Path::to_path_buf)
        .filter(|entry| !same_dir(entry, Some(shim.path())))
        .collect();
    assert_eq!(entries, [real.path().to_path_buf()]);
    assert_eq!(
        find_real_tool("cargo", &entries),
        Some(real.path().join("cargo"))
    );
    assert_eq!(find_real_tool("rustc", &entries), None);
}

#[test]
fn lookup_skips_a_legacy_thegn_wrapper_and_hands_off_to_the_real_tool() {
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dirs = tempfile::tempdir().unwrap();
    let current = dirs.path().join("current");
    let legacy = dirs.path().join("legacy");
    let real = dirs.path().join("real");
    for dir in [&current, &legacy, &real] {
        std::fs::create_dir(dir).unwrap();
    }
    let old_wrapper = legacy.join("cargo");
    std::fs::write(
        &old_wrapper,
        wrapper_script(Path::new("/old/thegn"), &legacy, "cargo"),
    )
    .unwrap();
    crate::platform::make_shim_executable(&old_wrapper).unwrap();
    let real_tool = real.join("cargo");
    std::fs::write(&real_tool, "#!/bin/sh\nprintf 'real-tool'\n").unwrap();
    crate::platform::make_shim_executable(&real_tool).unwrap();

    let entries = vec![current, legacy, real];
    let found = find_real_tool("cargo", &entries).expect("legacy wrapper is skipped");
    assert_eq!(found, real_tool);
    #[expect(
        clippy::disallowed_methods,
        reason = "executes a bounded fake tool fixture"
    )]
    let out = std::process::Command::new(&found).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"real-tool");
}

#[cfg(unix)]
#[test]
fn non_utf8_install_directory_is_rejected_before_writing_wrappers() {
    use std::os::unix::ffi::OsStringExt;
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let parent = tempfile::tempdir().unwrap();
    let path = parent
        .path()
        .join(std::ffi::OsString::from_vec(b"shim-\xff".to_vec()));
    let error = write_wrappers(&path).unwrap_err();
    assert!(error.to_string().contains("non-UTF-8 install directory"));
    assert!(!path.join("cargo").exists());
}

#[test]
fn the_wrapper_execs_the_shim_with_a_quoted_binary_path() {
    let script = wrapper_script(Path::new("/opt/it's/thegn"), Path::new("/s"), "cargo");
    assert!(script.starts_with("#!/bin/sh\n"));
    assert!(
        script.contains("exec '/opt/it'\\''s/thegn' job shim -- cargo \"$@\"\n"),
        "{script}"
    );
}

/// The wrapper records its own directory, so the passthrough drops it from
/// PATH even when the caller's `THEGN_JOB_SHIM_DIR` is missing or names a
/// different shim directory. Without this, the real-tool lookup found the
/// wrapper itself and `exec`ed it in an endless loop.
#[test]
fn the_wrapper_names_its_own_directory_before_the_exec() {
    let script = wrapper_script(
        Path::new("/opt/thegn"),
        Path::new("/home/build-host-1/it's shims"),
        "cargo",
    );
    let set =
        format!("{SHIM_DIR_ENV}='/home/build-host-1/it'\\''s shims'\nexport {SHIM_DIR_ENV}\n");
    let at = script.find(&set).unwrap_or_else(|| panic!("{script}"));
    assert!(at < script.find("exec ").unwrap(), "{script}");
}

/// End to end through `sh`: a wrapper run with no shim variable in its
/// environment still hands the shim its own directory.
#[test]
fn an_installed_wrapper_exports_its_directory_to_the_shim() {
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fake-thegn");
    std::fs::write(&fake, "#!/bin/sh\nprintf '%s' \"$THEGN_JOB_SHIM_DIR\"\n").unwrap();
    crate::platform::make_shim_executable(&fake).unwrap();
    let wrapper = dir.path().join("cargo");
    std::fs::write(&wrapper, wrapper_script(&fake, dir.path(), "cargo")).unwrap();
    #[expect(clippy::disallowed_methods, reason = "runs a test fixture script")]
    let out = std::process::Command::new("sh")
        .arg(&wrapper)
        .env_remove(SHIM_DIR_ENV)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        dir.path().display().to_string()
    );
}

#[test]
fn only_wrapped_tools_are_accepted_by_the_shim_verb() {
    let cfg = Config::default();
    let args = ShimArgs {
        argv: argv(&["make", "test"]),
    };
    let error = shim(&cfg, &args).unwrap_err().to_string();
    assert!(error.contains("not shimmed"), "{error}");
}

#[test]
fn the_shim_verbs_parse() {
    match parse(&["job", "shim", "--", "cargo", "build", "--release"])
        .unwrap()
        .command
    {
        Some(crate::Command::Job {
            action: super::super::job::Action::Shim(args),
        }) => assert_eq!(args.argv, argv(&["cargo", "build", "--release"])),
        _ => panic!("not a job shim"),
    }
    match parse(&["job", "match", "--json", "cargo build && cargo test"])
        .unwrap()
        .command
    {
        Some(crate::Command::Job {
            action: super::super::job::Action::Match(args),
        }) => {
            assert!(args.json);
            assert_eq!(args.line, "cargo build && cargo test");
        }
        _ => panic!("not a job match"),
    }
    assert!(parse(&["job", "shim"]).is_err());
    assert!(parse(&["job", "shim-install"]).is_err());
}

#[test]
fn a_pane_gets_no_shim_unless_the_project_routes_automatically() {
    let cfg = Config::default();
    assert!(!pane_gets_shim(&cfg, Path::new("/repo")));
    let mut env = vec![("PATH".to_owned(), "/bin".to_owned())];
    inject_pane_env(&cfg, Path::new("/repo"), &mut env);
    assert_eq!(env, vec![("PATH".to_owned(), "/bin".to_owned())]);
}

#[test]
fn the_shim_directory_goes_first_on_the_pane_path() {
    let mut env = vec![
        ("LANG".to_owned(), "C".to_owned()),
        ("PATH".to_owned(), "/act/bin:/bin".to_owned()),
    ];
    prepend_shim_env(&mut env, Path::new("/state/job-shim"), "/ignored");
    let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    assert_eq!(get("PATH"), Some("/state/job-shim:/act/bin:/bin"));
    assert_eq!(get(SHIM_DIR_ENV), Some("/state/job-shim"));
    assert_eq!(get("LANG"), Some("C"));
    // Composing twice does not stack or duplicate the directory variable.
    prepend_shim_env(&mut env, Path::new("/state/job-shim"), "/ignored");
    assert_eq!(env.iter().filter(|(k, _)| k == "PATH").count(), 1);
    assert_eq!(env.iter().filter(|(k, _)| k == SHIM_DIR_ENV).count(), 1);
}

#[test]
fn the_pane_path_falls_back_to_the_base_when_the_env_has_none() {
    let mut env = Vec::new();
    prepend_shim_env(&mut env, Path::new("/s"), "/usr/bin");
    assert!(env.contains(&("PATH".to_owned(), "/s:/usr/bin".to_owned())));
}

#[test]
fn writing_the_wrappers_twice_is_idempotent() {
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("shim");
    let first = write_wrappers(&target).unwrap();
    let second = write_wrappers(&target).unwrap();
    assert_eq!(first, second);
    assert!(is_executable(&first.join("cargo")));
}

/// A link planted at the wrapper's name is replaced, never written through.
/// Before the fix `write_wrappers` wrote via `std::fs::write`, which followed
/// the link: the victim file became the wrapper script and was made executable.
#[cfg(unix)]
#[test]
fn a_symlink_at_the_wrapper_name_is_replaced_not_followed() {
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("shim");
    std::fs::create_dir(&target).unwrap();
    let victim = dir.path().join("victim");
    std::fs::write(&victim, "keep me").unwrap();
    std::os::unix::fs::symlink(&victim, target.join("cargo")).unwrap();

    let installed = write_wrappers(&target).unwrap();

    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
    assert!(!is_executable(&victim), "the victim must not gain +x");
    let wrapper = installed.join("cargo");
    assert!(
        !wrapper.symlink_metadata().unwrap().file_type().is_symlink(),
        "the wrapper name is a regular file after install"
    );
    assert!(is_executable(&wrapper));
    assert!(is_thegn_wrapper(&wrapper));
    // No staging file is left behind.
    let names: Vec<_> = std::fs::read_dir(&installed)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [std::ffi::OsString::from("cargo")], "{names:?}");
}

/// Overlapping installs in the same process must not share a staging name.
/// Before the fix every call used `.cargo.<pid>.tmp`: one worker could unlink
/// and recreate the other's stage, then publish its unfinished file and fail.
#[test]
fn overlapping_installs_publish_a_complete_executable_wrapper() {
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("shim");
    std::fs::create_dir(&target).unwrap();
    const WORKERS: usize = 8;
    const ROUNDS: usize = 20;
    let barrier = std::sync::Barrier::new(WORKERS);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let target = target.clone();
            let barrier = &barrier;
            handles.push(scope.spawn(move || {
                barrier.wait();
                for _ in 0..ROUNDS {
                    write_wrappers(&target).expect("overlapping install must succeed");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("install worker panicked");
        }
    });
    let installed = write_wrappers(&target).unwrap();
    let wrapper = installed.join("cargo");
    let expected = wrapper_script(&std::env::current_exe().unwrap(), &installed, "cargo");
    assert_eq!(std::fs::read_to_string(&wrapper).unwrap(), expected);
    assert!(is_executable(&wrapper));
    assert!(is_thegn_wrapper(&wrapper));
    let mut names: Vec<_> = std::fs::read_dir(&installed)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, [std::ffi::OsString::from("cargo")], "{names:?}");
}

/// Replacing the staging name with a link after the stage exists must not
/// chmod the linked-to victim or publish the link. Before the fix chmod used
/// the path, so the victim gained +x and the link became `cargo`.
#[cfg(unix)]
#[test]
fn a_substituted_staging_name_is_rejected_without_chmodding_the_victim() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("shim");
    std::fs::create_dir(&target).unwrap();
    let victim = dir.path().join("victim");
    std::fs::write(&victim, "keep me").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let pinned = crate::platform::open_beneath::open_dir(&target).unwrap();
    let script = wrapper_script(Path::new("/opt/thegn"), &target, "cargo");
    let result = pinned.install_executable_with_hook(
        std::ffi::OsStr::new("cargo"),
        script.as_bytes(),
        |stage| {
            let stage_path = target.join(stage);
            std::fs::remove_file(&stage_path).unwrap();
            std::os::unix::fs::symlink(&victim, &stage_path).unwrap();
        },
    );
    assert!(result.is_err(), "a replaced stage must not be published");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
    assert_eq!(
        std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert!(!is_executable(&victim));
    assert!(!target.join("cargo").exists());
}

#[cfg(unix)]
#[test]
fn unchanged_wrappers_are_not_rewritten() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::platform::JOB_SHIM_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("shim");
    let first = write_wrappers(&target).unwrap();
    let cargo = first.join("cargo");
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o555)).unwrap();
    let second = write_wrappers(&target).unwrap();
    assert_eq!(first, second);
    assert_eq!(
        std::fs::metadata(&cargo).unwrap().permissions().mode() & 0o777,
        0o555
    );
}
