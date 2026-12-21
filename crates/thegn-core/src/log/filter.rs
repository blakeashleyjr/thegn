use crate::log::parser::{LogLevel, ParsedLog};

pub enum Filter {
    Text(String),
    Level(LogLevel),
    /// Exact match on one of the structured fields [`ParsedLog`] keeps:
    /// `wt` (or `worktree`) and `target`. A line without that field, or a key
    /// the parser does not keep, never matches.
    ExactField(String, String),
    And(Vec<Filter>),
}

impl Filter {
    pub fn matches(&self, log: &ParsedLog) -> bool {
        match self {
            Filter::Text(text) => log.message.contains(text) || log.original.contains(text),
            Filter::Level(level) => log.level == *level, // exact level for now, could be >=
            Filter::ExactField(key, val) => {
                let field = match key.as_str() {
                    "wt" | "worktree" => log.worktree.as_deref(),
                    "target" => log.target.as_deref(),
                    _ => None,
                };
                field == Some(val.as_str())
            }
            Filter::And(filters) => filters.iter().all(|f| f.matches(log)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::parser::parse_log;

    // THE-3390: `ExactField` used to return false unconditionally, so any
    // `And` holding it never matched.
    #[test]
    fn exact_field_matches_parsed_worktree_and_target() {
        let log = parse_log(r#"{"level":"warn","wt":"feat-a","target":"thegn::host","msg":"hi"}"#);
        let field = |k: &str, v: &str| Filter::ExactField(k.into(), v.into());
        assert!(field("wt", "feat-a").matches(&log));
        assert!(field("worktree", "feat-a").matches(&log));
        assert!(field("target", "thegn::host").matches(&log));
        assert!(!field("wt", "feat-b").matches(&log));
        assert!(!field("target", "thegn").matches(&log));
        assert!(!field("msg", "hi").matches(&log));
        assert!(
            Filter::And(vec![
                Filter::Level(LogLevel::Warn),
                field("wt", "feat-a"),
                Filter::Text("hi".into()),
            ])
            .matches(&log)
        );
        let global = parse_log(r#"{"level":"info","msg":"startup"}"#);
        assert!(!field("wt", "feat-a").matches(&global));
    }
}
