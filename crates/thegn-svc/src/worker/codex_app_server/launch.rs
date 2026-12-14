//! How a provider box runs `codex app-server` on the user's ChatGPT plan.
//!
//! The plan token is a Sign in with ChatGPT access token that the user
//! obtained locally (loopback OAuth with PKCE) and keeps under their control.
//! It reaches the box only as the `ACCESS_TOKEN` environment variable of the
//! app-server process: it is never written into `config.toml`, a command
//! line, the worker ledger or an event. The box's `config.toml` names a custom
//! model provider whose `env_key` reads that variable.
//!
//! Renewal: an access token cannot be swapped into a running app-server, so
//! renewal is stop, restart with the new token, `initialize`, then
//! `thread/resume` on every live thread
//! (`CodexAppServerProvider::reconnect`). Thread history lives in the box's
//! Codex home, so it survives the restart.

/// The model-provider id the box config defines.
pub const PLAN_PROVIDER_ID: &str = "openai_chatgpt_plan";

/// The environment variable the provider's `env_key` reads.
pub const ACCESS_TOKEN_ENV: &str = "ACCESS_TOKEN";
/// The only supported Responses API destination for plan tokens.
pub const PLAN_BASE_URL: &str = "https://api.openai.com/v1";

/// Settings for the box-side app-server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanProviderConfig {
    /// OpenAI's Responses API endpoint for plan usage.
    pub base_url: String,
    /// Display name for the provider entry.
    pub name: String,
}

/// Why a box config could not be rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchConfigError {
    /// `base_url` is not the fixed OpenAI Responses endpoint.
    UnsupportedBaseUrl,
    /// A value contains a character that would break out of a TOML string.
    UnsafeValue(&'static str),
}

impl std::fmt::Display for LaunchConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedBaseUrl => {
                f.write_str("plan provider base_url must be https://api.openai.com/v1")
            }
            Self::UnsafeValue(field) => write!(f, "plan provider {field} has unsafe characters"),
        }
    }
}

impl std::error::Error for LaunchConfigError {}

fn toml_safe(value: &str, field: &'static str) -> Result<(), LaunchConfigError> {
    if value
        .chars()
        .any(|c| c == '"' || c == '\\' || c.is_control())
    {
        Err(LaunchConfigError::UnsafeValue(field))
    } else {
        Ok(())
    }
}

/// The `config.toml` the box's Codex home carries. Responses wire API only:
/// the plan-usage program serves no Chat Completions endpoint.
pub fn box_config_toml(config: &PlanProviderConfig) -> Result<String, LaunchConfigError> {
    if config.base_url != PLAN_BASE_URL {
        return Err(LaunchConfigError::UnsupportedBaseUrl);
    }
    toml_safe(&config.base_url, "base_url")?;
    toml_safe(&config.name, "name")?;
    Ok(format!(
        "model_provider = \"{PLAN_PROVIDER_ID}\"\n\
         \n\
         [model_providers.{PLAN_PROVIDER_ID}]\n\
         name = \"{name}\"\n\
         base_url = \"{base_url}\"\n\
         env_key = \"{ACCESS_TOKEN_ENV}\"\n\
         wire_api = \"responses\"\n\
         requires_openai_auth = false\n\
         supports_websockets = false\n",
        name = config.name,
        base_url = config.base_url,
    ))
}

/// The box-side command: the app-server on stdio. The caller wraps it in the
/// substrate's exec (`sprite exec`, a Vercel sandbox command) and supplies the
/// token through that exec's environment channel, never through argv.
pub fn app_server_argv() -> Vec<String> {
    vec!["codex".into(), "app-server".into()]
}
