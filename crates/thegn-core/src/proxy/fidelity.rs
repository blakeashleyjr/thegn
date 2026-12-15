//! Pure policy helpers for exact response reuse and context transforms.
//!
//! These helpers do not persist responses or authorize callers. The proxy must
//! supply a complete, already-authorized identity and enforce the returned
//! eligibility decision before using any derived entry.

use serde::Serialize;
use sha2::{Digest, Sha256};

/// All inputs that distinguish an exact reusable response.
#[derive(Debug, Clone, Serialize)]
pub struct CacheIdentity {
    /// Tenant identity, including its trust domain.
    pub tenant_scope: String,
    /// Worktree identity within the tenant.
    pub worktree_scope: String,
    /// Effective caller authorization generation.
    pub authorization_generation: String,
    /// Effective proxy configuration generation.
    pub configuration_generation: String,
    /// Provider adapter or endpoint revision.
    pub provider_revision: String,
    /// Immutable model revision, not a moving alias.
    pub model_revision: String,
    /// Provider wire operation, such as chat completions or messages.
    pub wire_operation: String,
    /// Full client request, including ordered messages and opaque fields.
    pub request: serde_json::Value,
    /// Effective wire representation when provider behavior depends on object
    /// member order (for example, structured-output schema properties).
    pub wire_request: String,
    /// Effective generation settings after defaults and policy are applied.
    pub generation_settings: serde_json::Value,
    /// Effective tool definitions and schemas.
    pub tools: serde_json::Value,
    /// Effective authorization and fidelity policy revision.
    pub policy_version: String,
    /// Version of transforms that affect the dispatched request or response.
    pub transform_version: String,
}

/// Whether this request satisfies the conservative exact-reuse gate.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReuseEligibility {
    /// Explicit opt-in for this trust scope.
    pub enabled: bool,
    /// The proxy verified the caller's attribution credential.
    pub verified_caller: bool,
    /// The policy and provider route have been fully resolved.
    pub effective_configuration: bool,
    /// The requested model resolves to an immutable revision.
    pub pinned_model: bool,
    /// Sampling and provider behavior are qualified as deterministic.
    pub determinism_qualified: bool,
    /// Every effective tool is classified for mutability and external effects.
    pub tools_classified: bool,
    /// The request continues an upstream or gateway conversation.
    pub stateful_continuation: bool,
    /// Any tool may observe or mutate state outside this request.
    pub has_stateful_or_external_tools: bool,
}

impl ReuseEligibility {
    /// Returns true only when every required exact-reuse condition is present.
    pub fn allows_exact_reuse(self) -> bool {
        self.enabled
            && self.verified_caller
            && self.effective_configuration
            && self.pinned_model
            && self.determinism_qualified
            && self.tools_classified
            && !self.stateful_continuation
            && !self.has_stateful_or_external_tools
    }
}

/// A full lowercase SHA-256 digest of the canonical cache identity.
pub fn cache_identity(identity: &CacheIdentity) -> Result<String, serde_json::Error> {
    let value = serde_json::to_value(identity)?;
    let canonical = canonicalize(&value).to_string();
    let digest = Sha256::digest(canonical.as_bytes());
    let mut output = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(output)
}

fn canonicalize(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            let mut keys: Vec<_> = object.keys().collect();
            keys.sort();
            let mut canonical = serde_json::Map::new();
            for key in keys {
                canonical.insert(key.clone(), canonicalize(&object[key]));
            }
            serde_json::Value::Object(canonical)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize).collect())
        }
        other => other.clone(),
    }
}

/// Classification used by the bounded context transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    /// Ordinary prompt text.
    Text,
    /// Output explicitly classified as terminal-rendered text.
    TerminalOutput,
    /// Output from a stable file or search read.
    ReadOutput,
    /// A tool invocation; this is always preserved.
    ToolCall,
    /// A tool result associated with a tool invocation.
    ToolResult,
    /// Content whose structure or signature the gateway cannot interpret.
    Opaque,
}

