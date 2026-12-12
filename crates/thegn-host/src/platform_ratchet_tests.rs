//! Architecture ratchets for the host crate (see
//! `thegn_core::test_support::ratchet`): platform-conditional code, and the
//! two render chokepoints. Each allowlist under `test/` is shrink-only and
//! explains its rule in its header.

use thegn_core::test_support::ratchet::{
    file_ratchet, has_platform_cfg, sets_state_env_directly, state_env_test_body,
};

const MANIFEST: &str = env!("CARGO_MANIFEST_DIR");

/// `#[cfg(unix|windows|target_os|…)]` belongs in `src/platform/` — the one
/// seam whose job is per-OS code — so call sites stay platform-free and a new
/// OS is a new file there, not a sweep of the tree.
#[test]
fn platform_cfgs_live_in_platform_modules() {
    file_ratchet(
        MANIFEST,
        "platform-cfg-host-ratchet.txt",
        &["platform/"],
        |_, body| has_platform_cfg(body),
        "Platform-conditional code belongs in src/platform/ (CLAUDE.md: keep the \
         seam thin, call sites platform-free). Move the `#[cfg]` arm behind a \
         `platform::` function.",
    );
}

/// Keep the hostile pane-output corpus present in the query parser test module.
#[test]
fn hostile_pane_output_corpus_is_ratchet_pinned() {
    file_ratchet(
        MANIFEST,
        "terminal-hostile-corpus-ratchet.txt",
        &[],
        |key, body| {
            key == "queries.rs"
                && body.contains("fn hostile_pane_output_corpus_is_filtered_and_bounded")
        },
        "Keep the THE-2996 hostile pane-output corpus regression test; update the ratchet only when an equivalent corpus replaces it.",
    );
}

/// Colors are composed in truecolor and quantized once, at `wire.rs`'s
/// `color_spec`; the theme resolves roles to RGB. A literal anywhere else
/// bypasses both the theme and the degradation ladder.
#[test]
fn color_literals_stay_in_the_chokepoints() {
    let re = regex::Regex::new(r"Color::Rgb|Color::TrueColor|\bRgb\s*\(|\brgb\(").unwrap();
    file_ratchet(
        MANIFEST,
        "color-literal-ratchet.txt",
        // wire.rs quantizes; caps.rs holds the resolved depth; theme* resolve
        // roles; the two ratatui bridges (apps/bridge.rs blits cells,
        // apps/mod.rs converts the Palette to tg_kit::Theme) convert whole
        // palettes, which is exactly a chokepoint's job.
        &[
            "wire.rs",
            "caps.rs",
            "theme",
            "apps/bridge.rs",
            "apps/mod.rs",
        ],
        |_, body| re.is_match(body),
        "Color literals belong to the theme (a `Hue` role resolved by the active \
         palette) and are quantized once in wire.rs. Name a role instead of an RGB.",
    );
}

/// The sprite/nix ssh call sites in thegn-host (`agent.rs`, `agent_ssh.rs`,
/// `autoscale.rs`) get their host-key options from the one chokepoint; no
/// literal here. See `thegn_core::hostkey`.
#[test]
fn host_key_literals_stay_in_the_chokepoint() {
    file_ratchet(
        MANIFEST,
        "hostkey-host-ratchet.txt",
        &[],
        |_, body| thegn_core::hostkey::is_host_key_literal(body),
        "SSH host-key options belong to the one policy chokepoint \
         (`thegn_core::hostkey::host_key_args`): name a connection class and let \
         it build the `-o` args. Do not write a StrictHostKeyChecking / \
         UserKnownHostsFile / HostKeyAlias literal at a call site.",
    );
}

/// A long-lived thread that declares no QoS class runs `Interactive` — on Apple
/// silicon that makes housekeeping (samplers, watchers, reapers) eligible for
/// the performance cores it is competing with the render loop for. Every named
/// `thread::Builder` thread should declare its class on entry
/// (`platform::qos::set_self`); see the module doc in `platform/qos.rs`.
#[test]
fn long_lived_threads_declare_a_qos_class() {
    file_ratchet(
        MANIFEST,
        "thread-qos-ratchet.txt",
        // qos.rs itself spawns threads in its own tests.
        &["platform/"],
        |_, body| undeclared_named_thread(body),
        "A named long-lived thread must declare its scheduler class with \
         `crate::platform::qos::set_self(...)` as the first statement in its \
         body (CLAUDE.md; see platform/qos.rs). Add the declaration, or — with \
         a written reason on its line — pin the file.",
    );
}

