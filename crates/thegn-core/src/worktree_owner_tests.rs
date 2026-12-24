use super::*;
use crate::config::Config;

fn owner(label: &str) -> InstanceOwner {
    InstanceOwner {
        label: label.into(),
        state_dir: format!("/state/{label}"),
    }
}

/// One repo with a `lane` worktree created by this process's instance.
struct Fixture {
    _state: crate::testenv::IsolatedState,
    _temp: tempfile::TempDir,
    root: PathBuf,
    lane: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CHANNEL", "dev"),
            ("THEGN_PROFILE", ""),
        ]);
        let root = base.join("repo");
        std::fs::create_dir(&root).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t.t"],
            &["config", "user.name", "t"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(util::git_cmd(&root).args(args).status().unwrap().success());
        }
        let lane = base.join("wt").join("lane");
        crate::worktree::add_checked(&root, "tg/lane", "main", &lane, &Config::default()).unwrap();
        Self {
            _state: state,
            _temp: temp,
            root,
            lane,
        }
    }

    fn give_to(&self, label: &str) {
        assert_eq!(
            claim(&self.root, &self.lane, &owner(label), true),
            Ok(Claim::Stamped)
        );
    }

    fn registered(&self) -> bool {
        let listed = util::worktree_branches(&self.root).unwrap();
        listed.iter().any(|(path, _)| Path::new(path) == self.lane)
    }
}

#[test]
fn created_worktrees_carry_their_owner_without_dirtying_the_tree() {
    let fixture = Fixture::new();
    assert_eq!(ownership(&fixture.root, &fixture.lane), Ownership::Ours);
    let seen = ownership_for(&fixture.root, &fixture.lane, &owner("stable"));
    let reason = seen.refusal().unwrap();
    assert!(reason.starts_with("owned by dev (state "), "{reason}");
    let status = util::git_cmd(&fixture.lane)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty());
}

#[test]
fn failed_owner_marker_publication_fails_and_rolls_back_creation() {
    if !crate::testenv::require_or_skip("Unix private-write fault injection", cfg!(unix)) {
        return;
    }
    let fixture = Fixture::new();
    let path = fixture.lane.parent().unwrap().join("unowned-if-marker-fails");
    let error = crate::fsperm::with_private_write_fault(
        crate::fsperm::PrivateWriteFault::Write,
        || crate::worktree::add_checked(&fixture.root, "tg/marker-fails", "main", &path, &Config::default()),
    )
    .unwrap_err();
    assert!(error.contains("could not record this instance as the owner"), "{error}");
    assert!(!path.exists(), "failed owner publication removes the checkout");
    assert!(!crate::worktree::branch_exists(&fixture.root, "tg/marker-fails"));
}

#[test]
fn removal_keeps_another_instances_worktree_and_branch() {
    let fixture = Fixture::new();
    fixture.give_to("other");
    let refusal = crate::worktree::removal_refusal(&fixture.root, &fixture.lane).unwrap();
    assert!(refusal.contains("owned by other"), "{refusal}");
    let error =
        crate::worktree::remove_detailed(&fixture.root, &fixture.lane, "tg/lane", true, true)
            .unwrap_err();
    assert!(error.contains("owned by other"), "{error}");
    assert!(fixture.lane.is_dir());
    assert!(crate::worktree::branch_exists(&fixture.root, "tg/lane"));

    // Taking it over is what makes it removable again.
    assert_eq!(
        claim(
            &fixture.root,
            &fixture.lane,
            &InstanceOwner::current(),
            true
        ),
        Ok(Claim::Stamped)
    );
    crate::worktree::remove_detailed(&fixture.root, &fixture.lane, "tg/lane", true, true).unwrap();
    assert!(!fixture.lane.exists());
}

#[test]
fn pruning_registrations_keeps_another_instances_missing_worktree() {
    let fixture = Fixture::new();
    fixture.give_to("other");
    let parked = fixture.root.with_file_name("parked");
    std::fs::rename(&fixture.lane, &parked).unwrap();

    // Ownership is still known although the folder (and its `.git`) is gone.
    assert!(refusal(&fixture.root, &fixture.lane).is_some());
    crate::worktree::prune_registrations(&fixture.root).unwrap();
    assert!(fixture.registered());
    let admin = admin_dir(&fixture.root, &fixture.lane).unwrap();
    assert!(!admin.join("locked").exists(), "temporary lock was left");

    claim(
        &fixture.root,
        &fixture.lane,
        &InstanceOwner::current(),
        true,
    )
    .unwrap();
    crate::worktree::prune_registrations(&fixture.root).unwrap();
    assert!(!fixture.registered());
}

