use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

use thegn_core::plugin_api::{Capability, PluginSpec};

use super::*;
use crate::plugin::loader::{PluginDecision, admit_with_backend, native_trust_refusal_with};

fn spec(id: &str, command: &[&str], capabilities: &[&str]) -> PluginSpec {
    let mut spec: PluginSpec = toml::from_str(&format!(
        "id = \"{id}\"\nname = \"{id}\"\nversion = \"1\"\napi = \"0.6.0\"\ncommand = [\"true\"]\nmode = \"one_shot\""
    ))
    .unwrap();
    spec.command = command.iter().map(ToString::to_string).collect();
    spec.manifest.capabilities = capabilities
        .iter()
        .map(|cap| Capability::parse(cap).unwrap())
        .collect();
    spec
}

fn loaded(spec: PluginSpec) -> LoadedPlugin {
    LoadedPlugin {
        spec,
        dir: None,
        trusted_native_ignored: false,
    }
}

fn missing() -> Backend {
    Backend::Missing("bwrap (bubblewrap) is not installed".to_string())
}

/// A scratch root outside `/tmp`: the sandbox always gives a private `/tmp`,
/// so a fixture there would be hidden whatever the plan says.
fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(".plugin-sandbox-test")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap()
}

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    host: SandboxHost,
}

fn fixture() -> Fixture {
    let root = scratch();
    let home = root.path().join("home");
    let private = home.join(".local/state/thegn");
    std::fs::create_dir_all(&private).unwrap();
    let state = root.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let host = SandboxHost {
        home: home.clone(),
        control: Vec::new(),
        private: vec![private],
        masked_files: Vec::new(),
    };
    Fixture {
        _root: root,
        home,
        state,
        host,
    }
}

/// The live backend (bwrap, or sandbox-exec on macOS), or `None` (the live
/// tests then return early on Linux hosts without user namespaces).
fn live_backend() -> Option<Backend> {
    let backend = detect_backend();
    backend.is_available().then_some(backend)
}

/// Launch `plugin` through the real sandbox and return (success, stdout,
/// stderr).
fn run(fx: &Fixture, backend: &Backend, plugin: &LoadedPlugin) -> (bool, String, String) {
    let launch = resolve_launch_in(plugin, &fx.state, backend, &fx.host).unwrap();
    let expected = match backend {
        Backend::Bwrap(_) => CONTAINMENT_BWRAP,
        Backend::SandboxExec(_) => CONTAINMENT_SANDBOX_EXEC,
        Backend::Missing(_) => panic!("live backend cannot be missing"),
    };
    assert_eq!(launch.containment, expected);
    let (program, args) = launch.argv.split_first().unwrap();
    let out = Command::new(program)
        .args(args)
        .current_dir(launch.cwd.as_deref().unwrap_or_else(|| Path::new(".")))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(&launch.env)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The `(allow <operations> ...)` block of `profile` that starts with
/// `operations`, or "" when it has none.
fn profile_block<'a>(profile: &'a str, operations: &str) -> &'a str {
    let head = format!("(allow {operations}\n");
    profile.find(&head).map_or("", |start| {
        let rest = &profile[start..];
        &rest[..rest.find("\n)\n").map_or(rest.len(), |end| end + 3)]
    })
}

#[test]
fn sandbox_exec_profile_limits_paths_exec_and_network() {
    let profile = sandbox_exec_profile(
        &[PathBuf::from("/opt/plugin"), PathBuf::from("/srv/read")],
        &[
            PathBuf::from("/var/state/plugin"),
            PathBuf::from("/srv/write"),
        ],
        false,
    )
    .unwrap();
    assert!(
        profile.starts_with("(version 1)\n(deny default)\n"),
        "{profile}"
    );
    let granted = profile_block(&profile, "file-read* file-map-executable process-exec");
    for path in [
        "/opt/plugin",
        "/srv/read",
        "/var/state/plugin",
        "/srv/write",
    ]
    .into_iter()
    .chain(SANDBOX_EXEC_SYSTEM_PATHS.iter().copied())
    {
        assert!(
            granted.contains(&format!("(subpath \"{path}\")")),
            "{path}: {profile}"
        );
    }
    // The Data volume (user homes) under /System/Volumes is never granted.
    assert!(!granted.contains("(subpath \"/System\")"), "{profile}");
    assert!(
        !granted.contains("(subpath \"/System/Volumes\")"),
        "{profile}"
    );
    assert!(!granted.contains("/Users"), "{profile}");
    let writes = profile_block(&profile, "file-write*");
    assert!(
        writes.contains("(subpath \"/var/state/plugin\")"),
        "{profile}"
    );
    assert!(writes.contains("(subpath \"/srv/write\")"), "{profile}");
    assert!(
        !writes.contains("/srv/read") && !writes.contains("/opt/plugin"),
        "{profile}"
    );
    assert!(!profile.contains("network-outbound"), "{profile}");
    assert!(!profile.contains("network-inbound"), "{profile}");
    // Signals never reach a host process.
    assert!(
        profile.contains("(allow signal\n    (target same-sandbox)\n)"),
        "{profile}"
    );
    assert!(!profile.contains("(allow signal)"), "{profile}");

    let network = sandbox_exec_profile(&[], &[], true).unwrap();
    assert!(
        network.contains("(allow network-outbound\n    (remote ip \"*:*\")\n)"),
        "{network}"
    );
    assert!(
        network.contains("(allow network-inbound\n    (local ip \"*:*\")\n)"),
        "{network}"
    );
    // network:any is IP only: no blanket grant that would reach the daemon's
    // unix control socket.
    assert!(!network.contains("(allow network-outbound)"), "{network}");
    assert!(!network.contains("(allow network*)"), "{network}");
    assert_eq!(profile_block(&network, "file-write*"), "", "{network}");
}

