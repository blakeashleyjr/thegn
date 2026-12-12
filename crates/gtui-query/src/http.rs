use gtui_core::datasource::QueryError;

pub(crate) const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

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

/// Map a non-success HTTP response to a typed error, surfacing the server's
/// own `{"status":"error","error":"..."}` message (Prometheus and Loki both
/// send one with 4xx) instead of only the status code. 400/422 are query
/// errors ([`QueryError::Syntax`]); everything else stays a network error.
pub(crate) async fn status_error(response: reqwest::Response, label: &str) -> QueryError {
    let status = response.status();
    let detail = match read_limited(response, label).await {
        Ok(body) => error_message(&body),
        Err(_) => None,
    };
    if matches!(status.as_u16(), 400 | 422)
        && let Some(message) = &detail
    {
        return QueryError::Syntax(message.clone());
    }
    match detail {
        Some(message) => QueryError::Network(format!("{label} HTTP status {status}: {message}")),
        None => QueryError::Network(format!("{label} HTTP status {status}")),
    }
}

fn error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let message = value.get("error")?.as_str()?.trim();
    (!message.is_empty()).then(|| message.chars().take(500).collect())
}
