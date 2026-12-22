//! Shrink-only ratchet: every `unsafe { … }` block and `unsafe impl` carries a
//! `// SAFETY:` comment explaining why it is sound.
//!
//! The rule is the Google Rust guide's "Unsafe code" section ("Add a safety
//! comment starting with SAFETY:") and clippy's `undocumented_unsafe_blocks`.
//! That lint cannot be switched on workspace-wide yet (the existing debt is
//! pinned per file below), so this source scan keeps NEW unsafe code honest
//! while the pinned files are paid down. Crates with no unsafe code at all use
//! `#![forbid(unsafe_code)]` in their lib.rs instead.

use thegn_core::test_support::ratchet::{code_only, file_ratchet, sources};

const WHY: &str = "Every `unsafe { … }` block and `unsafe impl` needs a `// SAFETY:` comment \
on the lines just above it (or on the same line) saying why the operation is sound: which \
invariant holds and who upholds it (Google Rust style guide, \"Unsafe code\"; clippy \
`undocumented_unsafe_blocks`). This list is shrink-only: document the unsafe site and delete \
the entry.";

/// How far above an unsafe site a `SAFETY:` comment may sit. rustfmt puts
/// the comment directly above the statement, which can start a few lines
/// before the `unsafe` keyword (`let x =\n    unsafe { … }`).
const WINDOW: usize = 6;

/// True when the line has the whole word `unsafe` at byte `at`, outside a
/// same-line string literal.
fn is_unsafe_keyword(line: &str, at: usize) -> bool {
    let before = line[..at].chars().next_back();
    let after = line[at + "unsafe".len()..].chars().next();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let quotes = line[..at].matches('"').count() - line[..at].matches("\\\"").count();
    !word(before) && !word(after) && quotes.is_multiple_of(2)
}

/// True when the source has an unsafe block or impl without a nearby SAFETY
/// comment. `code` is the line-preserving result of `code_only`.
fn has_undocumented_unsafe(raw: &str, code: &str) -> bool {
    let raw_lines: Vec<&str> = raw.lines().collect();
    code.lines().enumerate().any(|(index, line)| {
        line.match_indices("unsafe").any(|(at, _)| {
            if !is_unsafe_keyword(line, at) {
                return false;
            }
            let rest = line[at + "unsafe".len()..].trim_start();
            let is_site = rest.starts_with('{') || rest.starts_with("impl ");
            let documented = (index.saturating_sub(WINDOW)..=index).any(|row| {
                raw_lines
                    .get(row)
                    .is_some_and(|text| text.contains("SAFETY:"))
            });
            is_site && !documented
        })
    })
}

fn ratchet(crate_dir: &str, name: &str) {
    let raw: std::collections::BTreeMap<String, String> =
        sources(crate_dir, &[]).into_iter().collect();
    file_ratchet(
        crate_dir,
        name,
        &[],
        |key, code| {
            raw.get(key)
                .is_some_and(|body| has_undocumented_unsafe(body, code))
        },
        WHY,
    );
}

#[test]
fn safety_comment_ratchet_pins_core() {
    ratchet(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../thegn-core"),
        "safety-comment-core-ratchet.txt",
    );
}

#[test]
fn safety_comment_ratchet_pins_svc() {
    ratchet(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../thegn-svc"),
        "safety-comment-svc-ratchet.txt",
    );
}

#[test]
fn safety_comment_ratchet_pins_host() {
    ratchet(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../thegn-host"),
        "safety-comment-host-ratchet.txt",
    );
}

#[test]
fn safety_comment_ratchet_pins_leaf_crates() {
    for (krate, name) in [
        ("thegn-metrics", "safety-comment-metrics-ratchet.txt"),
        ("thegn-media", "safety-comment-media-ratchet.txt"),
        ("thegn-proc", "safety-comment-proc-ratchet.txt"),
        ("thegn-proxy", "safety-comment-proxy-ratchet.txt"),
        ("thegn-voice", "safety-comment-voice-ratchet.txt"),
    ] {
        ratchet(&format!("{}/../{krate}", env!("CARGO_MANIFEST_DIR")), name);
    }
}

#[test]
fn safety_comment_predicate_flags_only_undocumented_sites() {
    let check = |src: &str| has_undocumented_unsafe(src, &code_only(src));
    for bad in [
        "fn f() { unsafe { libc::getpid() }; }",
        "let pid =\n    unsafe { libc::getpid() };",
        "unsafe impl Send for Handle {}",
        "// Not a safety note.\nfn f() { unsafe { g() } }",
    ] {
        assert!(check(bad), "expected an undocumented unsafe site: {bad}");
    }
    for good in [
        "// SAFETY: getpid has no preconditions.\nlet pid = unsafe { libc::getpid() };",
        "let pid = unsafe { libc::getpid() }; // SAFETY: no preconditions.",
        "// SAFETY: access is synchronized.\nunsafe impl Send for Handle {}",
        "/// # Safety\n/// The caller owns `fd`.\npub unsafe fn adopt(fd: i32) {}",
        "unsafe extern \"C\" {\n    fn getpid() -> i32;\n}",
        "#[unsafe(no_mangle)]\npub extern \"C\" fn f() {}",
        "let s = \"unsafe { not code }\";",
        "// unsafe { commented out }\nlet x = 1;",
        "#![forbid(unsafe_code)]",
    ] {
        assert!(!check(good), "unexpected undocumented unsafe site: {good}");
    }
}