#[test]
fn a_missing_unregistered_worktree_is_unowned_only_when_git_proves_it() {
    let fixture = Fixture::new();
    let gone = fixture.lane.with_file_name("gone");
    assert_eq!(ownership(&fixture.root, &gone), Ownership::Unowned);

    // A registration that cannot be read might be the missing worktree's.
    let admin = admin_dir(&fixture.root, &fixture.lane).unwrap();
    std::fs::write(admin.join("gitdir"), "").unwrap();
    assert!(matches!(
        ownership(&fixture.root, &gone),
        Ownership::Unreadable(_)
    ));
    // So might one in a repository that cannot be read at all.
    assert!(matches!(ownership(&gone, &gone), Ownership::Unreadable(_)));
}

#[test]
fn claim_stamps_unowned_and_never_steals_without_take_over() {
    let fixture = Fixture::new();
    let marker = admin_dir(&fixture.root, &fixture.lane)
        .unwrap()
        .join(MARKER);
    std::fs::remove_file(&marker).unwrap();
    assert_eq!(ownership(&fixture.root, &fixture.lane), Ownership::Unowned);

    let (ours, other) = (InstanceOwner::current(), owner("other"));
    let claim = |who: &InstanceOwner| claim(&fixture.root, &fixture.lane, who, false).unwrap();
    assert_eq!(claim(&ours), Claim::Stamped);
    assert_eq!(claim(&ours), Claim::AlreadyOurs);
    assert!(matches!(claim(&other), Claim::Refused(why) if why.contains("owned by dev")));
    assert_eq!(ownership(&fixture.root, &fixture.lane), Ownership::Ours);
}

#[test]
fn unreadable_marker_fails_closed_and_output_has_no_control_characters() {
    let fixture = Fixture::new();
    let marker = admin_dir(&fixture.root, &fixture.lane)
        .unwrap()
        .join(MARKER);
    for contents in [b"not json".to_vec(), vec![b' '; 20 * 1024]] {
        std::fs::write(&marker, contents).unwrap();
        assert!(matches!(
            ownership(&fixture.root, &fixture.lane),
            Ownership::Unreadable(_)
        ));
        assert!(refusal(&fixture.root, &fixture.lane).is_some());
    }
    assert!(
        !owner("a\u{1b}[2J\nb")
            .to_string()
            .contains(char::is_control)
    );
}

#[test]
fn main_checkout_and_non_repositories_are_unowned() {
    let fixture = Fixture::new();
    assert_eq!(ownership(&fixture.root, &fixture.root), Ownership::Unowned);
    let outside = tempfile::tempdir().unwrap();
    assert_eq!(
        ownership(outside.path(), outside.path()),
        Ownership::Unowned
    );
    assert!(claim(&fixture.root, &fixture.root, &owner("other"), true).is_err());
}

#[test]
fn ownership_refuses_a_checkout_registered_to_another_repository() {
    let fixture = Fixture::new();
    let other = fixture.lane.parent().unwrap().parent().unwrap().join("other-repo");
    std::fs::create_dir(&other).unwrap();
    for args in [
        &(["init", "-q", "-b", "main"][..]),
        &(["config", "user.email", "t@t.t"][..]),
        &(["config", "user.name", "t"][..]),
        &(["commit", "--allow-empty", "-q", "-m", "init"][..]),
    ] {
        assert!(util::git_cmd(&other).args(args).status().unwrap().success());
    }
    let outside = other.join("lane");
    crate::worktree::add_checked(&other, "tg/other", "main", &outside, &Config::default()).unwrap();
    assert!(matches!(
        ownership_for(&fixture.root, &outside, &InstanceOwner::current()),
        Ownership::Unreadable(_)
    ));
}

#[test]
fn owner_label_names_the_instance_and_profile() {
    {
        let _state = crate::testenv::IsolatedState::with_env(&[("THEGN_CHANNEL", "stable")]);
        assert_eq!(InstanceOwner::current().label, "stable");
    }
    {
        let _state = crate::testenv::IsolatedState::with_env(&[("THEGN_CHANNEL", "dev")]);
        assert_eq!(InstanceOwner::current().label, "dev");
    }
    {
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CHANNEL", "dev"),
            ("THEGN_PROFILE", "work"),
        ]);
        assert_eq!(InstanceOwner::current().label, "dev:work");
    }
}