#[test]
fn relative_discovery_root_produces_absolute_directory_plugin_launch_cwd() {
    let fx = fixture();
    let current = std::env::current_dir().unwrap();
    let root = fx._root.path().join("relative-root");
    let plugin_dir = root.join("plugins/relative-plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let manifest = spec("relative-plugin", &["true"], &[]);
    std::fs::write(
        plugin_dir.join("plugin.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    let relative_root = root.strip_prefix(&current).unwrap();
    let (plugins, problems) =
        crate::plugin::loader::discover(&thegn_core::config::Config::default(), relative_root);
    assert!(problems.is_empty(), "{problems:?}");
    let launch = resolve_launch_in(
        &plugins[0],
        &fx.state,
        &Backend::Bwrap(PathBuf::from("/bin/true")),
        &fx.host,
    )
    .unwrap();
    assert_eq!(launch.cwd.as_deref(), Some(plugin_dir.as_path()));
    assert!(launch.cwd.as_deref().is_some_and(Path::is_absolute));
}

#[test]
fn directory_plugin_relative_cwd_cannot_escape_through_parent_components() {
    let fx = fixture();
    let plugin_dir = fx._root.path().join("plugins/relative-plugin");
    let sibling = fx._root.path().join("sibling");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    let mut plugin = loaded(spec("relative-plugin", &["true"], &[]));
    plugin.dir = Some(plugin_dir.clone());
    plugin.spec.cwd = "../sibling".into();
    let result = resolve_launch_in(
        &plugin,
        &fx.state,
        &Backend::Bwrap(PathBuf::from("/bin/true")),
        &fx.host,
    );
    assert!(result.is_err());
}

#[test]
fn sandbox_exec_profile_matches_complete_core_writer_goldens() {
    let readable = [PathBuf::from("/tmp/a\"b\\c")];
    let writable = [PathBuf::from("/tmp/write grant")];
    let without_network = sandbox_exec_profile(&readable, &writable, false).unwrap();
    assert_eq!(
        without_network,
        include_str!("golden/seatbelt-plugin-no-network.sbpl")
    );
    assert!(thegn_core::seatbelt_sbpl_lint::lint(&without_network).is_ok());

    let with_network = sandbox_exec_profile(&readable, &writable, true).unwrap();
    assert_eq!(
        with_network,
        include_str!("golden/seatbelt-plugin-network.sbpl")
    );
    assert!(thegn_core::seatbelt_sbpl_lint::lint(&with_network).is_ok());
}

#[test]
fn sandbox_exec_profile_escapes_profile_string_literals() {
    let profile = sandbox_exec_profile(&[PathBuf::from("/tmp/a\"b\\c")], &[], false).unwrap();
    assert!(
        profile.contains("(subpath \"/tmp/a\\\"b\\\\c\")"),
        "{profile}"
    );
    assert_eq!(profile_block(&profile, "file-write*"), "", "{profile}");
    let bad = sandbox_exec_profile(&[PathBuf::from("/tmp/bad\npath")], &[], false).unwrap_err();
    assert!(bad.contains("control character"), "{bad}");
}

#[test]
fn sandbox_exec_launch_runs_the_resolved_program_under_the_profile() {
    let fx = fixture();
    let backend = Backend::SandboxExec(PathBuf::from("/usr/bin/sandbox-exec"));
    let program = fx.state.join("plugin=worker");
    std::fs::write(&program, "fixture").unwrap();
    let plugin = loaded(spec(
        "p",
        &[program.to_str().unwrap(), "argument=kept"],
        &[],
    ));
    let launch = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap();
    assert_eq!(launch.containment, CONTAINMENT_SANDBOX_EXEC);
    assert_eq!(launch.argv[0], "/usr/bin/sandbox-exec");
    assert_eq!(launch.argv[1], "-p");
    assert!(
        launch.argv[2].contains("(deny default)"),
        "{}",
        launch.argv[2]
    );
    assert_eq!(launch.argv[3], "/bin/sh");
    assert!(
        launch
            .argv
            .iter()
            .any(|arg| arg == program.to_str().unwrap())
    );
    assert!(launch.argv.iter().any(|arg| arg == "argument=kept"));
    assert!(launch.env.is_empty());
    // The plugin starts in its state directory, which the profile grants.
    let cwd = launch.cwd.expect("sandbox-exec launch has a cwd");
    assert!(cwd.ends_with("plugins/p"), "{}", cwd.display());
    let canonical = std::fs::canonicalize(&cwd).unwrap();
    assert!(
        launch.argv[2].contains(&format!("(subpath \"{}\")", canonical.display())),
        "{}",
        launch.argv[2]
    );
    // An unenforceable grant is refused with the escape hatch, as on Linux.
    let refused = loaded(spec("q", &["/bin/sh"], &["network:api.example.com"]));
    let why = resolve_launch_in(&refused, &fx.state, &backend, &fx.host).unwrap_err();
    assert!(
        why.problem.contains("trusted_native = true"),
        "{}",
        why.problem
    );
}

#[test]
fn fs_targets_parse_read_only_and_rw_absolute_paths() {
    assert_eq!(
        parse_fs_target("/srv/notes").unwrap(),
        FsGrant {
            path: PathBuf::from("/srv/notes"),
            writable: false
        }
    );
    assert_eq!(
        parse_fs_target("rw:/srv/out").unwrap(),
        FsGrant {
            path: PathBuf::from("/srv/out"),
            writable: true
        }
    );
    for bad in [
        "/",
        "rw:/",
        "notes",
        "rw:notes",
        "/srv/../etc",
        "/srv/./notes",
        "rw:/srv/./out",
        "./srv",
    ] {
        assert!(parse_fs_target(bad).is_err(), "{bad}");
    }
}

#[test]
fn needs_map_fs_and_network_any_and_refuse_what_the_sandbox_cannot_enforce() {
    let needs = sandbox_needs(&loaded(spec(
        "p",
        &["true"],
        &[
            "surface:statusbar",
            "fs:/srv/a",
            "fs:rw:/srv/b",
            "network:any",
        ],
    )))
    .unwrap();
    assert!(needs.network);
    assert_eq!(needs.fs.len(), 2);
    assert!(
        !sandbox_needs(&loaded(spec("p", &["true"], &["surface:statusbar"])))
            .unwrap()
            .network
    );
    for (cap, says) in [
        ("network:api.example.com", "network:any"),
        ("process:spawn", "keeps every child process inside it"),
        ("run:git", "does not know how to enforce capability run:git"),
        ("fs:relative", "absolute path"),
    ] {
        let why = sandbox_needs(&loaded(spec("p", &["true"], &[cap]))).unwrap_err();
        assert!(why.contains(says), "{cap}: {why}");
    }
}

#[test]
fn missing_backend_refuses_admission_and_launch_naming_bwrap_and_the_escape_hatch() {
    let plugin = loaded(spec("p", &["true"], &["surface:statusbar"]));
    let problem = native_trust_refusal_with(&plugin, &missing()).expect("refused");
    assert!(problem.problem.contains("plugin sandbox is unavailable"));
    assert!(
        problem
            .problem
            .contains("bwrap (bubblewrap) is not installed")
    );
    assert!(problem.problem.contains("trusted_native = true"));

    let fx = fixture();
    let refused = resolve_launch_in(&plugin, &fx.state, &missing(), &fx.host).unwrap_err();
    assert!(refused.problem.contains("bwrap (bubblewrap)"), "{refused}");
    assert!(
        refused.problem.contains("trusted_native = true"),
        "{refused}"
    );
}

#[test]
fn sandboxed_plugin_is_admitted_without_trusted_native() {
    let backend = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
    let plugin = loaded(spec("p", &["true"], &["surface:statusbar", "network:any"]));
    assert!(native_trust_refusal_with(&plugin, &backend).is_none());

    let cfg = thegn_core::config::Config {
        plugins: vec![plugin.spec.clone()],
        ..Default::default()
    };
    let root = scratch();
    let admitted = admit_with_backend(&cfg, root.path(), &backend);
    assert!(
        matches!(admitted.plugins[0].decision, PluginDecision::Admitted(_)),
        "{:?}",
        admitted.plugins[0].decision
    );
    let platform_containment = if cfg!(target_os = "macos") {
        CONTAINMENT_SANDBOX_EXEC
    } else {
        CONTAINMENT_BWRAP
    };
    assert_eq!(
        crate::plugin::loader::containment(&admitted.plugins[0]),
        platform_containment
    );
    // An unenforceable grant is still refused with the escape hatch.
    let refused = loaded(spec("q", &["true"], &["network:api.example.com"]));
    let problem = native_trust_refusal_with(&refused, &backend).expect("refused");
    assert!(problem.problem.contains("trusted_native = true"));
}

#[test]
fn trusted_native_keeps_the_unsandboxed_launch() {
    let fx = fixture();
    let mut plugin = loaded(spec("p", &["true", "x"], &["run:git"]));
    plugin.spec.trusted_native = true;
    let launch = resolve_launch_in(&plugin, &fx.state, &missing(), &fx.host).unwrap();
    assert_eq!(launch.argv, ["true", "x"]);
    assert_eq!(launch.containment, CONTAINMENT_NONE);
}

#[test]
fn plan_hides_home_binds_state_and_isolates_the_network_by_default() {
    let fx = fixture();
    let own = fx.home.join("plugin");
    std::fs::create_dir_all(&own).unwrap();
    let plan = mount_plan(
        &fx.host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&own),
        &fx.state,
        &own,
    )
    .unwrap();
    let home = std::fs::canonicalize(&fx.home).unwrap();
    assert!(plan.state_masked.contains(&home));
    assert!(
        plan.readable
            .contains(&std::fs::canonicalize(&own).unwrap())
    );
    assert!(
        plan.writable
            .contains(&std::fs::canonicalize(&fx.state).unwrap())
    );
    assert!(plan.isolate_net && plan.new_session && plan.die_with_parent);
    let argv = wrap_argv(Path::new("/opt/bwrap"), &plan, &["true".to_string()]).unwrap();
    assert_eq!(argv[0], "/opt/bwrap");
    assert!(!argv.iter().any(|a| a == "--share-net"));
    assert!(argv.iter().any(|a| a == "--new-session"));
}

/// Regression (THE-3342): a relative plugin cwd with a path-based command
/// must start bwrap in that cwd, not the state directory, and mount the cwd
/// among the plugin's own paths.
#[test]
fn bwrap_launch_resolves_a_relative_cwd_for_chdir_and_mounts() {
    let fx = fixture();
    let demo = fx._root.path().join("plugins/demo");
    std::fs::create_dir_all(&demo).unwrap();
    std::fs::write(demo.join("run.sh"), "#!/bin/sh\n").unwrap();
    let here = std::env::current_dir().unwrap();
    let relative = demo
        .strip_prefix(&here)
        .expect("scratch lives under the test's working directory");
    assert!(relative.is_relative());
    let mut plugin = loaded(spec("demo", &["./run.sh"], &[]));
    plugin.spec.cwd = relative.display().to_string();
    let backend = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
    let launch = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap();
    assert_eq!(launch.containment, CONTAINMENT_BWRAP);
    let chdir = launch
        .argv
        .iter()
        .position(|a| a == "--chdir")
        .map(|i| launch.argv[i + 1].clone())
        .expect("bwrap argv has --chdir");
    assert_eq!(Path::new(&chdir), demo.as_path(), "{:?}", launch.argv);
    let canonical = std::fs::canonicalize(&demo).unwrap();
    let canonical = canonical.display().to_string();
    assert!(
        launch
            .argv
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == canonical && w[2] == canonical),
        "plugin cwd is not mounted: {:?}",
        launch.argv
    );
}

#[cfg(unix)]
#[test]
fn bwrap_chdir_uses_the_canonical_target_of_a_symlinked_relative_cwd() {
    use std::os::unix::fs::symlink;

    let fx = fixture();
    let target = fx._root.path().join("plugin-target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("run.sh"), "#!/bin/sh\n").unwrap();
    symlink(&fx.home, fx._root.path().join("plugins")).unwrap();
    symlink(&target, fx.home.join("demo")).unwrap();

    let here = std::env::current_dir().unwrap();
    let relative = fx
        ._root
        .path()
        .join("plugins/demo")
        .strip_prefix(&here)
        .unwrap()
        .to_path_buf();
    let mut plugin = loaded(spec("demo", &["./run.sh"], &[]));
    plugin.spec.cwd = relative.display().to_string();
    let backend = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
    let launch = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap();

    let canonical = std::fs::canonicalize(&target).unwrap();
    let chdir = launch
        .argv
        .iter()
        .position(|arg| arg == "--chdir")
        .map(|index| PathBuf::from(&launch.argv[index + 1]))
        .expect("bwrap argv has --chdir");
    assert_eq!(chdir, canonical, "{:?}", launch.argv);
    assert!(
        launch.argv.windows(3).any(|window| {
            window[0] == "--ro-bind"
                && Path::new(&window[1]) == canonical
                && Path::new(&window[2]) == canonical
        }),
        "canonical plugin cwd is not mounted read-only: {:?}",
        launch.argv
    );
}

#[test]
fn sandbox_exec_keeps_relative_cwd_out_of_its_path_grants() {
    let fx = fixture();
    let plugin_dir = fx._root.path().join("plugins/demo");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("run.sh"), "#!/bin/sh\n").unwrap();
    let here = std::env::current_dir().unwrap();
    let relative = plugin_dir.strip_prefix(&here).unwrap();
    let mut plugin = loaded(spec("demo", &["./run.sh"], &[]));
    plugin.spec.cwd = relative.display().to_string();

    let backend = Backend::SandboxExec(PathBuf::from("/usr/bin/sandbox-exec"));
    let launch = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap();
    let cwd = launch.cwd.expect("sandbox-exec launch has a cwd");
    assert_eq!(
        cwd,
        std::path::absolute(relative).unwrap(),
        "relative cwd must resolve against the host working directory"
    );
    let program = std::fs::canonicalize(plugin_dir.join("run.sh")).unwrap();
    assert!(
        launch.argv.iter().any(|arg| {
            Path::new(arg).is_absolute()
                && std::fs::canonicalize(arg).is_ok_and(|path| path == program)
        }),
        "resolved program is not absolute: {:?}",
        launch.argv
    );
    let canonical = std::fs::canonicalize(&plugin_dir).unwrap();
    assert!(
        !launch.argv[2].contains(&format!("(subpath \"{}\")", canonical.display())),
        "relative cwd unexpectedly received a Seatbelt path grant: {}",
        launch.argv[2]
    );
}

#[test]
fn sandbox_exec_refuses_a_relative_cwd_resolving_into_a_hidden_directory() {
    let fx = fixture();
    let control = fx._root.path().join("control");
    let hidden = control.join("hidden");
    std::fs::create_dir_all(&hidden).unwrap();
    let mut host = fx.host.clone();
    host.control.push(control);
    let here = std::env::current_dir().unwrap();
    let relative = hidden.strip_prefix(&here).unwrap();
    let mut plugin = loaded(spec("p", &["/bin/sh"], &[]));
    plugin.spec.cwd = relative.display().to_string();

    let backend = Backend::SandboxExec(PathBuf::from("/usr/bin/sandbox-exec"));
    let why = resolve_launch_in(&plugin, &fx.state, &backend, &host).unwrap_err();
    assert!(
        why.problem.contains("which the plugin sandbox hides"),
        "{}",
        why.problem
    );
}

#[test]
fn plan_refuses_fs_grants_over_a_protected_dir_that_does_not_exist_yet() {
    // A writable grant over the parent of a not-yet-created thegn dir would
    // let the plugin create that dir (config, state) on the host.
    let fx = fixture();
    let parent = fx.home.join(".config");
    std::fs::create_dir_all(&parent).unwrap();
    let mut host = fx.host.clone();
    host.private.push(parent.join("thegn"));
    let needs = SandboxNeeds {
        fs: vec![FsGrant {
            path: parent.clone(),
            writable: true,
        }],
        network: false,
    };
    let why = mount_plan(&host, &needs, &[], &fx.state, &fx.state).unwrap_err();
    assert!(why.contains("always hides"), "{why}");
    // A sibling grant stays allowed.
    let sibling = fx.home.join("work");
    std::fs::create_dir_all(&sibling).unwrap();
    let needs = SandboxNeeds {
        fs: vec![FsGrant {
            path: sibling,
            writable: true,
        }],
        network: false,
    };
    mount_plan(&host, &needs, &[], &fx.state, &fx.state).unwrap();
}

#[test]
fn plan_refuses_grants_over_symlinked_protected_entries_and_targets() {
    let fx = fixture();
    let real = fx.home.join("real");
    let alias = fx.home.join("alias");
    std::fs::create_dir_all(&real).unwrap();
    if let Err(error) = thegn_core::fsperm::create_symlink(&real, &alias, true) {
        if matches!(
            error.kind(),
            std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
        ) {
            return;
        }
        panic!("could not create parent symlink fixture: {error}");
    }

    let protected = alias.join("thegn");
    let mut host = fx.host.clone();
    host.private.push(protected.clone());
    let needs = SandboxNeeds {
        fs: vec![FsGrant {
            path: real.clone(),
            writable: true,
        }],
        network: false,
    };
    let why = mount_plan(&host, &needs, &[], &fx.state, &fx.state).unwrap_err();
    assert!(why.contains("always hides"), "{why}");

    let target = fx.home.join("protected-target");
    std::fs::create_dir_all(&target).unwrap();
    if let Err(error) = thegn_core::fsperm::create_symlink(&target, &protected, true) {
        if matches!(
            error.kind(),
            std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
        ) {
            return;
        }
        panic!("could not create protected leaf symlink fixture: {error}");
    }

    // The target's contents and the symlink's directory entry are distinct
    // host paths, and each can be changed through a different grant.
    for path in [real, target] {
        let needs = SandboxNeeds {
            fs: vec![FsGrant {
                path,
                writable: true,
            }],
            network: false,
        };
        let why = mount_plan(&host, &needs, &[], &fx.state, &fx.state).unwrap_err();
        assert!(why.contains("always hides"), "{why}");
    }
}

#[test]
fn sandboxed_plugin_env_is_applied_after_bwrap_containment() {
    let fx = fixture();
    let backend = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
    let executable = fx.state.join("plugin");
    std::fs::write(&executable, "fixture").unwrap();
    let mut plugin = loaded(spec("loader-env", &[executable.to_str().unwrap()], &[]));
    plugin
        .spec
        .env
        .insert("LD_PRELOAD".into(), "/tmp/hook.so".into());
    plugin
        .spec
        .env
        .insert("GIT_DIR".into(), "/tmp/redirected-git".into());
    plugin
        .spec
        .env
        .insert("SSH_AUTH_SOCK".into(), "/tmp/redirected-agent".into());

    let launch = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap();

    assert!(launch.env.is_empty());
    let delimiter = launch
        .argv
        .iter()
        .position(|arg| arg == "--")
        .expect("bwrap separates its arguments from the plugin command");
    assert!(
        !launch.argv[..delimiter].iter().any(|arg| arg == "--setenv"),
        "manifest environment must not be applied by bwrap before containment"
    );
    assert_eq!(launch.argv[delimiter + 1], "/bin/sh");
    assert!(
        launch.argv[delimiter + 1..]
            .iter()
            .any(|arg| arg == "LD_PRELOAD=/tmp/hook.so")
    );
    assert!(!launch.argv.iter().any(|arg| arg.starts_with("GIT_DIR=")));
    assert!(
        !launch
            .argv
            .iter()
            .any(|arg| arg.starts_with("SSH_AUTH_SOCK="))
    );
}

#[test]
fn sandboxed_launch_scrubs_every_repo_targeting_git_env_var() {
    let fx = fixture();
    let backend = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
    let executable = fx.state.join("plugin");
    std::fs::write(&executable, "fixture").unwrap();
    let mut plugin = loaded(spec("scrub-git-env", &[executable.to_str().unwrap()], &[]));
    let mut scrubbed = thegn_core::util::GIT_ENV_VARS.to_vec();
    scrubbed.push("SSH_AUTH_SOCK");
    for var in &scrubbed {
        plugin
            .spec
            .env
            .insert((*var).to_string(), "/tmp/redirected".to_string());
    }

    let launch = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap();
    for var in &scrubbed {
        assert!(
            launch
                .argv
                .windows(2)
                .any(|window| window[0] == "--unsetenv" && window[1].as_str() == *var),
            "bwrap does not unset {var}: {:?}",
            launch.argv
        );
        let assignment = format!("{var}=");
        assert!(
            !launch.argv.iter().any(|arg| arg.starts_with(&assignment)),
            "manifest reintroduced {var} inside the sandbox: {:?}",
            launch.argv
        );
    }
}

#[test]
fn plan_refuses_fs_grants_that_reach_hidden_dirs_or_contain_home() {
    let fx = fixture();
    let private = fx.home.join(".local/state/thegn");
    for path in [private.clone(), private.join("x"), fx.home.clone()] {
        std::fs::create_dir_all(&path).unwrap();
        let needs = SandboxNeeds {
            fs: vec![FsGrant {
                path: path.clone(),
                writable: false,
            }],
            network: false,
        };
        let why = mount_plan(&fx.host, &needs, &[], &fx.state, &fx.state).unwrap_err();
        assert!(why.contains("always hides"), "{}: {why}", path.display());
    }
    let why = mount_plan(
        &fx.host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&fx.home),
        &fx.state,
        &fx.state,
    )
    .unwrap_err();
    assert!(why.contains("which the plugin sandbox hides"), "{why}");
}

