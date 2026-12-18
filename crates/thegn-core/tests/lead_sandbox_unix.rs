//! Unix-only Lead sandbox path cases that need native Unix path semantics.
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use thegn_core::lead_sandbox::{
    LeadMountPlan, LeadSeatbeltAliases, LeadSeatbeltNet, bwrap_argv, seatbelt_profile,
};
use thegn_core::seatbelt_sbpl_lint::lint;

fn p(path: &str) -> PathBuf {
    PathBuf::from(path)
}

#[test]
fn seatbelt_profile_masks_then_reexposes_paths_and_limits_network() {
    let plan = LeadMountPlan {
        masked: vec![p("/var/run"), p("/fixture/alias-mask")],
        state_masked: vec![p("/home/u/.local/state/thegn")],
        masked_files: vec![p("/home/u/.claude.json"), p("/fixture/secret-canonical")],
        readable: vec![
            p("/home/u/.local/state/thegn/token.json"),
            p("/fixture/config-link"),
        ],
        writable: vec![
            p("/home/u/.local/state/thegn/lead"),
            p("/home/u/.local/state/thegn/lead-harness/claude"),
        ],
        chdir: p("/home/u/.local/state/thegn/lead"),
        ..LeadMountPlan::default()
    };
    let temp_path = p("/private/var/tmp/lead-tmp-parent/tmp");
    let mut path_aliases: Vec<(PathBuf, PathBuf)> = plan
        .masked
        .iter()
        .chain(&plan.state_masked)
        .chain(&plan.masked_files)
        .chain(&plan.readable)
        .chain(&plan.writable)
        .chain(std::iter::once(&temp_path))
        .map(|path| {
            (
                path.clone(),
                path.canonicalize().unwrap_or_else(|_| path.clone()),
            )
        })
        .collect();
    let alias_mask = path_aliases
        .iter_mut()
        .find(|(lexical, _)| lexical == Path::new("/fixture/alias-mask"))
        .unwrap();
    alias_mask.1 = p("/fixture/canonical-mask");
    path_aliases.push((p("/fixture/config-link"), p("/fixture/secret-canonical")));
    let profile = seatbelt_profile(
        &plan,
        &LeadSeatbeltNet {
            proxy_port: 4567,
            control_port: 4568,
            temp_dir: temp_path,
            runtime_dir: p("/private/var/tmp/lead-tmp-parent"),
        },
        &LeadSeatbeltAliases {
            paths: path_aliases,
        },
        None,
        &[],
        false,
    )
    .unwrap();
    lint(&profile).unwrap();
    let base = profile.find("(allow default").unwrap();
    let mask = profile
        .find("(deny file-read* file-write*\n    (subpath \"/var/run\")")
        .unwrap();
    let state_mask = profile
        .find("(subpath \"/home/u/.local/state/thegn\")")
        .unwrap();
    let masked_file = profile
        .find("(deny file-read* file-write*\n    (literal \"/home/u/.claude.json\")")
        .unwrap();
    let readable = profile
        .find("(allow file-read*\n    (literal \"/home/u/.local/state/thegn/token.json\")")
        .unwrap();
    let writable = profile
        .find("(allow file-read* file-write*\n    (subpath \"/home/u/.local/state/thegn/lead\")")
        .unwrap();
    assert!(base < mask && mask < masked_file && masked_file < readable && readable < writable);
    assert!(mask < state_mask && state_mask < masked_file);
    let canonical_run = p("/var/run").canonicalize().unwrap();
    assert!(profile.contains(canonical_run.to_str().unwrap()));
    assert!(profile.contains("/fixture/alias-mask"));
    assert!(profile.contains("/fixture/canonical-mask"));
    assert!(!profile.contains("(allow file-read*\n    (literal \"/fixture/config-link\")"));
    assert!(profile.contains("localhost:4567"));
    assert!(profile.contains("localhost:4568"));
    assert!(!profile.contains("localhost:*"));
    assert_eq!(profile.matches("(allow network-outbound").count(), 2);
    assert!(profile.contains("(deny network*\n)"));
    assert!(profile.contains("(deny mach-lookup\n    (global-name \"com.apple.dnssd.service\")"));
    assert!(profile.contains("/private/var/run/mDNSResponder"));
}

