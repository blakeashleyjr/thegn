//! Stable Claude Cloud error mapping and safe remediation.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedError {
    pub code: &'static str,
    pub fix: &'static str,
}

/// Map documented CLI/API phrases to a stable code and one-line fix.
pub fn map_error(message: &str) -> MappedError {
    let lower = message.to_ascii_lowercase();
    let (code, fix) =
        if (lower.contains("login") || lower.contains("sign-in")) && lower.contains("claude.ai") {
            (
                "not_authorized",
                "Log in to claude.ai in the configured Claude profile.",
            )
        } else if lower.contains("provider not supported")
            || lower.contains("cloud sessions aren't available with")
            || lower.contains("cloud sessions are not available with")
        {
            (
                "provider_not_supported",
                "Select a provider supported by Claude Cloud.",
            )
        } else if (lower.contains("org policy") || lower.contains("organization's policy"))
            && (lower.contains("off") || lower.contains("disabled"))
        {
            (
                "org_policy_disabled",
                "Ask an organization admin to enable Claude Cloud.",
            )
        } else if lower.contains("policy could not be verified")
            || lower.contains("couldn't verify your organization's policy")
            || lower.contains("could not verify your organization's policy")
        {
            (
                "policy_unverified",
                "Check organization policy connectivity and retry.",
            )
        } else if lower.contains("session creation failed") {
            (
                "session_creation_failed",
                "Check the task and Claude Cloud availability, then retry.",
            )
        } else if lower.contains("branch") && lower.contains("is not on github") {
            (
                "branch_not_on_github",
                "Review the starting branch; push your branch and start a new session if needed.",
            )
        } else if lower.contains("not uploading this working tree") {
            (
                "working_tree_not_uploaded",
                "Use a GitHub-backed working tree or enable bundle upload.",
            )
        } else if lower.contains("left on this machine") || lower.contains("bundle upload") {
            (
                "bundle_upload_failed",
                "Check local bundle access and retry the dispatch.",
            )
        } else if lower.contains("session not found") {
            (
                "session_not_found",
                "Check the session id and account used to create it.",
            )
        } else if lower.contains("archived") {
            (
                "session_archived",
                "Start a new Claude Cloud session for this task.",
            )
        } else if lower.contains("attach") && lower.contains("not enabled") {
            (
                "attach_not_enabled",
                "Send the follow-up with `-p <message> --cloud <session-id>`.",
            )
        } else {
            (
                "claude_cloud_failed",
                "Check the Claude Cloud session and retry.",
            )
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
            ("Cloud sessions need a claude.ai sign-in.", "not_authorized"),
            ("provider not supported", "provider_not_supported"),
            (
                "Cloud sessions aren't available with Amazon Bedrock.",
                "provider_not_supported",
            ),
            ("org policy is off", "org_policy_disabled"),
            (
                "Cloud sessions are disabled by your organization's policy.",
                "org_policy_disabled",
            ),
            ("policy could not be verified", "policy_unverified"),
            (
                "Couldn't verify your organization's policy for cloud sessions.",
                "policy_unverified",
            ),
            ("Session creation failed", "session_creation_failed"),
            ("Branch main is not on GitHub", "branch_not_on_github"),
            (
                "Not uploading this working tree",
                "working_tree_not_uploaded",
            ),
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
