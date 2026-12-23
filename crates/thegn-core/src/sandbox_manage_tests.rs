//! Tests for the pure container-management op surface. The load-bearing ones
//! are the ownership invariants (§structural): no destructive argv can be built
//! for a resource thegn does not own, and every owned-listing builder carries
//! its ownership filter.

use super::*;
use crate::sandbox::Backend;

// --- ownership: structural, not reviewed-for --------------------------------

#[test]
fn owned_container_claim_rejects_foreign_names() {
    assert!(OwnedContainer::claim("thegn-myrepo-abc").is_some());
    assert!(OwnedContainer::claim("thegn-agent-1-tgvpn").is_some());
    // Anything not in the thegn- family cannot be claimed — so no control/logs/
    // exec argv can ever be spelled for it.
    for foreign in ["postgres", "redis", "my-thegn-thing", "", "docker-proxy"] {
        assert!(
            OwnedContainer::claim(foreign).is_none(),
            "foreign `{foreign}` must not be claimable"
        );
    }
}

#[test]
fn no_control_argv_exists_for_a_foreign_container() {
    // The type system is the proof: `mgmt_control_argv` takes `&OwnedContainer`,
    // and the only constructor rejects foreign names. This test documents the
    // consequence — a foreign name yields no witness, hence no argv.
    assert!(OwnedContainer::claim("someone-elses-db").is_none());
    let ours = OwnedContainer::claim("thegn-w1").unwrap();
    for op in [
        ControlOp::Stop,
        ControlOp::Start,
        ControlOp::Restart,
        ControlOp::Remove,
        ControlOp::RemoveForce,
    ] {
        let argv = mgmt_control_argv(Backend::Docker, op, &ours).unwrap();
        // The container name is always the last arg, and it is always ours.
        assert_eq!(argv.last().unwrap(), "thegn-w1");
        assert!(is_owned_container(argv.last().unwrap()));
    }
    // A stopped-row confirmation removes without forcing; a running-row
    // confirmation uses the distinct force operation.
    let rm = mgmt_control_argv(Backend::Docker, ControlOp::Remove, &ours).unwrap();
    assert_eq!(rm, vec!["rm", "thegn-w1"]);
    let force_rm = mgmt_control_argv(Backend::Docker, ControlOp::RemoveForce, &ours).unwrap();
    assert_eq!(force_rm, vec!["rm", "-f", "thegn-w1"]);
}

#[test]
fn every_owned_volume_listing_carries_the_label_filter() {
    // The destructive path for volumes is list(label-filtered) → rm. If a
    // volume-listing builder ever omitted the filter, a foreign volume could be
    // parsed into an OwnedVolume and removed. Pin the filter on every backend
    // that supports it.
    for b in Backend::ALL {
        if let Some(argv) = mgmt_volume_list_argv(b) {
            assert!(
                argv.iter().any(|a| a == OWNED_LABEL_FILTER),
                "{b:?} volume listing missing the ownership filter: {argv:?}"
            );
        }
    }
}

#[test]
fn parse_owned_images_drops_foreign_references() {
    // A mixed `images` listing: one thegn base image, several foreign. Only the
    // owned one survives — its managed tag is the only thing rm accepts.
    let docker = concat!(
        r#"{"ID":"aaa","Repository":"localhost/thegn/base","Tag":"abc123","Size":"120MB"}"#,
        "\n",
        r#"{"ID":"bbb","Repository":"docker.io/library/postgres","Tag":"16","Size":"400MB"}"#,
        "\n",
        r#"{"ID":"ccc","Repository":"nginx","Tag":"latest","Size":"180MB"}"#,
    );
    let owned = parse_owned_images(docker);
    assert_eq!(owned.len(), 1, "only the thegn base image is owned");
    assert_eq!(owned[0].reference, "localhost/thegn/base:abc123");
    assert_eq!(owned[0].remove_ref(), "localhost/thegn/base:abc123");
    assert_eq!(owned[0].size_bytes, Some(120_000_000));
    // The rm argv targets only the owned reference, preserving foreign tags.
    let rm = mgmt_image_rm_argv(Backend::Docker, &owned[0]).unwrap();
    assert_eq!(rm, vec!["image", "rm", "localhost/thegn/base:abc123"]);
}

