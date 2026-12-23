use super::*;
use crate::config::Config;
use crate::testenv::EnvGuard;

fn owner(label: &str) -> InstanceOwner {
    InstanceOwner {
        label: label.into(),
        state_dir: format!("/state/{label}"),
    }
}

/// One repo with a `lane` worktree created by this process's instance.
struct Fixture {
    _env: EnvGuard,
    _temp: tempfile::TempDir,
    root: PathBuf,
    lane: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let env = EnvGuard::set_os(&[
            ("HOME", base.join("home").as_os_str()),
            ("XDG_STATE_HOME", base.join("state").as_os_str()),
            ("THEGN_CHANNEL", "dev".as_ref()),
            ("THEGN_PROFILE", "".as_ref()),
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
            _env: env,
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
fn owner_label_names_the_instance_and_profile() {
    let temp = tempfile::tempdir().unwrap();
    let label = |state: &str, channel: &str, profile: &str| {
        let _env = EnvGuard::set_os(&[
            ("HOME", temp.path().as_os_str()),
            ("XDG_STATE_HOME", temp.path().join(state).as_os_str()),
            ("THEGN_CHANNEL", channel.as_ref()),
            ("THEGN_PROFILE", profile.as_ref()),
        ]);
        InstanceOwner::current().label
    };
    assert_eq!(label(".local/state", "", ""), "stable");
    assert_eq!(label(".thegn-devel/state", "", "default"), "dev");
    assert_eq!(label("elsewhere", "dev", "work"), "dev:work");
}
