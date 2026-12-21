//! Pure extraction of useful diagnostics from a completed runner log.

#[cfg(test)]
use thegn_core::pipeline_report::display_clip;

/// Bounded summary of a nextest, clippy, or panic log.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct JobFailureReport {
    pub failing_tests: Vec<String>,
    pub diagnostics: Vec<String>,
}

/// Extract failure names and first diagnostic lines without executing a job.
#[cfg(test)]
pub fn parse_job_failures(log: &str) -> JobFailureReport {
    const MAX_ITEMS: usize = 12;
    let mut report = JobFailureReport {
        failing_tests: Vec::new(),
        diagnostics: Vec::new(),
    };
    for raw in log.lines() {
        let line = raw.trim();
        if let Some((_, tail)) = line.split_once("] ")
            && line.starts_with("FAIL [")
        {
            let tail = tail.trim_start();
            let test = match tail.split_once(' ') {
                Some((progress, name)) if progress.starts_with('(') && progress.ends_with(')') => {
                    name
                }
                _ => tail,
            };
            if !report.failing_tests.iter().any(|seen| seen == test)
                && report.failing_tests.len() < MAX_ITEMS
            {
                report.failing_tests.push(display_clip(test, 240));
            }
        }
        let diagnostic = line.starts_with("error") || line.contains("panicked at");
        if diagnostic
            && !report.diagnostics.iter().any(|seen| seen == line)
            && report.diagnostics.len() < MAX_ITEMS
        {
            report.diagnostics.push(display_clip(line, 240));
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::parse_job_failures;

    #[test]
    fn parses_nextest_failure_names_and_clippy_errors() {
        let nextest = "FAIL [ 0.02s] (2/3) crate::tests::rejects_bad_input\n";
        let report = parse_job_failures(nextest);
        assert_eq!(report.failing_tests, ["crate::tests::rejects_bad_input"]);

        let clippy = "error: unused variable: `value`\n  --> src/lib.rs:3:9\n";
        let report = parse_job_failures(clippy);
        assert_eq!(report.diagnostics, ["error: unused variable: `value`"]);
    }

    #[test]
    fn parses_first_panic_line_and_strips_controls() {
        let log =
            "thread 'worker' panicked at src/lib.rs:8:2:\u{1b}[31m\nstack backtrace:\n  frame 0\n";
        let report = parse_job_failures(log);
        assert_eq!(report.diagnostics.len(), 1);
        assert!(!report.diagnostics[0].contains('\u{1b}'));
        assert!(report.diagnostics[0].contains('\u{fffd}'));
    }

    #[test]
    fn caps_parser_output() {
        let log = (0..100)
            .map(|index| format!("FAIL [0.1s] ({index}) crate::case_{index}\nerror: issue {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let report = parse_job_failures(&log);
        assert_eq!(report.failing_tests.len(), 12);
        assert_eq!(report.diagnostics.len(), 12);
    }
}
