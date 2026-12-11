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
    /// Immutable model revision, not a moving alias.
    pub model_revision: String,
    /// Full client request, including ordered messages and opaque fields.
    pub request: serde_json::Value,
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
    /// The requested model resolves to an immutable revision.
    pub pinned_model: bool,
    /// Sampling and provider behavior are known to be deterministic.
    pub deterministic: bool,
    /// The request continues an upstream or gateway conversation.
    pub stateful_continuation: bool,
    /// Any tool may observe or mutate state outside this request.
    pub has_stateful_or_external_tools: bool,
}

impl ReuseEligibility {
    /// Returns true only when every required exact-reuse condition is present.
    pub fn allows_exact_reuse(self) -> bool {
        self.enabled
            && self.pinned_model
            && self.deterministic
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
pub const TRANSFORM_VERSION: &str = "context-v1";
const REPEATED_READ_MARKER: &str = "\n[unchanged read repeated; omitted by context-v1]";
const TRUNCATED_TOOL_MARKER: &str = "\n[tool result shortened by context-v1]";

/// Removes terminal ANSI control sequences, keeping the visible text.
fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] == 0x1b && cursor + 1 < bytes.len() {
            match bytes[cursor + 1] {
                b'[' => {
                    cursor += 2;
                    while cursor < bytes.len() {
                        let byte = bytes[cursor];
                        cursor += 1;
                        if (0x40..=0x7e).contains(&byte) {
                            break;
                        }
                    }
                    continue;
                }
                b']' => {
                    cursor += 2;
                    while cursor < bytes.len() {
                        if bytes[cursor] == 0x07 {
                            cursor += 1;
                            break;
                        }
                        if bytes[cursor] == 0x1b
                            && cursor + 1 < bytes.len()
                            && bytes[cursor + 1] == b'\\'
                        {
                            cursor += 2;
                            break;
                        }
                        cursor += 1;
                    }
                    continue;
                }
                _ => cursor += 1,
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
/// Repeated-read collapse only replaces an identical adjacent read segment.
/// Tool-call and tool-result segments are never removed. An input containing a
/// signed or opaque segment is returned unchanged so transformations cannot
/// invalidate a native signature.
pub fn transform_context(
    segments: &[ContextSegment],
    enabled: bool,
    max_tool_result_bytes: usize,
) -> TransformResult {
    let before_token_estimate = token_estimate(segments);
    let has_signed_or_opaque = segments.iter().any(|segment| {
        segment.signed_or_opaque || segment.kind == SegmentKind::Opaque
    });
    let mut output = segments.to_vec();
    let mut affected_segments = Vec::new();

    if enabled && !has_signed_or_opaque {
        for segment in &mut output {
            if matches!(
                segment.kind,
                SegmentKind::Text | SegmentKind::ReadOutput | SegmentKind::ToolResult
            ) {
                let stripped = strip_progress_overwrites(&strip_ansi(&segment.content));
                if stripped != segment.content {
                    segment.content = stripped;
                    affected_segments.push(segment.id.clone());
                }
            }
        }

        let mut previous_read: Option<String> = None;
        for segment in &mut output {
            if segment.kind == SegmentKind::ReadOutput {
                if previous_read.as_deref() == Some(segment.content.as_str()) {
                    segment.content = REPEATED_READ_MARKER.to_string();
                    affected_segments.push(segment.id.clone());
                } else {
                    previous_read = Some(segment.content.clone());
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
        },
    }
}

fn token_estimate(segments: &[ContextSegment]) -> usize {
    segments
        .iter()
        .fold(0usize, |total, segment| {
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
            model_revision: "model@rev-1".to_string(),
            request: request.clone(),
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
        let changed_transform = CacheIdentity {
            transform_version: "context-v2".to_string(),
            ..first.clone()
        };
        for changed in [
            changed_settings,
            changed_tools,
            changed_policy,
            changed_worktree,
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
            pinned_model: true,
            deterministic: true,
            ..Default::default()
        };
        assert!(eligible.allows_exact_reuse());
        assert!(!(ReuseEligibility {
            enabled: false,
            ..eligible
        })
        .allows_exact_reuse());
        assert!(!(ReuseEligibility {
            stateful_continuation: true,
            ..eligible
        })
        .allows_exact_reuse());
        assert!(!(ReuseEligibility {
            has_stateful_or_external_tools: true,
            ..eligible
        })
        .allows_exact_reuse());
        assert!(!(ReuseEligibility {
            pinned_model: false,
            ..eligible
        })
        .allows_exact_reuse());
    }

    #[test]
    fn transform_discloses_ansi_progress_repeated_reads_and_tool_result_bounds() {
        let segments = vec![
            ContextSegment {
                id: "read-1".into(),
                kind: SegmentKind::ReadOutput,
                content: "\u{1b}[31mline\u{1b}[0m\rprogress\rline".into(),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "read-2".into(),
                kind: SegmentKind::ReadOutput,
                content: "\u{1b}[31mline\u{1b}[0m".into(),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "call".into(),
                kind: SegmentKind::ToolCall,
                content: "read_file".into(),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "result".into(),
                kind: SegmentKind::ToolResult,
                content: "0123456789".repeat(10),
                signed_or_opaque: false,
            },
        ];
        let transformed = transform_context(&segments, true, 48);
        assert_eq!(transformed.segments[0].content, "line");
        assert_eq!(transformed.segments[1].content, REPEATED_READ_MARKER);
        assert_eq!(transformed.segments[2].content, "read_file");
        assert!(transformed.segments[3].content.contains(TRUNCATED_TOOL_MARKER));
        assert_eq!(transformed.disclosure.version, TRANSFORM_VERSION);
        assert_eq!(
            transformed.disclosure.affected_segments,
            vec![
                "read-1".to_string(),
                "read-2".to_string(),
                "result".to_string()
            ]
        );
        assert!(!transformed.disclosure.originals_available);
        assert!(
            transformed.disclosure.after_token_estimate
                < transformed.disclosure.before_token_estimate
        );
    }

    #[test]
    fn signed_or_opaque_context_is_left_wholly_unchanged() {
        let segments = vec![
            ContextSegment {
                id: "output".into(),
                kind: SegmentKind::Text,
                content: "\u{1b}[31mkeep\u{1b}[0m".into(),
                signed_or_opaque: false,
            },
            ContextSegment {
                id: "signature".into(),
                kind: SegmentKind::Opaque,
                content: "opaque-signature".into(),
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
            signed_or_opaque: false,
        }];
        let transformed = transform_context(&segments, false, 1);
        assert_eq!(transformed.segments, segments);
        assert!(transformed.disclosure.affected_segments.is_empty());
    }
}
