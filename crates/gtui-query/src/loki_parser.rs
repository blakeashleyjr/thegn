use std::collections::{HashMap, HashSet};

use gtui_core::datasource::QueryError;
use gtui_core::frame::{Field, FieldType, Frame};
use serde::Deserialize;

const MAX_DIAGNOSTIC_CHARS: usize = 500;

#[derive(Deserialize, Debug)]
pub struct LokiResponse {
    pub status: String,
    pub data: Option<LokiData>,
    pub error: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct LokiData {
    #[serde(rename = "resultType")]
    pub result_type: String,
    pub result: serde_json::Value,
}

#[derive(Deserialize, Debug)]
pub struct LokiResult {
    pub stream: std::collections::HashMap<String, String>,
    pub values: Vec<LokiValueTuple>,
}

/// One `[timestamp, line]` entry. Loki 3 may append a third element
/// (structured metadata) when `categorize-labels` response encoding is enabled;
/// extra elements are ignored rather than failing the whole response.
#[derive(Debug)]
pub struct LokiValueTuple(String, String);

impl<'de> Deserialize<'de> for LokiValueTuple {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, SeqAccess, Visitor};
        struct TupleVisitor;
        impl<'de> Visitor<'de> for TupleVisitor {
            type Value = LokiValueTuple;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a [timestamp, line, ...] array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let ts = seq
                    .next_element::<String>()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                let line = seq
                    .next_element::<String>()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LokiValueTuple(ts, line))
            }
        }
        deserializer.deserialize_seq(TupleVisitor)
    }
}

/// Parse Loki stream responses. Rows with timestamps that are not valid
/// nanosecond integers are skipped; valid rows retain their original order.
pub fn parse_loki_response(json: &str) -> Result<Vec<Frame>, QueryError> {
    let resp: LokiResponse = serde_json::from_str(json)
        .map_err(|error| QueryError::Syntax(sanitize_diagnostic(&error.to_string())))?;

    if resp.status != "success" {
        let message = resp
            .error
            .as_deref()
            .map(sanitize_diagnostic)
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| "Unknown Loki error".to_string());
        return Err(QueryError::Other(message));
    }

    let data = resp
        .data
        .ok_or_else(|| QueryError::Syntax("Missing data field".to_string()))?;
    if data.result_type != "streams" {
        return Err(QueryError::Syntax(format!(
            "unsupported Loki resultType '{}' (expected 'streams')",
            sanitize_diagnostic(&data.result_type)
        )));
    }
    let serde_json::Value::Array(items) = data.result else {
        return Err(QueryError::Syntax(
            "Loki streams result must be an array".to_string(),
        ));
    };
    let results = items
        .into_iter()
        .map(|item| {
            serde_json::from_value::<LokiResult>(item)
                .map_err(|error| QueryError::Syntax(sanitize_diagnostic(&error.to_string())))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut frames = Vec::new();
    let names = series_names(&results);
    for (result, series_name) in results.into_iter().zip(names) {
        let mut times = Vec::new();
        let mut values = Vec::new();

        for v in result.values {
            // Loki timestamps are nanoseconds as strings
            if let Ok(ts_nano) = v.0.parse::<u64>() {
                // We'll store it as f64 seconds for the MVP Time Field representation
                let ts_sec = (ts_nano as f64) / 1_000_000_000.0;
                times.push(ts_sec);
                values.push(v.1);
            }
        }

        let time_field = Field::new("time", FieldType::Time, times);

        // The log lines themselves, as a real string series.
        let val_field = Field::new_str(&series_name, values);

        frames.push(Frame::new(vec![time_field, val_field]));
    }

    Ok(frames)
}

fn series_names(results: &[LokiResult]) -> Vec<String> {
    let bases: Vec<_> = results
        .iter()
        .map(|result| {
            result
                .stream
                .get("filename")
                .map(String::as_str)
                .unwrap_or_default()
        })
        .collect();
    let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, base) in bases.iter().enumerate() {
        groups.entry(*base).or_default().push(index);
    }
    let mut distinguishing_by_base: HashMap<&str, Vec<&str>> = HashMap::new();
    for (base, indices) in &groups {
        let mut stats: HashMap<&str, (&str, usize, bool)> = HashMap::new();
        for index in indices {
            for (key, value) in &results[*index].stream {
                if !base.is_empty() && key == "filename" {
                    continue;
                }
                let stat = stats
                    .entry(key.as_str())
                    .or_insert((value.as_str(), 0, false));
                stat.1 += 1;
                if stat.0 != value.as_str() {
                    stat.2 = true;
                }
            }
        }
        let distinguishing = stats
            .into_iter()
            .filter_map(|(key, (_, present, differs))| {
                (differs || present != indices.len()).then_some(key)
            })
            .collect();
        distinguishing_by_base.insert(*base, distinguishing);
    }

    let mut names = Vec::with_capacity(results.len());
    for (index, result) in results.iter().enumerate() {
        let base = bases[index];
        let display_base = escape_control_chars(base);
        let group = &groups[base];
        let distinguishing = &distinguishing_by_base[base];
        let name = if !base.is_empty() && group.len() == 1 {
            display_base.clone()
        } else if result.stream.is_empty() {
            format!("stream_{index}")
        } else {
            let mut keys: Vec<_> = if distinguishing.is_empty() {
                if base.is_empty() {
                    result.stream.keys().map(String::as_str).collect()
                } else {
                    Vec::new()
                }
            } else {
                distinguishing.clone()
            };
            keys.retain(|key| result.stream.contains_key(*key));
            keys.sort_unstable();
            if !base.is_empty() && keys.is_empty() {
                names.push(display_base.clone());
                continue;
            }
            let label_set = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}=\"{}\"",
                        escape_control_chars(key),
                        escape_label_value(result.stream.get(*key).unwrap())
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            if base.is_empty() {
                format!("{{{label_set}}}")
            } else {
                format!("{display_base}{{{label_set}}}")
            }
        };
        names.push(name);
    }
    let mut used: HashSet<String> = HashSet::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    names
        .into_iter()
        .map(|name| {
            if used.insert(name.clone()) {
                return name;
            }
            let count = seen.entry(name.clone()).or_insert(1);
            loop {
                *count += 1;
                let candidate = format!("{name} #{}", *count);
                if used.insert(candidate.clone()) {
                    return candidate;
                }
            }
        })
        .collect()
}

