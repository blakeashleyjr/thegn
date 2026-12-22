//! "No literal outside the tokens": a source scan.
//!
//! The view and ui sources may not contain a pixel size, ratio, alpha or
//! duration literal of their own, or construct a colour: those live in
//! `tokens.rs` and are referenced by name. The scan reads every source file
//! under `src/view` and `src/ui` (except `tokens.rs`, test files and test
//! modules), strips comments and strings, and fails on
//!
//! - any float literal other than `0.0`, `0.5`, `1.0`, `2.0` (halving,
//!   centring and identity),
//! - an `Rgba(` / `rgb8(` colour constructor,
//! - a `Duration::from_*` call.
//!
//! Integers are not policed: pixel quantities are `f32` here, so an integer
//! is a count, an index or a tag. An exception goes in [`ALLOWED`] with a
//! reason.

use std::fs;
use std::path::{Path, PathBuf};

/// `(file suffix, literal, why)`.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "view/mod.rs",
        "0.55",
        "NullText: a fake advance for the throwaway hit map, never drawn",
    ),
    (
        "view/mod.rs",
        "0.6",
        "NullText: a fake cell advance, never drawn",
    ),
    (
        "view/mod.rs",
        "1.25",
        "NullText: a fake line height, never drawn",
    ),
    (
        "view/center.rs",
        "100.0",
        "a percentage: the 'fit N%' label",
    ),
    ("view/mod.rs", "1024.0", "bytes per KiB in human_bytes"),
];

const FLOAT_OK: &[&str] = &["0.0", "0.5", "1.0", "2.0"];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !matches!(
                name,
                "tokens.rs" | "tests.rs" | "lint.rs" | "alloc_probe.rs" | "testkit.rs"
            ) {
                out.push(p);
            }
        }
    }
}

/// The production code of `src`: no comments, no string contents, no
/// `#[cfg(test)]` tail.
fn production(src: &str) -> String {
    let cut = src.find("#[cfg(test)]").unwrap_or(src.len());
    let src = &src[..cut];
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '"' => {
                out.push('"');
                while let Some(n) = chars.next() {
                    match n {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
                out.push('"');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Float literals in `code` (`digits.digits`, not part of an identifier or
/// a longer number, not a tuple index `x.0`).
fn float_literals(code: &str) -> Vec<String> {
    let b: Vec<char> = code.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit()
            && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_' || b[i - 1] == '.'))
        {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < b.len() && b[j] == '.' && b[j + 1].is_ascii_digit() {
                let mut k = j + 1;
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                out.push(b[i..k].iter().collect());
                i = k;
                continue;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn violations(rel: &str, code: &str) -> Vec<String> {
    let allowed = |lit: &str| {
        ALLOWED
            .iter()
            .any(|(f, l, _)| rel.ends_with(f) && *l == lit)
    };
    let mut v = Vec::new();
    for lit in float_literals(code) {
        if !FLOAT_OK.contains(&lit.as_str()) && !allowed(&lit) {
            v.push(format!("{rel}: float literal {lit}"));
        }
    }
    for pat in ["Rgba(", "rgb8(", "Duration::from_"] {
        if code.contains(pat) {
            v.push(format!("{rel}: `{pat}` outside tokens.rs"));
        }
    }
    v
}

#[test]
fn no_size_alpha_colour_or_duration_literal_outside_the_tokens() {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let root = Path::new(manifest).join("src");
    let mut files = Vec::new();
    sources(&root.join("view"), &mut files);
    sources(&root.join("ui"), &mut files);
    assert!(files.len() >= 15, "found the sources: {}", files.len());
    let mut bad = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&root).unwrap_or(&f).display().to_string();
        let text = fs::read_to_string(&f).unwrap_or_default();
        bad.extend(violations(&rel, &production(&text)));
    }
    assert!(
        bad.is_empty(),
        "move these into ui/tokens.rs (or ALLOWED with a reason):\n{}",
        bad.join("\n")
    );
}

#[test]
fn the_scanner_catches_what_it_claims_to_and_ignores_the_rest() {
    let code = production(
        "let a = 12.5; // 99.9\nlet s = \"3.14\"; let c = Rgba([0.1, 0.2, 0.3, 1.0]); x.0 = y.1; 1.0 + 0.5 * 2.0;",
    );
    assert_eq!(
        float_literals(&code),
        vec!["12.5", "0.1", "0.2", "0.3", "1.0", "1.0", "0.5", "2.0"]
    );
    let v = violations("view/x.rs", &code);
    assert!(
        v.iter().any(|m| m.contains("12.5")) && v.iter().any(|m| m.contains("Rgba(")),
        "{v:?}"
    );
    assert!(
        !v.iter().any(|m| m.contains("99.9") || m.contains("3.14")),
        "comments and strings are ignored: {v:?}"
    );
    assert!(
        violations(
            "view/x.rs",
            &production("let d = Duration::from_millis(5);")
        )
        .iter()
        .any(|m| m.contains("Duration"))
    );
    assert!(violations("view/x.rs", &production("let ok = 2.0 * 0.5 + 0.0; // 7.5")).is_empty());
    assert!(production("fn a() {}\n#[cfg(test)]\nmod t { const X: f32 = 9.9; }").contains("fn a"));
    assert!(!production("fn a() {}\n#[cfg(test)]\nmod t { const X: f32 = 9.9; }").contains("9.9"));
}
