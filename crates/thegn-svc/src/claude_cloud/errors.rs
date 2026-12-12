//! Stable Claude Cloud error mapping and safe remediation.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedError {
    pub code: &'static str,
    pub fix: &'static str,
}

/// Map documented CLI/API phrases to a stable code and one-line fix.
pub fn map_error(message: &str) -> MappedError {
    let lower = message.to_ascii_lowercase();
    let (code, fix) = if lower.contains("login") && lower.contains("claude.ai") {
        ("not_authorized", "Log in to claude.ai in the configured Claude profile.")
    } else if lower.contains("provider not supported") {
        ("provider_not_supported", "Select a provider supported by Claude Cloud.")
    } else if lower.contains("org policy") && lower.contains("off") {
        ("org_policy_disabled", "Ask an organization admin to enable Claude Cloud.")
    } else if lower.contains("policy could not be verified") {
        ("policy_unverified", "Check organization policy connectivity and retry.")
    } else if lower.contains("session creation failed") {
        ("session_creation_failed", "Check the task and Claude Cloud availability, then retry.")
    } else if lower.contains("branch") && lower.contains("is not on github") {
        ("branch_not_on_github", "Push the branch to GitHub before dispatching.")
    } else if lower.contains("not uploading this working tree") {
        ("working_tree_not_uploaded", "Use a GitHub-backed working tree or enable bundle upload.")
    } else if lower.contains("left on this machine") || lower.contains("bundle upload") {
        ("bundle_upload_failed", "Check local bundle access and retry the dispatch.")
    } else if lower.contains("session not found") {
        ("session_not_found", "Check the session id and account used to create it.")
    } else if lower.contains("archived") {
        ("session_archived", "Start a new Claude Cloud session for this task.")
    } else if lower.contains("attach") && lower.contains("not enabled") {
        ("attach_not_enabled", "Enable Claude Cloud session attachment for the account.")
    } else {
        ("claude_cloud_failed", "Check the Claude Cloud session and retry.")
    };
    MappedError { code, fix }
}

#[cfg(test)]
mod tests {
    use super::map_error;

    #[test]
    fn documented_error_phrases_have_stable_codes_and_fixes() {
        for (message, code) in [
            ("claude.ai login required", "not_authorized"),
            ("provider not supported", "provider_not_supported"),
            ("org policy is off", "org_policy_disabled"),
            ("policy could not be verified", "policy_unverified"),
            ("Session creation failed", "session_creation_failed"),
            ("Branch main is not on GitHub", "branch_not_on_github"),
            ("Not uploading this working tree", "working_tree_not_uploaded"),
            ("Left on this machine", "bundle_upload_failed"),
            ("Session not found", "session_not_found"),
            ("session is archived", "session_archived"),
            ("attach is not enabled", "attach_not_enabled"),
        ] {
            let mapped = map_error(message);
            assert_eq!(mapped.code, code, "{message}");
            assert!(!mapped.fix.is_empty(), "{message}");
        }
    }
}
