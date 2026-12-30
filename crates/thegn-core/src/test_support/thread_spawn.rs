//! Helpers for ratcheting production thread naming.

use regex::Regex;

/// Return whether production code contains a bare `thread::spawn` call.
///
/// The scan stops at the first inline `#[cfg(test)]` or
/// `#[cfg(all(test, ..))]` module. Consequently production code placed after
/// such a module is not scanned. A direct `use std::thread::spawn; spawn(..)`
/// import is also outside this lexical check.
pub fn spawns_unnamed_thread(code: &str) -> bool {
    let code = production_code_without_literals(code);

    Regex::new(r"(?:^|[^A-Za-z0-9_])thread::spawn\s*\(")
        .expect("thread spawn predicate regex is valid")
        .is_match(&code)
}

/// Return whether production code constructs a thread with `thread::Builder`.
///
/// Production threads go through `thegn_proto::thread_name::spawn_named` or
/// `try_spawn_named`; a direct Builder is debt because those helpers are the
/// naming chokepoint (which lives in `thegn-proto/src/thread_name.rs`, outside
/// every crate this ratchet scans).
pub fn builds_thread_directly(code: &str) -> bool {
    let code = production_code_without_literals(code);

    Regex::new(r"(?:^|[^A-Za-z0-9_])thread::Builder::new\s*\(")
        .expect("thread builder predicate regex is valid")
        .is_match(&code)
}

/// Return whether a source file is a whole-file test module (or part of a
/// `tests/` module directory) excluded from production thread scans.
pub fn is_test_module_file(key: &str) -> bool {
    let (dirs, file_name) = key.rsplit_once('/').unwrap_or(("", key));
    file_name == "tests.rs"
        || file_name.ends_with("_tests.rs")
        || dirs.split('/').any(|dir| dir == "tests")
}

/// Return thread-name literals that lack the `thegn-` prefix or exceed Linux's
/// 15-byte comm limit. For `format!` names, the literal prefix before the
/// first `{` is checked. Variables, constants and helper-returned names remain
/// unchecked because a lexical scan cannot evaluate them.
pub fn bad_thread_name_literals(code: &str) -> Vec<String> {
    let mut code = crate::test_support::ratchet::code_only(code);
    let blanked = crate::test_support::ratchet::blank_literals(&code);
    // Blanking preserves byte offsets, so the header found in the blanked
    // text truncates the literal-bearing text at the same place.
    if let Some(test_module) = inline_test_module_start(&blanked) {
        code.truncate(test_module);
    }

    Regex::new(
        r#"(?:\bthread::Builder::new\(\)\s*\.name|\.thread_name|\bspawn_named|\btry_spawn_named)\s*\(\s*(?:"([^"\\]*)"|&?\s*format!\s*\(\s*"([^"\\]*)")"#,
    )
    .expect("thread name literal regex is valid")
    .captures_iter(&code)
    .filter_map(|captures| {
        captures
            .get(1)
            .or_else(|| captures.get(2))
            .map(|name| name.as_str())
    })
    .filter(|name| {
        let prefix = name.split_once('{').map_or(*name, |(prefix, _)| prefix);
        prefix.len() > 15 || !prefix.starts_with("thegn-")
    })
    .map(str::to_owned)
    .collect()
}

/// Comment-free, literal-blanked production code: everything before the first
/// inline test module. Literal text can neither match a predicate nor fake a
/// test-module header that would hide later production code.
fn production_code_without_literals(code: &str) -> String {
    let code = crate::test_support::ratchet::code_only(code);
    let mut code = crate::test_support::ratchet::blank_literals(&code);
    if let Some(test_module) = inline_test_module_start(&code) {
        code.truncate(test_module);
    }
    code
}

/// Byte offset of the first inline module whose attribute lines make it
/// test-only. Each attribute line must hold only attributes (it ends in `]`):
/// a line such as `#[cfg(test)] mod tests;` or `#[cfg(test)] use x;` is a
/// complete item, so it must not lend its `cfg(test)` to the next `mod`.
fn inline_test_module_start(code: &str) -> Option<usize> {
    let header = Regex::new(
        r"(?m)((?:^[ \t]*#[^\n]*\][ \t]*\r?\n)+)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{",
    )
    .expect("inline module header regex is valid");

    header.captures_iter(code).find_map(|captures| {
        let attributes = captures.get(1)?.as_str();
        if has_test_only_cfg(attributes) {
            captures.get(0).map(|capture| capture.start())
        } else {
            None
        }
    })
}

