//! Minimal Prometheus text-format parser for the sidebar metrics scraper.
//!
//! The parser intentionally extracts only sample rows into a compact struct. It
//! ignores comments, malformed lines, and optional timestamps; high-cardinality
//! reduction happens via [`filter_samples`] before data reaches the UI.

use std::collections::BTreeMap;

/// One metric sample.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSample {
    pub name: String,
    pub value: f64,
    pub labels: BTreeMap<String, String>,
}

/// Parse Prometheus text format into samples.
pub fn parse_metrics(input: &str) -> Vec<MetricSample> {
    input
        .lines()
        .filter_map(|line| parse_sample_line(line.trim()))
        .collect()
}

fn parse_sample_line(line: &str) -> Option<MetricSample> {
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let (name_and_labels, rest) = split_sample(line)?;
    let value_str = rest.split_whitespace().next()?;
    let value = value_str.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }

    let (name, labels) = parse_name_and_labels(name_and_labels)?;
    Some(MetricSample {
        name,
        value,
        labels,
    })
}

/// Split a sample line into `name{labels}` and the rest. Quoted label values
/// may contain whitespace and braces, so a label set ends at the first `}`
/// outside quotes rather than at the first whitespace.
fn split_sample(s: &str) -> Option<(&str, &str)> {
    let ws = s.find(char::is_whitespace);
    let open = s.find('{');
    let idx = match open {
        Some(open) if ws.is_none_or(|ws| open <= ws || s[ws..open].trim().is_empty()) => {
            let close = open + 1 + label_set_end(&s[open + 1..])?;
            close + 1
        }
        _ => ws?,
    };
    let left = s[..idx].trim_end();
    let right = s[idx..].trim_start();
    (!left.is_empty() && !right.is_empty()).then_some((left, right))
}

/// Byte offset of the `}` closing a label set, skipping quoted values. Input
/// starts after the opening `{`.
fn label_set_end(s: &str) -> Option<usize> {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '}' {
            return Some(idx);
        }
    }
    None
}

fn parse_name_and_labels(s: &str) -> Option<(String, BTreeMap<String, String>)> {
    let Some(open) = s.find('{') else {
        return valid_metric_name(s).then(|| (s.to_string(), BTreeMap::new()));
    };
    let name = s[..open].trim_end();
    if !valid_metric_name(name) || !s.ends_with('}') {
        return None;
    }
    let labels = parse_labels(&s[open + 1..s.len() - 1])?;
    Some((name.to_string(), labels))
}

fn valid_metric_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first == ':' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c == ':' || c.is_ascii_alphanumeric())
}

fn parse_labels(s: &str) -> Option<BTreeMap<String, String>> {
    let mut labels = BTreeMap::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let eq = rest.find('=')?;
        let key = rest[..eq].trim();
        if !valid_label_name(key) {
            return None;
        }
        rest = rest[eq + 1..].trim_start();
        if !rest.starts_with('"') {
            return None;
        }
        let (value, consumed) = parse_quoted(&rest[1..])?;
        if labels.insert(key.to_string(), value).is_some() {
            return None;
        }
        rest = rest[1 + consumed..].trim_start();
        if rest.is_empty() {
            break;
        }
        if !rest.starts_with(',') {
            return None;
        }
        rest = rest[1..].trim_start();
    }
    Some(labels)
}

fn valid_label_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Parse a quoted Prometheus label value. Input starts after the opening quote;
/// returned byte count includes the closing quote.
fn parse_quoted(s: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            out.push(match ch {
                'n' => '\n',
                '\\' => '\\',
                '"' => '"',
                other => other,
            });
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some((out, idx + ch.len_utf8())),
            other => out.push(other),
        }
    }
    None
}