fn sanitize_diagnostic(input: &str) -> String {
    let mut output = String::with_capacity(MAX_DIAGNOSTIC_CHARS);
    let mut output_chars = 0;
    for character in input.trim().chars() {
        let escaped = match character {
            '\n' => "\\n".to_owned(),
            '\r' => "\\r".to_owned(),
            '\t' => "\\t".to_owned(),
            ch if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') => {
                format!("\\u{{{:x}}}", ch as u32)
            }
            ch => ch.to_string(),
        };
        let escaped_chars = escaped.chars().count();
        if output_chars + escaped_chars > MAX_DIAGNOSTIC_CHARS {
            break;
        }
        output.push_str(&escaped);
        output_chars += escaped_chars;
    }
    output
}

fn push_escaped_control(character: char, escaped: &mut String) -> bool {
    match character {
        '\n' => escaped.push_str("\\n"),
        '\r' => escaped.push_str("\\r"),
        '\t' => escaped.push_str("\\t"),
        ch if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') => {
            escaped.push_str(&format!("\\u{{{:x}}}", ch as u32));
        }
        _ => return false,
    }
    true
}

fn escape_control_chars(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if !push_escaped_control(character, &mut escaped) {
            escaped.push(character);
        }
    }
    escaped
}

fn escape_label_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => {
                if !push_escaped_control(other, &mut escaped) {
                    escaped.push(other);
                }
            }
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_loki_response() {
        let json = r#"{
            "status": "success",
            "data": {
                "resultType": "streams",
                "result": [
                    {
                        "stream": {
                            "filename": "/var/log/syslog",
                            "job": "syslog"
                        },
                        "values": [
                            ["1569266497240578000", "foo"],
                            ["1569266492548155000", "bar"]
                        ]
                    }
                ]
            }
        }"#;

        let frames = parse_loki_response(json).unwrap();
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.fields.len(), 2);

        // Check fields
        assert_eq!(frame.fields[0].name, "time");
        assert_eq!(frame.fields[1].name, "/var/log/syslog");
    }

    #[test]
    fn same_filename_streams_use_distinguishing_labels() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"filename":"/var/log/app","job":"a","host":"same"},"values":[["1000000000","a"]]},{"stream":{"filename":"/var/log/app","job":"b","host":"same"},"values":[["2000000000","b"]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        assert_eq!(frames[0].fields[1].name, "/var/log/app{job=\"a\"}");
        assert_eq!(frames[1].fields[1].name, "/var/log/app{job=\"b\"}");
    }

    #[test]
    fn metric_result_type_is_a_typed_syntax_error() {
        let json = r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{"__name__":"up"},"value":[1,"1"]}]}}"#;
        assert!(matches!(
            parse_loki_response(json),
            Err(QueryError::Syntax(message))
                if message == "unsupported Loki resultType 'matrix' (expected 'streams')"
        ));
    }

    #[test]
    fn unsupported_result_type_diagnostic_is_escaped_and_bounded() {
        let result_type = format!("\u{1b}[31m{}", "a".repeat(1_000));
        let json = serde_json::json!({
            "status": "success",
            "data": {"resultType": result_type, "result": []},
        })
        .to_string();
        let error = parse_loki_response(&json).unwrap_err();
        let QueryError::Syntax(message) = error else {
            panic!("expected QueryError::Syntax");
        };
        assert!(message.contains(r"\u{1b}[31m"));
        assert!(message.chars().all(|character| !character.is_control()));
        let remote_chars = message.matches('a').count();
        assert!(remote_chars <= MAX_DIAGNOSTIC_CHARS);
        assert!(remote_chars < 1_000);
    }

    #[test]
    fn serde_type_error_diagnostic_is_escaped_and_bounded() {
        let backend = format!("\u{1b}[31m{}", "b".repeat(1_000));
        let json = serde_json::json!({
            "status": "success",
            "data": backend,
        })
        .to_string();
        let error = parse_loki_response(&json).unwrap_err();
        let QueryError::Syntax(message) = error else {
            panic!("expected QueryError::Syntax");
        };
        assert!(message.chars().all(|character| !character.is_control()));
        let backend_chars = message.matches('b').count();
        assert!(backend_chars <= MAX_DIAGNOSTIC_CHARS);
        assert!(backend_chars < 1_000);
    }

    #[test]
    fn values_with_structured_metadata_third_element_still_parse() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"filename":"/logs/app"},"values":[["2000000000","kept",{"structuredMetadata":{"k":"v"}}]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        assert_eq!(frames[0].fields[1].strings()[0], "kept");
    }

    #[test]
    fn invalid_timestamp_rows_are_skipped() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"filename":"/logs/app"},"values":[["invalid","dropped"],["2000000000","kept"]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        assert_eq!(frames[0].fields[0].floats(), &[2.0]);
        assert_eq!(frames[0].fields[1].strings()[0], "kept");
    }

    #[test]
    fn unique_filename_escapes_terminal_controls() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"filename":"/logs/\u001b[31mapp","job":"web"},"values":[["1000000000","line"]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        let name = &frames[0].fields[1].name;
        assert!(name.chars().all(|character| !character.is_control()));
        assert_eq!(name, r#"/logs/\u{1b}[31mapp"#);
    }

    #[test]
    fn stream_label_values_escape_terminal_controls() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"filename":"/logs/app","job":"\u001b]0;pwn\u0007"},"values":[["1000000000","line"]]},{"stream":{"filename":"/logs/app","job":"web"},"values":[["2000000000","line"]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        let names: Vec<_> = frames
            .iter()
            .map(|frame| frame.fields[1].name.as_str())
            .collect();
        assert!(
            names
                .iter()
                .all(|name| name.chars().all(|character| !character.is_control()))
        );
        assert_eq!(
            names,
            vec![
                r#"/logs/app{job="\u{1b}]0;pwn\u{7}"}"#,
                r#"/logs/app{job="web"}"#,
            ]
        );
    }

    #[test]
    fn stream_label_keys_escape_terminal_controls() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"\u001b[31m":"x"},"values":[["1000000000","line"]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        assert_eq!(frames[0].fields[1].name, r#"{\u{1b}[31m="x"}"#);
    }

    #[test]
    fn escaped_stream_names_never_collide_with_suffixes() {
        let json = r#"{"status":"success","data":{"resultType":"streams","result":[{"stream":{"filename":"x\u001b"},"values":[["1000000000","a"]]},{"stream":{"filename":"x\\u{1b}"},"values":[["2000000000","b"]]},{"stream":{"filename":"x\\u{1b} #2"},"values":[["3000000000","c"]]}]}}"#;
        let frames = parse_loki_response(json).unwrap();
        let names: Vec<_> = frames
            .iter()
            .map(|frame| frame.fields[1].name.clone())
            .collect();
        assert!(
            names
                .iter()
                .all(|name| name.chars().all(|character| !character.is_control()))
        );
        assert_eq!(
            names,
            vec![
                r"x\u{1b}".to_string(),
                r"x\u{1b} #2".to_string(),
                r"x\u{1b} #2 #2".to_string(),
            ]
        );
    }

    #[test]
    fn error_diagnostics_escape_controls_and_are_bounded() {
        let json = r#"{"status":"error","error":"\u001b[31mboom\u001b[0m"}"#;
        let error = parse_loki_response(json).unwrap_err();
        let QueryError::Other(message) = error else {
            panic!("expected QueryError::Other");
        };
        assert_eq!(message, r#"\u{1b}[31mboom\u{1b}[0m"#);
        assert!(message.chars().all(|character| !character.is_control()));

        let long = format!(r#"{{"status":"error","error":"{}"}}"#, "a".repeat(600));
        let error = parse_loki_response(&long).unwrap_err();
        let QueryError::Other(message) = error else {
            panic!("expected QueryError::Other");
        };
        assert_eq!(message.chars().count(), MAX_DIAGNOSTIC_CHARS);
    }
}