#[test]
fn parse_owned_images_preserves_owned_docker_tags_by_reference() {
    let docker = concat!(
        r#"{"ID":"aaa","Repository":"localhost/thegn/base","Tag":"a","Size":"120MB"}"#,
        "\n",
        r#"{"ID":"aaa","Repository":"localhost/thegn/base","Tag":"b","Size":"120MB"}"#,
    );
    let owned = parse_owned_images(docker);
    assert_eq!(owned.len(), 2);
    assert_eq!(owned[0].reference, "localhost/thegn/base:a");
    assert_eq!(owned[0].remove_ref(), "localhost/thegn/base:a");
    assert_eq!(owned[0].size_bytes, Some(120_000_000));
    assert_eq!(owned[1].reference, "localhost/thegn/base:b");
    assert_eq!(owned[1].remove_ref(), "localhost/thegn/base:b");
    assert_eq!(owned[1].size_bytes, None, "one image size is counted once");
    assert_eq!(owned_image_count(&owned), 1);
}

#[test]
fn is_owned_image_matches_only_the_managed_repo() {
    assert!(is_owned_image("localhost/thegn/base:deadbeef"));
    assert!(is_owned_image("localhost/thegn/base"));
    assert!(!is_owned_image("localhost/thegn/basefoo:1")); // not the repo
    assert!(!is_owned_image("docker.io/library/debian:stable"));
    assert!(!is_owned_image(""));
}

// --- persistent-role volume skip --------------------------------------------

#[test]
fn persistent_role_volumes_are_kept() {
    // podman-shape: Labels is a map.
    let podman = r#"[
        {"Name":"thegn-nix-store","Labels":{"thegn.managed":"true","thegn.volume.role":"thegn-nix-store"}},
        {"Name":"thegn-scratch-xyz","Labels":{"thegn.managed":"true"}}
    ]"#;
    let vols = parse_owned_volumes(podman);
    assert_eq!(vols.len(), 2);
    let warm = vols.iter().find(|v| v.name() == "thegn-nix-store").unwrap();
    assert!(warm.is_persistent(), "a role-labelled warm volume is kept");
    assert_eq!(warm.role, "thegn-nix-store");
    let scratch = vols
        .iter()
        .find(|v| v.name() == "thegn-scratch-xyz")
        .unwrap();
    assert!(
        !scratch.is_persistent(),
        "a role-less managed volume is prunable"
    );
    // Only the ephemeral one is removable.
    assert!(mgmt_volume_rm_argv(Backend::Podman, scratch).is_some());
}

#[test]
fn parse_owned_volumes_docker_label_string() {
    // docker-shape: Labels is a comma-joined string.
    let docker = concat!(
        r#"{"Name":"thegn-cargo","Labels":"thegn.managed=true,thegn.volume.role=thegn-cargo"}"#,
        "\n",
        r#"{"Name":"thegn-tmp","Labels":"thegn.managed=true"}"#,
    );
    let vols = parse_owned_volumes(docker);
    assert_eq!(vols.len(), 2);
    assert!(
        vols.iter()
            .find(|v| v.name() == "thegn-cargo")
            .unwrap()
            .is_persistent()
    );
    assert!(
        !vols
            .iter()
            .find(|v| v.name() == "thegn-tmp")
            .unwrap()
            .is_persistent()
    );
}

#[test]
fn role_is_persistent_predicate() {
    assert!(role_is_persistent("thegn-nix-store"));
    assert!(role_is_persistent("anything-nonempty"));
    assert!(!role_is_persistent(""));
    assert!(!role_is_persistent("   "));
}

// --- caps ⇔ optional ops -----------------------------------------------------

#[test]
fn manage_ops_matches_the_builders_for_every_backend() {
    for b in Backend::ALL {
        let ops = manage_ops(b);
        assert_eq!(ops.list, mgmt_list_argv(b).is_some(), "{b:?} list");
        assert_eq!(ops.stats, mgmt_stats_argv(b).is_some(), "{b:?} stats");
        assert_eq!(ops.df, mgmt_df_argv(b).is_some(), "{b:?} df");
        // logs/control need a witness; check via a claimed owned container.
        let c = OwnedContainer::claim("thegn-x").unwrap();
        assert_eq!(ops.logs, mgmt_logs_argv(b, &c, 100).is_some(), "{b:?} logs");
        assert_eq!(
            ops.control,
            mgmt_control_argv(b, ControlOp::Stop, &c).is_some(),
            "{b:?} control"
        );
        // prune ⇔ both image and volume listing available.
        assert_eq!(
            ops.prune,
            mgmt_image_list_argv(b).is_some() && mgmt_volume_list_argv(b).is_some(),
            "{b:?} prune"
        );
    }
}