#[test]
fn plan_refuses_fs_grants_and_plugin_paths_that_overlap_masked_files() {
    let mut fx = fixture();
    let sockets = fx._root.path().join("run/dbus");
    std::fs::create_dir_all(&sockets).unwrap();
    let socket = sockets.join("system_bus_socket");
    std::fs::write(&socket, "masked socket placeholder").unwrap();
    fx.host.masked_files = vec![socket.clone()];

    for path in [&socket, &sockets] {
        for writable in [false, true] {
            let needs = SandboxNeeds {
                fs: vec![FsGrant {
                    path: path.to_path_buf(),
                    writable,
                }],
                network: false,
            };
            let why = mount_plan(&fx.host, &needs, &[], &fx.state, &fx.state).unwrap_err();
            assert!(why.contains("always hides"), "{}: {why}", path.display());
        }
    }

    let why = mount_plan(
        &fx.host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&sockets),
        &fx.state,
        &fx.state,
    )
    .unwrap_err();
    assert!(why.contains("which the plugin sandbox hides"), "{why}");
}

#[cfg(unix)]
#[test]
fn plan_refuses_writable_parent_grant_for_missing_masked_file_through_alias() {
    let mut fx = fixture();
    let sockets = fx._root.path().join("run/dbus");
    std::fs::create_dir_all(&sockets).unwrap();
    let alias = fx._root.path().join("run/dbus-alias");
    std::os::unix::fs::symlink(&sockets, &alias).unwrap();
    let socket = alias.join("system_bus_socket");
    assert!(!socket.exists());
    fx.host.masked_files = vec![socket];

    let needs = SandboxNeeds {
        fs: vec![FsGrant {
            path: sockets.clone(),
            writable: true,
        }],
        network: false,
    };
    let why = mount_plan(&fx.host, &needs, &[], &fx.state, &fx.state).unwrap_err();
    assert!(why.contains("always hides"), "{}: {why}", sockets.display());
}