/// Whether `attributes` carries a `#[cfg(test)]` or `#[cfg(all(test, ..))]`
/// attribute: one whose predicate can only hold under `cfg(test)`. The
/// predicate is split on top-level commas with balanced parentheses, so
/// nested arguments such as `not(windows)` are read whole and a `test`
/// that is only a string (`feature = "test"`) or sits under `not(..)` or
/// `any(..)` does not count.
fn has_test_only_cfg(attributes: &str) -> bool {
    let attributes = crate::test_support::ratchet::blank_literals(
        &crate::test_support::ratchet::code_only(attributes),
    );
    let opener = Regex::new(r"#\[\s*cfg\s*\(").expect("cfg opener regex is valid");
    opener.find_iter(&attributes).any(|open| {
        balanced_args(&attributes[open.end()..]).is_some_and(|args| {
            let [predicate] = args.as_slice() else {
                return false;
            };
            if *predicate == "test" {
                return true;
            }
            predicate
                .strip_prefix("all")
                .map(str::trim_start)
                .and_then(|rest| rest.strip_prefix('('))
                .and_then(balanced_args)
                .is_some_and(|args| args.contains(&"test"))
        })
    })
}

/// Split the text up to the `)` that closes an already-opened `(` into its
/// trimmed top-level comma-separated arguments. `None` if it never closes.
fn balanced_args(text: &str) -> Option<Vec<&str>> {
    let mut depth = 0usize;
    let mut start = 0;
    let mut args = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in text.bytes().enumerate() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'(' => depth += 1,
            b')' if depth == 0 => {
                let last = text[start..index].trim();
                if !last.is_empty() || !args.is_empty() {
                    args.push(last);
                }
                return Some(args);
            }
            b')' => depth -= 1,
            b',' if depth == 0 => {
                args.push(text[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        bad_thread_name_literals, builds_thread_directly, is_test_module_file,
        spawns_unnamed_thread,
    };

    #[test]
    fn builds_thread_directly_finds_production_builders() {
        let cases = [
            ("std::thread::Builder::new().spawn(f);", true),
            (
                "#[cfg(test)]\nmod tests { std::thread::Builder::new(); }",
                false,
            ),
            ("// thread::Builder::new()", false),
            ("spawn_named(\"thegn-worker\", f);", false),
            ("tokio::runtime::Builder::new_multi_thread();", false),
            ("let s = \"thread::Builder::new()\";", false),
            (
                "let s = \"\n#[cfg(test)]\nmod x {\";\nstd::thread::Builder::new();",
                true,
            ),
        ];

        for (source, expected) in cases {
            assert_eq!(builds_thread_directly(source), expected, "{source}");
        }
    }

    #[test]
    fn test_module_files_are_recognized_by_basename() {
        let cases = [
            ("db_tests.rs", true),
            ("plugin/session/tests.rs", true),
            ("issue/gh_run/unix_tests.rs", true),
            ("control/tests/scopes.rs", true),
            ("control/tests/mod.rs", true),
            ("latests/run.rs", false),
            ("tests_util.rs", false),
            ("run.rs", false),
        ];

        for (key, expected) in cases {
            assert_eq!(is_test_module_file(key), expected, "{key}");
        }
    }

    #[test]
    fn predicate_distinguishes_bare_and_named_spawn_calls() {
        let cases = [
            ("std::thread::spawn(|| {});", true),
            ("use std::thread; thread::spawn (|| {});", true),
            ("thread::Builder::new().name(\"x\").spawn(|| {});", false),
            ("spawn_named(\"thegn-x\", || {});", false),
            ("named_thread::spawn(|| {});", false),
            (
                "tokio::spawn(async {}); tokio::task::spawn_blocking(|| {});",
                false,
            ),
            ("#[cfg(test)]\nmod tests { thread::spawn(|| {}); }", false),
            (
                "#[cfg(all(test, unix))]\n#[allow(dead_code)]\nmod t { thread::spawn(|| {}); }",
                false,
            ),
            ("#[cfg(not(test))] mod real { thread::spawn(|| {}); }", true),
            ("#[cfg(test)] mod tests;\nthread::spawn(|| {});", true),
            (
                "#[cfg(test)] mod tests;\nmod real { thread::spawn(|| {}); }",
                true,
            ),
            (
                "#[cfg(test)] use super::*;\npub(crate) mod real { thread::spawn(|| {}); }",
                true,
            ),
            (
                "#[cfg(all(test, not(windows)))]\nmod tests { thread::spawn(|| {}); }",
                false,
            ),
            (
                "#[cfg(all(test, target_os = \"linux\"))]\nmod tests { thread::spawn(|| {}); }",
                false,
            ),
            (
                "#[cfg(all(feature = \"test\", unix))]\nmod real { thread::spawn(|| {}); }",
                true,
            ),
            (
                "#[cfg(all(unix, not(test)))]\nmod real { thread::spawn(|| {}); }",
                true,
            ),
            (
                "#[cfg(any(test, feature = \"x\"))]\nmod real { thread::spawn(|| {}); }",
                true,
            ),
            ("// thread::spawn(|| {});", false),
            ("let s = \"thread::spawn(\";", false),
            ("let s = r#\"thread::spawn(\"#;", false),
            ("let c = '\"'; let s = \"thread::spawn(\";", false),
            (
                "let s = \"\n#[cfg(test)]\nmod x {\";\nthread::spawn(|| {});",
                true,
            ),
        ];

        for (source, expected) in cases {
            assert_eq!(spawns_unnamed_thread(source), expected, "{source}");
        }
    }

    #[test]
    fn cfg_text_inside_doc_literals_does_not_hide_production_modules() {
        let source = r##"#[doc = "Example: #[cfg (test)]"]
mod production {
    thread::spawn(|| {});
    std::thread::Builder::new().name("bad-worker");
}"##;

        assert!(spawns_unnamed_thread(source));
        assert!(builds_thread_directly(source));
        assert_eq!(
            bad_thread_name_literals(source),
            vec!["bad-worker".to_string()]
        );
    }

    #[test]
    fn bad_thread_name_literals_cover_builder_and_spawn_named_shapes() {
        let cases: [(&str, &[&str]); 16] = [
            (
                r#"std::thread::Builder::new().name("thegn-plugin-once".into()).spawn(f);"#,
                &["thegn-plugin-once"],
            ),
            (
                "std::thread::Builder::new()\n    .name(\"bridge-fs-flush\".into())\n    .spawn(f);",
                &["bridge-fs-flush"],
            ),
            (
                r#"thegn_core::thread_name::spawn_named("thegn-plug-once", f);"#,
                &[],
            ),
            (
                r#"try_spawn_named("thegn-123456789a", f);"#,
                &["thegn-123456789a"],
            ),
            (r#"spawn_named("thegn-12345678a", f);"#, &[]),
            (
                r#"tokio::runtime::Builder::new_multi_thread().thread_name("thegn-rt");"#,
                &[],
            ),
            (
                r#".thread_name("tokio-runtime-worker")"#,
                &["tokio-runtime-worker"],
            ),
            (
                r#"std::thread::Builder::new().name(format!("mcp-up-{n}"))"#,
                &["mcp-up-{n}"],
            ),
            (r#"spawn_named(format!("thegn-x-{n}"), f)"#, &[]),
            (r#"spawn_named(format!("thegn-mcp-{n}"), f)"#, &[]),
            (
                r#"try_spawn_named(&format!("thegn-a-very-long-{n}"), f)"#,
                &["thegn-a-very-long-{n}"],
            ),
            (
                r#"clap::Arg::new("x").name("a-very-long-argument-name")"#,
                &[],
            ),
            (r#"// std::thread::Builder::new().name("bad-name")"#, &[]),
            (
                r##"#[cfg(test)]
mod tests { fn t() { std::thread::Builder::new().name("private-late-resource"); } }"##,
                &[],
            ),
            (
                "let s = \"\n#[cfg(test)]\nmod x {\";\nspawn_named(\"late-name\", f);",
                &["late-name"],
            ),
            (
                "#[cfg(test)] mod tests;\nmod real { fn f() { spawn_named(\"hidden-name\", f); } }",
                &["hidden-name"],
            ),
        ];

        for (source, expected) in cases {
            let names: Vec<String> = bad_thread_name_literals(source);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            assert_eq!(names, expected, "{source}");
        }
    }
}
