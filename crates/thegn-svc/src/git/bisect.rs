//! Bisect: marks drive `git bisect` and each step's stdout is scanned for
//! the culprit line. State reads come from the gitdir (`BISECT_LOG`,
//! `BISECT_TERMS`) and `refs/bisect`.

use super::{GitBackend, run_w};
use anyhow::{Context, Result, anyhow};
use thegn_core::git_operand as op;
use thegn_core::gitrefs::{BisectState, find_culprit, parse_bisect};
use thegn_core::remote::GitLoc;

pub trait BisectOps: GitBackend {
    /// Whether a bisect session is in progress. A read failure is an error,
    /// never "not bisecting".
    fn bisecting(&self, loc: &GitLoc) -> Result<bool> {
        Ok(loc
            .read_git_path_checked("BISECT_LOG")
            .context("read BISECT_LOG")?
            .is_some())
    }

    /// The live bisect state, or `None` outside a session.
    fn bisect_state(&self, loc: &GitLoc) -> Result<Option<BisectState>> {
        if !self.bisecting(loc)? {
            return Ok(None);
        }
        let refs = run_w(
            loc,
            &[],
            &[
                "for-each-ref",
                "refs/bisect",
                "--format=%(refname:short)\u{1f}%(objectname)",
            ],
        )?;
        let terms = loc
            .read_git_path_checked("BISECT_TERMS")
            .context("read BISECT_TERMS")?
            .map(|b| String::from_utf8_lossy(&b).into_owned());
        let head = loc
            .git_text(&["rev-parse", "HEAD"])
            .map_err(|e| anyhow!("read bisect HEAD: {e}"))?;
        Ok(Some(parse_bisect(&refs, terms.as_deref(), &head)?))
    }

    /// Start a session, optionally seeding bad/good (each mark checks out
    /// the next candidate, so the caller re-hydrates after every step).
    /// Returns the culprit sha if git already narrowed it to one commit.
    ///
    /// The seeds are followed by `--`: without it git reads an argument that
    /// does not resolve to a commit as the start of a pathspec, so a mistyped
    /// revision would silently start an unseeded, path-limited session.
    fn bisect_start(
        &self,
        loc: &GitLoc,
        bad: Option<&str>,
        good: Option<&str>,
    ) -> Result<Option<String>> {
        if bad.is_none() && good.is_some() {
            return Err(anyhow!("bisect start: a good commit needs a bad commit"));
        }
        let mut args = vec!["bisect", "start"];
        if let Some(b) = bad {
            op::revision(b)?;
            if let Some(g) = good {
                op::revision(g)?;
            }
            args.push(b);
            if let Some(g) = good {
                args.push(g);
            }
            args.push("--");
        }
        let out = run_w(loc, &[], &args)?;
        Ok(find_culprit(&out))
    }

    /// Mark a commit with a bisect term (`good`/`bad` or custom). Empty
    /// `sha` marks the current candidate. Returns the culprit when found.
    fn bisect_mark(&self, loc: &GitLoc, term: &str, sha: Option<&str>) -> Result<Option<String>> {
        op::bisect_term(term)?;
        let mut args = vec!["bisect", term];
        if let Some(s) = sha {
            op::revision(s)?;
            args.push(s);
        }
        let out = run_w(loc, &[], &args)?;
        Ok(find_culprit(&out))
    }

    fn bisect_skip(&self, loc: &GitLoc) -> Result<Option<String>> {
        let out = run_w(loc, &[], &["bisect", "skip"])?;
        Ok(find_culprit(&out))
    }

    /// End the session and return to the pre-bisect HEAD.
    fn bisect_reset(&self, loc: &GitLoc) -> Result<()> {
        run_w(loc, &[], &["bisect", "reset"]).map(|_| ())
    }
}

impl<T: GitBackend + ?Sized> BisectOps for T {}

#[cfg(test)]
mod tests {
    use super::super::testutil::TestRepo;
    use super::super::{CliGit, GitBackend};
    use super::BisectOps;