#[test]
fn plan_refuses_own_paths_inside_private_dirs() {
    let fx = fixture();
    let private_subdir = fx.home.join(".local/state/thegn/plugin");
    std::fs::create_dir_all(&private_subdir).unwrap();

    let why = mount_plan(
        &fx.host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&private_subdir),
        &fx.state,
        &fx.state,
    )
    .unwrap_err();

    assert!(why.contains("which the plugin sandbox hides"), "{why}");
}

#[cfg(unix)]
#[test]
fn plan_refuses_own_path_spellings_inside_a_control_dir() {
    let fx = fixture();
    let control = fx._root.path().join("control");
    let outside = fx._root.path().join("outside");
    std::fs::create_dir_all(&control).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let alias = control.join("alias");
    std::os::unix::fs::symlink(&outside, &alias).unwrap();
    let mut host = fx.host.clone();
    host.control.push(control);

    let why = mount_plan(
        &host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&alias),
        &fx.state,
        &fx.state,
    )
    .unwrap_err();
    assert!(why.contains("which the plugin sandbox hides"), "{why}");
}

#[cfg(unix)]
#[test]
fn plan_refuses_own_paths_under_a_symlinked_control_root() {
    use std::os::unix::fs::symlink;

    let fx = fixture();
    let actual = fx._root.path().join("actual-control");
    let link = fx._root.path().join("control-link");
    let outside = fx._root.path().join("outside");
    std::fs::create_dir_all(&actual).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&actual, &link).unwrap();
    symlink(&outside, actual.join("escape")).unwrap();
    let mut host = fx.host.clone();
    host.control.push(link.clone());

    let why = mount_plan(
        &host,
        &SandboxNeeds::default(),
        &[link.join("escape")],
        &fx.state,
        &fx.state,
    )
    .unwrap_err();
    assert!(why.contains("which the plugin sandbox hides"), "{why}");
}