#[test]
fn verified_daemon_backends_get_the_full_op_set() {
    for b in [Backend::Podman, Backend::PodmanRootful, Backend::Docker] {
        let ops = manage_ops(b);
        assert!(ops.list && ops.stats && ops.df && ops.logs && ops.control && ops.prune);
        assert_eq!(
            ops.names(),
            vec!["list", "stats", "df", "logs", "control", "prune"]
        );
    }
}

#[test]
fn manage_ops_smol_is_empty() {
    // smol is reserved: never created, so nothing to list or manage.
    assert_eq!(manage_ops(Backend::Smol), ManageOps::default());
    assert!(mgmt_list_argv(Backend::Smol).is_none());
}

#[test]
fn apple_is_list_only() {
    // Apple's `container` CLI has no `stats`/`system df` and unverified control
    // verbs — it is offered read-only listing, never a guessed destructive verb.
    let apple = manage_ops(Backend::Apple);
    assert_eq!(apple.names(), vec!["list"]);
    assert_eq!(
        mgmt_list_argv(Backend::Apple).unwrap(),
        vec!["ls", "-a", "--format", "json"]
    );
    // Non-container and reserved backends advertise nothing.
    for b in [
        Backend::Bwrap,
        Backend::Systemd,
        Backend::None,
        Backend::Wsl,
        Backend::Smol,
    ] {
        assert_eq!(manage_ops(b), ManageOps::default());
        assert!(mgmt_list_argv(b).is_none());
    }
}

// --- read-only listing dialects ---------------------------------------------

#[test]
fn list_argv_dialects() {
    assert_eq!(
        mgmt_list_argv(Backend::Podman).unwrap(),
        vec!["ps", "-a", "--format", "json"]
    );
    assert_eq!(
        mgmt_list_argv(Backend::Docker).unwrap(),
        vec!["ps", "-a", "--format", "{{json .}}"]
    );
    assert_eq!(
        mgmt_stats_argv(Backend::Podman).unwrap(),
        vec!["stats", "--no-stream", "--format", "json"]
    );
    assert_eq!(
        mgmt_df_argv(Backend::Docker).unwrap(),
        vec!["system", "df", "--format", "json"]
    );
}

#[test]
fn logs_and_exec_argv() {
    let c = OwnedContainer::claim("thegn-w1").unwrap();
    assert_eq!(
        mgmt_logs_argv(Backend::Docker, &c, 200).unwrap(),
        vec!["logs", "--tail", "200", "thegn-w1"]
    );
    assert_eq!(
        mgmt_exec_argv(Backend::Podman, &c, &["/bin/sh", "-l"]).unwrap(),
        vec!["exec", "-it", "thegn-w1", "/bin/sh", "-l"]
    );
    assert!(mgmt_exec_argv(Backend::Apple, &c, &["sh"]).is_none());
}

// --- health / running -------------------------------------------------------

#[test]
fn health_from_status() {
    assert!(container_running("Up 3 minutes"));
    assert!(container_running("running"));
    assert!(!container_running("Up 2 hours (Paused)"));
    assert!(!container_running("Up 2 hours (pAuSeD)"));
    assert!(!container_running("Exited (0) 2 hours ago"));
    assert!(!container_running("Created"));

    assert_eq!(container_health("Up 3 minutes (healthy)"), Health::Healthy);
    assert_eq!(
        container_health("Up 1 second (health: starting)"),
        Health::Starting
    );
    assert_eq!(
        container_health("Up 5 minutes (unhealthy)"),
        Health::Unhealthy
    );
    assert_eq!(container_health("Up 5 minutes"), Health::None);
    assert_eq!(container_health("Exited (137) 1 hour ago"), Health::Stopped);
    assert_eq!(container_health("Up 2 hours (Paused)"), Health::Paused);
    assert_eq!(container_health("Up 2 hours (pAuSeD)"), Health::Paused);
    // podman and Apple report a paused container by its bare state; it must
    // not roll up to `Stopped`, which would put it in a prune plan.
    assert!(!container_running("Paused"));
    assert_eq!(container_health("Paused"), Health::Paused);
    assert_eq!(container_health(" paused "), Health::Paused);
    assert_eq!(Health::Paused.label(), "paused");
    assert_eq!(Health::Healthy.label(), "healthy");
    assert_eq!(Health::Stopped.label(), "stopped");
}

