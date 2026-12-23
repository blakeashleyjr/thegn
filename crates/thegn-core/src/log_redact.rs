//! The log/diagnostics redaction chokepoint.
//!
//! Every argv or environment map that reaches a log line, a crash report, or a
//! debug bundle passes through here first: values whose key is on the sensitive
//! list — or the value half of a secret-bearing command-line flag — become a
//! fixed placeholder. Redaction is best-effort pattern matching; the primary
//! rule enforced at the call sites is *don't log secret-bearing shapes at all*
//! (a spawned command is logged by program name + argument count at DEBUG,
//! never full argv).
//!
//! The canonical config-key list, `is_sensitive` predicate and placeholder now
//! live in [`crate::redact`]; this module reuses them and layers on only the
//! extra concerns of the log/argv domain (CLI `-` separators, auth-header
//! keywords, argv/env shapes).

/// The placeholder a redacted value is replaced with — the single
/// [`crate::redact::PLACEHOLDER`] marker, so every leak surface reads alike.
pub const REDACTED: &str = crate::redact::PLACEHOLDER;

/// Log/argv-domain sensitive keywords *in addition to* the canonical config-key
/// list ([`crate::redact::SENSITIVE`]): auth-header shapes that ride on command
/// lines and environment variables but are not themselves config-key names.
const LOG_EXTRA_SENSITIVE: &[&str] = &["bearer", "auth", "cookie"];

/// Does this key name look like it holds a secret value? Delegates to the
/// canonical [`crate::redact::is_sensitive`] (the shared config-key list plus
/// the `_key` suffix rule) after normalizing CLI `-` separators to `_`, then
/// adds the log-domain extras in `LOG_EXTRA_SENSITIVE`.
pub fn is_sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase().replace('-', "_");
    crate::redact::is_sensitive(&k) || LOG_EXTRA_SENSITIVE.iter().any(|s| k.contains(s))
}

/// Does this key name an auth field whose value may be an auth scheme word
/// (`Authorization: Bearer ...`, `auth=Basic ...`) followed by a credential?
/// Other sensitive fields such as `PASSWORD` must be masked whole even when
/// their literal value happens to be `Basic` or `Bearer`.
fn is_auth_scheme_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase().replace('-', "_");
    k.contains("auth") || k.contains("bearer")
}

