//! AWS Secrets Manager and KMS reads for the managed-secret seal key.
//!
//! The host's `[secrets].key_source` seam calls [`fetch_key`] once, during
//! single-threaded startup and before any async runtime exists, so this uses
//! the blocking client. Requests are signed with AWS Signature Version 4 using
//! credentials from the standard chain: the environment, then the ECS/EKS
//! container credential endpoint, then EC2 IMDSv2. Neither key material nor
//! credentials appear in errors or `Debug` output.

use std::io::Read as _;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use sha2::{Digest, Sha256};

const IMDS_BASE: &str = "http://169.254.169.254";
const ECS_BASE: &str = "http://169.254.170.2";
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;
const MAX_TOKEN_FILE_BYTES: u64 = 16 * 1024;
const METADATA_TIMEOUT: Duration = Duration::from_secs(3);
const API_TIMEOUT: Duration = Duration::from_secs(15);

/// One AWS read that yields seal key material.
pub enum AwsKeyRequest {
    /// `secretsmanager:GetSecretValue` for a secret name or ARN.
    SecretsManager(String),
    /// `kms:Decrypt` of a ciphertext blob produced by `kms:Encrypt`.
    KmsDecrypt(Vec<u8>),
}

impl std::fmt::Debug for AwsKeyRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SecretsManager(id) => f.debug_tuple("SecretsManager").field(id).finish(),
            Self::KmsDecrypt(blob) => write!(f, "KmsDecrypt(<{} bytes>)", blob.len()),
        }
    }
}

impl AwsKeyRequest {
    fn service(&self) -> &'static str {
        match self {
            Self::SecretsManager(_) => "secretsmanager",
            Self::KmsDecrypt(_) => "kms",
        }
    }

    fn target(&self) -> &'static str {
        match self {
            Self::SecretsManager(_) => "secretsmanager.GetSecretValue",
            Self::KmsDecrypt(_) => "TrentService.Decrypt",
        }
    }

    fn endpoint_env(&self) -> &'static str {
        match self {
            Self::SecretsManager(_) => "AWS_ENDPOINT_URL_SECRETS_MANAGER",
            Self::KmsDecrypt(_) => "AWS_ENDPOINT_URL_KMS",
        }
    }

    fn body(&self) -> String {
        match self {
            Self::SecretsManager(id) => serde_json::json!({ "SecretId": id }).to_string(),
            Self::KmsDecrypt(blob) => {
                serde_json::json!({ "CiphertextBlob": B64.encode(blob) }).to_string()
            }
        }
    }

    fn key_from_response(&self, body: &serde_json::Value) -> Result<Vec<u8>> {
        let material = match self {
            Self::SecretsManager(_) => {
                if let Some(text) = body.get("SecretString").and_then(|v| v.as_str()) {
                    text.as_bytes().to_vec()
                } else if let Some(binary) = body.get("SecretBinary").and_then(|v| v.as_str()) {
                    B64.decode(binary).map_err(|_| {
                        anyhow::anyhow!("Secrets Manager returned malformed SecretBinary")
                    })?
                } else {
                    bail!("Secrets Manager returned neither SecretString nor SecretBinary");
                }
            }
            Self::KmsDecrypt(_) => {
                let plaintext = body
                    .get("Plaintext")
                    .and_then(|v| v.as_str())
                    .context("KMS Decrypt returned no Plaintext")?;
                B64.decode(plaintext)
                    .map_err(|_| anyhow::anyhow!("KMS Decrypt returned malformed Plaintext"))?
            }
        };
        if material.iter().all(u8::is_ascii_whitespace) {
            bail!("{} returned no key material", self.service());
        }
        Ok(material)
    }
}

/// Where the metadata credential and region endpoints live. Tests point these
/// at a loopback server; production uses the fixed link-local addresses.
pub(crate) struct MetadataEndpoints {
    pub(crate) imds: String,
    pub(crate) ecs: String,
}