fn undeclared_named_thread(body: &str) -> bool {
    (body.contains("thread::Builder::new()") || body.contains("spawn_named("))
        && !body.contains("qos::set_self")
}

#[test]
fn undeclared_named_thread_covers_builders_and_spawn_named() {
    let cases = [
        ("thread::Builder::new()", true),
        ("spawn_named(\"thegn-x\", f)", true),
        (
            "thread::Builder::new(); qos::set_self(Qos::Background)",
            false,
        ),
        (
            "spawn_named(\"thegn-x\", f); qos::set_self(Qos::Background)",
            false,
        ),
    ];

    for (body, expected) in cases {
        assert_eq!(undeclared_named_thread(body), expected, "{body}");
    }
}

#[test]
fn threads_are_named_ratchet() {
    file_ratchet(
        MANIFEST,
        "thread-name-host-ratchet.txt",
        // proc_workload_alloc.rs is compiled only from main.rs's cfg(test) module (line 209).
        &["proc_workload_alloc.rs"],
        |key, body| {
            !thegn_core::test_support::thread_spawn::is_test_module_file(key)
                && thegn_core::test_support::thread_spawn::spawns_unnamed_thread(body)
        },
        "Name production threads with `thegn_core::thread_name::spawn_named`. \
         Each allowlist entry needs a QoS decision alongside its name.",
    );
}

/// Box-drawing / block glyphs come from `caps::active_glyphs()` (Unicode or
/// ASCII, per the detected terminal). A literal bypasses the ASCII fallback.
#[test]
fn glyph_literals_go_through_active_glyphs() {
    file_ratchet(
        MANIFEST,
        "glyph-literal-ratchet.txt",
        &["caps.rs"],
        |_, body| body.chars().any(|c| ('\u{2500}'..='\u{259f}').contains(&c)),
        "Box-drawing and block glyphs must come from `caps::active_glyphs()` so \
         the ASCII fallback (`[theme] glyphs = ascii`, non-UTF-8 locales) still \
         renders. Use the GlyphSet field instead of the literal.",
    );
}

#[test]
fn state_env_ratchet_tracks_direct_test_environment_writes() {
    file_ratchet(
        MANIFEST,
        "state-env-host-ratchet.txt",
        &["testenv.rs", "test_support/ratchet.rs"],
        |key, body| state_env_test_body(key, body).is_some_and(sets_state_env_directly),
        "Tests that mutate HOME/XDG or Windows user-state variables should use \
         testenv::IsolatedState and state_env_for so isolation works on every OS.",
    );
}

fn spawn_named_without_entry_qos(body: &str) -> Vec<usize> {
    let code = thegn_core::test_support::ratchet::code_only(body);
    let lines: Vec<&str> = code.lines().collect();
    let production_end = lines
        .windows(2)
        .position(|pair| {
            pair[0].trim() == "#[cfg(test)]" && pair[1].trim_start().starts_with("mod ")
        })
        .unwrap_or(lines.len());
    lines[..production_end]
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            if !line.contains("spawn_named(") {
                return None;
            }
            let next = lines[index + 1..production_end]
                .iter()
                .find(|candidate| !candidate.trim().is_empty());
            (!next.is_some_and(|candidate| candidate.contains("qos::set_self")))
                .then_some(index + 1)
        })
        .collect()
}

#[test]
fn qos_debt_threads_declare_on_entry() {
    const FILES: &[&str] = &[
        "cmd/attach.rs",
        "env_ui.rs",
        "env_wizard.rs",
        "handlers/provision.rs",
        "hibernator.rs",
        "hook_run.rs",
        "lifecycle.rs",
        "placement_flow.rs",
        "secret.rs",
    ];

    for file in FILES {
        let path = format!("{MANIFEST}/src/{file}");
        let body = std::fs::read_to_string(path).expect("read production source file");
        assert!(body.contains("spawn_named("), "{file} has no named thread");
        assert!(
            spawn_named_without_entry_qos(&body).is_empty(),
            "{file} has a named thread without entry QoS"
        );
    }
}

