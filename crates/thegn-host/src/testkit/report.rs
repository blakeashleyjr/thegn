//! Report-file test ingestion: JUnit XML (Maven/Gradle/sbt) and TRX (.NET).
//!
//! These runners don't emit usable structured stdout, but they write machine
//! report files. The test-run worker globs `task.report_glob` under the
//! worktree after the command completes. Parsing is a tolerant attribute scan —
//! no XML dependency — robust to the small, well-known shapes these tools produce.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::panel::{self, TestNode, TestNodeKind, TestState};

/// Largest single report file read. A larger match is skipped rather than
/// loaded: the run that wrote it is untrusted repository code, and the host
/// must not buffer an unbounded file (task output is capped the same way).
const MAX_REPORT_BYTES: u64 = 64 * 1024 * 1024;
/// Total report bytes read for one run across every matching file.
const MAX_REPORT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Read reports matching `glob` that were modified at or after the run start.
pub fn parse_glob_since(worktree: &Path, glob: &str, started_at: SystemTime) -> Vec<TestNode> {
    parse_glob_since_within(
        worktree,
        glob,
        started_at,
        MAX_REPORT_BYTES,
        MAX_REPORT_TOTAL_BYTES,
    )
}

fn parse_glob_since_within(
    worktree: &Path,
    glob: &str,
    started_at: SystemTime,
    per_file_limit: u64,
    total_limit: u64,
) -> Vec<TestNode> {
    // File mtimes come from a coarse kernel clock and can read slightly earlier
    // than a fine-grained `now()` taken before the write; allow for that.
    let since = started_at
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or(started_at);
    let mut nodes = Vec::new();
    let Ok(root) = worktree.canonicalize() else {
        return Vec::new();
    };
    let mut remaining = total_limit;
    for path in glob_files(&root, glob) {
        if remaining == 0 {
            break;
        }
        let limit = per_file_limit.min(remaining);
        let Ok(metadata) = std::fs::metadata(root.join(&path)) else {
            continue;
        };
        if !metadata.modified().is_ok_and(|modified| modified >= since) || metadata.len() > limit {
            continue;
        }
        let Ok(text) = read_report(&root, &path, limit) else {
            continue;
        };
        remaining = remaining.saturating_sub(text.len() as u64);
        nodes.extend(parse_report(&text));
    }
    panel::tree_from_flat_tests(nodes)
}

/// Read one report of at most `limit` bytes; a longer file is an error, never
/// a truncated parse.
fn read_report(root: &Path, relative: &Path, limit: u64) -> std::io::Result<String> {
    let file = crate::platform::open_beneath::open_regular_beneath(root, relative)?;
    let mut text = String::new();
    file.take(limit.saturating_add(1))
        .read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "report file exceeds the size limit",
        ));
    }
    Ok(text)
}

/// Detect format by content and parse. Public for fixture tests.
pub fn parse_report(text: &str) -> Vec<TestNode> {
    if text.contains("<UnitTestResult") {
        parse_trx(text)
    } else if text.contains("<test-case") {
        // NUnit (Pester / .NET NUnit). Hyphenated tag, unlike JUnit's `<testcase`.
        parse_nunit(text)
    } else {
        parse_junit(text)
    }
}

/// JUnit XML: `<testcase name="…" classname="…">` with optional `<failure>`,
/// `<error>`, or `<skipped/>` children; self-closing == pass.
fn parse_junit(text: &str) -> Vec<TestNode> {
    let mut nodes = Vec::new();
    for chunk in text.split("<testcase").skip(1) {
        let Some(gt) = chunk.find('>') else { continue };
        let attrs = &chunk[..gt];
        // Body up to the close tag (empty for self-closing `/>`).
        let body = chunk
            .split_once("</testcase>")
            .map(|(b, _)| b)
            .unwrap_or("");
        let name = attr(attrs, "name").unwrap_or_else(|| "<test>".into());
        let class = attr(attrs, "classname").unwrap_or_default();
        let id = if class.is_empty() {
            name.clone()
        } else {
            format!("{class}::{name}")
        };
        let (state, msg) = if body.contains("<failure") || body.contains("<error") {
            (TestState::Fail, panel::first_failure_message(body))
        } else if body.contains("<skipped") {
            (TestState::Skip, None)
        } else {
            (TestState::Pass, None)
        };
        let location = if state == TestState::Fail {
            panel::extract_locations(body).into_iter().next()
        } else {
            None
        };
        nodes.push(node(&id, state, location, msg));
    }
    nodes
}