/// Fetch seal key material from AWS using the process environment and any
/// credential handed over outside it.
pub fn fetch_key(request: &AwsKeyRequest) -> Result<Vec<u8>> {
    let env = |name: &str| thegn_core::secret_env::var(name).filter(|v| !v.trim().is_empty());
    let endpoints = MetadataEndpoints {
        imds: IMDS_BASE.to_owned(),
        ecs: ECS_BASE.to_owned(),
    };
    fetch_key_with(&env, &endpoints, request, chrono::Utc::now())
}

pub(crate) fn fetch_key_with(
    env: &dyn Fn(&str) -> Option<String>,
    endpoints: &MetadataEndpoints,
    request: &AwsKeyRequest,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<u8>> {
    let metadata = crate::blocking_reqwest_client_builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(METADATA_TIMEOUT)
        .build()
        .context("could not build the AWS metadata client")?;
    let mut imds = Imds::new(&metadata, &endpoints.imds, env);
    let credentials = resolve_credentials(env, endpoints, &metadata, &mut imds)?;
    let region = resolve_region(env, &mut imds)?;
    let endpoint = resolve_endpoint(env, request, &region)?;

    let api = crate::blocking_reqwest_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(API_TIMEOUT)
        .build()
        .context("could not build the AWS API client")?;
    let body = request.body();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let host = host_header(&endpoint)?;
    let mut headers = vec![
        (
            "content-type".to_owned(),
            "application/x-amz-json-1.1".to_owned(),
        ),
        ("host".to_owned(), host),
        ("x-amz-date".to_owned(), amz_date.clone()),
        ("x-amz-target".to_owned(), request.target().to_owned()),
    ];
    if let Some(token) = &credentials.session_token {
        headers.push(("x-amz-security-token".to_owned(), token.clone()));
    }
    headers.sort();
    let authorization = authorization(
        &credentials,
        &region,
        request.service(),
        &amz_date,
        "POST",
        endpoint.path(),
        endpoint.query().unwrap_or(""),
        &headers,
        body.as_bytes(),
    );
    let mut builder = api.post(endpoint.clone());
    for (name, value) in headers.iter().filter(|(name, _)| name != "host") {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let response = builder
        .header("authorization", authorization)
        .body(body)
        .send()
        .map_err(|_| {
            anyhow::anyhow!("{} {} request failed", request.service(), request.target())
        })?;
    let status = response.status();
    let bytes = read_capped(response)?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
        anyhow::anyhow!(
            "{} {} returned a non-JSON response ({status})",
            request.service(),
            request.target()
        )
    })?;
    if !status.is_success() {
        bail!(
            "{} {} refused ({status})",
            request.service(),
            request.target()
        );
    }
    request.key_from_response(&json)
}

/// AWS credentials. `Debug` never prints the secret parts.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: String,
    pub(crate) session_token: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

fn resolve_credentials(
    env: &dyn Fn(&str) -> Option<String>,
    endpoints: &MetadataEndpoints,
    client: &reqwest::blocking::Client,
    imds: &mut Imds<'_>,
) -> Result<Credentials> {
    if let (Some(access_key_id), Some(secret_access_key)) =
        (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY"))
    {
        return Ok(Credentials {
            access_key_id,
            secret_access_key,
            session_token: env("AWS_SESSION_TOKEN"),
        });
    }
    if let Some(relative) = env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
        if !relative.starts_with('/') {
            bail!("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI must start with '/'");
        }
        let url = format!("{}{relative}", endpoints.ecs.trim_end_matches('/'));
        return container_credentials(client, &url, None);
    }
    if let Some(full) = env("AWS_CONTAINER_CREDENTIALS_FULL_URI") {
        let url = reqwest::Url::parse(&full)
            .context("AWS_CONTAINER_CREDENTIALS_FULL_URI is not a URL")?;
        if !container_endpoint_allowed(&url) {
            bail!(
                "AWS_CONTAINER_CREDENTIALS_FULL_URI must use https or a loopback or container link-local host"
            );
        }
        let token = match env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
            Some(path) => Some(read_token_file(&path)?),
            None => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
        };
        return container_credentials(client, url.as_str(), token.as_deref());
    }
    imds.credentials()
}