#[test]
fn launch_refuses_own_paths_overlapping_a_masked_file() {
    let mut fx = fixture();
    // The working directory must be a directory (checked first), so the own
    // path is a project directory holding the masked file.
    let project = fx.home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let protected = project.join(".claude.json");
    std::fs::write(&protected, "credential placeholder").unwrap();
    fx.host.masked_files.push(protected.clone());

    let mut plugin = loaded(spec("p", &["/bin/sh"], &[]));
    plugin.spec.cwd = project.display().to_string();
    let backend = Backend::SandboxExec(PathBuf::from("/usr/bin/sandbox-exec"));
    let why = resolve_launch_in(&plugin, &fx.state, &backend, &fx.host).unwrap_err();

    assert!(why.problem.contains("plugin path"), "{why}");
    assert!(why.problem.contains(".claude.json"), "{why}");
}

#[test]
fn discovered_plugin_exception_requires_a_direct_child_of_the_real_plugins_root() {
    let fx = fixture();
    let config = fx._root.path().join("config");
    let plugins = config.join("plugins");
    let plugin_dir = plugins.join("normal");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let mut host = fx.host.clone();
    host.private.push(config.clone());

    let plan = mount_plan_with_plugin_dir_and_config(
        &host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&plugin_dir),
        &fx.state,
        &plugin_dir,
        Some(&plugin_dir),
        &config,
    )
    .unwrap();
    assert!(
        plan.readable
            .contains(&std::fs::canonicalize(&plugin_dir).unwrap())
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let redirected = config.join("redirected");
        let redirected_plugin = redirected.join("redirected-plugin");
        std::fs::create_dir_all(&redirected_plugin).unwrap();
        std::fs::remove_dir_all(&plugins).unwrap();
        symlink(&redirected, &plugins).unwrap();

        let why = mount_plan_with_plugin_dir_and_config(
            &host,
            &SandboxNeeds::default(),
            std::slice::from_ref(&redirected_plugin),
            &fx.state,
            &redirected_plugin,
            Some(&redirected_plugin),
            &config,
        )
        .unwrap_err();
        assert!(why.contains("which the plugin sandbox hides"), "{why}");
    }
}