    #[test]
    fn full_bisect_drive_finds_the_culprit() {
        let repo = TestRepo::new("bi-drive");
        // 8 linear commits; commit 5 introduces the BUG marker.
        for i in 1..=8 {
            let content = if i >= 5 {
                format!("v{i}\nBUG\n")
            } else {
                format!("v{i}\n")
            };
            repo.commit_file("data.txt", &content, &format!("c{i}"));
        }
        let first = repo.sha_of("c1");
        let culprit_sha = repo.sha_of("c5");
        let bad_head = repo.head();
        let loc = repo.loc();

        assert!(!CliGit.bisecting(&loc).unwrap());
        assert!(CliGit.bisect_state(&loc).unwrap().is_none());

        let mut culprit = CliGit
            .bisect_start(&loc, Some(&bad_head), Some(&first))
            .unwrap();

        // Mid-session: state is live and seeded with our endpoints.
        assert!(CliGit.bisecting(&loc).unwrap());
        let st = CliGit.bisect_state(&loc).unwrap().expect("live state");
        assert_eq!(st.bad_term, "bad");
        assert_eq!(st.good_term, "good");
        assert_eq!(st.bad.as_deref(), Some(bad_head.as_str()));
        assert!(st.good.contains(&first), "good list: {:?}", st.good);
        assert!(st.culprit.is_none());

        // Drive: test the checked-out tree, mark, repeat. log2(6) ≈ 3 steps.
        let mut steps = 0;
        while culprit.is_none() {
            steps += 1;
            assert!(steps <= 8, "bisect did not converge");
            let data = std::fs::read_to_string(repo.dir.join("data.txt")).unwrap();
            let term = if data.contains("BUG") { "bad" } else { "good" };
            culprit = CliGit.bisect_mark(&loc, term, None).unwrap();
        }
        assert_eq!(culprit.unwrap(), culprit_sha);
        assert!(
            CliGit.bisecting(&loc).unwrap(),
            "still in session until reset"
        );

        CliGit.bisect_reset(&loc).unwrap();
        assert!(!CliGit.bisecting(&loc).unwrap());
        assert!(CliGit.bisect_state(&loc).unwrap().is_none());
        assert_eq!(CliGit.current_branch(&loc).unwrap(), "main");
        assert_eq!(
            repo.head(),
            bad_head,
            "reset returns to the pre-bisect HEAD"
        );
    }

    #[test]
    fn unreadable_bisect_log_is_an_error_not_absence() {
        let repo = TestRepo::new("bi-unreadable");
        repo.commit_file("data.txt", "content\n", "initial");
        let loc = repo.loc();
        std::fs::create_dir(repo.dir.join(".git").join("BISECT_LOG")).unwrap();

        assert!(CliGit.bisecting(&loc).is_err());
        assert!(CliGit.bisect_state(&loc).is_err());
    }

    #[test]
    fn mistyped_seed_revision_is_refused_not_read_as_a_pathspec() {
        let repo = TestRepo::new("bi-typo-seed");
        repo.commit_file("data.txt", "v1\n", "c1");
        repo.commit_file("data.txt", "v2\n", "c2");
        let loc = repo.loc();
        let head = repo.head();

        assert!(
            CliGit
                .bisect_start(&loc, Some(&head), Some("no-such-rev"))
                .is_err(),
            "an unresolvable good seed must fail the start"
        );
        assert!(
            !CliGit.bisecting(&loc).unwrap(),
            "no session may be left behind by a refused start"
        );
    }

    #[test]
    fn good_seed_without_bad_seed_is_refused() {
        let repo = TestRepo::new("bi-good-only");
        repo.commit_file("data.txt", "v1\n", "c1");
        let loc = repo.loc();
        let head = repo.head();

        assert!(CliGit.bisect_start(&loc, None, Some(&head)).is_err());
        assert!(!CliGit.bisecting(&loc).unwrap());
    }

    #[test]
    fn absent_bisect_log_is_not_bisecting() {
        let repo = TestRepo::new("bi-absent");
        repo.commit_file("data.txt", "content\n", "initial");
        let loc = repo.loc();

        assert!(!CliGit.bisecting(&loc).unwrap());
        assert!(CliGit.bisect_state(&loc).unwrap().is_none());
    }
}