#[test]
fn seatbelt_profile_skips_empty_path_rules() {
    let profile = seatbelt_profile(
        &LeadMountPlan::default(),
        &LeadSeatbeltNet {
            proxy_port: 4567,
            control_port: 4568,
            temp_dir: p("/tmp/lead-empty-rules-parent/tmp"),
            runtime_dir: p("/tmp/lead-empty-rules-parent"),
        },
        &LeadSeatbeltAliases::default(),
        None,
        &[],
        false,
    )
    .unwrap();
    assert!(!profile.contains("(allow file-read*\n)"));
    assert!(!profile.contains("(allow file-read* file-write*\n)"));
    assert!(!profile.contains("(deny file-read* file-write*\n)"));
}

#[test]
fn seatbelt_repo_exception_covers_children_but_keeps_nested_denials() {
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let marker = repo.join("approved-marker");
    std::fs::write(&marker, "approved").unwrap();
    let private_dir = repo.join("private");
    std::fs::create_dir(&private_dir).unwrap();
    let private_file = repo.join("private-file");
    std::fs::write(&private_file, "private").unwrap();
    let plan = LeadMountPlan {
        state_masked: vec![fixture.path().join(".thegn-devel/home"), private_dir],
        masked_files: vec![private_file],
        readable: vec![repo.clone(), marker.clone()],
        ..LeadMountPlan::default()
    };
    let runtime_dir = fixture.path().join("runtime");
    let profile = seatbelt_profile(
        &plan,
        &LeadSeatbeltNet {
            proxy_port: 4567,
            control_port: 4568,
            temp_dir: runtime_dir.join("tmp"),
            runtime_dir,
        },
        &LeadSeatbeltAliases::default(),
        None,
        &[],
        false,
    )
    .unwrap();
    lint(&profile).unwrap();
    let repo_allow = profile
        .find(&format!(
            "(allow file-read*\n    (subpath \"{}\")",
            repo.display()
        ))
        .unwrap();
    let marker_allow = profile
        .find(&format!("(literal \"{}\")", marker.display()))
        .unwrap();
    let nested_dir_deny = profile
        .rfind(&format!(
            "(deny file-read* file-write*\n    (subpath \"{}\")",
            repo.join("private").display()
        ))
        .unwrap();
    let nested_file_deny = profile
        .rfind(&format!(
            "(literal \"{}\")",
            repo.join("private-file").display()
        ))
        .unwrap();
    assert!(
        repo_allow < nested_dir_deny
            && repo_allow < nested_file_deny
            && marker_allow < nested_dir_deny,
        "{profile}"
    );
    assert!(profile.contains(&format!("(literal \"{}\")", marker.display())));
}

#[test]
fn bwrap_argv_refuses_non_utf8_paths() {
    let bad = PathBuf::from(OsStr::from_bytes(b"/home/u/.local/state/\xffmask"));
    let cases: [fn(&mut LeadMountPlan, PathBuf); 6] = [
        |plan, path| plan.masked.push(path),
        |plan, path| plan.state_masked.push(path),
        |plan, path| plan.masked_files.push(path),
        |plan, path| plan.readable.push(path),
        |plan, path| plan.file_binds.push((path, p("/run/thegn-lead"))),
        |plan, path| plan.writable.push(path),
    ];
    for (index, add_path) in cases.into_iter().enumerate() {
        let mut plan = LeadMountPlan::default();
        add_path(&mut plan, bad.clone());
        let error = bwrap_argv(&plan, &[]).unwrap_err();
        assert!(error.contains("not valid UTF-8"), "case {index}: {error}");
    }
    let mut plan = LeadMountPlan::default();
    plan.file_binds.push((p("/run/x"), bad.clone()));
    assert!(bwrap_argv(&plan, &[]).is_err());
    plan.file_binds.clear();
    plan.chdir = bad;
    assert!(bwrap_argv(&plan, &[]).is_err());
}

