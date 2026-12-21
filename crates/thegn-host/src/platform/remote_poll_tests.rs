//! Unix-only process fixtures for the remote poller.

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::PermissionsExt;

    use super::super::tests::git;
    use super::super::{claim, release_fetch_result, run_fetch_with_timeout};

    #[test]
    fn fetch_timeout_kills_selected_ssh_program_and_releases_claim() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", "ssh://build-host-1/srv/repo.git"],
        );
        let wrapper = fixture.path().join("ssh-wrapper");
        let marker = fixture.path().join("ssh-started");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\ntouch '{}'\nsleep 10\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let wrapper = wrapper.to_string_lossy().into_owned();
        let _env = crate::testenv::EnvVarGuard::set_and_unset(
            &[("GIT_SSH", &wrapper), ("GIT_CONFIG_GLOBAL", "/dev/null")],
            &["GIT_SSH_COMMAND"],
        );

        let repo_key = format!("remote-poll-timeout-{}", std::process::id());
        assert!(claim(&repo_key, 10_000, 0));
        let result = run_fetch_with_timeout(
            &thegn_core::remote::GitLoc::Local(repo),
            "origin",
            None,
            std::time::Duration::from_millis(100),
        );
        assert!(
            result
                .as_ref()
                .is_err_and(|error| error.contains("timed out"))
        );
        assert!(marker.exists(), "the selected GIT_SSH program must run");
        release_fetch_result(&repo_key, 10_000, 300, &result);
        assert!(
            claim(&repo_key, 20_000, 0),
            "the timeout failure path must release the in-flight claim"
        );
        release_fetch_result(&repo_key, 20_000, 300, &Ok(()));
    }

    #[test]
    fn fetch_runs_the_git_ssh_program() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", "ssh://build-host-1/srv/repo.git"],
        );
        let marker = fixture.path().join("wrapper-ran");
        let wrapper = fixture.path().join("ssh-wrapper");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let wrapper = wrapper.to_string_lossy().into_owned();
        let _env = crate::testenv::EnvVarGuard::set_and_unset(
            &[("GIT_SSH", &wrapper), ("GIT_CONFIG_GLOBAL", "/dev/null")],
            &["GIT_SSH_COMMAND"],
        );

        assert!(
            run_fetch_with_timeout(
                &thegn_core::remote::GitLoc::Local(repo),
                "origin",
                None,
                std::time::Duration::from_secs(5),
            )
            .is_err()
        );
        assert!(marker.exists(), "the fetch must use the GIT_SSH program");
    }
}