#[cfg(unix)]
#[test]
fn directory_plugin_config_exception_refuses_symlink_escape_but_allows_own_path() {
    use std::os::unix::fs::symlink;

    let fx = fixture();
    let config = fx._root.path().join("config");
    let plugin_dir = config.join("plugins/demo");
    let own = plugin_dir.join("own");
    std::fs::create_dir_all(&own).unwrap();
    let escape = plugin_dir.join("escape");
    symlink(&config, &escape).unwrap();
    let mut host = fx.host.clone();
    host.private.push(config.clone());

    let why = mount_plan_with_plugin_dir_and_config(
        &host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&escape),
        &fx.state,
        &plugin_dir,
        Some(&plugin_dir),
        &config,
    )
    .unwrap_err();
    assert!(why.contains("which the plugin sandbox hides"), "{why}");

    let plan = mount_plan_with_plugin_dir_and_config(
        &host,
        &SandboxNeeds::default(),
        std::slice::from_ref(&own),
        &fx.state,
        &plugin_dir,
        Some(&plugin_dir),
        &config,
    )
    .unwrap();
    assert!(
        plan.readable
            .contains(&std::fs::canonicalize(&own).unwrap())
    );
    assert!(
        !plan
            .readable
            .contains(&std::fs::canonicalize(&config).unwrap())
    );
}