#[test]
fn seatbelt_temp_grant_obeys_writable_path_overlaps() {
    let state_mask = p("/home/u/.local/state/thegn");
    let plan = LeadMountPlan {
        masked: vec![p("/var/run/thegn")],
        state_masked: vec![state_mask.clone()],
        masked_files: vec![p("/home/u/.claude.json")],
        ..LeadMountPlan::default()
    };
    let render = |runtime: &str, home: Option<&Path>, roots: &[PathBuf]| {
        let runtime_dir = p(runtime);
        let net = LeadSeatbeltNet {
            proxy_port: 4567,
            control_port: 4568,
            temp_dir: runtime_dir.join("tmp"),
            runtime_dir,
        };
        seatbelt_profile(
            &plan,
            &net,
            &LeadSeatbeltAliases::default(),
            home,
            roots,
            false,
        )
    };

    let unrelated_state_descendant = "/home/u/.local/state/thegn/unrelated-temp/launch-1";
    let error = render(unrelated_state_descendant, Some(Path::new("/home/u")), &[])
        .unwrap_err()
        .to_string();
    assert!(error.contains("overlaps masked state"), "{error}");
    let error = render("/home/u", Some(Path::new("/home/u/tmp")), &[])
        .unwrap_err()
        .to_string();
    assert!(error.contains("$HOME"), "{error}");
    let error = render("/home/u", Some(Path::new("/home/u/tmp/child")), &[])
        .unwrap_err()
        .to_string();
    assert!(error.contains("$HOME"), "{error}");
    assert!(
        render("/var/run/thegn", Some(Path::new("/home/u")), &[]).is_err(),
        "a temp grant beneath a control mask must be refused"
    );
    assert!(
        render("/home/u/.claude.json", Some(Path::new("/home/u")), &[]).is_err(),
        "a temp grant beneath a masked file must be refused"
    );
    let error = render(
        "/srv/repo/tmp/lead-runtime",
        Some(Path::new("/home/u")),
        &[p("/srv/repo")],
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("overlaps guarded path"), "{error}");

    let trusted_runtime = "/home/u/.local/state/thegn/lead-net/123-456-0";
    assert!(render(trusted_runtime, Some(Path::new("/home/u")), &[]).is_ok());
}

#[test]
fn seatbelt_profile_denies_login_keychain_after_writable_grants() {
    let plan = LeadMountPlan {
        masked: vec![p("/var/run"), p("/home/u/Library/Keychains")],
        writable: vec![
            p("/home/u/.local/state/thegn/lead"),
            p("/fixture/canonical-keychains/subdir"),
        ],
        chdir: p("/home/u/.local/state/thegn/lead"),
        ..LeadMountPlan::default()
    };
    let aliases = LeadSeatbeltAliases {
        paths: vec![(
            p("/home/u/Library/Keychains"),
            p("/fixture/canonical-keychains"),
        )],
    };
    let render = |deny: bool| {
        seatbelt_profile(
            &plan,
            &LeadSeatbeltNet {
                proxy_port: 4567,
                control_port: 4568,
                temp_dir: p("/tmp/lead-keychain-parent/tmp"),
                runtime_dir: p("/tmp/lead-keychain-parent"),
            },
            &aliases,
            None,
            &[],
            deny,
        )
        .unwrap()
    };
    let profile = render(true);
    lint(&profile).unwrap();
    let writable = profile
        .find("(allow file-read* file-write*\n    (subpath \"/home/u/.local/state/thegn/lead\")")
        .unwrap();
    let keychain_deny = profile
        .find("(deny file-read* file-write*\n    (subpath \"/home/u/Library/Keychains\")")
        .unwrap();
    assert!(writable < keychain_deny, "{profile}");
    assert!(profile.contains("(subpath \"/fixture/canonical-keychains\")"));
    assert!(profile.contains("(global-name \"com.apple.SecurityServer\")"));
    assert!(profile.contains("(global-name \"com.apple.securityd\")"));

    let allowed = render(false);
    assert!(!allowed.contains("com.apple.SecurityServer"));
    assert!(!allowed.contains("com.apple.securityd"));
}
