//! Locality ratchet for the control API (R14-M1, R15-M2).
//!
//! `AuthCtx::is_local()` is a TRANSPORT fact ("no pairing row"), true for the
//! owner and for a push-inbox dispatch admitted on behalf of a remote sender.
//! Every entitlement asks `AuthCtx::is_local_owner()`. This test pins the few
//! production sites that really mean transport locality, construct the owner,
//! or test the peer identity, in `test/control-locality-ratchet.txt`, each with
//! a written reason, and fails on any new use — so a future
//! `if ctx.is_local() { whole report }` cannot land unnoticed.
//!
//! Scanned: the control surface in `thegn-svc`, the owner's in-process handle in
//! `thegn-host` (`control_handle*`) and the host daemon (the push inbox lives
//! there and must never dispatch as the owner). Inline `mod tests {` blocks (and
//! any `#[cfg(test)] mod x {` block) are skipped by indentation, never the rest
//! of the file; a `mod tests;` declaration skips nothing. Test files are skipped
//! by name (`tests.rs`, `*_tests.rs`) or by living in a `tests/` directory.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn scanned_files() -> Vec<PathBuf> {
    let crates = crates_dir();
    let mut files = Vec::new();
    rs_files(&crates.join("thegn-svc/src/control"), &mut files);
    rs_files(&crates.join("thegn-host/src/control_handle"), &mut files);
    rs_files(&crates.join("thegn-host/src/daemon"), &mut files);
    files.push(crates.join("thegn-host/src/control_handle.rs"));
    files.retain(|path| {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let in_tests_dir = path
            .strip_prefix(&crates)
            .is_ok_and(|rel| rel.components().any(|c| c.as_os_str() == "tests"));
        name != "tests.rs" && !name.ends_with("_tests.rs") && !in_tests_dir && path.exists()
    });
    files.sort();
    files
}