/// TRX (.NET): `<UnitTestResult testName="…" outcome="Passed|Failed|…"/>` with
/// failure detail in a nested `<Message>`/`<StackTrace>`.
fn parse_trx(text: &str) -> Vec<TestNode> {
    let mut nodes = Vec::new();
    for chunk in text.split("<UnitTestResult").skip(1) {
        let Some(gt) = chunk.find('>') else { continue };
        let attrs = &chunk[..gt];
        let body = chunk
            .split_once("</UnitTestResult>")
            .map(|(b, _)| b)
            .unwrap_or("");
        let name = attr(attrs, "testName").unwrap_or_else(|| "<test>".into());
        let outcome = attr(attrs, "outcome").unwrap_or_default();
        let (state, msg) = match outcome.as_str() {
            "Passed" => (TestState::Pass, None),
            "NotExecuted" | "Inconclusive" => (TestState::Skip, None),
            _ => (TestState::Fail, panel::first_failure_message(body)),
        };
        let location = if state == TestState::Fail {
            panel::extract_locations(body).into_iter().next()
        } else {
            None
        };
        nodes.push(node(&name, state, location, msg));
    }
    nodes
}

/// NUnit XML (`<test-case>` — Pester `-CI`/NUnitXml and .NET NUnit). NUnit3 uses
/// `result="Passed|Failed|Skipped"`; NUnit2/Pester-v4 uses `success="True"` +
/// `executed="True"`.
fn parse_nunit(text: &str) -> Vec<TestNode> {
    let mut nodes = Vec::new();
    for chunk in text.split("<test-case").skip(1) {
        let Some(gt) = chunk.find('>') else { continue };
        let attrs = &chunk[..gt];
        let body = chunk
            .split_once("</test-case>")
            .map(|(b, _)| b)
            .unwrap_or("");
        let name = attr(attrs, "fullname")
            .or_else(|| attr(attrs, "name"))
            .unwrap_or_else(|| "<test>".into());
        let state = if let Some(result) = attr(attrs, "result") {
            match result.as_str() {
                "Passed" | "Success" => TestState::Pass,
                "Skipped" | "Ignored" | "Inconclusive" | "NotRunnable" => TestState::Skip,
                _ => TestState::Fail,
            }
        } else {
            // NUnit2 / older Pester: success + executed attributes.
            let executed = attr(attrs, "executed").as_deref() != Some("False");
            let success = attr(attrs, "success").as_deref() == Some("True");
            if !executed {
                TestState::Skip
            } else if success {
                TestState::Pass
            } else {
                TestState::Fail
            }
        };
        let (msg, location) = if state == TestState::Fail {
            (
                panel::first_failure_message(body),
                panel::extract_locations(body).into_iter().next(),
            )
        } else {
            (None, None)
        };
        nodes.push(node(&name, state, location, msg));
    }
    nodes
}

fn node(
    id: &str,
    state: TestState,
    loc: Option<crate::panel::TestLocation>,
    msg: Option<String>,
) -> TestNode {
    TestNode {
        id: id.to_string(),
        label: id.to_string(),
        depth: 0,
        kind: TestNodeKind::Test,
        state,
        location: loc,
        message: msg,
        placeholder: false,
    }
}

