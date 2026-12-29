use std::path::Path;

#[test]
fn connect_root_matches_canonical_paths_but_preserves_registry_keys() {
    let dir = tempfile::tempdir().unwrap();
    let actual = dir.path().join("actual");
    std::fs::create_dir(&actual).unwrap();
    let workspace_alias = dir.path().join("workspace-alias");
    let worktree_alias = dir.path().join("worktree-alias");
    crate::platform::symlink_dir_for_test(&actual, &workspace_alias).unwrap();
    crate::platform::symlink_dir_for_test(&actual, &worktree_alias).unwrap();
    let canonical_actual = std::fs::canonicalize(&actual).unwrap();
    let canonical_workspace = std::fs::canonicalize(&workspace_alias).unwrap();
    let canonical_worktree = std::fs::canonicalize(&worktree_alias).unwrap();
    let root = canonical_actual.as_path();
    let cwd = actual.join("src");

    let open = vec![(
        canonical_worktree.display().to_string(),
        worktree_alias.display().to_string(),
    )];
    assert_eq!(
        crate::nav::connect_target(Some(root), Some(&cwd), &open, &[], &[]),
        Some(crate::nav::ConnectTarget::CurrentTab(0))
    );
    assert_eq!(
        crate::workspace_switch_prep::resolve_connect_tab_index(
            true,
            0,
            &open,
            &[worktree_alias.display().to_string()],
        ),
        Some(0),
        "tab revalidation follows the original group key after canonical matching"
    );

    let rows = vec![(
        canonical_worktree.display().to_string(),
        canonical_workspace.display().to_string(),
        workspace_alias.display().to_string(),
        "repo/feat".to_string(),
    )];
    let target = crate::nav::connect_target(Some(root), Some(&cwd), &[], &rows, &[]);
    assert_eq!(
        target,
        Some(crate::nav::ConnectTarget::Workspace {
            repo_path: workspace_alias.display().to_string(),
            tab: Some("repo/feat".to_string()),
        })
    );

    let workspaces = vec![(
        canonical_workspace.display().to_string(),
        workspace_alias.display().to_string(),
    )];
    assert_eq!(
        crate::nav::connect_target(
            Some(&canonical_workspace),
            Some(&cwd),
            &[],
            &[],
            &workspaces
        ),
        Some(crate::nav::ConnectTarget::Workspace {
            repo_path: workspace_alias.display().to_string(),
            tab: None,
        })
    );
    assert!(Path::new(&canonical_actual).is_absolute());
}