/// Redact the values of an environment map (`(name, value)` pairs), returning a
/// new vector safe to log. A value under a sensitive key becomes [`REDACTED`].
pub fn redact_env_pairs(env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .map(|(k, v)| {
            if is_sensitive_key(k) {
                (k.clone(), REDACTED.to_string())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// Redact an argv for logging. Handles three secret-bearing shapes:
///
/// * `--token VALUE` / `--api-key VALUE` — the value in the *following* token
///   is redacted (only when it does not itself look like a flag),
/// * `--token=VALUE` — the value after `=` is redacted,
/// * `FOO_TOKEN=VALUE` — an inline env-assignment whose key is sensitive; when
///   `VALUE` is only an auth scheme (`Authorization=Bearer <token>`), the
///   scheme is kept and the credential in the following token is redacted.
///
/// The program name (`argv[0]`) is never treated as a value. Best-effort: a
/// secret passed as a bare positional (`mytool sk-abcd`) cannot be recognized
/// by shape and is *not* redacted — which is exactly why the DEBUG log site
/// records only program name + arg count, never the full argv.
pub fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(argv.len());
    let mut redact_next = false;
    let mut redact_credential_next = false;
    for (i, tok) in argv.iter().enumerate() {
        if redact_credential_next {
            // The previous token was `KEY=Bearer` / `KEY=Basic`: the scheme
            // word is not the secret, the credential after it is — whatever
            // characters it starts with. If the next token is itself a
            // sensitive flag, leave it to normal handling so its own value is
            // redacted too rather than swallowing the flag and exposing the
            // token after it.
            redact_credential_next = false;
            let key = tok.trim_start_matches('-');
            let is_sensitive_flag =
                tok.starts_with('-') && !tok.contains('=') && is_sensitive_key(key);
            if !is_sensitive_flag {
                out.push(REDACTED.to_string());
                continue;
            }
        }
        if redact_next {
            // The previous token was a bare sensitive flag; this is its value —
            // unless it is itself a flag (the previous flag took no value).
            redact_next = false;
            if !tok.starts_with('-') {
                out.push(REDACTED.to_string());
                continue;
            }
        }

        // `argv[0]` is the program; never a value or an assignment to redact.
        if i == 0 {
            out.push(tok.clone());
            continue;
        }

        if let Some((lhs, rhs)) = tok.split_once('=') {
            // `--token=VALUE`, `-token=VALUE`, or `FOO_TOKEN=VALUE`.
            let key = lhs.trim_start_matches('-');
            // Do not mistake a URL containing a sensitive query parameter for
            // one opaque assignment. The text-line pass handles the query
            // field itself so unrelated parameters remain available in logs.
            if is_sensitive_key(key) && !key.chars().any(|c| ":/?&#;".contains(c)) {
                if is_auth_scheme_key(key)
                    && matches!(rhs.to_ascii_lowercase().as_str(), "bearer" | "basic")
                {
                    // `Authorization=Bearer <token>`: keep the scheme and
                    // redact the credential that follows it.
                    redact_credential_next = true;
                    out.push(tok.clone());
                    continue;
                }
                out.push(format!("{lhs}={REDACTED}"));
                continue;
            }
            out.push(tok.clone());
            continue;
        }

        if tok.starts_with('-') {
            let key = tok.trim_start_matches('-');
            if is_sensitive_key(key) {
                // Value (if any) is in the next token.
                redact_next = true;
            }
        }
        out.push(tok.clone());
    }
    out
}

/// Redact supported secret-bearing shapes in a text line while preserving all
/// non-sensitive text, including its whitespace. This is intentionally
/// best-effort: an arbitrary bare positional secret cannot be recognized by
/// shape, so callers must not log positional secrets.
pub fn redact_text_line(line: &str) -> String {
    let mut ranges = Vec::new();
    let mut start = None;
    for (idx, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = start.take() {
                ranges.push((start, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(start) = start {
        ranges.push((start, line.len()));
    }

    if ranges.is_empty() {
        return line.to_string();
    }

    // Give the first real token a synthetic argv[0], so a KEY=value at the
    // beginning of the line is treated like every other inline assignment.
    let mut argv = Vec::with_capacity(ranges.len() + 1);
    argv.push("<line>".to_string());
    argv.extend(
        ranges
            .iter()
            .map(|&(start, end)| line[start..end].to_string()),
    );
    let redacted = redact_argv(&argv);

    let mut out = String::with_capacity(line.len());
    let mut cursor = 0;
    for (i, &(start, end)) in ranges.iter().enumerate() {
        out.push_str(&line[cursor..start]);
        out.push_str(&redacted[i + 1]);
        cursor = end;
    }
    out.push_str(&line[cursor..]);
    redact_delimited_fields(&redact_url_userinfo(&out))
}

/// Redact a multi-line diagnostic, including PEM private-key blocks. An
/// unterminated `BEGIN ... PRIVATE KEY` block redacts every following line.
/// Call this at storage boundaries where a message may contain embedded newlines.
pub fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_private_key = false;
    for line in text.split_inclusive('\n') {
        // A marker may be indented (YAML/TOML, pretty-printed dumps), follow a
        // prefix (`invalid key: -----BEGIN ...`), or share one physical line
        // with the whole block (JSON-escaped PEM), so find it anywhere.
        // Mask each block in place, then run the line pass once over the
        // whole result so text around a marker is redacted as usual.
        let mut masked = String::with_capacity(line.len());
        let mut rest = line;
        if in_private_key {
            let Some((_, end)) = pem_private_key_marker(rest, "END") else {
                out.push_str(REDACTED);
                if line.ends_with('\n') {
                    out.push('\n');
                }
                continue;
            };
            in_private_key = false;
            masked.push_str(REDACTED);
            rest = &rest[end..];
        }
        while let Some((start, end)) = pem_private_key_marker(rest, "BEGIN") {
            masked.push_str(&rest[..start]);
            masked.push_str(REDACTED);
            let after = &rest[end..];
            if let Some((_, close)) = pem_private_key_marker(after, "END") {
                rest = &after[close..];
            } else {
                in_private_key = true;
                rest = if line.ends_with('\n') { "\n" } else { "" };
                break;
            }
        }
        masked.push_str(rest);
        out.push_str(&redact_text_line(&masked));
    }
    out
}

/// Locate a PEM private-key marker line fragment (`-----BEGIN [LABEL ]PRIVATE
/// KEY-----`, likewise `END`) in `line`, returning its byte range.
fn pem_private_key_marker(line: &str, kind: &str) -> Option<(usize, usize)> {
    const TAIL: &str = "PRIVATE KEY-----";
    let open = format!("-----{kind} ");
    let mut search_from = 0;
    while let Some(relative) = line[search_from..].find(open.as_str()) {
        let start = search_from + relative;
        let label_start = start + open.len();
        let mut scan = label_start;
        loop {
            if line[scan..].starts_with(TAIL) {
                let label = &line[label_start..scan];
                if label.is_empty() || label.ends_with(' ') {
                    return Some((start, scan + TAIL.len()));
                }
                // `FOOPRIVATE KEY-----` is not a label+tail; move past this
                // opening so a later marker can still be found.
                search_from = start + open.len();
                break;
            }
            if line[scan..].starts_with("-----") {
                // Another marker delimiter ends any candidate label here; the
                // next loop starts at this delimiter so scanning never revisits
                // the same suffix for each malformed opening prefix.
                search_from = scan;
                break;
            }
            let Some(ch) = line[scan..].chars().next() else {
                return None;
            };
            if matches!(ch, '\r' | '\n') {
                return None;
            }
            scan += ch.len_utf8();
        }
    }
    None
}

/// Remove URL userinfo while retaining the scheme and host. This intentionally
/// masks both username and password because either can be an account secret.
fn redact_url_userinfo(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut remaining = line;
    while let Some(scheme_end) = remaining.find("://") {
        let authority_start = scheme_end + 3;
        // An apostrophe is a legal userinfo sub-delimiter, not an authority
        // terminator; surrounding single quotes are still preserved because
        // they sit after the host. Stop before a following URL's scheme too so
        // adjacent quoted URLs are each scanned without swallowing the next.
        let rest = &remaining[authority_start..];
        let delimiter = rest.find(|ch: char| ch.is_whitespace() || "/?#\"<>".contains(ch));
        let next_scheme = rest.find("://");
        let authority_end = match (delimiter, next_scheme) {
            (Some(delimiter), Some(scheme)) => authority_start + delimiter.min(scheme),
            (Some(delimiter), None) => authority_start + delimiter,
            (None, Some(scheme)) => authority_start + scheme,
            (None, None) => remaining.len(),
        };
        let authority = &remaining[authority_start..authority_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(&remaining[..authority_start]);
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at + 1..]);
            remaining = &remaining[authority_end..];
        } else {
            out.push_str(&remaining[..authority_end]);
            remaining = &remaining[authority_end..];
        }
    }
    out.push_str(remaining);
    out
}

/// Redact sensitive values in the colon-delimited forms commonly found in
/// headers and structured log fields. This runs after [`redact_argv`] because
/// a header value can be split across several whitespace-delimited tokens:
/// `Authorization: Bearer <token>`.
fn redact_delimited_fields(line: &str) -> String {
    let mut replacements = Vec::new();
    let mut search_from = 0;

    while let Some((relative, delimiter)) = line[search_from..]
        .char_indices()
        .find(|(_, ch)| *ch == ':' || *ch == '=')
    {
        let delimiter_start = search_from + relative;
        let delimiter_len = delimiter.len_utf8();
        // `key = value` / `key : value`: the key ends before any whitespace
        // that precedes the delimiter.
        let before = line[..delimiter_start].trim_end();
        let field_start = before
            .char_indices()
            .rfind(|(_, ch)| ch.is_whitespace() || "{[(,?&#;".contains(*ch))
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        let raw_key = before[field_start..].trim();
        let key = raw_key.trim_matches(|ch: char| ch == '"' || ch == '\'');
        if !is_sensitive_key(key) {
            search_from = delimiter_start + delimiter_len;
            continue;
        }
        let url_query = is_url_query_position(line, delimiter_start);

        let mut value_start = delimiter_start + delimiter_len;
        while line[value_start..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
        {
            value_start += line[value_start..].chars().next().unwrap().len_utf8();
        }
        if value_start == line.len() {
            search_from = value_start;
            continue;
        }

        let value_range =
            if line[value_start..].starts_with('"') || line[value_start..].starts_with('\'') {
                // Quoted field: keep the delimiters and redact only the string
                // contents, stopping at an escaped or matching closing quote.
                let quote = line.as_bytes()[value_start] as char;
                let content_start = value_start + 1;
                let content_end = line[content_start..]
                    .char_indices()
                    .scan(false, |escaped, (idx, ch)| {
                        if *escaped {
                            *escaped = false;
                            return Some(None);
                        }
                        if ch == '\\' {
                            *escaped = true;
                            return Some(None);
                        }
                        if ch == quote {
                            return Some(Some(idx));
                        }
                        Some(None)
                    })
                    .flatten()
                    .next()
                    // An unterminated quote runs to the end of the line, but
                    // never over the line break itself: `redact_text` feeds
                    // lines with their `\n`, and swallowing it would merge the
                    // next line into this one.
                    .map_or(line.trim_end_matches(['\n', '\r']).len(), |idx| {
                        content_start + idx
                    });
                (content_start, content_end)
            } else if key.to_ascii_lowercase().contains("cookie") {
                // A raw Cookie/Set-Cookie header is an opaque collection of
                // credentials. Redact the whole payload, but preserve trailing
                // whitespace/newlines belonging to the log line.
                let value_end = line.trim_end().len();
                (value_start, value_end)
            } else {
                let first = if url_query {
                    url_query_value_token(line, value_start)
                } else {
                    value_token(line, value_start)
                };
                if first.0 == first.1 {
                    search_from = value_start;
                    continue;
                }
                let first_text = &line[first.0..first.1];
                if is_auth_scheme_key(key)
                    && matches!(first_text.to_ascii_lowercase().as_str(), "bearer" | "basic")
                {
                    let second_start = skip_whitespace(line, first.1);
                    let second = if url_query {
                        url_query_value_token(line, second_start)
                    } else {
                        value_token(line, second_start)
                    };
                    if second.0 != second.1 { second } else { first }
                } else {
                    first
                }
            };

        if value_range.0 != value_range.1 {
            replacements.push(value_range);
            search_from = value_range.1;
        } else {
            search_from = delimiter_start + delimiter_len;
        }
    }

    let mut redacted = line.to_string();
    // Rebuilding from the previous result would make later byte ranges stale;
    // apply all replacements in reverse order instead.
    for (start, end) in replacements.into_iter().rev() {
        redacted.replace_range(start..end, REDACTED);
    }
    redacted
}

fn skip_whitespace(line: &str, mut start: usize) -> usize {
    while line[start..]
        .chars()
        .next()
        .is_some_and(char::is_whitespace)
    {
        start += line[start..].chars().next().unwrap().len_utf8();
    }
    start
}

fn value_token(line: &str, start: usize) -> (usize, usize) {
    let end = line[start..]
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace() || ",}]&#;".contains(*ch))
        .map_or(line.len(), |(idx, _)| start + idx);
    (start, end)
}

/// Whether the delimiter at `at` belongs to a URL's query string in the
/// current whitespace-delimited token.
fn is_url_query_position(line: &str, at: usize) -> bool {
    let prefix = &line[..at];
    let token_start = prefix
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace() || "\"'<>".contains(*ch))
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    let token = &prefix[token_start..];
    let Some(scheme_end) = token.find("://") else {
        return false;
    };
    token[scheme_end + 3..].contains('?')
}

/// In a URL query value, commas and semicolons are value characters; only the
/// next parameter/fragment or the enclosing delimiter ends the value.
fn url_query_value_token(line: &str, start: usize) -> (usize, usize) {
    let end = line[start..]
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace() || "&#'\"<>)]}".contains(*ch))
        .map_or(line.len(), |(idx, _)| start + idx);
    (start, end)
}

/// A one-line, secret-free summary of a spawned command: the program's base
/// name and the number of arguments — the shape logged at DEBUG. Never renders
/// argument values.
pub fn command_summary(argv: &[String]) -> String {
    let prog = argv.first().map(String::as_str).unwrap_or("<empty>");
    // Base name only — a full path can carry a home dir / user name.
    let base = std::path::Path::new(prog)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| prog.to_string());
    let argc = argv.len().saturating_sub(1);
    format!("{base} ({argc} args)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_key_matches_the_shapes() {
        assert!(is_sensitive_key("token"));
        assert!(is_sensitive_key("GITHUB_TOKEN"));
        assert!(is_sensitive_key("api_key"));
        assert!(is_sensitive_key("api-key")); // dash normalized
        assert!(is_sensitive_key("openai_api_key"));
        assert!(is_sensitive_key("PASSWORD"));
        assert!(is_sensitive_key("db_password"));
        assert!(is_sensitive_key("private_key"));
        assert!(is_sensitive_key("some_key")); // _key suffix
        assert!(is_sensitive_key("BEARER"));
        assert!(!is_sensitive_key("path"));
        assert!(!is_sensitive_key("cwd"));
        assert!(!is_sensitive_key("keyboard")); // contains "key" but not _key suffix, no sensitive substr
    }

    #[test]
    fn env_pairs_redacts_only_sensitive() {
        let env = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp_secret".to_string()),
            ("HOME".to_string(), "/home/x".to_string()),
        ];
        let out = redact_env_pairs(&env);
        assert_eq!(out[0], ("PATH".into(), "/usr/bin".into()));
        assert_eq!(out[1], ("GITHUB_TOKEN".into(), REDACTED.into()));
        assert_eq!(out[2], ("HOME".into(), "/home/x".into()));
    }

    #[test]
    fn argv_redacts_space_separated_flag_value() {
        let argv = vec![
            "mytool".to_string(),
            "--token".to_string(),
            "sk-abcd".to_string(),
            "--verbose".to_string(),
        ];
        let out = redact_argv(&argv);
        assert_eq!(out, vec!["mytool", "--token", REDACTED, "--verbose"]);
    }

    #[test]
    fn argv_redacts_equals_flag_value() {
        let argv = vec![
            "mytool".to_string(),
            "--api-key=sk-abcd".to_string(),
            "positional".to_string(),
        ];
        let out = redact_argv(&argv);
        assert_eq!(
            out,
            vec!["mytool", "--api-key=***redacted***", "positional"]
        );
    }

    #[test]
    fn argv_redacts_inline_env_assignment() {
        let argv = vec![
            "env".to_string(),
            "FOO_TOKEN=sk-abcd".to_string(),
            "PATH=/usr/bin".to_string(),
            "run".to_string(),
        ];
        let out = redact_argv(&argv);
        assert_eq!(
            out,
            vec!["env", "FOO_TOKEN=***redacted***", "PATH=/usr/bin", "run"]
        );
    }

    #[test]
    fn argv_flag_with_no_value_does_not_eat_next_flag() {
        // `--token` immediately followed by another flag: no value to redact.
        let argv = vec![
            "mytool".to_string(),
            "--token".to_string(),
            "--other".to_string(),
        ];
        let out = redact_argv(&argv);
        assert_eq!(out, vec!["mytool", "--token", "--other"]);
    }

    #[test]
    fn argv0_is_never_redacted_even_if_it_looks_sensitive() {
        let argv = vec!["/opt/token=x".to_string(), "run".to_string()];
        let out = redact_argv(&argv);
        assert_eq!(out[0], "/opt/token=x");
    }

    #[test]
    fn text_line_redacts_supported_shapes_and_preserves_safe_text() {
        let line = "WARN   keep this  --token sk-secret  TOKEN=inline-secret";
        assert_eq!(
            redact_text_line(line),
            "WARN   keep this  --token ***redacted***  TOKEN=***redacted***"
        );
    }

    #[test]
    fn text_line_redacts_secret_after_multibyte_whitespace() {
        let line = "failed\u{2003}TOKEN=panic-secret-sentinel";
        let redacted = redact_text_line(line);
        assert!(redacted.contains("TOKEN=***redacted***"), "{redacted:?}");
        assert!(!redacted.contains("panic-secret-sentinel"), "{redacted:?}");
    }

    #[test]
    fn text_line_leaves_unstructured_positional_secret_unchanged() {
        let line = "mytool sk-positional-secret safe text";
        assert_eq!(redact_text_line(line), line);
    }

    #[test]
    fn text_line_redacts_header_cookie_json_and_colon_fields() {
        assert_eq!(
            redact_text_line("curl --header Authorization: Bearer live-token"),
            "curl --header Authorization: Bearer ***redacted***"
        );
        assert_eq!(
            redact_text_line("Proxy-Authorization: Basic live-credentials"),
            "Proxy-Authorization: Basic ***redacted***"
        );
        assert_eq!(
            redact_text_line("Cookie: session=live-cookie; theme=dark"),
            "Cookie: ***redacted***"
        );
        assert_eq!(
            redact_text_line(r#"{"authorization":"Bearer json-secret","name":"safe"}"#),
            r#"{"authorization":"***redacted***","name":"safe"}"#
        );
        assert_eq!(
            redact_text_line("token: colon-secret safe"),
            "token: ***redacted*** safe"
        );
        assert_eq!(
            redact_text_line("GET https://example.test/?token=url-secret&ok=yes"),
            "GET https://example.test/?token=***redacted***&ok=yes"
        );
    }

    #[test]
    fn text_line_redacts_url_userinfo_and_preserves_host_and_path() {
        assert_eq!(
            redact_text_line("GET https://user:pass@build-host-1.example/path?q=safe"),
            "GET https://***redacted***@build-host-1.example/path?q=safe"
        );
        assert_eq!(
            redact_text_line("GET https://ci:sentinel'password@cache.example.invalid/store"),
            "GET https://***redacted***@cache.example.invalid/store"
        );
        assert_eq!(
            redact_text_line("GET https://cache.example.invalid/store?token=first,sentinel&ok=yes"),
            "GET https://cache.example.invalid/store?token=***redacted***&ok=yes"
        );
        assert_eq!(
            redact_text_line("https://cache.example.invalid/store's"),
            "https://cache.example.invalid/store's"
        );
        assert_eq!(
            redact_text_line("'https://a','https://user:pass@b'"),
            "'https://a','https://***redacted***@b'"
        );
    }

    #[test]
    fn multiline_text_redacts_private_key_blocks_and_file_secret_refs() {
        let input = concat!(
            "secret=file:secret-sentinel-8f2\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "ssh-key-sentinel-2a9\n",
            "-----END OPENSSH PRIVATE KEY-----\n",
            "safe=visible\n",
        );
        let output = redact_text(input);
        assert!(output.contains("secret=***redacted***"), "{output}");
        assert!(!output.contains("file:secret-sentinel-8f2"), "{output}");
        assert!(!output.contains("ssh-key-sentinel-2a9"), "{output}");
        assert!(output.contains("safe=visible"), "{output}");
    }

    #[test]
    fn redacts_each_token_format() {
        for credential in crate::secret_test_corpus::CREDENTIALS {
            let input = match credential.name {
                "jwt" => format!("Authorization: Bearer {}", credential.value),
                "ssh" => credential.value.to_string(),
                _ => format!("{}={}", credential.key, credential.value),
            };
            let output = if credential.name == "ssh" {
                redact_text(&input)
            } else {
                redact_text_line(&input)
            };
            assert!(
                !output.contains(credential.value),
                "leaked {}: {output}",
                credential.name
            );
            assert!(
                output.contains(REDACTED),
                "{} was not masked: {output}",
                credential.name
            );
            match credential.name {
                "jwt" => assert!(
                    output.contains(&format!("Authorization: Bearer {REDACTED}")),
                    "{output}"
                ),
                "ssh" => assert!(
                    !output.contains("FAKE_SSH_PRIVATE_KEY_MATERIAL"),
                    "{output}"
                ),
                _ => assert!(
                    output.contains(&format!("{}={REDACTED}", credential.key)),
                    "{output}"
                ),
            }
        }
    }

    #[test]
    fn leaves_lookalikes() {
        let input = concat!(
            "PATH=/usr/bin ",
            "AWS_ACCESS_KEY_ID=AKIAFAKEEXAMPLE ",
            "GITHUB_REPOSITORY=example/project ",
            "GITHUB_LABEL=ghp_FAKE0123456789abcdef0123456789abcdef ",
            "VERCEL_PROJECT=vcp_FAKE0123456789abcdef0123456789 ",
            "MODEL_ID=sk-proj-FAKE0123456789abcdef ",
            "PUBLIC_NOTE=eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.FAKE_SIGNATURE ",
            "SSH_PUBLIC_BLOB=ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFAKEPUBLICKEY build-host-1 ",
            "OPENAI_MODEL=gpt-test ",
            "VERCEL_PROJECT=demo"
        );
        assert_eq!(redact_text_line(input), input);
    }

    #[test]
    fn redaction_idempotent() {
        let mut input = String::new();
        for credential in crate::secret_test_corpus::CREDENTIALS {
            match credential.name {
                "jwt" => input.push_str(&format!("Authorization: Bearer {}\n", credential.value)),
                "ssh" => input.push_str(&format!("{}\n", credential.value)),
                _ => input.push_str(&format!("{}={}\n", credential.key, credential.value)),
            }
        }
        let once = redact_text(&input);
        for credential in crate::secret_test_corpus::CREDENTIALS {
            assert!(!once.contains(credential.value), "{}", credential.name);
            match credential.name {
                "jwt" => assert!(
                    once.contains(&format!("Authorization: Bearer {REDACTED}")),
                    "{}",
                    credential.name
                ),
                "ssh" => {
                    assert!(once.contains(REDACTED), "{}", credential.name);
                    assert!(
                        !once.contains("FAKE_SSH_PRIVATE_KEY_MATERIAL"),
                        "{}",
                        credential.name
                    );
                }
                _ => assert!(
                    once.contains(&format!("{}={REDACTED}", credential.key)),
                    "{}",
                    credential.name
                ),
            }
        }
        assert_eq!(redact_text(&once), once);
    }

    #[test]
    fn indented_private_key_block_is_redacted() {
        // A PEM block nested in YAML/TOML or a pretty-printed dump is indented;
        // the key material must not survive because of the leading whitespace.
        let input = concat!(
            "config:\n",
            "  key: |\n",
            "    -----BEGIN RSA PRIVATE KEY-----\n",
            "    indented-key-sentinel-7c1\n",
            "    -----END RSA PRIVATE KEY-----\n",
            "  name: visible\n",
        );
        let output = redact_text(input);
        assert!(!output.contains("indented-key-sentinel-7c1"), "{output}");
        assert!(output.contains("name: visible"), "{output}");
    }

    #[test]
    fn spaced_assignment_value_is_redacted() {
        // `key = value` (TOML / config-dump style) and `key : value` must be
        // treated like their unspaced forms.
        assert_eq!(
            redact_text_line("api_key = spaced-secret-3d4 next"),
            "api_key = ***redacted*** next"
        );
        assert_eq!(
            redact_text_line(r#"password = "quoted-secret-9e1""#),
            r#"password = "***redacted***""#
        );
        let single_quoted = redact_text_line("password = 'first leaked-tail' path = /usr/bin");
        assert!(!single_quoted.contains("first"), "{single_quoted}");
        assert!(!single_quoted.contains("leaked-tail"), "{single_quoted}");
        assert!(single_quoted.contains("path = /usr/bin"), "{single_quoted}");
        assert_eq!(
            redact_text_line("token : colon-secret-5b2"),
            "token : ***redacted***"
        );
        // Unrelated spaced assignments are untouched.
        assert_eq!(redact_text_line("path = /usr/bin"), "path = /usr/bin");
    }

    #[test]
    fn unspaced_assignment_auth_scheme_value_redacts_the_credential() {
        // `KEY=Bearer <token>`: the argv pass used to rewrite only the scheme
        // word, leaving the credential in the next token unredacted.
        let out = redact_text_line("Authorization=Bearer live-bearer-sentinel ok=yes");
        assert!(!out.contains("live-bearer-sentinel"), "{out}");
        assert_eq!(out, "Authorization=Bearer ***redacted*** ok=yes");
        let out = redact_text_line("auth=Basic live-basic-sentinel");
        assert!(!out.contains("live-basic-sentinel"), "{out}");
        // A credential that happens to start with `-` is still the value.
        let out = redact_argv(&[
            "curl".to_string(),
            "authorization=bearer".to_string(),
            "-dash-sentinel".to_string(),
        ]);
        assert_eq!(out, vec!["curl", "authorization=bearer", REDACTED]);
    }

    #[test]
    fn non_auth_scheme_assignment_and_adjacent_flag_do_not_leak() {
        // `PASSWORD=Basic` is not an auth field, so the whole assignment must
        // be masked; a following bare sensitive flag must still mask its value.
        let argv = vec![
            "tool".to_string(),
            "PASSWORD=Basic".to_string(),
            "--token".to_string(),
            "live-token-sentinel".to_string(),
        ];
        let out = redact_argv(&argv);
        assert_eq!(
            out,
            vec!["tool", "PASSWORD=***redacted***", "--token", REDACTED]
        );

        let line = redact_text_line("PASSWORD=Basic --token live-token-sentinel");
        assert_eq!(line, "PASSWORD=***redacted*** --token ***redacted***");
    }

    #[test]
    fn auth_scheme_followed_by_sensitive_flag_redacts_the_flag_value() {
        let argv = vec![
            "curl".to_string(),
            "authorization=bearer".to_string(),
            "--token".to_string(),
            "live-token-sentinel".to_string(),
        ];
        let out = redact_argv(&argv);
        assert_eq!(
            out,
            vec!["curl", "authorization=bearer", "--token", REDACTED]
        );

        let line = redact_text_line("auth=Basic --token live-token-sentinel");
        assert!(!line.contains("live-token-sentinel"), "{line}");
        assert!(line.contains(REDACTED), "{line}");
    }

    #[test]
    fn private_key_block_opened_mid_line_is_redacted() {
        // An error that quotes a key after a prefix (`invalid key: -----BEGIN`)
        // used to skip block mode, leaking every body line.
        let input = concat!(
            "ssh: invalid key: -----BEGIN OPENSSH PRIVATE KEY-----\n",
            "midline-key-sentinel-4b7\n",
            "-----END OPENSSH PRIVATE KEY----- (rejected)\n",
            "after=visible\n",
        );
        let output = redact_text(input);
        assert!(!output.contains("midline-key-sentinel-4b7"), "{output}");
        assert!(output.contains("ssh: invalid key: "), "{output}");
        assert!(output.contains("(rejected)"), "{output}");
        assert!(output.contains("after=visible"), "{output}");
        assert_eq!(redact_text(&output), output);
    }

    #[test]
    fn single_line_escaped_private_key_is_redacted() {
        // JSON-escaped PEM (`\n` as two characters) sits on one physical line.
        let input = r#"{"pem":"-----BEGIN RSA PRIVATE KEY-----\nescaped-key-sentinel-1d3\n-----END RSA PRIVATE KEY-----\n","name":"safe"}"#;
        let output = redact_text(input);
        assert!(!output.contains("escaped-key-sentinel-1d3"), "{output}");
        assert!(output.contains(r#""name":"safe""#), "{output}");
    }

    #[test]
    fn hyphenated_private_key_label_is_redacted() {
        let input = concat!(
            "-----BEGIN VENDOR-X PRIVATE KEY-----\n",
            "vendor-key-sentinel-9e4\n",
            "-----END VENDOR-X PRIVATE KEY-----\n",
            "after=visible\n",
        );
        let output = redact_text(input);
        assert!(!output.contains("vendor-key-sentinel-9e4"), "{output}");
        assert!(output.contains("after=visible"), "{output}");
    }

    #[test]
    fn long_malformed_marker_run_still_redacts_real_block() {
        let mut input = "-----BEGIN ".repeat(100_000);
        input.push_str("-----BEGIN RSA PRIVATE KEY-----\n");
        input.push_str("malformed-key-sentinel-8c1\n");
        input.push_str("-----END RSA PRIVATE KEY-----\n");
        let output = redact_text(&input);
        assert!(!output.contains("malformed-key-sentinel-8c1"), "{output}");
        assert!(output.contains(REDACTED), "{output}");
    }

    #[test]
    fn unterminated_quoted_value_keeps_the_line_break() {
        // The redaction of an unclosed quoted value used to swallow the line's
        // `\n`, merging the following line into the redacted one.
        let output = redact_text("password = \"open-quote-sentinel\nnext line\n");
        assert!(!output.contains("open-quote-sentinel"), "{output}");
        assert_eq!(output, "password = \"***redacted***\nnext line\n");
    }

    #[test]
    fn command_summary_is_base_name_and_count() {
        let argv = vec![
            "/usr/local/bin/mytool".to_string(),
            "--token".to_string(),
            "sk-abcd".to_string(),
        ];
        assert_eq!(command_summary(&argv), "mytool (2 args)");
        assert_eq!(command_summary(&[]), "<empty> (0 args)");
    }
}