/// One ordered context segment. `id` is an opaque disclosure label, not content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSegment {
    /// Opaque segment identifier used in the disclosure record.
    pub id: String,
    /// Semantic segment kind used to select safe transforms.
    pub kind: SegmentKind,
    /// Segment content.
    pub content: String,
    /// Stable source identity, such as a file path and revision, for read reuse.
    pub provenance: Option<String>,
    /// True when edits could invalidate a signature or opaque native payload.
    pub signed_or_opaque: bool,
}

/// Summary of applied transformations. Token values are estimates, not billing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformDisclosure {
    /// Stable transform contract version.
    pub version: &'static str,
    /// Estimated token count before transformation.
    pub before_token_estimate: usize,
    /// Estimated token count after transformation.
    pub after_token_estimate: usize,
    /// Segment IDs whose content changed.
    pub affected_segments: Vec<String>,
    /// This transform does not retain originals, so reversal is unavailable.
    pub originals_available: bool,
    /// Why reversal is unavailable when the original content was not retained.
    pub originals_unavailable_reason: Option<&'static str>,
}

/// Result of a bounded context transform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformResult {
    /// Ordered transformed segments.
    pub segments: Vec<ContextSegment>,
    /// Attribution and size bounds for the transformations.
    pub disclosure: TransformDisclosure,
}

/// Current deterministic transform version; bump when output semantics change.
pub const TRANSFORM_VERSION: &str = "context-v2";
const REPEATED_READ_MARKER: &str = "\n[unchanged read repeated; omitted by context-v2]";
const TRUNCATED_TOOL_MARKER: &str = "\n[tool result shortened by context-v2]";

/// Removes complete terminal ANSI control sequences, keeping visible text.
fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] == 0x1b && cursor + 1 < bytes.len() {
            match bytes[cursor + 1] {
                b'[' => {
                    let start = cursor;
                    cursor += 2;
                    let mut complete = false;
                    while cursor < bytes.len() {
                        let byte = bytes[cursor];
                        cursor += 1;
                        if (0x40..=0x7e).contains(&byte) {
                            complete = true;
                            break;
                        }
                    }
                    if !complete {
                        out.push_str(&input[start..]);
                        break;
                    }
                    continue;
                }
                b']' => {
                    let start = cursor;
                    cursor += 2;
                    let mut complete = false;
                    while cursor < bytes.len() {
                        if bytes[cursor] == 0x07 {
                            cursor += 1;
                            complete = true;
                            break;
                        }
                        if bytes[cursor] == 0x1b
                            && cursor + 1 < bytes.len()
                            && bytes[cursor + 1] == b'\\'
                        {
                            cursor += 2;
                            complete = true;
                            break;
                        }
                        cursor += 1;
                    }
                    if !complete {
                        out.push_str(&input[start..]);
                        break;
                    }
                    continue;
                }
                _ => {
                    out.push('\u{1b}');
                    cursor += 1;
                }
            }
        } else {
            let tail = &input[cursor..];
            let Some(ch) = tail.chars().next() else {
                break;
            };
            out.push(ch);
            cursor += ch.len_utf8();
        }
    }
    out
}

fn strip_progress_overwrites(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for (index, line) in input.split('\n').enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        output.push_str(line.rsplit('\r').next().unwrap_or_default());
    }
    output
}

