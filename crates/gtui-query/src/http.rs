use gtui_core::datasource::QueryError;

pub(crate) const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const ERROR_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
const MAX_DIAGNOSTIC_CHARS: usize = 500;

pub(crate) async fn read_limited(
    mut response: reqwest::Response,
    label: &str,
) -> Result<String, QueryError> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(QueryError::Other(format!(
            "{label} response exceeds 4 MiB limit"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| QueryError::Network(e.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(QueryError::Other(format!(
                "{label} response exceeds 4 MiB limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|e| QueryError::Syntax(e.to_string()))
}

/// Map a non-success HTTP response to a typed error. Only query failures get a
/// short, bounded diagnostic read; status-only failures return immediately.
pub(crate) async fn status_error(response: reqwest::Response, label: &str) -> QueryError {
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return QueryError::Auth(format!("{label} HTTP status {status}"));
    }

    if matches!(status.as_u16(), 400 | 422) {
        let detail =
            match tokio::time::timeout(ERROR_BODY_TIMEOUT, read_limited(response, label)).await {
                Ok(Ok(body)) => body_diagnostic(&body),
                _ => None,
            };
        if let Some((category, message)) = detail {
            return match (status.as_u16(), category.as_deref()) {
                (400, Some("bad_data" | "parse")) | (400, None) => {
                    QueryError::Syntax(message)
                }
                _ => QueryError::Other(format!("{label} HTTP status {status}: {message}")),
            };
        }
    }

    QueryError::Network(format!("{label} HTTP status {status}"))
}

fn body_diagnostic(body: &str) -> Option<(Option<String>, String)> {
    let (category, message) = if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let message = value.get("error")?.as_str()?;
        let message = sanitize_diagnostic(message);
        let category = value
            .get("errorType")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        (category, message)
    } else {
        (None, sanitize_diagnostic(body))
    };
    (!message.is_empty()).then(|| (category, message))
}

/// Escape control characters and bound remote text so a backend's diagnostic
/// cannot inject terminal controls or stretch the UI.
fn sanitize_diagnostic(input: &str) -> String {
    let mut output = String::with_capacity(MAX_DIAGNOSTIC_CHARS);
    let mut output_chars = 0;
    for character in input.trim().chars() {
        let escaped = match character {
            '\n' => "\\n".to_owned(),
            '\r' => "\\r".to_owned(),
            '\t' => "\\t".to_owned(),
            ch if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') => {
                format!("\\u{{{:x}}}", ch as u32)
            }
            ch => ch.to_string(),
        };
        let escaped_chars = escaped.chars().count();
        if output_chars + escaped_chars > MAX_DIAGNOSTIC_CHARS {
            break;
        }
        output.push_str(&escaped);
        output_chars += escaped_chars;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_diagnostic_escapes_controls_and_bounds_length() {
        let (category, message) =
            body_diagnostic("{\"error\":\"bad\\u001b[31m query\"}").unwrap();
        assert_eq!(category, None);
        assert_eq!(message, "bad\\u{1b}[31m query");
        assert!(message.chars().all(|character| !character.is_control()));

        let long = "x".repeat(1_000);
        let (_, message) = body_diagnostic(&long).unwrap();
        assert_eq!(message.chars().count(), MAX_DIAGNOSTIC_CHARS);
    }

    #[test]
    fn plain_text_body_diagnostic_escapes_line_separators() {
        let (category, message) = body_diagnostic("line1\nline2\u{2028}end").unwrap();
        assert_eq!(category, None);
        assert_eq!(message, "line1\\nline2\\u{2028}end");
    }
}