#[test]
fn spawn_named_entry_qos_predicate_tracks_the_next_statement() {
    let cases = [
        (
            "spawn_named(\"thegn-x\", f);\nqos::set_self(Qos::Background);",
            vec![],
        ),
        (
            "spawn_named(\"thegn-x\", f);\nlet x = 1;\nqos::set_self(Qos::Background);",
            vec![1],
        ),
        ("spawn_named(\"thegn-x\", f);", vec![1]),
        (
            "#[cfg(test)]\nmod tests {\nspawn_named(\"thegn-x\", f);\n}",
            vec![],
        ),
    ];

    for (source, expected) in cases {
        assert_eq!(spawn_named_without_entry_qos(source), expected, "{source}");
    }
}

fn has_runtime_platform_guard(code: &str) -> bool {
    let mut remaining = code;
    while let Some(start) = remaining.find("Path::new(\"") {
        remaining = &remaining[start + "Path::new(\"".len()..];
        let Some(end_quote) = remaining.find('\"') else {
            return false;
        };
        let path = &remaining[..end_quote];
        if path != "/bin/sh" && !path.starts_with("/proc") {
            continue;
        }
        let after_path = remaining[end_quote + 1..].trim_start();
        let Some(after_close) = after_path.strip_prefix(')') else {
            continue;
        };
        let after_close = after_close.trim_start();
        let Some(after_dot) = after_close.strip_prefix('.') else {
            continue;
        };
        let after_dot = after_dot.trim_start();
        if ["exists", "is_file", "is_dir"].iter().any(|method| {
            after_dot
                .strip_prefix(method)
                .is_some_and(|tail| tail.trim_start().starts_with('('))
        }) {
            return true;
        }
    }
    false
}

#[test]
fn converted_runtime_guards_stay_compile_time() {
    const FILES: &[&str] = &[
        "pane_pty.rs",
        "pane.rs",
        "actions.rs",
        "build_cache.rs",
        "mise_provider.rs",
        "bounded_git_probe_tests.rs",
    ];

    for file in FILES {
        let path = format!("{MANIFEST}/src/{file}");
        let body = std::fs::read_to_string(path).expect("read production source file");
        let code = thegn_core::test_support::ratchet::code_only(&body);
        assert!(
            !has_runtime_platform_guard(&code),
            "{file} still probes /proc or /bin/sh at runtime"
        );
    }
}