/// Applies safe, deterministic compression and returns a disclosure record.
///
/// Repeated-read collapse requires adjacent reads with matching provenance and
/// unchanged content, and applies only when the marker is shorter. Tool-call
/// and tool-result segments are never removed. An input containing a signed or
/// opaque segment is returned unchanged so transformations cannot invalidate a
/// native signature.
pub fn transform_context(
    segments: &[ContextSegment],
    enabled: bool,
    max_tool_result_bytes: usize,
) -> TransformResult {
    let before_token_estimate = token_estimate(segments);
    let has_signed_or_opaque = segments
        .iter()
        .any(|segment| segment.signed_or_opaque || segment.kind == SegmentKind::Opaque);
    let mut output = segments.to_vec();
    let mut affected_segments = Vec::new();

    if enabled && !has_signed_or_opaque {
        for segment in &mut output {
            if segment.kind == SegmentKind::TerminalOutput {
                let stripped = strip_progress_overwrites(&strip_ansi(&segment.content));
                if stripped != segment.content {
                    segment.content = stripped;
                    affected_segments.push(segment.id.clone());
                }
            }
        }

        let mut previous_read: Option<(Option<String>, String)> = None;
        for segment in &mut output {
            if segment.kind == SegmentKind::ReadOutput {
                if let Some((Some(previous_source), previous_content)) = &previous_read
                    && segment.provenance.as_ref() == Some(previous_source)
                    && segment.content.as_str() == previous_content.as_str()
                    && REPEATED_READ_MARKER.len() < segment.content.len()
                {
                    segment.content = REPEATED_READ_MARKER.to_string();
                    affected_segments.push(segment.id.clone());
                } else {
                    previous_read = Some((segment.provenance.clone(), segment.content.clone()));
                }
            } else {
                previous_read = None;
            }
        }

        for segment in &mut output {
            if segment.kind == SegmentKind::ToolResult
                && segment.content.len() > max_tool_result_bytes
            {
                let marker_len = TRUNCATED_TOOL_MARKER.len();
                let prefix_limit = max_tool_result_bytes.saturating_sub(marker_len);
                let mut boundary = prefix_limit.min(segment.content.len());
                while !segment.content.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                segment.content.truncate(boundary);
                if max_tool_result_bytes >= marker_len {
                    segment.content.push_str(TRUNCATED_TOOL_MARKER);
                }
                affected_segments.push(segment.id.clone());
            }
        }
    }

    affected_segments.sort();
    affected_segments.dedup();
    let after_token_estimate = token_estimate(&output);
    TransformResult {
        segments: output,
        disclosure: TransformDisclosure {
            version: TRANSFORM_VERSION,
            before_token_estimate,
            after_token_estimate,
            affected_segments,
            originals_available: false,
            originals_unavailable_reason: Some("originals-not-retained"),
        },
    }
}

