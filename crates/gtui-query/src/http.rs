use gtui_core::datasource::QueryError;

pub(crate) const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const ERROR_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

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
    let message = if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let message = value.get("error")?.as_str()?;
        let category = value
            .get("errorType")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        (category, message.trim().to_owned())
    } else {
        (None, body.trim().to_owned())
    };
    (!message.1.is_empty()).then(|| (message.0, message.1.chars().take(500).collect()))
}