#[test]
fn disk_usage_addition_and_footprint_total_saturate() {
    let mut usage = DiskUsage {
        images: (u64::MAX, u64::MAX),
        containers: (u64::MAX, u64::MAX),
        volumes: (u64::MAX, u64::MAX),
    };
    usage.saturating_add(DiskUsage {
        images: (1, 1),
        containers: (1, 1),
        volumes: (1, 1),
    });
    assert_eq!(
        usage,
        DiskUsage {
            images: (u64::MAX, u64::MAX),
            containers: (u64::MAX, u64::MAX),
            volumes: (u64::MAX, u64::MAX),
        }
    );
    assert_eq!(
        ContainerFootprint {
            disk: DiskUsage {
                images: (0, u64::MAX),
                containers: (0, 1),
                volumes: (0, 1),
            },
            ..ContainerFootprint::default()
        }
        .total_bytes(),
        u64::MAX
    );
}

#[test]
fn footprint_merges_backend_df_results_with_saturation() {
    let mut footprint = ContainerFootprint::default();
    footprint.add_disk_usage(DiskUsage {
        images: (u64::MAX, u64::MAX),
        containers: (1, u64::MAX),
        volumes: (0, 7),
    });
    footprint.add_disk_usage(DiskUsage {
        images: (2, 9),
        containers: (3, 1),
        volumes: (4, 8),
    });
    assert_eq!(footprint.disk.images, (u64::MAX, u64::MAX));
    assert_eq!(footprint.disk.containers, (4, u64::MAX));
    assert_eq!(footprint.disk.volumes, (4, 15));
    assert_eq!(footprint.total_bytes(), u64::MAX);
}

// --- size parsing / formatting ----------------------------------------------

#[test]
fn size_parse_and_format() {
    assert_eq!(parse_size_bytes("0B"), Some(0));
    assert_eq!(parse_size_bytes("120MB"), Some(120_000_000));
    assert_eq!(parse_size_bytes("1.2GB"), Some(1_200_000_000));
    assert_eq!(parse_size_bytes("512kB"), Some(512_000));
    assert_eq!(parse_size_bytes("12MiB"), Some(12 * 1024 * 1024));
    assert_eq!(
        parse_size_bytes("1.5 GiB"),
        Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64)
    );
    assert_eq!(parse_size_bytes(""), None);
    assert_eq!(parse_size_bytes("notasize"), None);
    assert_eq!(parse_size_bytes("10ZB"), None); // unknown unit

    assert_eq!(human_bytes(0), "0 B");
    assert_eq!(human_bytes(999), "999 B");
    assert_eq!(human_bytes(1_500), "1.5 kB");
    assert_eq!(human_bytes(1_200_000_000), "1.2 GB");
}

#[test]
fn human_bytes_steps_up_when_rounding_reaches_the_next_unit() {
    // 999_999 B is 999.999 kB, which one decimal rounds to "1000.0 kB".
    assert_eq!(human_bytes(999_999), "1.0 MB");
    assert_eq!(human_bytes(999_999_999), "1.0 GB");
    assert_eq!(human_bytes(999_900), "999.9 kB");
    assert_eq!(human_bytes(1_000), "1.0 kB");
}

#[test]
fn footprint_total_saturates_on_absurd_engine_sizes() {
    // `parse_size_bytes` saturates a huge engine string to u64::MAX; summing
    // that with any other row must not overflow (panic in debug, wrap in release).
    let huge = parse_size_bytes("99999999999999999999TB").expect("parses");
    assert_eq!(huge, u64::MAX);
    let fp = ContainerFootprint {
        disk: DiskUsage {
            images: (1, huge),
            containers: (1, 5),
            volumes: (1, 7),
        },
        ..ContainerFootprint::default()
    };
    assert_eq!(fp.total_bytes(), u64::MAX);
}