/// Extract a double-quoted XML attribute value (`key="value"`).
fn attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(xml_unescape(&rest[..end]))
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Minimal glob: a literal directory prefix followed by `*.ext`, with optional
/// `**` for a recursive walk. Returns absolute paths under `worktree`.
fn glob_files(worktree: &Path, glob: &str) -> Vec<PathBuf> {
    let glob_path = Path::new(glob);
    if glob_path.is_absolute()
        || glob_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Vec::new();
    }
    let Ok(root) = worktree.canonicalize() else {
        return Vec::new();
    };
    let recursive = glob.contains("**");
    let cleaned = glob.replace("**/", "").replace("**", "");
    let (dir_part, file_part) = match cleaned.rsplit_once('/') {
        Some((d, f)) => (d.to_string(), f.to_string()),
        None => (String::new(), cleaned),
    };
    let ext = file_part.rsplit_once('.').map(|(_, e)| e.to_string());
    let base = root.join(&dir_part);
    let mut out = Vec::new();
    collect(
        &base,
        &root,
        &dir_part,
        ext.as_deref(),
        recursive,
        &mut HashSet::new(),
        &mut out,
    );
    out.sort();
    out
}

fn collect(
    dir: &Path,
    root: &Path,
    relative_dir: &str,
    ext: Option<&str>,
    recursive: bool,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let Ok(checked_dir) = dir.canonicalize() else {
        return;
    };
    if !checked_dir.starts_with(root) || !visited.insert(checked_dir.clone()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&checked_dir) else {
        return;
    };
    for e in entries.flatten() {
        let entry_path = e.path();
        let name = e.file_name();
        let Ok(p) = entry_path.canonicalize() else {
            continue;
        };
        if !p.starts_with(root) {
            continue;
        }
        if p.is_dir() {
            if recursive {
                let child = if relative_dir.is_empty() {
                    name.to_string_lossy().into_owned()
                } else {
                    format!("{relative_dir}/{}", name.to_string_lossy())
                };
                collect(&p, root, &child, ext, recursive, visited, out);
            }
            continue;
        }
        let matches = ext
            .map(|x| Path::new(&name).extension().and_then(|s| s.to_str()) == Some(x))
            .unwrap_or(true);
        if p.is_file()
            && matches
            && let Ok(relative) = p.strip_prefix(root)
        {
            out.push(relative.to_path_buf());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every matching report, whatever its age.
    fn parse_glob(worktree: &Path, glob: &str) -> Vec<TestNode> {
        parse_glob_since(worktree, glob, SystemTime::UNIX_EPOCH)
    }

    #[test]
    fn junit_maps_pass_fail_skip_with_classname_grouping() {
        let xml = r#"<?xml version="1.0"?>
<testsuite name="MathTests" tests="3">
  <testcase name="adds" classname="com.x.MathTests" time="0.01"/>
  <testcase name="broken" classname="com.x.MathTests" time="0.02">
    <failure message="expected 5">at com.x.MathTests.broken(MathTests.java:14)</failure>
  </testcase>
  <testcase name="wip" classname="com.x.MathTests"><skipped/></testcase>
</testsuite>"#;
        let nodes = parse_report(xml);
        let by = |id: &str| nodes.iter().find(|n| n.id == id).cloned();
        assert_eq!(by("com.x.MathTests::adds").unwrap().state, TestState::Pass);
        assert_eq!(by("com.x.MathTests::wip").unwrap().state, TestState::Skip);
        let f = by("com.x.MathTests::broken").unwrap();
        assert_eq!(f.state, TestState::Fail);
        assert_eq!(f.location.unwrap().line, 14);
    }

    #[test]
    fn trx_maps_outcomes() {
        let xml = r#"<TestRun>
  <Results>
    <UnitTestResult testName="Adds" outcome="Passed"/>
    <UnitTestResult testName="Broken" outcome="Failed">
      <Output><ErrorInfo><Message>Assert.AreEqual failed</Message></ErrorInfo></Output>
    </UnitTestResult>
    <UnitTestResult testName="Wip" outcome="NotExecuted"/>
  </Results>
</TestRun>"#;
        let nodes = parse_report(xml);
        let by = |id: &str| nodes.iter().find(|n| n.id == id).cloned();
        assert_eq!(by("Adds").unwrap().state, TestState::Pass);
        assert_eq!(by("Broken").unwrap().state, TestState::Fail);
        assert_eq!(by("Wip").unwrap().state, TestState::Skip);
    }

    #[test]
    fn nunit_maps_result_and_success_forms() {
        // NUnit3 (result=) and NUnit2/Pester (success=) in one document.
        let xml = r#"<test-run>
  <test-case fullname="M.Adds" name="Adds" result="Passed"/>
  <test-case fullname="M.Broken" name="Broken" result="Failed">
    <failure><stack-trace>at C:\x\Calc.Tests.ps1:line 9</stack-trace></failure>
  </test-case>
  <test-case name="Old.Skipped" executed="False" success="False"/>
  <test-case name="Old.Pass" executed="True" success="True"/>
</test-run>"#;
        let nodes = parse_report(xml);
        let by = |id: &str| nodes.iter().find(|n| n.id == id).cloned();
        assert_eq!(by("M.Adds").unwrap().state, TestState::Pass);
        assert_eq!(by("M.Broken").unwrap().state, TestState::Fail);
        assert_eq!(by("Old.Skipped").unwrap().state, TestState::Skip);
        assert_eq!(by("Old.Pass").unwrap().state, TestState::Pass);
    }

    #[test]
    fn glob_reads_xml_files_in_a_report_dir() {
        let dir = std::env::temp_dir().join(format!("tg-report-{}", std::process::id()));
        let reports = dir.join("target/surefire-reports");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(
            reports.join("TEST-a.xml"),
            r#"<testsuite><testcase name="a" classname="A"/></testsuite>"#,
        )
        .unwrap();
        std::fs::write(reports.join("ignore.txt"), "nope").unwrap();
        let nodes = parse_glob_since(
            &dir,
            "target/surefire-reports/*.xml",
            SystemTime::UNIX_EPOCH,
        );
        assert!(nodes.iter().any(|n| n.id == "A::a"));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn glob_rejects_absolute_and_parent_paths() {
        let dir = std::env::temp_dir().join(format!("tg-report-path-{}", std::process::id()));
        let outside = dir.with_extension("outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("escape.xml"),
            r#"<testsuite><testcase name="outside"/></testsuite>"#,
        )
        .unwrap();

        let outside_name = outside.file_name().unwrap().to_str().unwrap();
        assert!(parse_glob(&dir, &format!("../{outside_name}/*.xml")).is_empty());
        let absolute = outside.join("*.xml");
        assert!(parse_glob(&dir, absolute.to_str().unwrap()).is_empty());

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&outside); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn glob_skips_symlinked_files_outside_the_worktree() {
        let dir = std::env::temp_dir().join(format!("tg-report-link-{}", std::process::id()));
        let outside = dir.with_extension("outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let report = outside.join("escape.xml");
        std::fs::write(
            &report,
            r#"<testsuite><testcase name="outside"/></testsuite>"#,
        )
        .unwrap();
        if !crate::platform::test_symlink_supported() {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&outside);
            return;
        }
        crate::platform::test_symlink(&report, &dir.join("escape.xml")).unwrap();

        assert!(parse_glob(&dir, "*.xml").is_empty());

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&outside); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn glob_matches_alias_name_and_opens_checked_in_tree_target() {
        let dir = std::env::temp_dir().join(format!("tg-report-alias-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("report.data");
        std::fs::write(
            &target,
            r#"<testsuite><testcase name="alias-target"/></testsuite>"#,
        )
        .unwrap();
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(&target, &dir.join("report.xml")).unwrap();
            crate::platform::test_symlink(&target, &dir.join("not-a-report.txt")).unwrap();
            let nodes = parse_glob(&dir, "*.xml");
            assert!(nodes.iter().any(|n| n.id == "alias-target"));
            assert_eq!(nodes.iter().filter(|n| n.id == "alias-target").count(), 1);
            // The alias's own name decides the match, so the `.txt` alias is
            // found by `*.txt`, and a glob neither name matches finds nothing.
            assert!(
                parse_glob(&dir, "*.txt")
                    .iter()
                    .any(|n| n.id == "alias-target")
            );
            assert!(parse_glob(&dir, "*.json").is_empty());
            assert!(
                parse_glob(&dir, "*.data")
                    .iter()
                    .any(|n| n.id == "alias-target")
            );
        }
        let _ = std::fs::remove_dir_all(&dir); // best-effort test cleanup
    }

    #[test]
    fn glob_skips_non_regular_entries() {
        let dir = std::env::temp_dir().join(format!("tg-report-special-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir(dir.join("directory.xml")).unwrap();
        if crate::platform::test_fifo_supported() {
            crate::platform::test_fifo(&dir.join("pipe.xml")).unwrap();
        }
        assert!(parse_glob(&dir, "*.xml").is_empty());
        let _ = std::fs::remove_dir_all(&dir); // best-effort test cleanup
    }

    #[test]
    fn glob_skips_reports_over_the_size_limit() {
        let dir = std::env::temp_dir().join(format!("tg-report-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = r#"<testsuite><testcase name="small"/></testsuite>"#;
        let big = format!(
            r#"<testsuite><testcase name="big"/></testsuite>{}"#,
            " ".repeat(256)
        );
        std::fs::write(dir.join("a.xml"), small).unwrap();
        std::fs::write(dir.join("b.xml"), &big).unwrap();
        let limit = small.len() as u64 + 16;
        let nodes = parse_glob_since_within(&dir, "*.xml", SystemTime::UNIX_EPOCH, limit, 1 << 20);
        assert!(nodes.iter().any(|n| n.id == "small"));
        assert!(
            !nodes.iter().any(|n| n.id == "big"),
            "an oversized report must not be read: {nodes:?}"
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort test cleanup
    }

    #[test]
    fn glob_stops_reading_once_the_total_budget_is_spent() {
        let dir = std::env::temp_dir().join(format!("tg-report-budget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = r#"<testsuite><testcase name="first"/></testsuite>"#;
        let second = r#"<testsuite><testcase name="second"/></testsuite>"#;
        std::fs::write(dir.join("a.xml"), first).unwrap();
        std::fs::write(dir.join("b.xml"), second).unwrap();
        let budget = first.len() as u64 + 4;
        let nodes = parse_glob_since_within(&dir, "*.xml", SystemTime::UNIX_EPOCH, 1 << 20, budget);
        assert!(nodes.iter().any(|n| n.id == "first"));
        assert!(
            !nodes.iter().any(|n| n.id == "second"),
            "reports past the run's byte budget must not be read: {nodes:?}"
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort test cleanup
    }

    #[test]
    fn checked_report_destination_rejects_symlink_replacement() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("tg-report-replace-{}", std::process::id()));
        let outside = dir.with_extension("outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let checked = dir.join("checked.data");
        let outside_report = outside.join("escape.xml");
        std::fs::write(
            &checked,
            r#"<testsuite><testcase name="checked"/></testsuite>"#,
        )
        .unwrap();
        std::fs::write(
            &outside_report,
            r#"<testsuite><testcase name="outside"/></testsuite>"#,
        )
        .unwrap();
        crate::platform::test_symlink(&checked, &dir.join("report.xml")).unwrap();
        let root = dir.canonicalize().unwrap();
        let checked_paths = glob_files(&root, "*.xml");
        assert_eq!(checked_paths, vec![PathBuf::from("checked.data")]);

        std::fs::remove_file(&checked).unwrap();
        crate::platform::test_symlink(&outside_report, &checked).unwrap();
        assert!(read_report(&root, &checked_paths[0], MAX_REPORT_BYTES).is_err());

        let _ = std::fs::remove_dir_all(&dir); // best-effort test cleanup
        let _ = std::fs::remove_dir_all(&outside); // best-effort test cleanup
    }
}