/// `line` without a trailing `//` comment. A `//` inside a string literal
/// (a URL, a path) does not cut the line.
fn strip_comment(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if !in_string
            && c == '\''
            && chars.get(i + 1) == Some(&'"')
            && chars.get(i + 2) == Some(&'\'')
        {
            out.extend(&chars[i..i + 3]);
            i += 3;
            continue;
        }
        if in_string && c == '\\' {
            out.extend(&chars[i..(i + 2).min(chars.len())]);
            i += 2;
            continue;
        }
        if c == '"' {
            in_string = !in_string;
        }
        if !in_string && c == '/' && chars.get(i + 1) == Some(&'/') {
            break;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// `(indent, name)` when `line` opens an inline module block (`mod x {`).
fn inline_mod(line: &str) -> Option<(String, String)> {
    let indent: String = line.chars().take_while(|c| *c == ' ').collect();
    let mut rest = line.trim_start();
    if let Some(after) = rest.strip_prefix("pub") {
        rest = match after.strip_prefix('(') {
            Some(inner) => inner.split_once(") ")?.1,
            None => after.strip_prefix(' ')?,
        };
    }
    let name = rest.strip_prefix("mod ")?.strip_suffix(" {")?;
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        .then(|| (indent, name.to_string()))
}

/// The file's code lines (comments dropped), with test modules blanked out.
/// A test module is an inline `mod tests {` or any inline module directly
/// after `#[cfg(test)]`; it ends at the closing brace at its own indent.
fn production_lines(body: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut skip: Option<String> = None;
    let mut previous = String::new();
    for line in body.lines() {
        if let Some(indent) = &skip {
            if line == format!("{indent}}}") {
                skip = None;
            }
            lines.push(String::new());
            continue;
        }
        if let Some((indent, name)) = inline_mod(line)
            && (name == "tests" || previous.trim() == "#[cfg(test)]")
        {
            skip = Some(indent);
            lines.push(String::new());
            previous = line.to_string();
            continue;
        }
        lines.push(strip_comment(line));
        if !line.trim().is_empty() {
            previous = line.to_string();
        }
    }
    lines
}

/// The identifier after the nearest `fn ` at or above `index`.
fn enclosing_fn(lines: &[String], index: usize) -> String {
    for line in lines[..=index].iter().rev() {
        let mut rest = line.as_str();
        while let Some(at) = rest.find("fn ") {
            let before_ok = at == 0 || !rest.as_bytes()[at - 1].is_ascii_alphanumeric();
            let name: String = rest[at + 3..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if before_ok && !name.is_empty() {
                return name;
            }
            rest = &rest[at + 3..];
        }
    }
    "-".to_string()
}

/// How often `needle` appears in `line` not followed by an identifier char
/// (so `AuthCtx::is_local` does not match `AuthCtx::is_local_owner`).
fn count_word_end(line: &str, needle: &str) -> usize {
    line.match_indices(needle)
        .filter(|(at, _)| {
            !line[at + needle.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .count()
}

/// Every pinned token on `line`, once per occurrence.
fn tokens_in(line: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    let mut add = |token: &'static str, n: usize| found.extend(std::iter::repeat_n(token, n));
    add(".is_local()", line.matches(".is_local()").count());
    // The path spelling: `AuthCtx::is_local(&c)`, `.map(AuthCtx::is_local)`.
    add(
        "AuthCtx::is_local",
        count_word_end(line, "AuthCtx::is_local"),
    );
    add(
        "AuthCtx::local_admin()",
        line.matches("AuthCtx::local_admin()").count(),
    );
    // A peer-identity test that is true for every in-process dispatch,
    // admitted ones included.
    add(
        "implicit_local_admin(",
        line.matches("implicit_local_admin(").count(),
    );
    add("dispatch_owner(", line.matches("dispatch_owner(").count());
    // The raw local pairing id, however it is spelled.
    if line.contains("\"local\"") && line.contains("pairing_id") {
        add("pairing_id \"local\"", 1);
    }
    found
}

/// `file::fn::token` → how many production uses.
fn found_uses() -> BTreeMap<String, usize> {
    let crates = crates_dir();
    let mut found = BTreeMap::new();
    for path in scanned_files() {
        let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let rel = path
            .strip_prefix(&crates)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let lines = production_lines(&body);
        for (index, line) in lines.iter().enumerate() {
            for token in tokens_in(line) {
                let key = format!("{rel}::{}::{token}", enclosing_fn(&lines, index));
                *found.entry(key).or_insert(0) += 1;
            }
        }
    }
    found
}

/// `file::fn::token` → (allowed count, reason). Read with the same helper, and
/// so the same path resolution, as the other Rust ratchets.
fn allowlist() -> BTreeMap<String, (usize, String)> {
    let mut out = BTreeMap::new();
    for line in thegn_core::test_support::ratchet::allowlist(
        env!("CARGO_MANIFEST_DIR"),
        "control-locality-ratchet.txt",
    ) {
        let (entry, reason) = line
            .split_once("  # ")
            .unwrap_or_else(|| panic!("allowlist line needs a `  # reason`: {line}"));
        assert!(
            reason.trim().len() >= 10,
            "allowlist reason too thin: {line}"
        );
        let (key, count) = entry
            .rsplit_once(" = ")
            .unwrap_or_else(|| panic!("allowlist line needs `key = count`: {line}"));
        let count: usize = count.trim().parse().expect("count is a number");
        let previous = out.insert(key.trim().to_string(), (count, reason.trim().to_string()));
        assert!(previous.is_none(), "duplicate allowlist key: {line}");
    }
    out
}

#[test]
fn control_locality_uses_are_pinned() {
    let found = found_uses();
    let allowed = allowlist();
    let mut problems = Vec::new();
    for (key, count) in &found {
        match allowed.get(key) {
            None => problems.push(format!(
                "NEW `{key}` ({count}x): an entitlement (whole vs redacted, user-level topics, \
                 override, cap or rate-limit exemption, owner-only namespace) must ask \
                 `AuthCtx::is_local_owner()`, because `is_local()` and `implicit_local_admin` are \
                 also true for a push-inbox dispatch admitted for a REMOTE sender. If this \
                 really is transport locality, add it to test/control-locality-ratchet.txt with \
                 a reason."
            )),
            Some((limit, _)) if count > limit => problems.push(format!(
                "MORE uses of `{key}`: {count} found, {limit} allowed (see test/control-locality-ratchet.txt)"
            )),
            Some(_) => {}
        }
    }
    for (key, (limit, _)) in &allowed {
        match found.get(key) {
            None => problems.push(format!(
                "STALE allowlist entry `{key}`: no longer present; the list is shrink-only, delete it"
            )),
            Some(count) if count < limit => problems.push(format!(
                "STALE count for `{key}`: {count} found, {limit} listed; lower it"
            )),
            Some(_) => {}
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The raw constant is how a "local" caller is spelled; it must not leak out
/// of the module that owns the notion.
#[test]
fn the_local_pairing_id_constant_stays_in_auth() {
    for path in scanned_files() {
        if path.file_name().is_some_and(|name| name == "auth.rs") {
            continue;
        }
        let body = fs::read_to_string(&path).unwrap_or_default();
        let code = production_lines(&body).join("\n");
        assert!(
            !code.contains("LOCAL_PAIRING_ID"),
            "{} names the local pairing id directly; use AuthCtx::is_local_owner",
            path.display()
        );
    }
}

/// The scanner finds what it is supposed to find, and skips only test blocks.
#[test]
fn the_scanner_sees_the_known_sites_and_skips_only_test_blocks() {
    // A test module split into a `tests/` directory is not production code.
    assert!(
        !scanned_files()
            .iter()
            .any(|path| path.ends_with("control/tests/mod.rs"))
    );
    let found = found_uses();
    assert!(
        found
            .keys()
            .any(|key| key.ends_with("auth.rs::is_local_owner::.is_local()")),
        "the definition of ownership must be visible to the scanner: {found:?}"
    );
    // `control/mod.rs` declares `mod tests;` early; the rest must be scanned.
    let source = fs::read_to_string(crates_dir().join("thegn-svc/src/control/mod.rs")).unwrap();
    let scanned = production_lines(&source)
        .iter()
        .filter(|l| !l.is_empty())
        .count();
    assert!(
        scanned > 500,
        "mod.rs was truncated by `mod tests;`: {scanned}"
    );

    let lines: Vec<String> = ["fn a() {", "    if ctx.is_local() {", "}"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(enclosing_fn(&lines, 1), "a");
    // A comment is dropped; a `//` inside a string is not a comment.
    assert_eq!(strip_comment("let x = 1; // ctx.is_local()"), "let x = 1; ");
    assert_eq!(
        strip_comment(r#"let u = "http://x"; ctx.is_local()"#),
        r#"let u = "http://x"; ctx.is_local()"#
    );
    // Only inline test modules are skipped, by indentation; code after them
    // and a `mod tests;` declaration are scanned.
    let lines = production_lines(
        "mod tests;\nfn a() { x.is_local() }\n#[cfg(test)]\nmod t {\n    fn b() { y.is_local() }\n}\nfn c() { z.is_local() }\nmod tests {\n    q.is_local()\n}\nfn d() { w.is_local() }",
    );
    let hits: Vec<&String> = lines.iter().filter(|l| l.contains(".is_local()")).collect();
    assert_eq!(hits.len(), 3, "{lines:?}");
    // Every spelling of the pinned notions is seen.
    for (line, token) in [
        ("AuthCtx::is_local(&c)", "AuthCtx::is_local"),
        (".map(AuthCtx::is_local)", "AuthCtx::is_local"),
        (
            "auth::implicit_local_admin(a, b, c)",
            "implicit_local_admin(",
        ),
        ("http::dispatch_owner(s, c, m, p, b)", "dispatch_owner("),
        ("pairing_id: \"local\".into(),", "pairing_id \"local\""),
        ("\"local\" == ctx.pairing_id", "pairing_id \"local\""),
    ] {
        assert!(tokens_in(line).contains(&token), "{line}");
    }
    assert!(tokens_in("ctx.is_local_owner()").is_empty());
    assert!(tokens_in("AuthCtx::is_local_owner(&c)").is_empty());
}
