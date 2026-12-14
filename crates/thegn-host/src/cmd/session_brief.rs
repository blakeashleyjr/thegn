//! Resolve a plain session-open prompt from an optional brief file.

use anyhow::Result;
use std::io::Read;
use std::path::Path;

const MAX_BRIEF_FILE_BYTES: usize = 256 * 1024;

fn truncation_warning(path: &str, rendered_bytes: usize) -> String {
    format!(
        "warning: brief file `{path}` rendered to {rendered_bytes} bytes and was truncated to the {}-byte cap",
        thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES
    )
}

#[expect(
    clippy::disallowed_macros,
    reason = "user-visible stderr warning about a truncated brief"
)]
pub(crate) fn resolve_brief(
    prompt: &str,
    brief_file: Option<&str>,
    raw_vars: &[String],
) -> Result<String> {
    let Some(path) = brief_file else {
        if !raw_vars.is_empty() {
            return Err(crate::public_refusal("--vars requires --brief-file"));
        }
        return Ok(prompt.to_string());
    };

    // Every refusal below is a caller mistake about their own brief file, so
    // it is a public refusal: main's error reporter shows only typed public
    // text, and a plain anyhow error would be replaced by the generic
    // "could not complete" message (THE-3310).
    let path = Path::new(path);
    // Debug formatting escapes newlines and terminal controls so a path stays
    // on one diagnostic line.
    let display_path = format!("{:?}", path.display().to_string());
    let read_refusal = |_error: std::io::Error| {
        crate::public_refusal(format!(
            "cannot read brief file {display_path}; check that it exists and is readable"
        ))
    };
    let file = std::fs::File::open(path).map_err(read_refusal)?;
    let mut bytes = Vec::new();
    file.take((MAX_BRIEF_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(read_refusal)?;
    if bytes.len() > MAX_BRIEF_FILE_BYTES {
        return Err(crate::public_refusal(format!(
            "brief file `{display_path}` exceeds the 256 KiB limit"
        )));
    }
    let template = String::from_utf8(bytes).map_err(|_| {
        crate::public_refusal(format!("brief file `{display_path}` is not valid UTF-8"))
    })?;
    if template.trim().is_empty() {
        return Err(crate::public_refusal(format!(
            "brief file `{display_path}` is empty"
        )));
    }

    let vars = raw_vars
        .iter()
        .map(|binding| {
            thegn_core::brief_render::parse_var(binding).map_err(|_| {
                crate::public_refusal(format!(
                    "invalid --vars binding for brief file {display_path}; use a valid lowercase KEY=VALUE pair"
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let rendered = thegn_core::brief_render::render_brief(&template, &vars)
        .map_err(|_error| {
            crate::public_refusal(format!(
                "brief file {display_path} could not be rendered; check placeholder names and balanced braces"
            ))
        })?;
    if rendered.truncated {
        eprintln!(
            "{}",
            truncation_warning(&display_path, rendered.rendered_bytes)
        );
    }
    Ok(rendered.text)
}

#[cfg(test)]
mod tests {
    use super::resolve_brief;
    use std::fs;

    #[test]
    fn missing_file_names_the_path() {
        let error = resolve_brief("", Some("/definitely/missing/brief"), &[]).unwrap_err();
        assert!(error.to_string().contains("/definitely/missing/brief"));
    }

    #[test]
    fn empty_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brief.md");
        fs::write(&path, " \n").unwrap();
        let error = resolve_brief("", path.to_str(), &[]).unwrap_err();
        assert!(error.to_string().contains("empty"));
        assert!(error.to_string().contains("brief.md"));
    }

    #[test]
    fn oversized_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brief.md");
        fs::write(&path, vec![b'x'; 256 * 1024 + 1]).unwrap();
        let error = resolve_brief("", path.to_str(), &[]).unwrap_err();
        assert!(error.to_string().contains("256 KiB"));
        assert!(error.to_string().contains("brief.md"));
    }

    #[test]
    fn file_is_rendered_once_when_vars_are_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brief.md");
        fs::write(&path, "Hello {name}").unwrap();
        let vars = vec!["name=lane".to_string()];
        assert_eq!(
            resolve_brief("unused", path.to_str(), &vars).unwrap(),
            "Hello lane"
        );
    }

    #[test]
    fn no_vars_keeps_braces_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brief.md");
        fs::write(&path, "Rust {code}").unwrap();
        assert_eq!(
            resolve_brief("unused", path.to_str(), &[]).unwrap(),
            "Rust {code}"
        );
    }

    #[test]
    fn non_utf8_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("brief.md");
        fs::write(&path, [0xff, 0xfe]).unwrap();
        let error = resolve_brief("", path.to_str(), &[]).unwrap_err();
        assert!(error.to_string().contains("UTF-8"));
        assert!(error.to_string().contains("brief.md"));
    }

    #[test]
    fn vars_without_a_file_are_refused() {
        let error = resolve_brief("prompt", None, &["name=x".to_string()]).unwrap_err();
        assert!(error.to_string().contains("--brief-file"));
    }

    #[test]
    fn brief_file_conflicts_with_prompt_and_issue() {
        use clap::Parser as _;

        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "session",
                "open",
                "--agent",
                "claude",
                "--worktree",
                "/w",
                "--brief-file",
                "brief.md",
                "--prompt",
                "task",
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "session",
                "open",
                "--agent",
                "claude",
                "--stage",
                "code",
                "--issue",
                "linear:THE-1",
                "--worktree",
                "/w",
                "--brief-file",
                "brief.md",
            ])
            .is_err()
        );
    }

    /// THE-3310: every brief refusal must reach the terminal through main's
    /// error reporter, which replaces any non-public error with a generic
    /// "could not complete" line.
    #[test]
    fn brief_refusals_reach_the_user_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.md");
        fs::write(&empty, "  \n").unwrap();
        let oversized = dir.path().join("big.md");
        fs::write(&oversized, vec![b'x'; 256 * 1024 + 1]).unwrap();
        let non_utf8 = dir.path().join("bytes.md");
        fs::write(&non_utf8, [0xff, 0xfe]).unwrap();
        let template = dir.path().join("brief.md");
        fs::write(&template, "Hello {name}").unwrap();
        let missing = dir.path().join("missing.md");

        let cases: Vec<(anyhow::Error, &str)> = vec![
            (
                resolve_brief("", missing.to_str(), &[]).unwrap_err(),
                "missing.md",
            ),
            (
                resolve_brief("", empty.to_str(), &[]).unwrap_err(),
                "is empty",
            ),
            (
                resolve_brief("", oversized.to_str(), &[]).unwrap_err(),
                "256 KiB",
            ),
            (
                resolve_brief("", non_utf8.to_str(), &[]).unwrap_err(),
                "not valid UTF-8",
            ),
            (
                resolve_brief("", template.to_str(), &["novalue".to_string()]).unwrap_err(),
                "invalid --vars binding",
            ),
            (
                resolve_brief("p", None, &["name=x".to_string()]).unwrap_err(),
                "--vars requires --brief-file",
            ),
        ];
        for (error, needle) in cases {
            let shown = crate::user_error_message(&error);
            assert!(
                shown.contains(needle),
                "expected {needle:?} in user-facing message {shown:?}"
            );
            assert!(!shown.contains("could not complete"), "{shown}");
        }
    }

    #[test]
    fn public_brief_errors_do_not_disclose_binding_values_or_placeholder_text() {
        let dir = tempfile::tempdir().unwrap();
        let invalid_binding = dir.path().join("brief.md");
        fs::write(&invalid_binding, "Hello {name}").unwrap();
        let error = resolve_brief(
            "",
            invalid_binding.to_str(),
            &["Bad=sentinel-binding-value".to_string()],
        )
        .unwrap_err();
        let shown = crate::user_error_message(&error);
        assert!(shown.contains("--vars"), "{shown}");
        assert!(shown.contains("KEY=VALUE"), "{shown}");
        assert!(shown.contains("brief.md"), "{shown}");
        assert!(!shown.contains("sentinel-binding-value"), "{shown}");

        let invalid_placeholder = dir.path().join("placeholder.md");
        fs::write(&invalid_placeholder, "Hello {arbitrary sentinel text}").unwrap();
        let error = resolve_brief(
            "",
            invalid_placeholder.to_str(),
            &["name=lane".to_string()],
        )
        .unwrap_err();
        let shown = crate::user_error_message(&error);
        assert!(shown.contains("placeholder"), "{shown}");
        assert!(shown.contains("placeholder.md"), "{shown}");
        assert!(!shown.contains("arbitrary sentinel text"), "{shown}");
    }

    #[test]
    fn truncation_warning_names_path_rendered_size_and_cap() {
        let warning = super::truncation_warning("brief.md", 70_000);
        assert!(warning.contains("brief.md"));
        assert!(warning.contains("70,000") || warning.contains("70000"));
        assert!(warning.contains("65536"));
    }
}