fn container_credentials(
    client: &reqwest::blocking::Client,
    url: &str,
    token: Option<&str>,
) -> Result<Credentials> {
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.header("authorization", token);
    }
    let response = request
        .send()
        .map_err(|_| anyhow::anyhow!("container credential endpoint is unreachable"))?;
    if !response.status().is_success() {
        bail!(
            "container credential endpoint refused ({})",
            response.status()
        );
    }
    credentials_from_json(&read_capped(response)?, "container credential endpoint")
}

fn read_token_file(path: &str) -> Result<String> {
    let file = thegn_core::fsperm::open_regular_file_following(std::path::Path::new(path))
        .context("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE is unreadable")?;
    let mut token = String::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_string(&mut token)
        .context("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE is not UTF-8")?;
    if token.len() as u64 > MAX_TOKEN_FILE_BYTES {
        bail!("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE exceeds {MAX_TOKEN_FILE_BYTES} bytes");
    }
    let token = token.trim().to_owned();
    if token.is_empty() {
        bail!("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE is empty");
    }
    Ok(token)
}

/// The container credential endpoint carries credentials, so plain HTTP is
/// accepted only to loopback and the ECS/EKS link-local agents.
fn container_endpoint_allowed(url: &reqwest::Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Ipv4(ip)) => {
                ip.is_loopback()
                    || ip == std::net::Ipv4Addr::new(169, 254, 170, 2)
                    || ip == std::net::Ipv4Addr::new(169, 254, 170, 23)
            }
            Some(url::Host::Ipv6(ip)) => {
                ip.is_loopback()
                    || ip == std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x23)
            }
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        },
        _ => false,
    }
}

fn credentials_from_json(bytes: &[u8], origin: &str) -> Result<Credentials> {
    let json: serde_json::Value =
        serde_json::from_slice(bytes).with_context(|| format!("{origin} returned non-JSON"))?;
    if json
        .get("Code")
        .and_then(|v| v.as_str())
        .is_some_and(|code| code != "Success")
    {
        bail!("{origin} reported a credential error");
    }
    let field = |name: &str| {
        json.get(name)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    Ok(Credentials {
        access_key_id: field("AccessKeyId")
            .with_context(|| format!("{origin} returned no AccessKeyId"))?,
        secret_access_key: field("SecretAccessKey")
            .with_context(|| format!("{origin} returned no SecretAccessKey"))?,
        session_token: field("Token"),
    })
}

/// EC2 instance metadata (IMDSv2 only), with the session token cached for the
/// credential and region lookups of one fetch.
struct Imds<'a> {
    client: &'a reqwest::blocking::Client,
    base: String,
    disabled: bool,
    token: Option<String>,
}

impl<'a> Imds<'a> {
    fn new(
        client: &'a reqwest::blocking::Client,
        base: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        Self {
            client,
            base: base.trim_end_matches('/').to_owned(),
            disabled: env("AWS_EC2_METADATA_DISABLED")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true")),
            token: None,
        }
    }

    fn token(&mut self) -> Result<String> {
        if self.disabled {
            bail!("no AWS credentials found and AWS_EC2_METADATA_DISABLED is set");
        }
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        let response = self
            .client
            .put(format!("{}/latest/api/token", self.base))
            .header("x-aws-ec2-metadata-token-ttl-seconds", "300")
            .send()
            .context(
                "no AWS credentials in the environment and EC2 instance metadata is unreachable",
            )?;
        if !response.status().is_success() {
            bail!(
                "EC2 instance metadata refused a session token ({})",
                response.status()
            );
        }
        let token = String::from_utf8(read_capped(response)?)
            .context("EC2 instance metadata token is not UTF-8")?
            .trim()
            .to_owned();
        self.token = Some(token.clone());
        Ok(token)
    }