#[test]
fn sandboxed_plugin_without_fs_cannot_read_a_file_in_home() {
    let Some(backend) = live_backend() else {
        return;
    };
    let fx = fixture();
    let data = fx.home.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let secret = data.join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET\n").unwrap();
    let script =
        r#"if IFS= read -r value < "$1"; then echo "$value"; echo READ; else echo DENIED; fi"#;
    let secret_arg = secret.display().to_string();
    let argv = ["sh", "-c", script, "plugin", secret_arg.as_str()];

    let (_, out, err) = run(&fx, &backend, &loaded(spec("p", &argv, &[])));
    assert!(out.contains("DENIED"), "stdout={out} stderr={err}");
    assert!(!out.contains("TOP-SECRET"), "{out}");

    // Positive control: an fs grant re-exposes that path inside the still
    // hidden home.
    let grant = format!("fs:{}", data.display());
    let (_, out, err) = run(&fx, &backend, &loaded(spec("p", &argv, &[grant.as_str()])));
    assert!(
        out.contains("TOP-SECRET") && out.contains("READ"),
        "stdout={out} stderr={err}"
    );
}

#[test]
fn sandboxed_plugin_without_network_cannot_connect_to_a_local_listener() {
    let Some(backend) = live_backend() else {
        return;
    };
    if thegn_core::util::which_path("bash").is_none() {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "if (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null; then echo CONNECTED; else echo REFUSED; fi"
    );
    let argv = ["bash", "-c", script.as_str()];
    let fx = fixture();

    let (_, out, err) = run(&fx, &backend, &loaded(spec("p", &argv, &[])));
    assert!(out.contains("REFUSED"), "stdout={out} stderr={err}");
    assert!(
        listener.accept().is_err(),
        "nothing reached the host listener"
    );

    // Positive control: network:any shares the host network.
    let (_, out, err) = run(&fx, &backend, &loaded(spec("p", &argv, &["network:any"])));
    assert!(out.contains("CONNECTED"), "stdout={out} stderr={err}");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while listener.accept().is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "listener never saw it"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sandboxed_plugin_cannot_exec_a_host_binary_outside_its_sandbox() {
    let Some(backend) = live_backend() else {
        return;
    };
    let fx = fixture();
    let bin = fx.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("host-tool");
    std::fs::write(&tool, "#!/bin/sh\necho HOST-EXEC\n").unwrap();
    crate::plugin::platform::set_mode_for_test(&tool, 0o755).unwrap();
    let tool_arg = tool.display().to_string();
    let host_pid = std::process::id().to_string();
    // The host binary is not visible, and no host process (this test) is
    // reachable from the plugin's PID namespace.
    let script =
        r#""$1" || echo NO-EXEC; kill -0 "$2" 2>/dev/null && echo SAW-HOST || echo NO-HOST"#;
    let argv = [
        "sh",
        "-c",
        script,
        "plugin",
        tool_arg.as_str(),
        host_pid.as_str(),
    ];
    let (_, out, err) = run(&fx, &backend, &loaded(spec("p", &argv, &[])));
    assert!(out.contains("NO-EXEC"), "stdout={out} stderr={err}");
    assert!(!out.contains("HOST-EXEC"), "{out}");
    assert!(out.contains("NO-HOST"), "stdout={out} stderr={err}");
}

#[test]
fn sandboxed_plugin_writes_only_its_state_dir() {
    let Some(backend) = live_backend() else {
        return;
    };
    let fx = fixture();
    let script = r#"echo kept > "$THEGN_PLUGIN_STATE_DIR/out" && echo STATE-OK; (echo x > "$1") 2>/dev/null && echo WROTE-ELSEWHERE"#;
    let elsewhere = fx.state.parent().unwrap().join("outside");
    let elsewhere_arg = elsewhere.display().to_string();
    let argv = ["sh", "-c", script, "plugin", elsewhere_arg.as_str()];
    let (_, out, err) = run(&fx, &backend, &loaded(spec("p", &argv, &[])));
    assert!(out.contains("STATE-OK"), "stdout={out} stderr={err}");
    assert!(!out.contains("WROTE-ELSEWHERE"), "{out}");
    assert!(!elsewhere.exists());
    assert_eq!(
        std::fs::read_to_string(fx.state.join("plugins/p/out")).unwrap(),
        "kept\n"
    );
}

/// macOS always has `sandbox-exec`, so the shared live tests above run there
/// instead of returning early.
#[cfg(target_os = "macos")]
#[test]
fn macos_plugin_sandbox_backend_is_sandbox_exec() {
    assert!(
        matches!(detect_backend(), Backend::SandboxExec(_)),
        "{:?}",
        detect_backend()
    );
}

/// THE-3341: a plugin whose directory has gone (renamed, deleted) is never
/// started in thegn's own cwd, where `./fetch.sh` could be a different,
/// untrusted script. The sandbox refuses it while planning mounts; the
/// trusted_native launch keeps the missing cwd and the one-shot runner refuses.
#[test]
fn a_launch_with_a_missing_plugin_dir_is_refused_not_run_in_the_host_cwd() {
    let fx = fixture();
    let gone = fx.home.join("renamed-plugin-dir");

    let mut sandboxed = loaded(spec("p", &["./fetch.sh"], &[]));
    sandboxed.dir = Some(gone.clone());
    let bwrap = Backend::Bwrap(PathBuf::from("/usr/bin/bwrap"));
    let why = resolve_launch_in(&sandboxed, &fx.state, &bwrap, &fx.host).unwrap_err();
    assert!(why.problem.contains("does not exist"), "{}", why.problem);

    let mut native = loaded(spec("p", &["./fetch.sh"], &[]));
    native.dir = Some(gone.clone());
    native.spec.trusted_native = true;
    let launch = resolve_launch_in(&native, &fx.state, &missing(), &fx.host).unwrap();
    assert_eq!(launch.cwd.as_deref(), Some(gone.as_path()));
    let err = crate::plugin::spawn_ndjson(
        &launch.argv,
        &launch.env,
        launch.cwd.as_deref(),
        Duration::from_secs(5),
    )
    .unwrap_err();
    match err {
        crate::plugin::PluginError::Spawn(why) => {
            assert!(why.contains("working directory"), "{why}");
            assert!(why.contains("does not exist"), "{why}");
        }
        other => panic!("expected a Spawn refusal, got {other:?}"),
    }
}

#[test]
fn sandbox_exec_refuses_a_missing_explicit_cwd_and_defaults_an_unspecified_cwd_to_state() {
    let fx = fixture();
    let backend = Backend::SandboxExec(PathBuf::from("/usr/bin/sandbox-exec"));
    let executable = std::env::current_exe().unwrap();
    let executable = executable.to_string_lossy();
    let root_name = fx._root.path().file_name().unwrap().to_string_lossy();
    let missing_cwd = format!("missing-configured-cwd-{root_name}");
    let mut configured = spec("p", &[executable.as_ref()], &[]);
    configured.cwd = missing_cwd;
    let configured = loaded(configured);
    let error = resolve_launch_in(&configured, &fx.state, &backend, &fx.host).unwrap_err();
    assert!(
        error.problem.contains("working directory"),
        "{}",
        error.problem
    );
    assert!(
        error.problem.contains("does not exist"),
        "{}",
        error.problem
    );

    let unspecified = loaded(spec("p", &[executable.as_ref()], &[]));
    let launch = resolve_launch_in(&unspecified, &fx.state, &backend, &fx.host).unwrap();
    let expected_state_dir = fx.state.join("plugins/p");
    assert_eq!(launch.cwd.as_deref(), Some(expected_state_dir.as_path()));
}