// --- system df parsing ------------------------------------------------------

#[test]
fn system_df_podman_array_shape() {
    // podman: array of {Type, Total, Size (int bytes)}.
    let podman = r#"[
        {"Type":"Images","Total":4,"Active":2,"Size":536870912,"Reclaimable":"..."},
        {"Type":"Containers","Total":3,"Active":1,"Size":1048576},
        {"Type":"Local Volumes","Total":2,"Active":2,"Size":104857600}
    ]"#;
    let du = parse_system_df(podman);
    assert_eq!(du.images, (4, 536_870_912));
    assert_eq!(du.containers, (3, 1_048_576));
    assert_eq!(du.volumes, (2, 104_857_600));
}

#[test]
fn system_df_docker_ndjson_shape() {
    // docker: NDJSON of {Type, TotalCount, Size ("human")}.
    let docker = concat!(
        r#"{"Type":"Images","TotalCount":5,"Size":"1.2GB","Reclaimable":"400MB"}"#,
        "\n",
        r#"{"Type":"Containers","TotalCount":2,"Size":"12MB"}"#,
        "\n",
        r#"{"Type":"Local Volumes","TotalCount":1,"Size":"512MB"}"#,
    );
    let du = parse_system_df(docker);
    assert_eq!(du.images, (5, 1_200_000_000));
    assert_eq!(du.containers, (2, 12_000_000));
    assert_eq!(du.volumes, (1, 512_000_000));
}

#[test]
fn system_df_garbage_degrades_to_zero() {
    assert_eq!(parse_system_df("not json"), DiskUsage::default());
    assert_eq!(parse_system_df(""), DiskUsage::default());
    // A row with an unknown Type is ignored, not an error.
    assert_eq!(
        parse_system_df(r#"[{"Type":"Build Cache","Total":9,"Size":1}]"#),
        DiskUsage::default()
    );
}

#[test]
fn image_reference_from_podman_names_array() {
    let podman = r#"[
        {"Id":"deadbeef","Names":["localhost/thegn/base:abc"],"Size":120000000},
        {"Id":"cafef00d","Names":["docker.io/library/redis:7"],"Size":40000000}
    ]"#;
    let owned = parse_owned_images(podman);
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].reference, "localhost/thegn/base:abc");
    assert_eq!(owned[0].remove_ref(), "localhost/thegn/base:abc");
    assert_eq!(owned[0].size_bytes, Some(120_000_000));
}

#[test]
fn podman_image_with_several_names_yields_every_owned_tag_once_sized() {
    // podman lists ONE row per image with every tag in `Names`. A managed tag
    // after a foreign one, or a second managed tag, must still reach prune;
    // the foreign tag must not; the size is counted once.
    let podman = r#"[
        {"Id":"deadbeef","Names":["docker.io/me/fork:1","localhost/thegn/base:abc","localhost/thegn/base:def"],"Size":120000000}
    ]"#;
    let owned = parse_owned_images(podman);
    let refs: Vec<&str> = owned.iter().map(OwnedImage::remove_ref).collect();
    assert_eq!(
        refs,
        vec!["localhost/thegn/base:abc", "localhost/thegn/base:def"]
    );
    assert_eq!(owned[0].size_bytes, Some(120_000_000));
    assert_eq!(owned[1].size_bytes, None);
    assert_eq!(owned_image_count(&owned), 1);
}

#[test]
fn owned_label_constants_are_stable() {
    // These strings are matched by the engine and by provisioning; a rename is a
    // breaking change to the owned estate.
    assert_eq!(OWNED_LABEL, "thegn.managed=true");
    assert_eq!(OWNED_LABEL_FILTER, "label=thegn.managed=true");
    assert_eq!(VOLUME_ROLE_LABEL, "thegn.volume.role");
    assert_eq!(ControlOp::Stop.label(), "stop");
    assert_eq!(ControlOp::Remove.label(), "remove");
}