#[test]
fn runtime_platform_guard_predicate_tracks_only_direct_probes() {
    let cases = [
        (r#"std::path::Path::new("/proc/self/stat").exists()"#, true),
        (r#"Path::new("/bin/sh").is_file()"#, true),
        (r#"Path::new("/proc").join(pid)"#, false),
        (r#"cfg!(target_os = "linux")"#, false),
        (r#"// Path::new("/proc/self/stat").exists()"#, false),
    ];

    for (source, expected) in cases {
        let code = thegn_core::test_support::ratchet::code_only(source);
        assert_eq!(has_runtime_platform_guard(&code), expected, "{source}");
    }
}

#[test]
fn thread_builders_go_through_spawn_named_ratchet() {
    file_ratchet(
        MANIFEST,
        "thread-builder-host-ratchet.txt",
        &["proc_workload_alloc.rs"],
        |key, body| {
            !thegn_core::test_support::thread_spawn::is_test_module_file(key)
                && thegn_core::test_support::thread_spawn::builds_thread_directly(body)
        },
        "Spawn production threads with `thegn_core::thread_name::spawn_named` / \
         `try_spawn_named` (named, `thegn-` prefix, <= 15 bytes, QoS declared first); \
         the allowlist is seeded debt (THE-931) and shrink-only.",
    );
}

#[test]
fn thread_names_fit_the_comm_limit_ratchet() {
    file_ratchet(
        MANIFEST,
        "thread-name-length-host-ratchet.txt",
        &["proc_workload_alloc.rs"],
        |key, body| {
            !thegn_core::test_support::thread_spawn::is_test_module_file(key)
                && !thegn_core::test_support::thread_spawn::bad_thread_name_literals(body)
                    .is_empty()
        },
        "A thread name literal must start with `thegn-` and be at most 15 bytes (the Linux comm limit; longer names are truncated in /proc and break attribution). Use `thegn_core::thread_name::spawn_named`/`try_spawn_named`; the allowlist is seeded debt (THE-931) and shrink-only.",
    );
}

/// Keep names behind spawn wrappers in the same namespace as literal names.
/// Match-returned names are covered by mapping tests; this also catches wrapper
/// literals and names passed directly through constants.
#[test]
fn indirect_thread_names_fit_the_comm_limit() {
    fn rust_files(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }

    let workspace = std::path::Path::new(MANIFEST).join("../..");
    let crates = workspace.join("crates");
    let mut files = Vec::new();
    rust_files(&crates, &mut files);
    let constant =
        regex::Regex::new(r#"\bconst\s+([A-Z0-9_]+)\s*:\s*&(?:'static\s+)?str\s*=\s*"([^"]*)""#)
            .unwrap();
    let named_call =
        regex::Regex::new(r#"(?:(?:try_)?spawn_named|\.thread_name)\s*\(\s*([A-Z][A-Z0-9_]*)"#)
            .unwrap();
    let named_wrapper = regex::Regex::new(
        r#"(?:Lane::new|subscribe_thread|spawn_pass|spawn_reader|Worker::new|spawn)\s*\(\s*"(thegn-[^"\\]*)""#,
    )
    .unwrap();
    let mut definitions = std::collections::BTreeMap::new();
    let mut uses = Vec::new();
    let mut names = Vec::new();
    for path in files {
        let source = std::fs::read_to_string(&path).unwrap();
        for captures in constant.captures_iter(&source) {
            if let (Some(key), Some(value)) = (captures.get(1), captures.get(2)) {
                // Many `thegn-` constants are not thread names (markers, tags, signing keys,
                // fixtures). Validate the ones named as thread names here; constants passed to a
                // spawner are validated through `uses` below.
                if value.as_str().starts_with("thegn-") && key.as_str().contains("THREAD") {
                    // Validate every named thread constant, including ones
                    // passed through a helper or injected spawner rather than
                    // directly to a spawn_named call.
                    names.push((path.clone(), value.as_str().to_owned()));
                }
                definitions.insert(
                    key.as_str().to_owned(),
                    (path.clone(), value.as_str().to_owned()),
                );
            }
        }
        uses.extend(
            named_call
                .captures_iter(&source)
                .filter_map(|captures| captures.get(1).map(|name| name.as_str().to_owned())),
        );
        names.extend(named_wrapper.captures_iter(&source).filter_map(|captures| {
            captures
                .get(1)
                .map(|name| (path.clone(), name.as_str().to_owned()))
        }));
    }

    for name in uses {
        let (path, value) = definitions
            .get(&name)
            .unwrap_or_else(|| panic!("spawn_named constant {name} has no literal definition"));
        names.push((path.clone(), value.clone()));
    }
    assert!(!names.is_empty(), "expected to find thread-name constants");
    for (path, name) in names {
        assert!(
            name.starts_with("thegn-") && name.len() <= 15,
            "thread-name constant in {} violates Linux comm limit: {name}",
            path.display()
        );
    }
}

#[test]
fn burned_down_builder_files_use_spawn_named_with_entry_qos() {
    // THE-931 slice f: these files left thread-builder-host-ratchet.txt; keep them there.
    const ENTRY_QOS: &[&str] = &[
        "notification_sound.rs",
        "pane_writer.rs",
        "preview_watch.rs",
        "startup_heal.rs",
    ];
    const BUILDER_ONLY: &[&str] = &["monitor_sampler.rs"]; // QoS is declared inside the boxed task it spawns

    for file in ENTRY_QOS.iter().chain(BUILDER_ONLY) {
        let path = format!("{MANIFEST}/src/{file}");
        let body = std::fs::read_to_string(path).expect("read production source file");
        assert!(
            !thegn_core::test_support::thread_spawn::builds_thread_directly(&body),
            "{file} still builds a thread directly"
        );
        assert!(body.contains("spawn_named("), "{file} has no named spawn");
    }

    for file in ENTRY_QOS {
        let path = format!("{MANIFEST}/src/{file}");
        let body = std::fs::read_to_string(path).expect("read production source file");
        assert!(
            spawn_named_without_entry_qos(&body).is_empty(),
            "{file} has a named thread without entry QoS"
        );
    }
}
