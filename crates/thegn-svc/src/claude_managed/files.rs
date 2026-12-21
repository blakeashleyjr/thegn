//! Files API: upload, list by `scope_id` (a session's outputs), download.
//!
//! Upload and download are out of beta and carry no Managed Agents beta
//! header; listing by `scope_id` does. Contents go through the transfer gate
//! with the long transfer deadline and a bounded body.

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::client::{ApiRequest, Beta, ManagedClient, Method, checked_id};
use super::{Field, ManagedError, PROVIDER, require};
use crate::provider::{
    FILE_TRANSFER_BODY_LIMIT, FILE_TRANSFER_TIMEOUT, TRANSFER_GATE, redacted_transport_error,
    response_bytes, response_json,
};

#[derive(Debug, Clone, PartialEq)]
pub struct FileMeta {
    pub id: String,
    pub filename: String,
    pub size_bytes: Option<u64>,
    pub mime_type: Option<String>,
    pub raw: Value,
}

/// A Files list page, using the API's `next_page`/`page` cursor scheme.
#[derive(Debug, Clone, PartialEq)]
pub struct FilePage {
    pub data: Vec<FileMeta>,
    pub next_page: Option<String>,
}

pub fn parse_file(op: &str, raw: Value) -> Result<FileMeta, ManagedError> {
    require(op, &raw, &[("id", Field::Str), ("filename", Field::Str)])?;
    Ok(FileMeta {
        id: raw["id"].as_str().unwrap_or_default().to_string(),
        filename: raw["filename"].as_str().unwrap_or_default().to_string(),
        size_bytes: raw.get("size_bytes").and_then(Value::as_u64),
        mime_type: raw
            .get("mime_type")
            .and_then(Value::as_str)
            .map(str::to_string),
        raw,
    })
}

pub fn parse_file_page(op: &str, raw: Value) -> Result<FilePage, ManagedError> {
    require(op, &raw, &[("data", Field::Array)])?;
    let next_page = match raw.get("next_page") {
        None | Some(Value::Null) => None,
        Some(Value::String(page)) => Some(page.clone()),
        _ => {
            return Err(ManagedError::BetaShape {
                operation: op.to_string(),
                field: "next_page".to_string(),
            });
        }
    };
    let data = raw["data"]
        .as_array()
        .into_iter()
        .flatten()
        .cloned()
        .map(|v| parse_file(op, v))
        .collect::<Result<_, _>>()?;
    Ok(FilePage { data, next_page })
}

/// `GET /v1/files?scope_id=…` (with the Managed Agents beta header).
pub fn files_list(scope_id: &str, page: Option<&str>) -> Result<ApiRequest, ManagedError> {
    let op = "list files";
    let mut query = vec![("scope_id".to_string(), checked_id(op, scope_id)?)];
    if let Some(page) = page {
        query.push(("page".to_string(), page.to_string()));
    }
    Ok(ApiRequest {
        operation: op,
        method: Method::Get,
        path: vec!["v1".into(), "files".into()],
        query,
        body: None,
        beta: Beta::ManagedAgents,
    })
}

pub fn file_download(file_id: &str) -> Result<ApiRequest, ManagedError> {
    let op = "download file";
    Ok(ApiRequest {
        operation: op,
        method: Method::Get,
        path: vec![
            "v1".into(),
            "files".into(),
            checked_id(op, file_id)?,
            "content".into(),
        ],
        query: Vec::new(),
        body: None,
        beta: Beta::None,
    })
}

fn file_upload() -> ApiRequest {
    ApiRequest {
        operation: "upload file",
        method: Method::Post,
        path: vec!["v1".into(), "files".into()],
        query: Vec::new(),
        body: None,
        beta: Beta::None,
    }
}

impl ManagedClient {
    /// Upload `bytes` as a multipart `file` part.
    pub async fn upload_file(
        &self,
        filename: &str,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> Result<FileMeta> {
        let req = file_upload();
        let op = req.operation;
        anyhow::ensure!(
            bytes.len() <= FILE_TRANSFER_BODY_LIMIT,
            "{PROVIDER}: {op}: file exceeds the {FILE_TRANSFER_BODY_LIMIT}-byte transfer limit"
        );
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(mime_type)
            .map_err(|_| anyhow!("{PROVIDER}: {op}: invalid mime type"))?;
        let form = reqwest::multipart::Form::new().part("file", part);
        let _permit = TRANSFER_GATE.acquire(&self.authority).await?;
        let resp = self
            .http
            .post(self.url(&req)?)
            .headers(self.headers(req.beta)?)
            .multipart(form)
            .timeout(FILE_TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|e| redacted_transport_error(PROVIDER, op, &e))?;
        if !resp.status().is_success() {
            return Err(self.status_error(op, resp).await.into());
        }
        Ok(parse_file(op, response_json(resp, PROVIDER, op).await?)?)
    }

    /// One page of the files scoped to `scope_id` (a session id).
    pub async fn list_files(&self, scope_id: &str, page: Option<&str>) -> Result<FilePage> {
        let req = files_list(scope_id, page)?;
        Ok(parse_file_page(req.operation, self.execute(&req).await?)?)
    }

    /// Download a file's contents, refusing more than `max_bytes` (capped at
    /// the transfer body limit).
    pub async fn download_file(&self, file_id: &str, max_bytes: usize) -> Result<Vec<u8>> {
        let req = file_download(file_id)?;
        let op = req.operation;
        let _permit = TRANSFER_GATE.acquire(&self.authority).await?;
        let resp = self
            .http
            .get(self.url(&req)?)
            .headers(self.headers(req.beta)?)
            .timeout(FILE_TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|e| redacted_transport_error(PROVIDER, op, &e))?;
        if !resp.status().is_success() {
            return Err(self.status_error(op, resp).await.into());
        }
        response_bytes(resp, PROVIDER, op, max_bytes.min(FILE_TRANSFER_BODY_LIMIT)).await
    }
}