#[test]
fn plan_gc_never_removes_unlabelled_or_foreign() {
    let active = vec!["/wt/live".to_string()];
    let own_dead = crate::sandbox::container_name("/wt/dead");
    let foreign_dead = "thegn-other-dead".to_string();
    let unlabelled = "thegn-foo".to_string();
    let live_own = crate::sandbox::container_name("/wt/live");
    let all = vec![
        own_dead.clone(),
        foreign_dead.clone(),
        unlabelled.clone(),
        live_own.clone(),
    ];
    let mine = vec![own_dead.clone(), live_own.clone()];
    let labelled = vec![own_dead.clone(), "thegn-other-dead".to_string()];

    let plan = plan_gc(&active, &all, Some(&mine), Some(&labelled));

    assert_eq!(plan.remove, vec![own_dead]);
    assert_eq!(plan.unverified, vec![unlabelled]);
    assert!(!plan.remove.contains(&live_own));
    assert!(!plan.remove.contains(&foreign_dead));
}

#[test]
fn plan_gc_without_owner_listing_removes_nothing() {
    let active = vec!["/wt/live".to_string()];
    let all = vec![
        crate::sandbox::container_name("/wt/dead"),
        crate::sandbox::container_name("/wt/live"),
    ];

    let plan = plan_gc(&active, &all, None, None);

    assert!(plan.remove.is_empty());
    assert_eq!(
        plan.unverified,
        vec![crate::sandbox::container_name("/wt/dead")]
    );
}

#[test]
fn plan_gc_quarantines_legacy_names_for_explicit_migration() {
    let active = Vec::new();
    let all = vec!["thegn-present".to_string()];
    let mine = vec!["thegn-present".to_string(), "thegn-absent".to_string()];

    let plan = plan_gc(&active, &all, Some(&mine), Some(&mine));

    assert!(plan.remove.is_empty());
    assert_eq!(plan.unverified, vec!["thegn-present"]);
}