/// Filter samples by allowlisted metric names and optional label matchers.
///
/// Allowlist entries are exact metric names. An empty allowlist admits all
/// samples, but label filters still apply. Takes the parsed samples by value
/// and keeps the admitted ones in place, so a scrape never deep-copies each
/// kept sample's name and label map.
pub fn filter_samples(
    mut samples: Vec<MetricSample>,
    allowlist: &[String],
    labels: &BTreeMap<String, String>,
) -> Vec<MetricSample> {
    samples.retain(|s| {
        if !allowlist.is_empty() && !allowlist.iter().any(|name| name == &s.name) {
            return false;
        }
        labels
            .iter()
            .all(|(key, expected)| s.labels.get(key) == Some(expected))
    });
    // `retain` keeps the input vector's allocation. A scrape can parse tens of
    // thousands of rows and retain a handful; release the excess so the last-good
    // samples kept in daemon memory do not pin that capacity until the next scrape.
    if samples.len().saturating_mul(2) < samples.capacity() {
        samples.shrink_to_fit();
    }
    samples
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{filter_samples, parse_metrics};

    #[test]
    fn parses_prometheus_samples_with_labels_and_ignores_comments() {
        let input = r#"
# HELP http_requests_total Total requests
# TYPE http_requests_total counter
http_requests_total{method="GET",code="200"} 12345
process_resident_memory_bytes 82440192
invalid_without_value
bad_metric nope
"#;
        let samples = parse_metrics(input);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].name, "http_requests_total");
        assert_eq!(samples[0].value, 12345.0);
        assert_eq!(
            samples[0].labels.get("method").map(String::as_str),
            Some("GET")
        );
        assert_eq!(
            samples[0].labels.get("code").map(String::as_str),
            Some("200")
        );
        assert_eq!(samples[1].name, "process_resident_memory_bytes");
        assert_eq!(samples[1].value, 82440192.0);
    }

    #[test]
    fn filter_samples_matches_allowlist_and_required_labels() {
        let samples = parse_metrics(
            r#"
http_requests_total{method="GET",code="200"} 10
http_requests_total{method="POST",code="200"} 3
go_goroutines 42
"#,
        );
        let mut labels = BTreeMap::new();
        labels.insert("method".to_string(), "GET".to_string());
        let allowlist = vec!["http_requests_total".to_string()];
        let filtered = filter_samples(samples, &allowlist, &labels);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, 10.0);
    }

    #[test]
    fn filter_samples_keeps_admitted_samples_without_copying_them() {
        // Regression: the filter used to `.cloned()` every admitted sample, so a
        // scrape with an empty allowlist deep-copied every name and label map
        // it had just parsed. Admitted samples must keep their own allocations.
        let samples = parse_metrics("a{env=\"prod\"} 1\nb{env=\"dev\"} 2\nc{env=\"prod\"} 3\n");
        let name_ptrs: Vec<*const u8> = samples.iter().map(|s| s.name.as_ptr()).collect();
        let label_ptrs: Vec<*const u8> = samples.iter().map(|s| s.labels["env"].as_ptr()).collect();
        let mut labels = BTreeMap::new();
        labels.insert("env".to_string(), "prod".to_string());
        let filtered = filter_samples(samples, &[], &labels);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name.as_ptr(), name_ptrs[0]);
        assert_eq!(filtered[1].name.as_ptr(), name_ptrs[2]);
        assert_eq!(filtered[0].labels["env"].as_ptr(), label_ptrs[0]);
        assert_eq!(filtered[1].labels["env"].as_ptr(), label_ptrs[2]);
    }

    #[test]
    fn filter_samples_releases_capacity_of_rejected_rows() {
        // Regression: `retain` left the input vector's capacity allocated, so a
        // scrape that admitted one row out of tens of thousands pinned capacity
        // for every parsed row in the daemon's last-good samples.
        let input = (0..10_000)
            .map(|index| format!("unwanted_{index} 1\n"))
            .collect::<String>()
            + "wanted 2\n";

        let allowlist = vec!["wanted".to_string()];
        let filtered = filter_samples(parse_metrics(&input), &allowlist, &BTreeMap::new());
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, 2.0);
        assert!(
            filtered.capacity() <= 16,
            "capacity {} retained for one admitted sample",
            filtered.capacity()
        );

        // Zero admitted rows must not keep the parsed vector either.
        let allowlist = vec!["missing".to_string()];
        let filtered = filter_samples(parse_metrics(&input), &allowlist, &BTreeMap::new());
        assert!(filtered.is_empty());
        assert!(
            filtered.capacity() <= 16,
            "capacity {} retained for zero admitted samples",
            filtered.capacity()
        );
    }

    #[test]
    fn parses_escaped_label_values() {
        let samples = parse_metrics("metric{path=\"/a,\\\"quoted\\\"\",kind=\"x\"} 1\n");
        assert_eq!(samples.len(), 1);
        assert_eq!(
            samples[0].labels.get("path").map(String::as_str),
            Some("/a,\"quoted\"")
        );
        assert_eq!(samples[0].labels.get("kind").map(String::as_str), Some("x"));
    }

    #[test]
    fn rejects_invalid_metric_names_and_non_finite_values() {
        assert!(parse_metrics("9bad 1\n").is_empty());
        assert!(parse_metrics("good NaN\n").is_empty());
        assert!(parse_metrics("good{bad-label=\"x\"} 1\n").is_empty());
    }

    #[test]
    fn rejects_inf_and_unparseable_values() {
        // +Inf / -Inf parse as f64 but are non-finite → rejected.
        assert!(parse_metrics("good inf\n").is_empty());
        assert!(parse_metrics("good -inf\n").is_empty());
        // A value token that isn't a number at all.
        assert!(parse_metrics("good notanumber\n").is_empty());
    }

    #[test]
    fn rejects_malformed_label_blocks() {
        // Opening brace but no closing brace.
        assert!(parse_metrics("m{a=\"1\" 5\n").is_empty());
        // A label with no '=' separator.
        assert!(parse_metrics("m{nope} 5\n").is_empty());
        // A label value that is not quoted.
        assert!(parse_metrics("m{a=1} 5\n").is_empty());
        // An empty label name.
        assert!(parse_metrics("m{=\"x\"} 5\n").is_empty());
        // Missing comma between two labels.
        assert!(parse_metrics("m{a=\"1\" b=\"2\"} 5\n").is_empty());
        // Unterminated quoted value (parse_quoted returns None).
        assert!(parse_metrics("m{a=\"unterminated} 5\n").is_empty());
        // Duplicate label names are invalid in a Prometheus label set.
        assert!(parse_metrics("m{a=\"1\",a=\"2\"} 5\n").is_empty());
    }

    #[test]
    fn rejects_lines_missing_value_or_name() {
        // Only whitespace after the name → split_sample has no value field;
        // a name-only line likewise has no value token.
        assert!(parse_metrics("lonely\n").is_empty());
        // A line that is only a value with leading whitespace collapses to one
        // token after trim, so there is no value field.
        assert!(parse_metrics("   onlyname   \n").is_empty());
    }

    #[test]
    fn bare_metric_without_labels_parses() {
        let samples = parse_metrics("up 1\n");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].name, "up");
        assert!(samples[0].labels.is_empty());
        // A name starting with ':' or '_' is valid.
        assert_eq!(parse_metrics(":colon_ok 1\n").len(), 1);
        assert_eq!(parse_metrics("_under 1\n").len(), 1);
    }

    #[test]
    fn empty_allowlist_admits_all_but_label_filter_still_applies() {
        let samples = parse_metrics("a{env=\"prod\"} 1\nb{env=\"dev\"} 2\nc 3\n");
        let mut labels = BTreeMap::new();
        labels.insert("env".to_string(), "prod".to_string());
        // Empty allowlist → all names admitted, but env=prod required.
        let filtered = filter_samples(samples.clone(), &[], &labels);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "a");

        // Empty allowlist + empty label filter → everything passes.
        let all = filter_samples(samples, &[], &BTreeMap::new());
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn label_values_and_label_sets_may_contain_whitespace() {
        // Prometheus label values are arbitrary UTF-8, so a space inside a quoted
        // value (or after a comma) must not split the sample at that point.
        let samples = parse_metrics(
            "http_requests_total{path=\"/a b\", user_agent=\"curl 8.0\"} 7 1700000000\n",
        );
        assert_eq!(samples.len(), 1, "{samples:?}");
        assert_eq!(samples[0].name, "http_requests_total");
        assert_eq!(samples[0].value, 7.0);
        assert_eq!(
            samples[0].labels.get("path").map(String::as_str),
            Some("/a b")
        );
        assert_eq!(
            samples[0].labels.get("user_agent").map(String::as_str),
            Some("curl 8.0")
        );
        // A brace inside a quoted value does not end the label set early.
        let samples = parse_metrics("m{a=\"x} y\"} 2\n");
        assert_eq!(samples.len(), 1, "{samples:?}");
        assert_eq!(samples[0].labels.get("a").map(String::as_str), Some("x} y"));
        // Still rejected: an unterminated label set.
        assert!(parse_metrics("m{a=\"x y\" 2\n").is_empty());
    }

    #[test]
    fn label_sets_allow_whitespace_before_open_and_no_space_after_close() {
        for line in ["m {a=\"x y\"} 2", "m\t{a=\"x y\"} 2", "m{a=\"x y\"}2"] {
            let samples = parse_metrics(line);
            assert_eq!(samples.len(), 1, "{line}");
            assert_eq!(samples[0].name, "m");
            assert_eq!(samples[0].value, 2.0);
            assert_eq!(samples[0].labels.get("a").map(String::as_str), Some("x y"));
        }
    }

    #[test]
    fn parses_escaped_newline_and_passthrough_escapes() {
        // \n maps to newline; an unknown escape (e.g. \t) passes the char through.
        let samples = parse_metrics("m{a=\"x\\ny\",b=\"c\\td\"} 1\n");
        assert_eq!(samples[0].labels.get("a").map(String::as_str), Some("x\ny"));
        assert_eq!(samples[0].labels.get("b").map(String::as_str), Some("ctd"));
    }
}
