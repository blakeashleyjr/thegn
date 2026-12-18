//! Public error types stay usable through `std::error::Error` (Rust API
//! Guidelines C-GOOD-ERR): each implements `Error + Send + Sync + 'static` so
//! callers can propagate it with `?` into boxed or `anyhow` errors.

use std::error::Error;

fn assert_error<E: Error + Send + Sync + 'static>() {}

#[test]
fn public_error_types_implement_std_error() {
    assert_error::<thegn_core::calendar::admission::AdmissionConfigError>();
    assert_error::<thegn_core::calendar::ExpansionError>();
    assert_error::<thegn_core::calendar::recur::RecurError>();
    assert_error::<thegn_core::ci::CiError>();
    assert_error::<thegn_core::config_budget::BudgetError>();
    assert_error::<thegn_core::config_compat::NormalizeError>();
    assert_error::<thegn_core::egress_nft::ProxyRulesError>();
    assert_error::<thegn_core::help::frontmatter::FrontmatterError>();
    assert_error::<thegn_core::help::registry::ValidationError>();
    assert_error::<thegn_core::pipeline_chunk::MatchError>();
    assert_error::<thegn_core::fsperm::SecretFileError>();
    assert_error::<thegn_core::pipeline_report::NoteError>();
    assert_error::<thegn_core::pipeline_report::ReportError>();
    assert_error::<thegn_core::pipeline_run::WaitSelectError>();
    assert_error::<thegn_core::plugin_api::PluginApiError>();
    assert_error::<thegn_core::worktree::AddError>();
    assert_error::<thegn_core::proxy::attribution::AttrError>();
    assert_error::<thegn_core::mcp::protocol::JsonRpcError>();
    assert_error::<thegn_core::config_repo::RepoOverlayParseError>();
    assert_error::<thegn_core::config::ShareOnError>();
    assert_error::<thegn_core::config::VpnOnError>();
    assert_error::<thegn_core::plugin_api::RpcError>();
}

#[test]
fn attr_and_jsonrpc_errors_render_messages() {
    use thegn_core::mcp::protocol::JsonRpcError;
    use thegn_core::proxy::attribution::AttrError;

    assert_eq!(
        AttrError::Expired.to_string(),
        "attribution token has expired"
    );
    let rpc = JsonRpcError {
        code: -32600,
        message: "bad request".to_string(),
        data: None,
    };
    assert_eq!(rpc.to_string(), "json-rpc error -32600: bad request");
}

#[test]
fn rpc_error_displays_its_wire_code() {
    use thegn_core::plugin_api::{RpcError, RpcErrorCode};

    for code in [
        RpcErrorCode::Unsupported,
        RpcErrorCode::NotFound,
        RpcErrorCode::Denied,
        RpcErrorCode::Auth,
        RpcErrorCode::RateLimited,
        RpcErrorCode::Timeout,
        RpcErrorCode::Invalid,
        RpcErrorCode::Other,
    ] {
        assert_eq!(
            serde_json::to_value(code).unwrap(),
            serde_json::Value::String(code.to_string()),
            "Display of {code:?} must match its wire spelling"
        );
    }
    let error = RpcError::new(RpcErrorCode::NotFound, "no such item");
    assert_eq!(error.to_string(), "not_found: no such item");
}