#[test]
fn owner_identity_is_stable_and_distinct() {
    use std::path::Path;

    let profile_root = Path::new("/tmp/thegn-root");
    let state_home = Path::new("/tmp/thegn-state");
    let identity = owner_identity_for("default", profile_root, state_home);
    assert_eq!(
        identity,
        owner_identity_for("default", profile_root, state_home)
    );
    assert!(identity.starts_with("default."));
    let (profile, hash) = identity.split_once('.').unwrap();
    assert_eq!(profile, "default");
    assert_eq!(hash.len(), 16);
    assert!(
        hash.bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_ne!(
        identity,
        owner_identity_for("other", profile_root, state_home)
    );
    assert_ne!(
        identity,
        owner_identity_for("default", Path::new("/tmp/other-root"), state_home)
    );
    assert_ne!(
        identity,
        owner_identity_for("default", profile_root, Path::new("/tmp/other-state"))
    );
    assert!(owner_identity_for("", profile_root, state_home).starts_with("default."));
    assert!(owner_identity_for("!!!", profile_root, state_home).starts_with("default."));
    assert!(owner_identity_for("My Profile", profile_root, state_home).starts_with("my-profile."));
}

#[test]
fn gc_owner_argv_only_for_filter_verified_backends() {
    let identity = owner_identity_for(
        "default",
        std::path::Path::new("/tmp/thegn-root"),
        std::path::Path::new("/tmp/thegn-state"),
    );
    let expected = vec![
        "ps".to_string(),
        "-a".to_string(),
        "--filter".to_string(),
        format!("label=thegn.owner={identity}"),
        "--format".to_string(),
        "{{.Names}}".to_string(),
    ];
    for backend in [Backend::Podman, Backend::PodmanRootful, Backend::Docker] {
        assert_eq!(
            gc_owned_list_argv(backend, &identity),
            Some(expected.clone())
        );
        assert_eq!(
            gc_labelled_list_argv(backend),
            Some(vec![
                "ps".into(),
                "-a".into(),
                "--filter".into(),
                "label=thegn.owner".into(),
                "--format".into(),
                "{{.Names}}".into(),
            ])
        );
    }
    for backend in [Backend::Apple, Backend::Smol, Backend::Bwrap, Backend::None] {
        assert_eq!(gc_owned_list_argv(backend, &identity), None);
        assert_eq!(gc_labelled_list_argv(backend), None);
    }
}

#[test]
fn owner_label_arg_has_the_key() {
    assert!(owner_label_arg().starts_with("thegn.owner="));
}

#[test]
fn suffix_like_live_main_container_is_never_removed() {
    let active = vec!["/w/foo-tgagent".into(), "/w/bar-tgvpn".into()];
    let foo = crate::sandbox::container_name("/w/foo-tgagent");
    let bar = crate::sandbox::container_name("/w/bar-tgvpn");
    let all = vec![foo.clone(), bar.clone()];
    let plain = plan_gc(&active, &all, Some(&all), Some(&all));
    assert!(
        plain.remove.is_empty(),
        "the name rule keeps suffix-like live main containers (THE-513f)"
    );

    let plan = refine_gc_plan(
        GcPlan {
            remove: all.clone(),
            unverified: Vec::new(),
        },
        &active,
        &mut |name| {
            let path = if name == foo.as_str() {
                b"/w/foo-tgagent".as_slice()
            } else {
                b"/w/bar-tgvpn".as_slice()
            };
            Some((MAIN_ROLE.to_string(), worktree_label_value(path)))
        },
    );

    assert!(plan.remove.is_empty());
    assert!(plan.unverified.is_empty());
}

#[test]
fn dead_labelled_container_is_removed_and_legacy_is_quarantined() {
    let plan = GcPlan {
        remove: vec!["thegn-dead".into(), "thegn-legacy".into()],
        unverified: Vec::new(),
    };
    let refined = refine_gc_plan(plan, &[], &mut |name| {
        if name == "thegn-dead" {
            Some((MAIN_ROLE.into(), worktree_label_value(b"/w/gone")))
        } else {
            Some((String::new(), String::new()))
        }
    });

    assert_eq!(refined.remove, vec!["thegn-dead"]);
    assert_eq!(refined.unverified, vec!["thegn-legacy"]);
}

#[test]
fn ambiguous_or_unreadable_labels_are_kept_and_surfaced() {
    let valid = worktree_label_value(b"/w/path");
    let cases = [
        ("thegn-no-worktree", Some((MAIN_ROLE.into(), String::new()))),
        ("thegn-no-role", Some((String::new(), valid.clone()))),
        ("thegn-sidecar", Some(("sidecar".into(), valid.clone()))),
        (
            "thegn-malformed",
            Some((MAIN_ROLE.into(), "not-a-digest".into())),
        ),
        ("thegn-unreadable", None),
    ];
    for (name, labels) in cases {
        let plan = GcPlan {
            remove: vec![name.into()],
            unverified: Vec::new(),
        };
        let refined = refine_gc_plan(plan, &[], &mut |_| labels.clone());
        assert!(refined.remove.is_empty(), "{name}");
        assert_eq!(refined.unverified, vec![name], "{name}");
    }
}

#[test]
fn label_verdict_table() {
    use std::collections::HashSet;

    let live_label = worktree_label_value(b"/w/live");
    let active = HashSet::from([live_label.clone()]);
    let dead_label = worktree_label_value(b"/w/dead");
    let malformed_label = format!("v1-{}", "g".repeat(32));
    let cases = [
        ("", "", LabelVerdict::Legacy),
        (MAIN_ROLE, live_label.as_str(), LabelVerdict::Live),
        (MAIN_ROLE, dead_label.as_str(), LabelVerdict::Dead),
        (MAIN_ROLE, "", LabelVerdict::Ambiguous),
        ("", live_label.as_str(), LabelVerdict::Ambiguous),
        ("sidecar", live_label.as_str(), LabelVerdict::Ambiguous),
        (MAIN_ROLE, "not-a-digest", LabelVerdict::Ambiguous),
        (MAIN_ROLE, "v1-short", LabelVerdict::Ambiguous),
        (MAIN_ROLE, malformed_label.as_str(), LabelVerdict::Ambiguous),
    ];
    for (role, worktree, expected) in cases {
        assert_eq!(label_verdict(role, worktree, &active), expected);
    }
}

#[test]
fn worktree_label_value_is_versioned_and_path_exact() {
    let value = worktree_label_value(b"/w/a");
    assert!(value.starts_with("v1-"));
    assert_eq!(value.len(), 35);
    assert_eq!(value, worktree_label_value(b"/w/a"));
    assert_ne!(value, worktree_label_value(b"/w/a/"));
    assert_ne!(value, worktree_label_value(b"/w/A"));
}