fn token_estimate(segments: &[ContextSegment]) -> usize {
    segments.iter().fold(0usize, |total, segment| {
        total.saturating_add(segment.content.len().saturating_add(3) / 4)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn identity(tenant_scope: &str, request: &serde_json::Value) -> CacheIdentity {
        CacheIdentity {
            tenant_scope: tenant_scope.to_string(),
            worktree_scope: "worktree-a".to_string(),
            authorization_generation: "authorization-1".to_string(),
            configuration_generation: "config-1".to_string(),
            provider_revision: "provider@rev-1".to_string(),
            model_revision: "model@rev-1".to_string(),
            wire_operation: "openai.chat.completions".to_string(),
            request: request.clone(),
            wire_request: String::new(),
            generation_settings: json!({"temperature": 0}),
            tools: json!([]),
            policy_version: "policy-1".to_string(),
            transform_version: TRANSFORM_VERSION.to_string(),
        }
    }

    #[test]
    fn cache_identity_is_canonical_and_scoped() {
        let request = json!({"messages": [{"content": "same"}], "limit": 7});
        let reordered = json!({"limit": 7, "messages": [{"content": "same"}]});
        let first = identity("tenant-a", &request);
        let same = identity("tenant-a", &reordered);
        let other_tenant = identity("tenant-b", &request);
        assert_eq!(
            cache_identity(&first).unwrap(),
            cache_identity(&same).unwrap()
        );
        assert_ne!(
            cache_identity(&first).unwrap(),
            cache_identity(&other_tenant).unwrap()
        );
        let changed_request = json!({"messages": []});
        assert_ne!(
            cache_identity(&first).unwrap(),
            cache_identity(&identity("tenant-a", &changed_request)).unwrap()
        );
        let ordered_schema = CacheIdentity {
            wire_request: r#"{"schema":{"properties":{"first":{},"second":{}}}}"#.into(),
            ..first.clone()
        };
        let reordered_schema = CacheIdentity {
            wire_request: r#"{"schema":{"properties":{"second":{},"first":{}}}}"#.into(),
            ..first.clone()
        };
        assert_ne!(
            cache_identity(&ordered_schema).unwrap(),
            cache_identity(&reordered_schema).unwrap()
        );

        let first_key = cache_identity(&first).unwrap();
        let changed_settings = CacheIdentity {
            generation_settings: json!({"temperature": 1}),
            ..first.clone()
        };
        let changed_tools = CacheIdentity {
            tools: json!([{"name": "write_file"}]),
            ..first.clone()
        };
        let changed_policy = CacheIdentity {
            policy_version: "policy-2".to_string(),
            ..first.clone()
        };
        let changed_worktree = CacheIdentity {
            worktree_scope: "worktree-b".to_string(),
            ..first.clone()
        };
        let changed_authorization = CacheIdentity {
            authorization_generation: "authorization-2".to_string(),
            ..first.clone()
        };
        let changed_configuration = CacheIdentity {
            configuration_generation: "config-2".to_string(),
            ..first.clone()
        };
        let changed_provider = CacheIdentity {
            provider_revision: "provider@rev-2".to_string(),
            ..first.clone()
        };
        let changed_operation = CacheIdentity {
            wire_operation: "anthropic.messages".to_string(),
            ..first.clone()
        };
        let changed_transform = CacheIdentity {
            transform_version: "context-v3".to_string(),
            ..first.clone()
        };
        for changed in [
            changed_settings,
            changed_tools,
            changed_policy,
            changed_worktree,
            changed_authorization,
            changed_configuration,
            changed_provider,
            changed_operation,
            changed_transform,
        ] {
            assert_ne!(first_key, cache_identity(&changed).unwrap());
        }
        let changed_model = CacheIdentity {
            model_revision: "model@rev-2".to_string(),
            ..first
        };
        assert_ne!(first_key, cache_identity(&changed_model).unwrap());
    }

    #[test]
    fn exact_reuse_requires_opt_in_and_stateless_deterministic_inputs() {
        let eligible = ReuseEligibility {
            enabled: true,
            verified_caller: true,
            effective_configuration: true,
            pinned_model: true,
            determinism_qualified: true,
            tools_classified: true,
            ..Default::default()
        };
        assert!(eligible.allows_exact_reuse());
        assert!(
            !(ReuseEligibility {
                enabled: false,
                ..eligible
            })
            .allows_exact_reuse()
        );
        assert!(
            !(ReuseEligibility {
                stateful_continuation: true,
                ..eligible
            })
            .allows_exact_reuse()
        );
        assert!(
            !(ReuseEligibility {
                has_stateful_or_external_tools: true,
                ..eligible
            })
            .allows_exact_reuse()
        );
        assert!(
            !(ReuseEligibility {
                pinned_model: false,
                ..eligible
            })
            .allows_exact_reuse()
        );
        assert!(
            !(ReuseEligibility {
                verified_caller: false,
                ..eligible
            })
            .allows_exact_reuse()
        );
        assert!(
            !(ReuseEligibility {
                tools_classified: false,
                ..eligible
            })
            .allows_exact_reuse()
        );
    }

    #[test]
    fn transform_discloses_terminal_cleanup_reads_and_tool_result_bounds() {
        let segments = vec![
            ContextSegment {
                id: "terminal".into(),
                kind: SegmentKind::TerminalOutput,
                content: "\u{1b}[31mline\u{1b}[0m\rprogress\rline".into(),
                provenance: None,
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "read-1".into(),
                kind: SegmentKind::ReadOutput,
                content: "unchanged file contents with enough bytes to save space".into(),
                provenance: Some("file-a@rev-1".into()),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "read-2".into(),
                kind: SegmentKind::ReadOutput,
                content: "unchanged file contents with enough bytes to save space".into(),
                provenance: Some("file-a@rev-1".into()),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "call".into(),
                kind: SegmentKind::ToolCall,
                content: "read_file".into(),
                provenance: None,
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "result".into(),
                kind: SegmentKind::ToolResult,
                content: "0123456789".repeat(10),
                provenance: None,
                signed_or_opaque: false,
            },
        ];
        let transformed = transform_context(&segments, true, 48);
        assert_eq!(transformed.segments[0].content, "line");
        assert_eq!(transformed.segments[2].content, REPEATED_READ_MARKER);
        assert_eq!(transformed.segments[3].content, "read_file");
        assert!(
            transformed.segments[4]
                .content
                .contains(TRUNCATED_TOOL_MARKER)
        );
        assert_eq!(transformed.disclosure.version, TRANSFORM_VERSION);
        assert_eq!(
            transformed.disclosure.affected_segments,
            vec![
                "read-2".to_string(),
                "result".to_string(),
                "terminal".to_string(),
            ]
        );
        assert!(!transformed.disclosure.originals_available);
        assert_eq!(
            transformed.disclosure.originals_unavailable_reason,
            Some("originals-not-retained")
        );
        assert!(
            transformed.disclosure.after_token_estimate
                < transformed.disclosure.before_token_estimate
        );
    }

    #[test]
    fn read_collapse_requires_same_provenance_and_saves_space() {
        let make_read = |id: &str, source: &str, content: &str| ContextSegment {
            id: id.into(),
            kind: SegmentKind::ReadOutput,
            content: content.into(),
            provenance: Some(source.into()),
            signed_or_opaque: false,
        };
        let segments = vec![
            make_read(
                "first",
                "file-a@rev-1",
                "long unchanged content that saves bytes",
            ),
            make_read(
                "other-source",
                "file-b@rev-1",
                "long unchanged content that saves bytes",
            ),
            make_read("short-first", "file-c@rev-1", "line"),
            make_read("short-repeat", "file-c@rev-1", "line"),
            // Longer than REPEATED_READ_MARKER, so the collapse saves space.
            make_read(
                "same-source-first",
                "file-d@rev-1",
                "long unchanged content that saves bytes once the repeat marker replaces it",
            ),
            make_read(
                "same-source-repeat",
                "file-d@rev-1",
                "long unchanged content that saves bytes once the repeat marker replaces it",
            ),
        ];
        let transformed = transform_context(&segments, true, 1024);
        assert_eq!(transformed.segments[1].content, segments[1].content);
        assert_eq!(transformed.segments[3].content, "line");
        assert_eq!(transformed.segments[5].content, REPEATED_READ_MARKER);
    }

    #[test]
    fn only_terminal_output_normalizes_controls_and_incomplete_escapes_survive() {
        let segments = vec![
            ContextSegment {
                id: "prompt".into(),
                kind: SegmentKind::Text,
                content: "keep\rthis".into(),
                provenance: None,
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "file".into(),
                kind: SegmentKind::ReadOutput,
                content: "file\rdata".into(),
                provenance: Some("file-cr@rev-1".into()),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "tool-data".into(),
                kind: SegmentKind::ToolResult,
                content: "tool\rdata".into(),
                provenance: None,
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "terminal".into(),
                kind: SegmentKind::TerminalOutput,
                content: "visible\u{1b}]unfinished visible tail".into(),
                provenance: None,
                signed_or_opaque: false,
            },
        ];
        let transformed = transform_context(&segments, true, 1024);
        assert_eq!(transformed.segments[0].content, "keep\rthis");
        assert_eq!(transformed.segments[1].content, "file\rdata");
        assert_eq!(transformed.segments[2].content, "tool\rdata");
        assert_eq!(
            transformed.segments[3].content,
            "visible\u{1b}]unfinished visible tail"
        );
    }

    #[test]
    fn signed_or_opaque_context_is_left_wholly_unchanged() {
        let segments = vec![
            ContextSegment {
                id: "output".into(),
                kind: SegmentKind::Text,
                content: "\u{1b}[31mkeep\u{1b}[0m".into(),
                provenance: None,
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "signature".into(),
                kind: SegmentKind::Opaque,
                content: "opaque-signature".into(),
                provenance: None,
                signed_or_opaque: true,
            },
        ];
        let transformed = transform_context(&segments, true, 1);
        assert_eq!(transformed.segments, segments);
        assert!(transformed.disclosure.affected_segments.is_empty());
    }

    #[test]
    fn transform_stays_disabled_without_explicit_policy_opt_in() {
        let segments = vec![ContextSegment {
            id: "output".into(),
            kind: SegmentKind::Text,
            content: "\u{1b}[31mkeep\u{1b}[0m".into(),
            provenance: None,
            signed_or_opaque: false,
        }];
        let transformed = transform_context(&segments, false, 1);
        assert_eq!(transformed.segments, segments);
        assert!(transformed.disclosure.affected_segments.is_empty());
    }
}