    fn get(&mut self, path: &str) -> Result<Vec<u8>> {
        let token = self.token()?;
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .header("x-aws-ec2-metadata-token", token)
            .send()
            .context("EC2 instance metadata is unreachable")?;
        if !response.status().is_success() {
            bail!(
                "EC2 instance metadata refused {path} ({})",
                response.status()
            );
        }
        read_capped(response)
    }

    fn credentials(&mut self) -> Result<Credentials> {
        let roles = self.get("/latest/meta-data/iam/security-credentials/")?;
        let roles = String::from_utf8(roles).context("EC2 role list is not UTF-8")?;
        let role = roles
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .context("the EC2 instance has no IAM role attached")?
            .to_owned();
        if role.contains('/') {
            bail!("EC2 instance metadata returned an invalid role name");
        }
        let body = self.get(&format!(
            "/latest/meta-data/iam/security-credentials/{role}"
        ))?;
        credentials_from_json(&body, "EC2 instance metadata")
    }

    fn region(&mut self) -> Result<String> {
        let body = self.get("/latest/meta-data/placement/region")?;
        Ok(String::from_utf8(body)
            .context("EC2 region is not UTF-8")?
            .trim()
            .to_owned())
    }
}

fn resolve_region(env: &dyn Fn(&str) -> Option<String>, imds: &mut Imds<'_>) -> Result<String> {
    let region = match env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")) {
        Some(region) => region.trim().to_owned(),
        None => imds
            .region()
            .context("set AWS_REGION, or run where EC2 instance metadata is reachable")?,
    };
    if region.is_empty()
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("AWS region {region:?} is not a valid region name");
    }
    Ok(region)
}

fn resolve_endpoint(
    env: &dyn Fn(&str) -> Option<String>,
    request: &AwsKeyRequest,
    region: &str,
) -> Result<reqwest::Url> {
    let configured = env(request.endpoint_env()).or_else(|| env("AWS_ENDPOINT_URL"));
    let Some(configured) = configured else {
        let suffix = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        let url = format!("https://{}.{region}.{suffix}/", request.service());
        return reqwest::Url::parse(&url).context("invalid AWS endpoint");
    };
    let url = reqwest::Url::parse(configured.trim())
        .with_context(|| format!("{} is not a URL", request.endpoint_env()))?;
    let loopback_http = url.scheme() == "http"
        && match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        };
    if url.scheme() != "https" && !loopback_http {
        bail!(
            "{} must use https (plain http only to loopback)",
            request.endpoint_env()
        );
    }
    Ok(url)
}

fn host_header(url: &reqwest::Url) -> Result<String> {
    let host = url.host_str().context("AWS endpoint has no host")?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn read_capped(response: reqwest::blocking::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("AWS response could not be read")?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        bail!("AWS response exceeds {MAX_RESPONSE_BYTES} bytes");
    }
    Ok(bytes)
}

/// The SigV4 `Authorization` header value. `headers` must be lowercase names
/// with trimmed values, sorted by name, and include `host` and `x-amz-date`;
/// `canonical_query` must already be in canonical form.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the SigV4 canonical request fields one to one"
)]
pub(crate) fn authorization(
    credentials: &Credentials,
    region: &str,
    service: &str,
    amz_date: &str,
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    headers: &[(String, String)],
    payload: &[u8],
) -> String {
    let date = &amz_date[..8.min(amz_date.len())];
    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{value}\n"))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{}",
        hex(&Sha256::digest(payload))
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let key = signing_key(&credentials.secret_access_key, date, region, service);
    let signature = hex(&hmac_sha256(&key, string_to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key_id
    )
}

pub(crate) fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> [u8; 32] {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// HMAC-SHA256 (RFC 2104) over the workspace's `sha2`.
pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner);
    outer.finalize().into()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

#[cfg(test)]
#[path = "aws_key_tests.rs"]
mod tests;
