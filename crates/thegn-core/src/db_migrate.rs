//! Legacy one-shot schema migrations extracted from `db.rs` (pinned by the
//! keep-god-files-flat guidance). These run inside [`crate::db::Db`]'s `init()` ladder and
//! are exercised by the ladder tests in `db.rs`.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params, types::ValueRef};

const V69_WORKTREE_INSTANCES_TABLE_DDL: &str = "CREATE TABLE worktree_instances (
           instance_id       BLOB NOT NULL PRIMARY KEY CHECK(length(instance_id)=32),
           generation        BLOB NOT NULL CHECK(length(generation)=16),
           repo_id           BLOB NOT NULL CHECK(length(repo_id)=32),
           common_dir        BLOB NOT NULL,
           admin_id          BLOB NOT NULL,
           branch_ref        BLOB,
           path              BLOB NOT NULL,
           owner             BLOB NOT NULL,
           state             TEXT NOT NULL CHECK(state IN ('verified','legacy','quarantined','split')),
           quarantine_reason TEXT,
           operation_revision INTEGER NOT NULL DEFAULT 0 CHECK(operation_revision >= 0),
           created_at        INTEGER NOT NULL
         );";

const V69_WORKTREE_INSTANCES_SUPPORT_INDEXES_DDL: &str =
    "CREATE INDEX IF NOT EXISTS idx_worktree_instances_path
           ON worktree_instances(path, created_at, instance_id);
         CREATE INDEX IF NOT EXISTS idx_worktree_instances_repo_admin
           ON worktree_instances(repo_id, admin_id, created_at, instance_id);
         CREATE INDEX IF NOT EXISTS idx_worktree_instances_repo
           ON worktree_instances(repo_id, created_at);
         CREATE INDEX IF NOT EXISTS idx_worktree_instances_state
           ON worktree_instances(state, created_at);";

impl crate::db::Db {
    /// The on-disk schema version when it is newer than this build understands,
    /// else `None`. Data the newer build wrote under tables/columns this build
    /// doesn't know about may be invisible; the host surfaces a warning once.
    pub fn schema_mismatch(&self) -> Option<i64> {
        self.schema_mismatch
    }
}

/// Classify the on-disk `user_version` against `current` (this build's
/// [`crate::db::SCHEMA_VERSION`]): `Some(on_disk)` when the DB was written by a
/// newer-schema build (a different branch sharing the file), else `None`.
/// Pure classifier — the caller (e.g. `crate::db::Db::init`) is responsible
/// for emitting the once-per-process warning.
pub(crate) fn detect_newer_schema(on_disk: i64, current: i64) -> Option<i64> {
    (on_disk > current).then_some(on_disk)
}

/// Split a legacy v4/v5 tab name into its worktree-group base and page number:
/// `"app/feat ·3"` → `("app/feat", Some(3))`, `"app/feat"` → `("app/feat", None, None)`.
pub(crate) fn split_page_suffix(name: &str) -> (&str, Option<u32>) {
    if let Some((base, page)) = name.rsplit_once(" ·")
        && !base.is_empty()
        && let Ok(n) = page.parse::<u32>()
    {
        return (base, Some(n));
    }
    (name, None)
}

/// v5 → v6: transform the flat `tab_layout` (one row per worktree, extra pages
/// as " ·N" name suffixes) into `tab_groups` + `group_tabs`, remap each
/// session's `session_state.active_tab` from a tab name to its group name, and
/// drop the legacy table. Runs in one transaction; on failure the legacy table
/// (and the old active markers) survive untouched and the host boots with a
/// fresh layout — the next open retries.
pub(crate) fn migrate_tab_layout_v6(conn: &Connection) {
    let has_legacy = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='tab_layout'",
            [],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some();
    if !has_legacy {
        return;
    }
    let run = || -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        struct Legacy {
            session: String,
            name: String,
            kind: String,
            worktree: String,
            pane_tree: String,
            focused: i64,
        }
        let legacy: Vec<Legacy> = {
            let mut stmt = tx.prepare(
                "SELECT session_name, tab_name, kind, worktree, pane_tree, focused_pane
                   FROM tab_layout ORDER BY session_name, ordinal",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(Legacy {
                    session: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    kind: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    worktree: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    pane_tree: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    focused: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                })
            })?;
            // A row that fails to decode aborts the transaction (keeping the
            // legacy table via the warn path below) rather than being silently
            // skipped and then lost to `DROP TABLE tab_layout`.
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        // Group rows by (session, base name) preserving first-seen order; track
        // each tab's original full name so active markers can be remapped.
        struct Group {
            session: String,
            name: String,
            kind: String,
            worktree: String,
            tabs: Vec<(String, String, i64)>, // (orig full name, pane_tree, focused)
        }
        let mut groups: Vec<Group> = Vec::new();
        for row in legacy {
            if row.name.is_empty() {
                continue;
            }
            let (base, _) = split_page_suffix(&row.name);
            let kind = if row.kind == "home" { "home" } else { "branch" };
            let g = match groups
                .iter_mut()
                .find(|g| g.session == row.session && g.name == base)
            {
                Some(g) => g,
                None => {
                    groups.push(Group {
                        session: row.session.clone(),
                        name: base.to_string(),
                        kind: kind.to_string(),
                        worktree: String::new(),
                        tabs: Vec::new(),
                    });
                    groups.last_mut().expect("just pushed")
                }
            };
            if g.worktree.is_empty() && !row.worktree.is_empty() {
                g.worktree = row.worktree.clone();
            }
            g.tabs.push((row.name, row.pane_tree, row.focused));
        }

        let mut ordinal_in: std::collections::HashMap<String, i64> = Default::default();
        // Each session's recorded active TAB name, read once before any remap:
        // the loop below rewrites `session_state.active_tab` to a GROUP name,
        // and re-reading it per group would match that group name against a
        // later group's tab names (`"a ·2"` is both a group and a tab of `"a"`).
        let mut active_names: std::collections::HashMap<String, Option<String>> =
            Default::default();
        for g in &groups {
            if active_names.contains_key(&g.session) {
                continue;
            }
            let name: Option<String> = tx
                .query_row(
                    "SELECT active_tab FROM session_state WHERE session_name=?1",
                    params![g.session],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            active_names.insert(g.session.clone(), name);
        }
        for g in &groups {
            let ord = ordinal_in.entry(g.session.clone()).or_insert(0);
            // The group's active tab: the session's recorded active tab name if
            // it lives in this group, else the first tab.
            let active_name: Option<String> = active_names.get(&g.session).cloned().flatten();
            let active_idx = active_name
                .as_deref()
                .and_then(|an| g.tabs.iter().position(|(orig, _, _)| orig == an))
                .unwrap_or(0) as i64;
            tx.execute(
                "INSERT OR REPLACE INTO tab_groups
                   (session_name, name, kind, worktree, ordinal, active_tab)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![g.session, g.name, g.kind, g.worktree, *ord, active_idx],
            )?;
            *ord += 1;
            for (i, (_, pane_tree, focused)) in g.tabs.iter().enumerate() {
                tx.execute(
                    "INSERT OR REPLACE INTO group_tabs
                       (session_name, group_name, ordinal, title, pane_tree, focused_pane)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        g.session,
                        g.name,
                        i as i64,
                        (i + 1).to_string(),
                        pane_tree,
                        focused
                    ],
                )?;
            }
            // Remap the session's active marker from tab name to group name.
            if let Some(an) = active_name.as_deref()
                && g.tabs.iter().any(|(orig, _, _)| orig == an)
            {
                tx.execute(
                    "UPDATE session_state SET active_tab=?2 WHERE session_name=?1",
                    params![g.session, g.name],
                )?;
            }
        }
        tx.execute("DROP TABLE tab_layout", [])?;
        tx.commit()?;
        Ok(())
    };
    if let Err(e) = run() {
        tracing::warn!(target: "thegn::db", error = %e, "v6 tab_layout migration failed; keeping legacy table");
    }
}

/// The additive schema-evolution ladder: columns and tables bolted onto a
/// pre-existing DB in place (every statement idempotent / ignored when
/// already applied), so upgrades never reset user data. Called from
/// `Db::init` after the base CREATEs.
pub(crate) fn additive_schema(conn: &Connection) -> Result<()> {
    // v144: value-free credential inventory, lease metadata, and audit history.
    // Secret material has no column in any of these tables.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS credentials (
           id TEXT PRIMARY KEY,
           kind TEXT NOT NULL,
           label TEXT NOT NULL,
           secret_ref TEXT,
           scope_json TEXT NOT NULL DEFAULT '{}',
           expires_at INTEGER,
           verified_at INTEGER,
           health TEXT NOT NULL DEFAULT 'unknown',
           origin TEXT NOT NULL DEFAULT 'projection'
         );
         CREATE TABLE IF NOT EXISTS credential_leases (
           id TEXT PRIMARY KEY,
           credential_id TEXT NOT NULL,
           worktree TEXT,
           sandbox TEXT,
           scope_json TEXT NOT NULL DEFAULT '{}',
           issued_at INTEGER NOT NULL,
           expires_at INTEGER,
           revoked_at INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_credential_leases_live
           ON credential_leases(credential_id, expires_at) WHERE revoked_at IS NULL;
         CREATE TABLE IF NOT EXISTS credential_audit (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           at INTEGER NOT NULL,
           actor TEXT NOT NULL,
           action TEXT NOT NULL,
           credential_id TEXT,
           worktree TEXT,
           sandbox TEXT,
           outcome TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_credential_audit_time
           ON credential_audit(at DESC, id DESC);",
    )?;
    // v131: `has_notification` checks this exact pair when deduplicating a
    // source notification. The base schema only runs on full initialization;
    // keep this in the additive migration for existing state databases.
    conn.execute_batch(
        r#"CREATE INDEX IF NOT EXISTS idx_notifications_kind_issue_id
           ON notifications (kind, issue_id)"#,
    )?;
    // v134: local cache of PR file review progress. GitHub remains the shared
    // authority when available; an empty table preserves the pre-feature view.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_file_views (
           worktree TEXT NOT NULL,
           pr_number INTEGER NOT NULL CHECK(pr_number > 0),
           file_path TEXT NOT NULL,
           viewed_at INTEGER NOT NULL,
           PRIMARY KEY (worktree, pr_number, file_path)
         );",
    )?;
    // Additive: a pre-existing v3 worktrees table predates the remote-worktree
    // `location` column. Add it in place (ignored if already present) so local
    // worktree history survives — no full migration/reset needed.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE worktrees ADD COLUMN location TEXT", []);
    // Additive: running-pin set per session (JSON), so the native host can
    // resurrect strip/float pins (the pin supervisor re-launches them).
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE session_state ADD COLUMN pin_state TEXT", []);
    // Additive: a workspace's kind — "repo" (a git repo) or "dir" (a plain
    // non-git directory). Defaults keep every pre-existing workspace a repo.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE workspaces ADD COLUMN kind TEXT DEFAULT 'repo'",
        [],
    );
    // v8: a persistent per-worktree sort key — the single source of truth
    // for sidebar order (loaded + unloaded). Additive; backfilled below.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE worktrees ADD COLUMN position INTEGER", []);
    // v14: per-leaf working directories (JSON map of pane id → cwd) so
    // resurrected panes respawn where they last were, not at the worktree
    // root. Additive; absent/NULL on pre-v14 rows = no cwd hints.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE group_tabs ADD COLUMN pane_cwds TEXT", []);
    // v15: per-leaf last foreground command (JSON map of pane id →
    // {argv, cwd}) so a resurrected/crashed pane can offer to relaunch the
    // program it was running. Additive; absent/NULL on pre-v15 rows = none.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE group_tabs ADD COLUMN pane_cmds TEXT", []);
    // v23: per-leaf provider exec session (JSON map of pane id →
    // {provider, id, session}) so a native-exec pane reattaches to its live
    // remote session on restart. Additive; absent/NULL on pre-v23 rows = none.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE group_tabs ADD COLUMN pane_sessions TEXT", []);
    // v26: warm spare-sandbox pool. `pool_spares` tracks pre-provisioned,
    // UNCLAIMED sandboxes per (repo, env) so a new worktree opens instantly by
    // claiming one; `pool_targets` is the runtime +/- override of the configured
    // `[lifecycle.pool]` size; `worktrees.provider_sandbox_id` binds a worktree
    // to the spare it claimed (overrides the derived sandbox name).
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS pool_spares (
           sandbox_name  TEXT PRIMARY KEY,
           repo_path     TEXT NOT NULL,
           env_name      TEXT NOT NULL,
           state         TEXT NOT NULL,
           checkpoint_id TEXT,
           lock_hash     TEXT,
           created_at    INTEGER NOT NULL,
           updated_at    INTEGER NOT NULL
         )",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS pool_targets (
           repo_path TEXT NOT NULL,
           env_name  TEXT NOT NULL,
           target    INTEGER NOT NULL,
           PRIMARY KEY (repo_path, env_name)
         )",
        [],
    );
    // v39: worktrees whose provider compute was (or is being) snapshot-then-
    // destroyed. Intent-ordered like the VPS ledger: 'capturing' BEFORE the
    // capture starts, 'hibernated' only after the snapshot verified into the
    // [lifecycle.snapshot] store (then destroy), 'restoring' while a re-open
    // replays it. A 'hibernated' row + a live instance means a crash
    // interrupted the destroy — the hibernator re-verifies and finishes.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS worktree_hibernations (
           worktree_path TEXT PRIMARY KEY,
           repo_path     TEXT NOT NULL,
           env_name      TEXT NOT NULL,
           sandbox_name  TEXT NOT NULL,
           snapshot_id   TEXT NOT NULL,
           head          TEXT,
           state         TEXT NOT NULL,
           created_at    INTEGER NOT NULL,
           updated_at    INTEGER NOT NULL
         )",
        [],
    );
    // v139: keep provider snapshot records distinct from live-pane suspension
    // intents. Existing rows become snapshots via the column default; propagate
    // failures so init cannot stamp a schema missing the identity fence.
    migrate_hibernations_v139(conn)?;
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE worktrees ADD COLUMN provider_sandbox_id TEXT",
        [],
    );
    // Backfill any unset positions deterministically by creation order
    // (path as the tie-breaker), giving pre-v8 worktrees a stable,
    // stable order on first launch after upgrade. New registrations are then
    // inserted before the existing workspace sequence.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "UPDATE worktrees SET position = (
             SELECT COUNT(*) FROM worktrees AS w2
             WHERE (w2.created_at, w2.worktree) < (worktrees.created_at, worktrees.worktree)
         ) WHERE position IS NULL",
        [],
    );
    // v16: a persistent per-workspace sort key — the source of truth for
    // sidebar workspace order (was `last_active DESC`). Additive; backfilled
    // below.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE workspaces ADD COLUMN position INTEGER", []);
    // Backfill from the prior recency order: position 0 = most-recently
    // active (recency is DESC, hence `>` here vs the worktrees' `<`), with
    // repo_path as the collision-free tie-breaker. Runs once: after this
    // every row has a position, and `put_workspace` assigns MAX+1.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "UPDATE workspaces SET position = (
             SELECT COUNT(*) FROM workspaces AS w2
             WHERE (w2.last_active, w2.repo_path) > (workspaces.last_active, workspaces.repo_path)
         ) WHERE position IS NULL",
        [],
    );

    // v17: folders table and worktrees.folder_id
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS folders (
            folder_id INTEGER PRIMARY KEY,
            repo_path TEXT NOT NULL REFERENCES workspaces(repo_path) ON DELETE CASCADE,
            name TEXT NOT NULL,
            position INTEGER NOT NULL,
            created_at INTEGER NOT NULL
         )",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS terminals (
          id                INTEGER PRIMARY KEY AUTOINCREMENT,
          name              TEXT    NOT NULL UNIQUE,
          kind              TEXT    NOT NULL,
          connection_string TEXT    NOT NULL,
          folder_id         INTEGER,
          created_at        INTEGER NOT NULL,
          last_active       INTEGER NOT NULL,
          position          INTEGER NOT NULL DEFAULT 0,
          sandbox_backend   TEXT,
          env_name          TEXT
        )",
        [],
    );
    // Per-terminal sandbox + env for DBs created before these columns existed
    // (additive, branch-merge-safe — no version bump; the ALTER is a no-op once
    // the column exists). A local terminal can launch wrapped in a sandbox /
    // named env just like a worktree pane.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE terminals ADD COLUMN sandbox_backend TEXT", []);
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE terminals ADD COLUMN env_name TEXT", []);
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE worktrees ADD COLUMN folder_id INTEGER", []);
    // Observed containment — what the last launch ACTUALLY entered, as derived
    // from its argv (`sandbox_truth`). Separate from `sandbox_backend`, which is
    // the user's PICK and stays a deliberate-override store driving
    // re-resolution: writing the observed value there would make the chip honest
    // and then lose the pick, so a user who later started their runtime would
    // silently get host shells forever. Display reads THIS column; resolution
    // reads the other. NULL = never launched, which displays as nothing rather
    // than as a guess. Additive, no version bump (same contract as above).
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE terminals ADD COLUMN observed_backend TEXT", []);
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE worktrees ADD COLUMN observed_backend TEXT", []);
    // v21: per-worktree ingress shares (`[share]`). A worktree can expose
    // several ports, so the key is (worktree, local_port). Additive; a row
    // is the resurrection record for a tunnel the host respawns on restart.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS shares (
          worktree   TEXT    NOT NULL,
          local_port INTEGER NOT NULL,
          provider   TEXT    NOT NULL,
          public_url TEXT,
          state      TEXT    NOT NULL,
          created_at INTEGER NOT NULL,
          PRIMARY KEY (worktree, local_port)
        )",
        [],
    );
    // v23: auto port forwards (`[forward]`). A worktree can forward several
    // ports, so the key is (worktree, container_port). Additive; a row is the
    // resurrection record so the host re-detects forwards on restart.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS forwards (
          worktree       TEXT    NOT NULL,
          container_port INTEGER NOT NULL,
          host_port      INTEGER NOT NULL,
          url            TEXT    NOT NULL,
          created_at     INTEGER NOT NULL,
          PRIMARY KEY (worktree, container_port)
        )",
        [],
    );
    // v18: the named execution environment selected per workspace/worktree
    // (`[env.<name>]`). Additive; absent/NULL = inherit the next layer down
    // (worktree → workspace → repo `.thegn.*` → global default → default).
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE workspaces ADD COLUMN env_name TEXT", []);
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE worktrees ADD COLUMN env_name TEXT", []);
    // v27: persisted vim-style registers (Phase 3 of time-travel-replay).
    // Additive; keyed by the single-char register id. The `"+` clipboard
    // register is volatile and never written here.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS registers (
          name       TEXT PRIMARY KEY,
          value      BLOB NOT NULL,
          updated_at INTEGER NOT NULL
        )",
        [],
    );
    // v29: per-leaf captured scrollback tail (JSON map of pane id → text) so a
    // resurrected pane repaints its recent history. Additive; NULL pre-v29.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE group_tabs ADD COLUMN scrollback_snapshot TEXT",
        [],
    );
    // v32: trust-on-first-use approvals for a repo `.thegn.*` overlay's
    // gated sandbox requests (mounts/scripts/image/…). One row per approved
    // request, keyed by (repo_root, canonical request JSON) — the canonical
    // string is the security match key, so a later edit to the requested set
    // re-prompts. `request_id` is a short display handle only. See
    // `crate::config_resolve` / `crate::repo_trust`.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS repo_trust (
          repo_root    TEXT NOT NULL,
          request_id   TEXT NOT NULL,
          request_json TEXT NOT NULL,
          decision     TEXT NOT NULL,
          decided_at   INTEGER NOT NULL,
          PRIMARY KEY (repo_root, request_json)
        )",
        [],
    );
    // v33: zones — a named group of workspaces inside a profile providing a
    // soft, concurrent firewall (credential sub-vault + egress/budget ceilings).
    // Membership is a nullable `workspaces.zone_id` (NULL = unzoned); exclusive
    // by construction (one column, not a join table). Policy lives in config
    // (`[zone.<name>]`); the DB owns existence + membership. See `crate::zone`.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS zones (
          zone_id    INTEGER PRIMARY KEY,
          name       TEXT NOT NULL UNIQUE,
          created_at INTEGER NOT NULL
        )",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE workspaces ADD COLUMN zone_id INTEGER", []);
    // v44: the queued worktree's location (mirrored from `worktrees.location`)
    // so a cross-host merge-queue drain can attribute a row to a host and decide
    // whether the branch tip must be fetched into the target store. Additive;
    // NULL on pre-v44 rows = treated as local (same store as the target).
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE merge_queue ADD COLUMN location TEXT", []);
    // v49: persist the agent-dispatch budget spent on a queue row. Additive;
    // pre-v49 rows start at 0, which is the pre-change behavior for their first
    // drain and correct thereafter.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE merge_queue ADD COLUMN agent_attempts INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // v122: persist whether the gate result used the sealed runner. Older
    // rows predate the explicit runner record and remain false.
    if !has_column(conn, "merge_queue", "isolated") {
        conn.execute(
            "ALTER TABLE merge_queue ADD COLUMN isolated INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // v50: `attention_acks` is re-keyed (worktree_path) → (worktree_path, reason)
    // and gains `episode`. SQLite cannot ALTER a primary key, and the base
    // `CREATE TABLE IF NOT EXISTS` is a no-op against the old-shaped table, so
    // this is a rebuild-and-copy. The rows are *copied*, not dropped: an ack the
    // user already made must not re-nag once just because the app upgraded.
    // Pre-v50 rows carry `episode = 0`, which still matches their (reason, since)
    // exactly — cache-derived signals gain a real episode on their next ack.
    if !has_column(conn, "attention_acks", "episode") {
        // The rebuild runs in a guarded transaction: a raw `BEGIN … COMMIT`
        // batch that fails part-way stops before its `COMMIT` and leaves the
        // connection inside an open transaction, so every later init step would
        // run (and fail with "cannot start a transaction within a transaction")
        // inside it. Dropping the guard on error rolls the rebuild back.
        let rebuild = || -> Result<()> {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS attention_acks_v50 (
                   worktree_path TEXT    NOT NULL,
                   reason        TEXT    NOT NULL,
                   since         INTEGER,
                   episode       INTEGER NOT NULL DEFAULT 0,
                   acked_at      INTEGER NOT NULL DEFAULT 0,
                   PRIMARY KEY (worktree_path, reason)
                 );
                 INSERT OR IGNORE INTO attention_acks_v50
                   (worktree_path, reason, since, episode, acked_at)
                   SELECT worktree_path, reason, since, 0, COALESCE(acked_at, 0)
                   FROM attention_acks;
                 DROP TABLE attention_acks;
                 ALTER TABLE attention_acks_v50 RENAME TO attention_acks;",
            )?;
            tx.commit()?;
            Ok(())
        };
        // Do not stamp the current schema version when this required rebuild
        // fails: later opens trust that stamp and would skip the migration.
        rebuild().map_err(|error| {
            anyhow::anyhow!("schema v50 attention_acks rebuild failed: {error}")
        })?;
    }
    // v51: the PR queue. Purely additive — a `CREATE TABLE IF NOT EXISTS` here
    // (rather than an ALTER) so an older DB gains the table on open with every
    // other cache intact. The DDL is duplicated from `db.rs`'s init batch on
    // purpose: init creates it for a fresh DB, this creates it for an upgrade,
    // and both are idempotent.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS pr_queue (
           key            TEXT PRIMARY KEY,
           repo_root      TEXT NOT NULL,
           number         INTEGER NOT NULL,
           worktree       TEXT,
           branch         TEXT NOT NULL,
           base_branch    TEXT NOT NULL DEFAULT '',
           forge          TEXT NOT NULL DEFAULT 'github',
           status         TEXT NOT NULL DEFAULT 'watching',
           blocker        TEXT,
           detail         TEXT,
           agent_attempts INTEGER NOT NULL DEFAULT 0,
           last_head_oid  TEXT,
           queued_at      INTEGER NOT NULL,
           updated_at     INTEGER NOT NULL
         )",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_pr_queue_repo ON pr_queue (repo_root, status, queued_at)",
        [],
    );
    // v54: projects — a grouping layer ABOVE workspaces (the zones *shape*, with
    // workflow semantics instead of policy: batched cross-repo worktree creation,
    // grouped navigation). Membership is a nullable `workspaces.project_id`
    // (NULL = unprojected); exclusive by construction (one column, not a join
    // table). `position` drives manual sidebar ordering of project headers, same
    // exact-order persistence as `set_workspace_order`. Projects carry ZERO
    // policy — assigning one never re-scopes credentials/egress/budget/sandbox
    // (that is zones' exclusive job); a project MAY span zones. No cross-repo
    // feature link rows are stored: git stays the sole source of truth per repo,
    // and feature sets are derived from branch-name equality. Purely additive
    // (`CREATE TABLE IF NOT EXISTS` + idempotent `ALTER`) so parallel-branch DBs
    // tolerate it. See `crate::store::ProjectStore`.
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS projects (
          project_id INTEGER PRIMARY KEY,
          name       TEXT    NOT NULL UNIQUE,
          created_at INTEGER NOT NULL,
          position   INTEGER NOT NULL DEFAULT 0
        )",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE workspaces ADD COLUMN project_id INTEGER", []);
    // v56: pipeline columns on the dispatch roster. Four nullable columns, each
    // idempotent (`ALTER` fails harmlessly once the column exists), so a
    // pre-v56 DB gains them on open with every row intact — NULL everywhere,
    // which reads back as `None` and is exactly the pre-change behaviour.
    //
    //  - `stage`         which `[[pipeline.stages]]` step this row is. thegn
    //                    stores and groups by it and NEVER advances it: stage
    //                    transitions are the supervising agent's judgment (the
    //                    complement of the rejected native drain driver).
    //  - `parent_id`     the row this one was chunked out of (architect → coder
    //                    fan-out). Deliberately not a foreign key: the roster is
    //                    a cache-side ledger, and a pruned parent must never
    //                    make a child unreadable.
    //  - `session_id`    the daemon session running this dispatch — the row's
    //                    identity for pane-exit attribution when several stages
    //                    share one worktree.
    //  - `artifact_path` a POINTER to the handoff file committed in the
    //                    worktree. Git stays the source of truth; the roster
    //                    never becomes a document store (hence no meta-JSON
    //                    blob column).
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute("ALTER TABLE agent_dispatches ADD COLUMN stage TEXT", []);
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN parent_id INTEGER",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN session_id TEXT",
        [],
    );
    // best-effort: idempotent additive migration: the ignore is the already-applied no-op
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN artifact_path TEXT",
        [],
    );
    // v59: `agent_dispatches.note` — the transport-retry observer's ledger
    // (THE-86). Free text written ONLY by the daemon stamper
    // (`stamp_dispatch_note`): why a headless worker died, which retry attempt
    // it reached, why a relaunch failed. Nullable everywhere; a pre-v59 row
    // reads back `None`, which is exactly the pre-change behaviour. Idempotent
    // (`ALTER` fails harmlessly once the column exists) so parallel-branch DBs
    // sharing the file tolerate it.
    let _ = conn.execute("ALTER TABLE agent_dispatches ADD COLUMN note TEXT", []);
    // v60: `agent_dispatches.chunk_path` — the chunk file a row dispatches
    // under (THE-86): a POINTER to `.thegn/pipeline/<ISSUE>/code/chunk-N.md`,
    // whose `files:` frontmatter is the row's declared scope. The scopes live
    // in the files (git is the source of truth); the roster stores pointers,
    // as always. Nullable everywhere; a pre-v60 row reads back `None`, which
    // is exactly the pre-change behaviour. Idempotent (`ALTER` fails
    // harmlessly once the column exists) so parallel-branch DBs sharing the
    // file tolerate it.
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN chunk_path TEXT",
        [],
    );
    // v61: `agent_dispatches.report` — the worker's structured handoff summary
    // (verdict/commits/unverified/findings/next), ≤16 KiB, stored on the row
    // because the Lead reads it WITHOUT opening the worktree — the artifact
    // pointer (artifact_path) still points at the full document, which stays
    // git's. Nullable everywhere; a pre-v61 row reads back `None`, which is
    // exactly the pre-change behaviour. Idempotent (`ALTER` fails harmlessly
    // once the column exists) so parallel-branch DBs sharing the file tolerate
    // it.
    if !has_column(conn, "agent_dispatches", "report") {
        let _ = conn.execute("ALTER TABLE agent_dispatches ADD COLUMN report TEXT", []);
    }
    // v61 companion: per-row progress queue — a worker or monitor appends short
    // notes (≤4 KiB), read newest-last by `dispatch status`. Kept separate from
    // `agent_dispatches.note` (the daemon's transport-retry observer ledger):
    // conflating them would make every progress read re-parse for transport
    // artifacts.
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_dispatch_notes (
           id             INTEGER PRIMARY KEY AUTOINCREMENT,
           dispatch_id    INTEGER NOT NULL,
           created_at_ms  INTEGER NOT NULL,
           text           TEXT    NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_dispatch_notes_dispatch
         ON agent_dispatch_notes (dispatch_id, created_at_ms);",
    );
    // v63: one complete PR review snapshot per canonical worktree key. The
    // identity columns are deliberately duplicated outside the JSON so a
    // caller can reject stale feedback before presenting it.
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS pr_review_cache (
           worktree   TEXT PRIMARY KEY,
           branch     TEXT NOT NULL,
           pr_number  INTEGER NOT NULL,
           head_oid   TEXT NOT NULL,
           json       TEXT NOT NULL,
           fetched_at INTEGER NOT NULL
         )",
        [],
    );
    // v64: nullable per-thread review-task metadata on the shared roster.
    // Existing pipeline rows remain NULL and retain their old projection.
    let _ = conn.execute("ALTER TABLE agent_dispatches ADD COLUMN task_kind TEXT", []);
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN source_key TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN source_revision TEXT",
        [],
    );
    let _ = conn.execute("ALTER TABLE agent_dispatches ADD COLUMN prompt TEXT", []);
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN expected_head_oid TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN forge_action_attempts INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN next_forge_action_at_ms INTEGER",
        [],
    );
    let _ = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_dispatch_review_source
         ON agent_dispatches (task_kind, source_key)
         WHERE task_kind IS NOT NULL AND source_key IS NOT NULL",
        [],
    );
    // v65: while a review handoff is active, its durable inputs are immutable.
    // One newer snapshot is retained on the same unique row for promotion after
    // the handoff, so refresh/handle interleavings cannot lose feedback or make
    // the worker resolve against a changed baseline.
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN content_revision TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN pending_source_revision TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN pending_content_revision TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN pending_prompt TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN pending_expected_head_oid TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN pending_role TEXT",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE agent_dispatches ADD COLUMN pending_worktree_path TEXT",
        [],
    );
    // v63: `agent_dispatches.exit_code` / `.exited_at_ms` — what the worker
    // process actually did, recorded when its session ends.
    //
    // Before this, a row's `status` was the ONLY liveness signal, and `running`
    // conflated two opposite situations: a worker still working, and a worker
    // that finished but whose row nobody closed. A supervisor reading liveness
    // from live sessions therefore saw a free slot for every exited-but-open
    // row and dispatched into it — the 121-row runaway of 2026-08-29. With the
    // exit stamped on the row, `pipeline_run::row_liveness` can name the
    // difference without consulting the daemon at all.
    //
    // Nullable and idempotent, like every column above: a pre-v63 row (and any
    // row whose worker predates the stamp) reads back `None`, which means
    // "unknown", never "still running".
    if !has_column(conn, "agent_dispatches", "exit_code") {
        let _ = conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN exit_code INTEGER",
            [],
        );
    }
    if !has_column(conn, "agent_dispatches", "exited_at_ms") {
        let _ = conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN exited_at_ms INTEGER",
            [],
        );
    }
    Ok(())
}

/// Add the pane identity fence to the v39 snapshot table. The default keeps
/// rows created before v139 visible to provider snapshot readers.
pub(crate) fn migrate_hibernations_v139(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "worktree_hibernations");
    for (column, definition) in [
        ("record_kind", "TEXT NOT NULL DEFAULT 'snapshot'"),
        ("session_id", "TEXT"),
        ("daemon_id", "TEXT"),
        ("generation", "INTEGER"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE worktree_hibernations ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    verify_hibernations_v139_schema(conn)
}

pub(crate) fn verify_hibernations_v139_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT record_kind, session_id, daemon_id, generation FROM worktree_hibernations LIMIT 0",
    )
    .map_err(|error| {
        anyhow::anyhow!("schema v139 worktree_hibernations is incomplete ({error})")
    })?;
    Ok(())
}

/// v63 companion: the monitor-ownership lease.
///
/// Two Lead processes driving one pipeline is not a hypothetical — a monitor
/// that appears wedged gets a second one started beside it, and both then fill
/// the same slots. A lease is the smallest thing that makes "I am the monitor"
/// checkable across processes and across restarts: an owner token and an
/// expiry, so a crashed holder's claim lapses on its own rather than needing a
/// human to clear it.
pub(crate) fn migrate_v63_leases(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pipeline_leases (
           name          TEXT PRIMARY KEY,
           owner         TEXT NOT NULL,
           acquired_at_ms INTEGER NOT NULL,
           expires_at_ms INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

/// v62: credential-free lineage for successful session forks. Recipes remain
/// in the live daemon entry only; this cache cannot resurrect a process.
pub(crate) fn migrate_v62(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_forks (
           child_id     TEXT PRIMARY KEY,
           source_kind  TEXT NOT NULL,
           source_id    TEXT NOT NULL,
           harness      TEXT,
           worktree     TEXT,
           created_at   INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_session_forks_source
           ON session_forks (source_kind, source_id);",
    )?;
    Ok(())
}

/// v64: trusted automation state plus metadata-only audit. This migration is
/// additive and idempotent for shared multi-branch state databases.
pub(crate) fn migrate_v64(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_state (
           rule_id           TEXT PRIMARY KEY,
           enabled_override  INTEGER,
           last_fired_at     INTEGER,
           recent_fires_json TEXT NOT NULL DEFAULT '[]',
           action_fires_json TEXT NOT NULL DEFAULT '{}',
           once_keys_json    TEXT NOT NULL DEFAULT '[]',
           updated_at        INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS automation_runs (
           id             INTEGER PRIMARY KEY AUTOINCREMENT,
           rule_id        TEXT NOT NULL,
           event_id       TEXT NOT NULL,
           event_key      TEXT NOT NULL,
           trigger_kind   TEXT NOT NULL,
           event_summary  TEXT NOT NULL DEFAULT '',
           action_cap     TEXT NOT NULL,
           action_summary TEXT NOT NULL DEFAULT '',
           outcome        TEXT NOT NULL,
           skip_reason    TEXT,
           error          TEXT,
           started_at     INTEGER NOT NULL,
           finished_at    INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_automation_runs_rule_time
           ON automation_runs (rule_id, started_at DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_automation_runs_outcome_time
           ON automation_runs (outcome, started_at DESC);",
    )?;
    Ok(())
}

/// v66: durable issue-autopilot claim/correlation journal. The unique
/// provider/account/issue key makes concurrent refreshes lose a claim race;
/// the existing dispatch roster remains the worker ledger.
pub(crate) fn migrate_v66(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS autopilot_runs (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           provider TEXT NOT NULL,
           account TEXT NOT NULL,
           issue_id TEXT NOT NULL,
           repo_root TEXT NOT NULL,
           worktree TEXT,
           branch TEXT,
           base_branch TEXT,
           state TEXT NOT NULL,
           attempt INTEGER NOT NULL DEFAULT 1,
           dispatch_id INTEGER,
           pr_number INTEGER,
           pr_head TEXT,
           pr_url TEXT,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL,
           claimed_at INTEGER,
           finished_at INTEGER,
           last_reason TEXT,
           UNIQUE(provider, account, issue_id)
         );
         CREATE INDEX IF NOT EXISTS idx_autopilot_runs_repo_state
           ON autopilot_runs (repo_root, state, updated_at);
         CREATE INDEX IF NOT EXISTS idx_autopilot_runs_repo_pr
           ON autopilot_runs (repo_root, pr_number);",
    )?;
    Ok(())
}

/// v67: bounded CI log tails plus an intent marker for deduplicated autofix
/// handoffs. Both are cache-side and additive.
pub(crate) fn migrate_v67(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_log_cache (
           worktree   TEXT NOT NULL,
           run_id     TEXT NOT NULL,
           job_id     TEXT NOT NULL,
           job_name   TEXT NOT NULL,
           head_sha   TEXT NOT NULL DEFAULT '',
           text       TEXT NOT NULL,
           truncated  INTEGER NOT NULL DEFAULT 0,
           redacted   INTEGER NOT NULL DEFAULT 1,
           fetched_at INTEGER NOT NULL,
           PRIMARY KEY (worktree, run_id, job_id)
         );
         CREATE INDEX IF NOT EXISTS idx_ci_log_cache_worktree
           ON ci_log_cache(worktree, fetched_at);
         CREATE TABLE IF NOT EXISTS ci_autofix_dedupe (
           worktree   TEXT NOT NULL,
           run_id     TEXT NOT NULL,
           job_id     TEXT NOT NULL,
           head_sha   TEXT NOT NULL,
           claimed_at INTEGER NOT NULL,
           PRIMARY KEY (worktree, run_id, job_id, head_sha)
         );",
    )?;
    Ok(())
}

fn refuse_v69_rebuild_remnants(conn: &Connection) -> Result<()> {
    let remnant: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='worktree_instances_v69_legacy')",
        [],
        |row| row.get(0),
    )?;
    if remnant {
        // This refusal also fires on the fast open path, so say exactly how to
        // get out of it: without a recovery recipe a surviving rebuild table
        // would read as an undiagnosable "thegn will not start".
        bail!(
            "stale v69 ledger rebuild table `worktree_instances_v69_legacy` is present: a \
             previous identity-ledger rebuild failed part-way and its claims are preserved \
             there. Inspect them with `sqlite3 <state.db> 'SELECT * FROM \
             worktree_instances_v69_legacy;'` (the state DB lives under \
             $XDG_STATE_HOME/thegn/), and once every row is accounted for, clear the refusal \
             with `sqlite3 <state.db> 'DROP TABLE worktree_instances_v69_legacy;'`. Nothing \
             is dropped automatically: that table is the only copy of those claims."
        );
    }
    Ok(())
}

/// v69: exact Git worktree identity ledger. This migration is deliberately
/// additive and schema-only: legacy rows remain legacy until an existing
/// background admission lane inspects Git and writes an exact claim.
pub(crate) fn migrate_v69(conn: &Connection) -> Result<()> {
    // A failed copy or index creation must restore the original claims and
    // schema together. Never leave an apparently complete replacement behind.
    let tx = conn.unchecked_transaction()?;
    let conn = &*tx;
    refuse_v69_rebuild_remnants(conn)?;
    let worktree_columns = table_columns(conn, "worktrees");
    if !worktree_columns
        .iter()
        .any(|name| name.as_str() == "instance_id")
    {
        conn.execute("ALTER TABLE worktrees ADD COLUMN instance_id BLOB", [])?;
    }
    if !worktree_columns
        .iter()
        .any(|name| name.as_str() == "identity_state")
    {
        conn.execute(
            "ALTER TABLE worktrees ADD COLUMN identity_state TEXT NOT NULL DEFAULT 'legacy'",
            [],
        )?;
    }
    if !worktree_columns
        .iter()
        .any(|name| name.as_str() == "quarantine_reason")
    {
        conn.execute(
            "ALTER TABLE worktrees ADD COLUMN quarantine_reason TEXT",
            [],
        )?;
    }
    let group_columns = table_columns(conn, "tab_groups");
    if !group_columns
        .iter()
        .any(|name| name.as_str() == "instance_id")
    {
        conn.execute("ALTER TABLE tab_groups ADD COLUMN instance_id BLOB", [])?;
    }
    if !group_columns
        .iter()
        .any(|name| name.as_str() == "identity_state")
    {
        conn.execute(
            "ALTER TABLE tab_groups ADD COLUMN identity_state TEXT NOT NULL DEFAULT 'legacy'",
            [],
        )?;
    }
    if !group_columns
        .iter()
        .any(|name| name.as_str() == "quarantine_reason")
    {
        conn.execute(
            "ALTER TABLE tab_groups ADD COLUMN quarantine_reason TEXT",
            [],
        )?;
    }
    let ledger_exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='worktree_instances'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    if ledger_exists && !has_column(conn, "worktree_instances", "operation_revision") {
        let old_columns: Vec<String> = conn
            .prepare("PRAGMA table_info(worktree_instances)")?
            .query_map([], |row| row.get(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let expected_old: Vec<String> = [
            "instance_id",
            "generation",
            "repo_id",
            "common_dir",
            "admin_id",
            "branch_ref",
            "path",
            "owner",
            "state",
            "quarantine_reason",
            "created_at",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if old_columns != expected_old {
            bail!("pre-existing worktree_instances table is malformed");
        }
        conn.execute_batch(&format!(
            "DROP INDEX IF EXISTS idx_worktree_instances_repo;
             DROP INDEX IF EXISTS idx_worktree_instances_state;
             DROP INDEX IF EXISTS idx_worktree_instances_path;
             DROP INDEX IF EXISTS idx_worktree_instances_repo_admin;
             ALTER TABLE worktree_instances RENAME TO worktree_instances_v69_legacy;
             {V69_WORKTREE_INSTANCES_TABLE_DDL}
             INSERT INTO worktree_instances
               (instance_id, generation, repo_id, common_dir, admin_id, branch_ref, path, owner,
                state, quarantine_reason, operation_revision, created_at)
             SELECT instance_id, generation, repo_id, common_dir, admin_id, branch_ref, path, owner,
                    state, quarantine_reason, 0, created_at
               FROM worktree_instances_v69_legacy;
             DROP TABLE worktree_instances_v69_legacy;"
        ))?;
    } else if !ledger_exists {
        conn.execute_batch(V69_WORKTREE_INSTANCES_TABLE_DDL)?;
    }
    conn.execute_batch(V69_WORKTREE_INSTANCES_SUPPORT_INDEXES_DDL)?;
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_worktree_instances_verified_path
           ON worktree_instances(path) WHERE state='verified';
         CREATE UNIQUE INDEX IF NOT EXISTS uq_worktree_instances_verified_repo_admin
           ON worktree_instances(repo_id, admin_id) WHERE state='verified';",
    )?;
    verify_v69_schema(conn)?;
    tx.commit()?;
    Ok(())
}

/// v70: the supervisor's two ledgers — what validation established about a
/// lane, and who approved which commit.
///
/// Additive and idempotent like every other shared-state migration here: two
/// new tables, nothing existing altered, so a DB opened by an older build keeps
/// working and this one re-runs harmlessly.
///
/// Both tables are keyed on a **commit**, which is the whole point. A
/// validation result and an approval are statements about a specific tree; key
/// them on the lane or the row instead and a stale result silently authorizes
/// work on code nobody checked. The `UNIQUE` constraints encode that: one
/// current result per (row, task, commit), one approval per (lane, stage,
/// commit).
pub(crate) fn migrate_v70(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pipeline_validations (
           id           INTEGER PRIMARY KEY AUTOINCREMENT,
           dispatch_id  INTEGER NOT NULL,
           task         TEXT    NOT NULL,
           commit_sha   TEXT    NOT NULL,
           class        TEXT    NOT NULL,
           exit_code    INTEGER,
           digest       TEXT    NOT NULL DEFAULT '',
           attempts     INTEGER NOT NULL DEFAULT 1,
           ran_at_ms    INTEGER NOT NULL,
           UNIQUE (dispatch_id, task, commit_sha)
         );
         CREATE INDEX IF NOT EXISTS idx_pipeline_validations_dispatch
           ON pipeline_validations (dispatch_id, ran_at_ms DESC);
         CREATE TABLE IF NOT EXISTS pipeline_approvals (
           id             INTEGER PRIMARY KEY AUTOINCREMENT,
           issue_id       TEXT    NOT NULL,
           stage          TEXT    NOT NULL,
           commit_sha     TEXT    NOT NULL,
           approver       TEXT    NOT NULL,
           note           TEXT,
           granted_at_ms  INTEGER NOT NULL,
           expires_at_ms  INTEGER,
           revoked_at_ms  INTEGER,
           UNIQUE (issue_id, stage, commit_sha)
         );
         CREATE INDEX IF NOT EXISTS idx_pipeline_approvals_lane
           ON pipeline_approvals (issue_id, stage, granted_at_ms DESC);",
    )?;
    Ok(())
}

/// v71: `agent_dispatches.run_gen`, the per-row launch (fencing) generation.
///
/// A retry replaces `session_id` and clears the exit pair on the SAME row, so
/// "row id + not yet exited" cannot tell the run that exited from the run that
/// replaced it. Every launch publication bumps this counter in the same UPDATE
/// that writes the new session, and an exit stamp is a CAS on (row, session,
/// generation): a late exit from a previous run matches nothing.
///
/// Additive and idempotent: existing rows read 0, keep their status, and no
/// exit fact is manufactured for them.
pub(crate) fn migrate_v71(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "run_gen") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN run_gen INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

/// Verify the v71 generation column before the version stamp.
pub(crate) fn verify_v71_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "run_gen") {
        bail!("schema v71 migration did not add agent_dispatches.run_gen");
    }
    Ok(())
}

/// v72: `agent_dispatches.native_session_id`, the harness-native conversation id
/// of the row's CURRENT run (claude's `--session-id`). Written only by a CAS on
/// `(id, session_id, run_gen)` and cleared in every UPDATE that bumps
/// `run_gen`, so a stale run can never leave or write an id a retry would
/// resume. Additive and idempotent: existing rows read NULL (cold restart).
pub(crate) fn migrate_v72(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "native_session_id") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN native_session_id TEXT",
            [],
        )?;
    }
    Ok(())
}

/// Verify the v72 column before the version stamp.
pub(crate) fn verify_v72_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "native_session_id") {
        bail!("schema v72 migration did not add agent_dispatches.native_session_id");
    }
    Ok(())
}

/// v73: `agent_dispatches.status_changed_at_ms`, the wall-clock ms of the last
/// `status` write. A trigger stamps it on EVERY `UPDATE OF status` (the CAS
/// helpers, `update_dispatch_status`, the retry reservation, raw SQL), so no
/// call site can forget. An explicit write of the column in the same UPDATE
/// wins (the trigger only fires while it is unchanged). Existing and freshly
/// inserted rows read NULL; readers fall back to `dispatched_at_ms`.
pub(crate) fn migrate_v73(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "status_changed_at_ms") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN status_changed_at_ms INTEGER",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS agent_dispatches_status_stamp
         AFTER UPDATE OF status ON agent_dispatches
         WHEN NEW.status_changed_at_ms IS OLD.status_changed_at_ms
         BEGIN
             UPDATE agent_dispatches
                SET status_changed_at_ms =
                    CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
              WHERE id = NEW.id;
         END;",
    )?;
    Ok(())
}

/// Verify the v73 column and trigger before the version stamp.
pub(crate) fn verify_v73_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "status_changed_at_ms") {
        bail!("schema v73 migration did not add agent_dispatches.status_changed_at_ms");
    }
    let trigger: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' \
         AND name='agent_dispatches_status_stamp'",
        [],
        |r| r.get(0),
    )?;
    if trigger == 0 {
        bail!("schema v73 migration did not create the status stamp trigger");
    }
    Ok(())
}

/// v74: one automatic CI retry reservation per PR head. The reservation is
/// durable before contacting the forge, so restart or an ambiguous provider
/// error cannot spend it again. `ci_rerun_head` is cleared only when the
/// observed `last_head_oid` changes.
pub(crate) fn migrate_v74(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pr_queue", "ci_rerun_head") {
        conn.execute("ALTER TABLE pr_queue ADD COLUMN ci_rerun_head TEXT", [])?;
    }
    Ok(())
}

/// Verify the v74 retry reservation column before the version stamp.
pub(crate) fn verify_v74_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pr_queue", "ci_rerun_head") {
        bail!("schema v74 migration did not add pr_queue.ci_rerun_head");
    }
    Ok(())
}

/// v75: retain the provider resource key for each cached calendar component.
/// Existing cache rows keep their event data with `href = NULL`; clearing
/// CalDAV sync tokens forces a full snapshot to repopulate those rows with hrefs.
pub(crate) fn migrate_v75(conn: &Connection) -> Result<()> {
    // The cursor reset is a one-time need of the rows that predate `href`, so it
    // commits together with the column: running it on every full init would
    // throw away valid CalDAV cursors (and force a full re-snapshot) on each
    // later schema upgrade.
    if !has_column(conn, "calendar_events", "href") {
        let tx = conn.unchecked_transaction()?;
        tx.execute("ALTER TABLE calendar_events ADD COLUMN href TEXT", [])?;
        tx.execute(
            "UPDATE calendar_sync SET sync_token = '' WHERE provider = 'caldav'",
            [],
        )?;
        tx.commit()?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS calendar_events_href ON calendar_events(account, href)",
    )?;
    Ok(())
}

/// Verify the v75 resource identity column and lookup index.
pub(crate) fn verify_v75_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "calendar_events", "href") {
        bail!("schema v75 migration did not add calendar_events.href");
    }
    let index: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type='index' AND name='calendar_events_href'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if index.is_none() {
        bail!("schema v75 migration did not create calendar_events_href");
    }
    Ok(())
}

/// v76: bind each filed dispatch report to the worktree HEAD observed then.
pub(crate) fn migrate_v76(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "report_head_oid") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN report_head_oid TEXT",
            [],
        )?;
    }
    Ok(())
}

/// Verify the v76 report commit binding column.
pub(crate) fn verify_v76_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "report_head_oid") {
        bail!("schema v76 migration did not add agent_dispatches.report_head_oid");
    }
    Ok(())
}

/// v77: persist the admitted chunk file scope on each dispatch row.
pub(crate) fn migrate_v77(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "chunk_scope") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN chunk_scope TEXT",
            [],
        )?;
    }
    Ok(())
}

/// Verify the v77 admitted scope snapshot column.
pub(crate) fn verify_v77_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "chunk_scope") {
        bail!("schema v77 migration did not add agent_dispatches.chunk_scope");
    }
    Ok(())
}

/// v78: discard never-live leases, bound legacy expiry, and index cleanup.
pub(crate) fn migrate_v78(conn: &Connection) -> Result<()> {
    let max_ttl_ms = crate::db::MAX_LEASE_TTL_SECS * 1000;
    let now = crate::util::now_ms();
    conn.execute(
        "DELETE FROM pipeline_leases WHERE expires_at_ms <= acquired_at_ms",
        [],
    )?;
    conn.execute(
        "UPDATE pipeline_leases
         SET expires_at_ms = MIN(expires_at_ms, MAX(acquired_at_ms, ?1) + ?2)
         WHERE expires_at_ms > MAX(acquired_at_ms, ?1) + ?2",
        rusqlite::params![now, max_ttl_ms],
    )?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_pipeline_leases_expiry
         ON pipeline_leases(expires_at_ms);",
    )?;
    Ok(())
}

/// Verify the v78 expiry index used by bounded lease cleanup.
pub(crate) fn verify_v78_schema(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT tbl_name FROM sqlite_master WHERE type='index' AND name='idx_pipeline_leases_expiry'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.as_deref() != Some("pipeline_leases") {
        bail!("schema v78 migration did not add idx_pipeline_leases_expiry to pipeline_leases");
    }
    let mut stmt = conn.prepare("PRAGMA index_info('idx_pipeline_leases_expiry')")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.len() != 1 || columns.first().map(String::as_str) != Some("expires_at_ms") {
        bail!("schema v78 expiry index must contain only pipeline_leases.expires_at_ms");
    }
    Ok(())
}

/// v79: normalize statuses the typed parser already treats as canonical and
/// index active admission plus issue/worktree history lookups.
pub(crate) fn migrate_v79(conn: &Connection) -> Result<()> {
    // Rust's status parser trims Unicode whitespace, while SQLite's trim()
    // only removes ASCII spaces. Keep the migration aligned with that parser,
    // and run the rewrite atomically so a failed stamp restore cannot leave a
    // normalized status with the new timestamp the v73 trigger stamped.
    let tx = conn.unchecked_transaction()?;
    let rows = {
        let mut stmt =
            tx.prepare("SELECT id, status, status_changed_at_ms FROM agent_dispatches")?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    tx.execute_batch(
        "DROP TABLE IF EXISTS temp.v79_dispatch_status_stamps;
         CREATE TEMP TABLE v79_dispatch_status_stamps (
             id INTEGER PRIMARY KEY,
             status_changed_at_ms INTEGER
         );",
    )?;
    for (id, status, status_changed_at_ms) in rows {
        let parsed = crate::issue::AgentDispatchStatus::parse(&status);
        if parsed != crate::issue::AgentDispatchStatus::Unknown && status != parsed.as_str() {
            tx.execute(
                "INSERT INTO temp.v79_dispatch_status_stamps (id, status_changed_at_ms)
                 VALUES (?1, ?2)",
                params![id, status_changed_at_ms],
            )?;
            tx.execute(
                "UPDATE agent_dispatches SET status=?1 WHERE id=?2",
                params![parsed.as_str(), id],
            )?;
        }
    }
    tx.execute(
        "UPDATE agent_dispatches
            SET status_changed_at_ms=(
                SELECT status_changed_at_ms FROM temp.v79_dispatch_status_stamps
                 WHERE v79_dispatch_status_stamps.id=agent_dispatches.id
            )
          WHERE id IN (SELECT id FROM temp.v79_dispatch_status_stamps)",
        [],
    )?;
    tx.execute_batch("DROP TABLE temp.v79_dispatch_status_stamps;")?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_agent_dispatches_status
             ON agent_dispatches(status);
         CREATE INDEX IF NOT EXISTS idx_agent_dispatches_issue_worktree
             ON agent_dispatches(issue_id, worktree_path);",
    )?;
    tx.commit()?;
    Ok(())
}

/// Verify the v79 indexes used by compact dispatch admission projections.
pub(crate) fn verify_v79_schema(conn: &Connection) -> Result<()> {
    for (index_name, expected_columns) in [
        ("idx_agent_dispatches_status", vec!["status"]),
        (
            "idx_agent_dispatches_issue_worktree",
            vec!["issue_id", "worktree_path"],
        ),
    ] {
        let table: Option<String> = conn
            .query_row(
                "SELECT tbl_name FROM sqlite_master WHERE type='index' AND name=?1",
                [index_name],
                |row| row.get(0),
            )
            .optional()?;
        if table.as_deref() != Some("agent_dispatches") {
            bail!("schema v79 migration did not add {index_name} to agent_dispatches");
        }
        let mut stmt = conn.prepare(&format!("PRAGMA index_info('{index_name}')"))?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(2))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if columns.iter().map(String::as_str).collect::<Vec<_>>() != expected_columns {
            bail!("schema v79 index {index_name} has unexpected columns");
        }
    }
    Ok(())
}

/// v80: bind queued PRs to the URL observed at enqueue. Legacy active rows
/// cannot be safely attributed and are held for an explicit re-add.
pub(crate) fn migrate_v80(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pr_queue", "pr_url") {
        // The column and the one-time hold must commit together: if the UPDATE
        // failed after an autocommitted ALTER, later opens would see the column
        // and skip the hold forever.
        let tx = conn.unchecked_transaction()?;
        tx.execute("ALTER TABLE pr_queue ADD COLUMN pr_url TEXT", [])?;
        tx.execute(
            "UPDATE pr_queue
                SET status='needs_human',
                    detail='repository identity not recorded (queued before v80); re-add with `thegn pr queue add --pr ' || number || '` to verify it'
              WHERE status NOT IN ('merged','closed','needs_human')",
            [],
        )?;
        tx.commit()?;
    }
    Ok(())
}

/// Verify the additive v80 PR identity column.
pub(crate) fn verify_v80_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pr_queue", "pr_url") {
        bail!("schema v80 migration did not add pr_queue.pr_url");
    }
    Ok(())
}

/// v81: persist the share run that owns each resurrection row.
pub(crate) fn migrate_v81(conn: &Connection) -> Result<()> {
    if !has_column(conn, "shares", "generation") {
        conn.execute(
            "ALTER TABLE shares ADD COLUMN generation INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_v81_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "shares", "generation") {
        bail!("schema v81 migration did not add shares.generation");
    }
    Ok(())
}

/// v82: persist forge/project identity and checkout generation for PR queue rows.
pub(crate) fn migrate_v82(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    if !present.iter().any(|name| name.as_str() == "forge_host") {
        conn.execute("ALTER TABLE pr_queue ADD COLUMN forge_host TEXT", [])?;
    }
    if !present.iter().any(|name| name.as_str() == "project") {
        conn.execute("ALTER TABLE pr_queue ADD COLUMN project TEXT", [])?;
    }
    if !present.iter().any(|name| name.as_str() == "checkout_gen") {
        conn.execute(
            "ALTER TABLE pr_queue ADD COLUMN checkout_gen INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let tx = conn.unchecked_transaction()?;
    let rows = {
        let mut stmt =
            tx.prepare("SELECT key,repo_root,number,pr_url,status,forge FROM pr_queue")?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            ))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (old_key, root, number, url, status, forge) in rows {
        if let Some(identity) = url
            .as_deref()
            .filter(|url| crate::pr_queue::pr_url_number_matches(url, number.max(0) as u64))
            .and_then(crate::forge::model::repo_identity_from_pr_url)
        {
            let host = identity.host.to_ascii_lowercase();
            let project = identity.path.to_ascii_lowercase();
            let new_key = crate::db::PrQueueRow::make_key(
                &root,
                &forge,
                Some(&identity),
                number.max(0) as u64,
            );
            let occupying_row = if new_key != old_key {
                tx.query_row(
                    "SELECT repo_root,number,forge,forge_host,project,pr_url
                       FROM pr_queue WHERE key=?1",
                    params![new_key],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .optional()?
            } else {
                None
            };
            if let Some((
                occupied_root,
                occupied_number,
                occupied_forge,
                occupied_host,
                occupied_project,
                occupied_url,
            )) = occupying_row
            {
                let occupied_identity_matches = occupied_url.as_deref().map_or_else(
                    || {
                        occupied_host
                            .as_deref()
                            .is_some_and(|stored_host| stored_host.eq_ignore_ascii_case(&host))
                            && occupied_project
                                .as_deref()
                                .is_some_and(|path| path.eq_ignore_ascii_case(&project))
                    },
                    |url| {
                        crate::pr_queue::pr_url_number_matches(url, number.max(0) as u64)
                            && crate::forge::model::repo_identity_from_pr_url(url)
                                .is_some_and(|occupied| occupied.matches(&identity))
                    },
                );
                let is_same_pr = occupied_root == root
                    && occupied_number == number
                    && occupied_forge.eq_ignore_ascii_case(&forge)
                    && occupied_identity_matches;
                if is_same_pr {
                    // The identity-key row already tracks this verified PR;
                    // discard only the verified legacy duplicate.
                    tracing::warn!(
                        target: "thegn::db",
                        legacy_key = %old_key,
                        key = %new_key,
                        "v82: dropping legacy pr_queue row that duplicates an identity-keyed row"
                    );
                    tx.execute("DELETE FROM pr_queue WHERE key=?1", params![old_key])?;
                    continue;
                }

                // The primary-key occupant belongs to another checkout or PR.
                // Preserve the source row under its legacy key for explicit
                // human review rather than deleting data or failing init.
                let detail = format!(
                    "legacy PR key collides with a different repository or pull request; run `thegn pr queue rebind --pr {}`",
                    number.max(0)
                );
                tracing::warn!(
                    target: "thegn::db",
                    legacy_key = %old_key,
                    key = %new_key,
                    "v82: preserving legacy pr_queue row after an unrelated key collision"
                );
                tx.execute(
                    "UPDATE pr_queue SET status='needs_human',blocker='needs_human',detail=?2 WHERE key=?1",
                    params![old_key, detail],
                )?;
                continue;
            }
            tx.execute(
                "UPDATE pr_queue SET key=?2,forge_host=?3,project=?4 WHERE key=?1",
                params![old_key, new_key, host, project],
            )?;
        } else if status == "needs_human" {
            tx.execute(
                "UPDATE pr_queue SET detail=?2 WHERE key=?1",
                params![old_key, format!("verification required (queued before v82 identity keys); run `thegn pr queue rebind --pr {}`", number.max(0))],
            )?;
        } else if !matches!(status.as_str(), "merged" | "closed") {
            tx.execute("UPDATE pr_queue SET status='needs_human',blocker='needs_human',detail=?2 WHERE key=?1", params![old_key, format!("verification required (queued before v82 identity keys); run `thegn pr queue rebind --pr {}`", number.max(0))])?;
        }
    }
    tx.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS idx_pr_queue_identity ON pr_queue(repo_root,forge,forge_host,project,number) WHERE project IS NOT NULL;")?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v82_schema(conn: &Connection) -> Result<()> {
    if let Some(column) =
        first_missing_column(conn, "pr_queue", &["forge_host", "project", "checkout_gen"])
    {
        bail!("schema v82 migration did not add pr_queue.{column}");
    }
    let index_shape = conn
        .query_row(
            "SELECT \"unique\",partial FROM pragma_index_list('pr_queue') WHERE name='idx_pr_queue_identity'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    if index_shape != Some((1, 1)) {
        bail!("schema v82 migration did not add the unique partial PR identity index");
    }
    let columns = {
        let mut stmt = conn.prepare(
            "SELECT name FROM pragma_index_info('idx_pr_queue_identity') ORDER BY seqno",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if columns != ["repo_root", "forge", "forge_host", "project", "number"] {
        bail!("schema v82 PR identity index has unexpected columns");
    }
    Ok(())
}

/// v83: persist merge queue ownership and fencing state.
pub(crate) fn migrate_v83(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for (column, declaration) in [
        ("claim_owner", "TEXT"),
        ("claim_generation", "INTEGER NOT NULL DEFAULT 0"),
        ("claim_phase", "TEXT NOT NULL DEFAULT 'unclaimed'"),
        ("claim_lease_until_ms", "INTEGER"),
        ("claim_owner_hint", "TEXT"),
        ("claim_launch_nonce", "TEXT"),
        ("claim_diagnostic", "TEXT"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE merge_queue ADD COLUMN {column} {declaration}"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v83_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in [
        "claim_owner",
        "claim_generation",
        "claim_phase",
        "claim_lease_until_ms",
        "claim_owner_hint",
        "claim_launch_nonce",
        "claim_diagnostic",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v83 migration did not add merge_queue.{column}");
        }
    }
    Ok(())
}

/// v84: key calendar components by account, UID, and normalized recurrence id.
/// Existing cache rows become masters; clearing every cursor forces a full
/// provider snapshot so detached components cannot remain collapsed.
pub(crate) fn migrate_v84(conn: &Connection) -> Result<()> {
    if has_column(conn, "calendar_events", "rid") {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "
         CREATE TABLE calendar_events_v84 (
             account TEXT NOT NULL,
             uid TEXT NOT NULL,
             calendar TEXT NOT NULL DEFAULT '',
             start_ms INTEGER NOT NULL,
             end_ms INTEGER NOT NULL,
             recurring INTEGER NOT NULL DEFAULT 0,
             json TEXT NOT NULL,
             fetched_at INTEGER NOT NULL,
             href TEXT,
             rid TEXT NOT NULL DEFAULT '',
             PRIMARY KEY (account, uid, rid)
         );
         INSERT INTO calendar_events_v84
             (account, uid, calendar, start_ms, end_ms, recurring, json, fetched_at, href, rid)
         SELECT account, uid, calendar, start_ms, end_ms, recurring, json, fetched_at, href, ''
         FROM calendar_events;
         DROP TABLE calendar_events;
         ALTER TABLE calendar_events_v84 RENAME TO calendar_events;
         CREATE INDEX calendar_events_span ON calendar_events(start_ms, end_ms);
         CREATE INDEX calendar_events_recurring ON calendar_events(recurring);
         CREATE INDEX calendar_events_href ON calendar_events(account, href);
         UPDATE calendar_sync SET sync_token = '', fetched_at = 0;",
    )?;
    tx.commit()?;
    // The table rebuild releases the old calendar table's pages. Reclaim
    // those pages now so a fresh incremental-mode database does not start
    // its maintenance cycle with migration-only freelist entries.
    // `incremental_vacuum` frees one page per step: step it to completion.
    let mut vacuum = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut freed = vacuum.query([])?;
    while freed.next()?.is_some() {}
    Ok(())
}

/// Verify the v84 recurrence key and calendar lookup indexes.
pub(crate) fn verify_v84_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "calendar_events", "rid") {
        bail!("schema v84 migration did not add calendar_events.rid");
    }
    let rid_pk: Option<i64> = conn
        .query_row(
            "SELECT pk FROM pragma_table_info('calendar_events') WHERE name = 'rid'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if rid_pk != Some(3) {
        bail!("schema v84 migration did not put rid in the calendar primary key");
    }
    for index_name in [
        "calendar_events_span",
        "calendar_events_recurring",
        "calendar_events_href",
    ] {
        let index: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='index' AND name=?1",
                [index_name],
                |row| row.get(0),
            )
            .optional()?;
        if index.is_none() {
            bail!("schema v84 migration did not create {index_name}");
        }
    }
    Ok(())
}

/// v85: durable reason and timestamp for a forced dispatch completion.
pub(crate) fn migrate_v85(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for (column, kind) in [
        ("override_kind", "TEXT"),
        ("override_reason", "TEXT"),
        ("override_at_ms", "INTEGER"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE agent_dispatches ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Verify all fields of the v85 forced-completion record.
pub(crate) fn verify_v85_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for column in ["override_kind", "override_reason", "override_at_ms"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v85 migration did not add agent_dispatches.{column}");
        }
    }
    Ok(())
}

/// v86: durable, run-fenced transport-retry budget for dispatch rows (THE-239).
pub(crate) fn migrate_v86(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for (column, kind) in [
        ("retry_attempt", "INTEGER NOT NULL DEFAULT 0"),
        ("retry_counted_gen", "INTEGER"),
        ("retry_last_class", "TEXT"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE agent_dispatches ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Verify all fields of the v86 durable transport-retry budget.
pub(crate) fn verify_v86_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for column in ["retry_attempt", "retry_counted_gen", "retry_last_class"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v86 migration did not add agent_dispatches.{column}");
        }
    }
    Ok(())
}

/// v87: merge_queue.branch_ref + candidate_oid, the identity captured at enqueue (THE-230).
pub(crate) fn migrate_v87(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in ["branch_ref", "candidate_oid"] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE merge_queue ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Verify all fields of the v87 merge candidate identity.
pub(crate) fn verify_v87_schema(conn: &Connection) -> Result<()> {
    if let Some(column) =
        first_missing_column(conn, "merge_queue", &["branch_ref", "candidate_oid"])
    {
        bail!("schema v87 migration did not add merge_queue.{column}");
    }
    Ok(())
}

/// v88: hashed per-row report/note worker capabilities (THE-206).
pub(crate) fn migrate_v88(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS dispatch_capabilities (
             token_sha256 TEXT PRIMARY KEY,
             dispatch_id INTEGER NOT NULL,
             session_id TEXT NOT NULL,
             run_gen INTEGER NOT NULL,
             verbs TEXT NOT NULL,
             created_at_ms INTEGER NOT NULL,
             expires_at_ms INTEGER NOT NULL,
             revoked_at_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_dispatch_capabilities_dispatch
             ON dispatch_capabilities(dispatch_id);",
    )?;
    Ok(())
}

/// Verify the v88 per-row worker capability table (THE-206).
pub(crate) fn verify_v88_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "dispatch_capabilities");
    for column in [
        "token_sha256",
        "dispatch_id",
        "session_id",
        "run_gen",
        "verbs",
        "created_at_ms",
        "expires_at_ms",
        "revoked_at_ms",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v88 migration did not add dispatch_capabilities.{column}");
        }
    }
    let dispatch_index_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
        ["idx_dispatch_capabilities_dispatch"],
        |row| row.get(0),
    )?;
    if !dispatch_index_exists {
        bail!("schema v88 migration did not add idx_dispatch_capabilities_dispatch");
    }
    Ok(())
}

/// v89: append-only pipeline gate attestations (THE-207).
pub(crate) fn migrate_v89(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pipeline_gate_attestations (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             dispatch_id INTEGER NOT NULL,
             repo TEXT NOT NULL,
             worktree TEXT NOT NULL,
             branch_ref TEXT NOT NULL,
             commit_oid TEXT NOT NULL,
             tree_oid TEXT NOT NULL,
             command TEXT NOT NULL,
             started_ms INTEGER NOT NULL,
             ended_ms INTEGER NOT NULL,
             exit_code INTEGER,
             outcome TEXT NOT NULL CHECK (outcome IN ('passed','failed','error')),
             reason TEXT NOT NULL DEFAULT '',
             log_path TEXT NOT NULL,
             runner TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_pipeline_gate_attestations_dispatch
             ON pipeline_gate_attestations(dispatch_id, id);
         CREATE TRIGGER IF NOT EXISTS pipeline_gate_attestations_append_only
             BEFORE UPDATE ON pipeline_gate_attestations
             BEGIN SELECT RAISE(ABORT, 'gate attestations are append-only'); END;",
    )?;
    Ok(())
}

/// Verify the v89 append-only trusted gate evidence store (THE-207).
pub(crate) fn verify_v89_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pipeline_gate_attestations");
    for column in [
        "id",
        "dispatch_id",
        "repo",
        "worktree",
        "branch_ref",
        "commit_oid",
        "tree_oid",
        "command",
        "started_ms",
        "ended_ms",
        "exit_code",
        "outcome",
        "reason",
        "log_path",
        "runner",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v89 migration did not add pipeline_gate_attestations.{column}");
        }
    }
    let index_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
        ["idx_pipeline_gate_attestations_dispatch"],
        |row| row.get(0),
    )?;
    if !index_exists {
        bail!("schema v89 migration did not add idx_pipeline_gate_attestations_dispatch");
    }
    let trigger_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name=?1)",
        ["pipeline_gate_attestations_append_only"],
        |row| row.get(0),
    )?;
    if !trigger_exists {
        bail!("schema v89 migration did not add pipeline_gate_attestations_append_only");
    }
    Ok(())
}

/// v90: bind dispatch rows to the Lead lease that admitted them (THE-208).
pub(crate) fn migrate_v90(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "lead_lease") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN lead_lease TEXT",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_v90_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "lead_lease") {
        bail!("schema v90 migration did not add agent_dispatches.lead_lease");
    }
    Ok(())
}

pub(crate) fn migrate_v91(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    for (column, definition) in [
        ("agent_claim_owner", "TEXT"),
        ("agent_claim_generation", "INTEGER NOT NULL DEFAULT 0"),
        ("agent_claim_lease_until_ms", "INTEGER"),
        ("agent_claim_owner_hint", "TEXT"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE pr_queue ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v91_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    for column in [
        "agent_claim_owner",
        "agent_claim_generation",
        "agent_claim_lease_until_ms",
        "agent_claim_owner_hint",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v91 migration did not add pr_queue.{column}");
        }
    }
    Ok(())
}

/// v92: the durable at-most-once calendar reminder firing ledger (THE-461).
pub(crate) fn migrate_v92(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS calendar_reminder_claims (
             source_ref TEXT PRIMARY KEY,
             claimed_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_calendar_reminder_claims_claimed
             ON calendar_reminder_claims(claimed_ms);",
    )?;
    let notifications_exist: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='notifications')",
        [],
        |row| row.get(0),
    )?;
    if notifications_exist {
        conn.execute(
            "INSERT OR IGNORE INTO calendar_reminder_claims(source_ref, claimed_ms)
             SELECT issue_id, MIN(created_at_ms) FROM notifications
             WHERE kind = 'calendar_reminder' GROUP BY issue_id",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_v92_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "calendar_reminder_claims");
    for column in ["source_ref", "claimed_ms"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v92 migration did not add calendar_reminder_claims.{column}");
        }
    }
    let has_index: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_calendar_reminder_claims_claimed')",
        [],
        |row| row.get(0),
    )?;
    if !has_index {
        bail!("schema v92 migration did not add idx_calendar_reminder_claims_claimed");
    }
    Ok(())
}

/// v93: the roster order index (THE-259): every roster reader orders by dispatched_at_ms DESC, id DESC.
pub(crate) fn migrate_v93(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_agent_dispatches_dispatched
             ON agent_dispatches(dispatched_at_ms, id);",
    )?;
    Ok(())
}

pub(crate) fn verify_v93_schema(conn: &Connection) -> Result<()> {
    let index_name = "idx_agent_dispatches_dispatched";
    let table: Option<String> = conn
        .query_row(
            "SELECT tbl_name FROM sqlite_master WHERE type='index' AND name=?1",
            [index_name],
            |row| row.get(0),
        )
        .optional()?;
    if table.as_deref() != Some("agent_dispatches") {
        bail!(
            "schema v93 migration did not add idx_agent_dispatches_dispatched to agent_dispatches"
        );
    }
    let mut stmt = conn.prepare(&format!("PRAGMA index_info('{index_name}')"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.iter().map(String::as_str).collect::<Vec<_>>() != ["dispatched_at_ms", "id"] {
        bail!(
            "schema v93 index idx_agent_dispatches_dispatched has columns {columns:?}, expected [\"dispatched_at_ms\", \"id\"]; drop or rename the colliding index"
        );
    }
    Ok(())
}

/// v94: merge_queue.enqueue_common_dir + enqueue_admin_dir, the repository and linked-worktree identity captured at a local enqueue (THE-230).
pub(crate) fn migrate_v94(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in ["enqueue_common_dir", "enqueue_admin_dir"] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE merge_queue ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v94_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in ["enqueue_common_dir", "enqueue_admin_dir"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v94 migration did not add merge_queue.{column}");
        }
    }
    Ok(())
}

/// v95: durable usage-alert claims and one-time compaction of legacy inbox rows.
pub(crate) fn migrate_v95(conn: &Connection, compact_legacy: bool) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_alert_claims (
             claim_key TEXT PRIMARY KEY,
             account_window TEXT NOT NULL,
             notification_id INTEGER,
             claimed_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_usage_alert_claims_window
             ON usage_alert_claims(account_window);
         CREATE INDEX IF NOT EXISTS idx_usage_alert_claims_claimed
             ON usage_alert_claims(claimed_at);",
    )?;
    if compact_legacy {
        conn.execute(
            "DELETE FROM notifications
             WHERE kind='usage_limit'
               AND issue_id NOT LIKE 'model-proxy-budget:%'
               AND id NOT IN (
                   SELECT newest.id FROM notifications AS newest
                   WHERE newest.kind='usage_limit'
                     AND newest.issue_id=notifications.issue_id
                     AND newest.issue_id NOT LIKE 'model-proxy-budget:%'
                   ORDER BY newest.created_at_ms DESC, newest.id DESC
                   LIMIT 1
               )",
            [],
        )?;
        conn.execute(
            "UPDATE notifications SET read=1
             WHERE kind='usage_limit'
               AND issue_id NOT LIKE 'model-proxy-budget:%'
               AND created_at_ms < ?1",
            [crate::util::now_ms() - 7 * 24 * 3600 * 1000],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_v95_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "usage_alert_claims");
    for column in [
        "claim_key",
        "account_window",
        "notification_id",
        "claimed_at",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v95 migration did not add usage_alert_claims.{column}");
        }
    }
    for (name, column) in [
        ("idx_usage_alert_claims_window", "account_window"),
        ("idx_usage_alert_claims_claimed", "claimed_at"),
    ] {
        let mut stmt = conn.prepare(&format!("PRAGMA index_info('{name}')"))?;
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(2))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if columns.iter().map(String::as_str).collect::<Vec<_>>() != [column] {
            bail!("schema v95 migration did not add index {name} on {column}");
        }
    }
    Ok(())
}

/// v96: append-only audit records for merge-queue operator transitions.
pub(crate) fn migrate_v96(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_queue_events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             worktree TEXT NOT NULL,
             operation TEXT NOT NULL,
             outcome TEXT NOT NULL,
             old_status TEXT NOT NULL,
             new_status TEXT,
             row_updated_at INTEGER NOT NULL,
             candidate_oid TEXT,
             result_oid TEXT,
             actor TEXT NOT NULL,
             at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_merge_queue_events_worktree
             ON merge_queue_events(worktree, id);",
    )?;
    Ok(())
}

pub(crate) fn verify_v96_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue_events");
    for column in [
        "id",
        "worktree",
        "operation",
        "outcome",
        "old_status",
        "new_status",
        "row_updated_at",
        "candidate_oid",
        "result_oid",
        "actor",
        "at_ms",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v96 migration did not add merge_queue_events.{column}");
        }
    }
    let mut statement = conn.prepare("PRAGMA index_info('idx_merge_queue_events_worktree')")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.iter().map(String::as_str).collect::<Vec<_>>() != ["worktree", "id"] {
        bail!(
            "schema v96 migration did not add index idx_merge_queue_events_worktree on worktree,id"
        );
    }
    Ok(())
}

/// v97: merge_queue_events.target_base_oid, the target ref OID a landing CAS replaced (THE-395).
pub(crate) fn migrate_v97(conn: &Connection) -> Result<()> {
    if !has_column(conn, "merge_queue_events", "target_base_oid") {
        conn.execute(
            "ALTER TABLE merge_queue_events ADD COLUMN target_base_oid TEXT",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_v97_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "merge_queue_events", "target_base_oid") {
        bail!("schema v97 migration did not add merge_queue_events.target_base_oid");
    }
    Ok(())
}

/// v98: pipeline_leases.generation and the pipeline_lease_fence counter, the Lead-lease fencing generation (THE-208).
pub(crate) fn migrate_v98(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pipeline_leases", "generation") {
        conn.execute(
            "ALTER TABLE pipeline_leases ADD COLUMN generation INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pipeline_lease_fence (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            last_generation INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO pipeline_lease_fence (id, last_generation) VALUES (1, 0);",
    )?;
    Ok(())
}

pub(crate) fn verify_v98_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pipeline_leases", "generation") {
        bail!("schema v98 migration did not add pipeline_leases.generation");
    }
    let count = conn
        .query_row(
            "SELECT COUNT(*) FROM pipeline_lease_fence WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0);
    if count != 1 {
        bail!("schema v98 migration did not create the pipeline_lease_fence row");
    }
    Ok(())
}

/// v99: provider context for cached CI logs and autofix claims (THE-550).
pub(crate) fn migrate_v99(conn: &Connection) -> Result<()> {
    for table in ["ci_log_cache", "ci_autofix_dedupe"] {
        if !has_column(conn, table, "context") {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN context TEXT NOT NULL DEFAULT ''"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v99_schema(conn: &Connection) -> Result<()> {
    for table in ["ci_log_cache", "ci_autofix_dedupe"] {
        if !has_column(conn, table, "context") {
            bail!("schema v99 migration did not add {table}.context");
        }
    }
    Ok(())
}

/// v100: calendar_diagnostics, the last applied page's value-free parser diagnostic counts per calendar account (THE-468).
pub(crate) fn migrate_v100(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS calendar_diagnostics (
            account TEXT PRIMARY KEY,
            quarantined_events INTEGER NOT NULL DEFAULT 0,
            unresolved_zones INTEGER NOT NULL DEFAULT 0,
            other INTEGER NOT NULL DEFAULT 0,
            overflow INTEGER NOT NULL DEFAULT 0,
            recorded_at INTEGER NOT NULL DEFAULT 0
        )",
    )?;
    Ok(())
}

pub(crate) fn verify_v100_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "calendar_diagnostics");
    for column in [
        "account",
        "quarantined_events",
        "unresolved_zones",
        "other",
        "overflow",
        "recorded_at",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v100 migration did not add calendar_diagnostics.{column}");
        }
    }
    Ok(())
}

/// v101: shares.owner_pid + shares.owner_start_ticks, the `thegn share start` process that owns a share row (THE-341).
pub(crate) fn migrate_v101(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "shares");
    for column in ["owner_pid", "owner_start_ticks"] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE shares ADD COLUMN {column} INTEGER"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v101_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "shares");
    for column in ["owner_pid", "owner_start_ticks"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v101 migration did not add shares.{column}");
        }
    }
    Ok(())
}

/// v102: bind worktree issue links to the account that produced them (THE-324).
pub(crate) fn migrate_v102(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "issue_links");
    for column in ["provider", "account"] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE issue_links ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v102_schema(conn: &Connection) -> Result<()> {
    if let Some(column) = first_missing_column(conn, "issue_links", &["provider", "account"]) {
        bail!("schema v102 migration did not add issue_links.{column}");
    }
    Ok(())
}

/// v103: record the provider attempt and redaction-change metadata for CI logs.
pub(crate) fn migrate_v103(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "ci_log_cache");
    for column in ["attempt", "redaction_changed"] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE ci_log_cache ADD COLUMN {column} INTEGER"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v103_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "ci_log_cache");
    for column in ["attempt", "redaction_changed"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v103 migration did not add ci_log_cache.{column}");
        }
    }
    Ok(())
}

/// v104: index daemon rows by scope and heartbeat for bounded startup reads.
pub(crate) fn migrate_v104(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_daemons_scope_heartbeat ON daemons(scope, heartbeat_at);",
    )?;
    Ok(())
}

pub(crate) fn verify_v104_schema(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT tbl_name FROM sqlite_master WHERE type='index' AND name='idx_daemons_scope_heartbeat'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.as_deref() != Some("daemons") {
        bail!("schema v104 migration did not add idx_daemons_scope_heartbeat to daemons");
    }
    let mut stmt = conn.prepare("PRAGMA index_info('idx_daemons_scope_heartbeat')")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.iter().map(String::as_str).collect::<Vec<_>>() != ["scope", "heartbeat_at"] {
        bail!("schema v104 index must contain only daemons.scope then daemons.heartbeat_at");
    }
    Ok(())
}

/// v105: ci_autofix_dedupe.attempt joins the primary key (THE-543). -1 = unknown attempt; legacy rows keep -1.
pub(crate) fn migrate_v105(conn: &Connection) -> Result<()> {
    if has_column(conn, "ci_autofix_dedupe", "attempt") {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    conn.execute_batch(
        "DROP TABLE IF EXISTS ci_autofix_dedupe_v105;
         CREATE TABLE ci_autofix_dedupe_v105 (
             worktree TEXT NOT NULL,
             run_id TEXT NOT NULL,
             job_id TEXT NOT NULL,
             head_sha TEXT NOT NULL,
             claimed_at INTEGER NOT NULL,
             context TEXT NOT NULL DEFAULT '',
             attempt INTEGER NOT NULL DEFAULT -1,
             PRIMARY KEY (worktree, run_id, job_id, head_sha, attempt)
         );
         INSERT INTO ci_autofix_dedupe_v105
             (worktree, run_id, job_id, head_sha, claimed_at, context, attempt)
         SELECT worktree, run_id, job_id, head_sha, claimed_at, context, -1
         FROM ci_autofix_dedupe;
         DROP TABLE ci_autofix_dedupe;
         ALTER TABLE ci_autofix_dedupe_v105 RENAME TO ci_autofix_dedupe;",
    )?;
    tx.commit()?;
    // Rebuilding the table releases its old pages. Reclaim them now so a
    // fresh incremental-mode database does not start maintenance with
    // migration-only freelist entries.
    // `incremental_vacuum` frees one page per step: step it to completion.
    let mut vacuum = conn.prepare("PRAGMA incremental_vacuum")?;
    let mut freed = vacuum.query([])?;
    while freed.next()?.is_some() {}
    Ok(())
}

pub(crate) fn verify_v105_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "ci_autofix_dedupe", "attempt") {
        bail!("schema v105 migration did not add ci_autofix_dedupe.attempt");
    }
    let mut statement = conn.prepare(
        "SELECT name FROM pragma_table_info('ci_autofix_dedupe') WHERE pk > 0 ORDER BY pk",
    )?;
    let keys = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if keys.iter().map(String::as_str).collect::<Vec<_>>()
        != ["worktree", "run_id", "job_id", "head_sha", "attempt"]
    {
        bail!("schema v105 primary key must be worktree, run_id, job_id, head_sha, attempt");
    }
    Ok(())
}

/// v106: workspace_clone_provenance (THE-366).
pub(crate) fn migrate_v106(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS workspace_clone_provenance (
             dest TEXT PRIMARY KEY,
             canonical_origin TEXT NOT NULL,
             label TEXT NOT NULL,
             state TEXT NOT NULL CHECK (state IN ('cloning','complete','abandoned')),
             clone_pid INTEGER,
             thegn_version TEXT NOT NULL,
             started_at INTEGER NOT NULL,
             validated_at INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_workspace_clone_provenance_started
             ON workspace_clone_provenance(started_at);",
    )?;
    Ok(())
}

pub(crate) fn verify_v106_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "workspace_clone_provenance");
    for column in [
        "dest",
        "canonical_origin",
        "label",
        "state",
        "clone_pid",
        "thegn_version",
        "started_at",
        "validated_at",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v106 migration did not add workspace_clone_provenance.{column}");
        }
    }
    let index_exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
        ["idx_workspace_clone_provenance_started"],
        |row| row.get(0),
    )?;
    if index_exists == 0 {
        bail!("schema v106 migration did not add idx_workspace_clone_provenance_started");
    }
    Ok(())
}

/// v107: merge_queue.landed_source_oid + landed_target_base_oid (THE-401).
pub(crate) fn migrate_v107(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in ["landed_source_oid", "landed_target_base_oid"] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE merge_queue ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v107_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in ["landed_source_oid", "landed_target_base_oid"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v107 migration did not add merge_queue.{column}");
        }
    }
    Ok(())
}

/// v108: pr_queue.agent_outcome + agent_outcome_gen + agent_outcome_at (THE-549).
pub(crate) fn migrate_v108(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    for (column, definition) in [
        ("agent_outcome", "TEXT"),
        ("agent_outcome_gen", "INTEGER"),
        ("agent_outcome_at", "INTEGER"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE pr_queue ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v108_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    for column in ["agent_outcome", "agent_outcome_gen", "agent_outcome_at"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v108 migration did not add pr_queue.{column}");
        }
    }
    Ok(())
}

/// v109: worktrees.sandbox_profile, an optional per-worktree profile pin.
pub(crate) fn migrate_v109(conn: &Connection) -> Result<()> {
    if !has_column(conn, "worktrees", "sandbox_profile") {
        conn.execute("ALTER TABLE worktrees ADD COLUMN sandbox_profile TEXT", [])?;
    }
    Ok(())
}

pub(crate) fn verify_v109_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "worktrees", "sandbox_profile") {
        bail!("schema v109 migration did not add worktrees.sandbox_profile");
    }
    Ok(())
}

enum LegacyDispatchField<'a> {
    Absent,
    Text(&'a str),
    Unreadable,
}

fn legacy_dispatch_field(value: ValueRef<'_>) -> LegacyDispatchField<'_> {
    match value {
        ValueRef::Null => LegacyDispatchField::Absent,
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => LegacyDispatchField::Text(text),
            Err(_) => LegacyDispatchField::Unreadable,
        },
        ValueRef::Blob(_) | ValueRef::Integer(_) | ValueRef::Real(_) => {
            LegacyDispatchField::Unreadable
        }
    }
}

fn classify_legacy_dispatch(stage: ValueRef<'_>, artifact: ValueRef<'_>) -> &'static str {
    let stage = match legacy_dispatch_field(stage) {
        LegacyDispatchField::Absent => return "plain",
        LegacyDispatchField::Text(text) if text.trim().is_empty() => return "plain",
        LegacyDispatchField::Text(text) => text,
        LegacyDispatchField::Unreadable => return "legacy_held",
    };
    let artifact = match legacy_dispatch_field(artifact) {
        LegacyDispatchField::Absent => return "legacy_held",
        LegacyDispatchField::Text(text) if text.trim().is_empty() => return "legacy_held",
        LegacyDispatchField::Text(text) => text,
        LegacyDispatchField::Unreadable => return "legacy_held",
    };
    crate::pipeline_run::classify_dispatch_kind(Some(stage), Some(artifact))
}

/// v110: agent_dispatches.dispatch_kind, the typed trust class of a roster row (THE-241).
pub(crate) fn migrate_v110(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "dispatch_kind") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN dispatch_kind TEXT",
            [],
        )?;
    }
    // Conservative, idempotent backfill: only rows never classified. Use the
    // same Rust trim as classify_dispatch_kind; SQLite's trim() removes only
    // ASCII spaces, so a legacy tab/newline/non-breaking-space would otherwise
    // be classified differently from every later write. Decode raw values
    // instead of requiring UTF-8 text so malformed legacy fields stay held
    // rather than aborting the whole migration.
    let tx = conn.unchecked_transaction()?;
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT id, stage, artifact_path FROM agent_dispatches WHERE dispatch_kind IS NULL",
        )?;
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                classify_legacy_dispatch(row.get_ref(1)?, row.get_ref(2)?),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, kind) in rows {
        tx.execute(
            "UPDATE agent_dispatches SET dispatch_kind=?1 WHERE id=?2",
            params![kind, id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v110_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "dispatch_kind") {
        bail!("schema v110 migration did not add agent_dispatches.dispatch_kind");
    }
    Ok(())
}

/// v111: automation_rules, Lead-authored automation rules stored with
/// origin = lead (THE-2181). Additive; config rules never live here.
pub(crate) fn migrate_v111(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_rules (
           id TEXT PRIMARY KEY,
           origin TEXT NOT NULL CHECK (origin = 'lead'),
           body_json TEXT NOT NULL,
           enabled INTEGER NOT NULL DEFAULT 1,
           author TEXT NOT NULL DEFAULT '',
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL
         )",
    )?;
    Ok(())
}

pub(crate) fn verify_v111_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT id, origin, body_json, enabled, author, created_at, updated_at \
         FROM automation_rules LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v111 incomplete: automation_rules unusable ({e})"))?;
    Ok(())
}

/// v112: autonomy on agent_dispatches and automation_runs (THE-2195).
/// Additive; both columns are NULL by default (rows written before the
/// automation autonomy ceiling existed carry no recorded level).
pub(crate) fn migrate_v112(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "autonomy") {
        conn.execute("ALTER TABLE agent_dispatches ADD COLUMN autonomy TEXT", [])?;
    }
    if !has_column(conn, "automation_runs", "autonomy") {
        conn.execute("ALTER TABLE automation_runs ADD COLUMN autonomy TEXT", [])?;
    }
    Ok(())
}

pub(crate) fn verify_v112_schema(conn: &Connection) -> Result<()> {
    for table in ["agent_dispatches", "automation_runs"] {
        if !has_column(conn, table, "autonomy") {
            bail!("schema v112 migration did not add {table}.autonomy");
        }
    }
    Ok(())
}

/// v113: lane rule id, automation proposals, approval push nonces (THE-2200/2202).
/// Additive: `agent_dispatches.automation_rule` is NULL for manual dispatches;
/// both tables are written only by the daemon.
pub(crate) fn migrate_v113(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "automation_rule") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN automation_rule TEXT",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_proposals (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           approval_issue TEXT NOT NULL,
           approval_stage TEXT NOT NULL,
           approval_sha TEXT NOT NULL,
           rule_id TEXT NOT NULL,
           repo_root TEXT NOT NULL,
           issue_id TEXT NOT NULL,
           provider TEXT NOT NULL,
           account TEXT NOT NULL,
           stage TEXT NOT NULL,
           base_sha TEXT NOT NULL,
           created_at_ms INTEGER NOT NULL,
           expires_at_ms INTEGER NOT NULL,
           state TEXT NOT NULL DEFAULT 'pending'
             CHECK (state IN ('pending','started','rejected','expired','failed')),
           UNIQUE (approval_issue, approval_stage, approval_sha)
         );
         CREATE TABLE IF NOT EXISTS approval_push_nonces (
           nonce_hash TEXT PRIMARY KEY,
           issue_id TEXT NOT NULL,
           stage TEXT NOT NULL,
           commit_sha TEXT NOT NULL,
           created_at_ms INTEGER NOT NULL,
           expires_at_ms INTEGER NOT NULL,
           used_at_ms INTEGER
         );",
    )?;
    Ok(())
}

pub(crate) fn verify_v113_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "automation_rule") {
        bail!("schema v113 migration did not add agent_dispatches.automation_rule");
    }
    conn.prepare(
        "SELECT id, approval_issue, approval_stage, approval_sha, rule_id, repo_root, issue_id, \
         provider, account, stage, base_sha, created_at_ms, expires_at_ms, state \
         FROM automation_proposals LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v113 incomplete: automation_proposals unusable ({e})"))?;
    conn.prepare(
        "SELECT nonce_hash, issue_id, stage, commit_sha, created_at_ms, expires_at_ms, used_at_ms \
         FROM approval_push_nonces LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v113 incomplete: approval_push_nonces unusable ({e})"))?;
    Ok(())
}

/// v114: producer leases (single headless producer per kind, THE-2208).
/// Additive: at most one row per producer kind (four), written only by the
/// daemon's producer owner, so no vacuum entry.
pub(crate) fn migrate_v114(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS producer_leases (
           producer TEXT PRIMARY KEY
             CHECK (producer IN ('tracker','pr_poll','mentions','pr_queue')),
           holder TEXT NOT NULL,
           holder_pid INTEGER NOT NULL,
           acquired_at_ms INTEGER NOT NULL,
           expires_at_ms INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

pub(crate) fn verify_v114_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT producer, holder, holder_pid, acquired_at_ms, expires_at_ms \
         FROM producer_leases LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v114 incomplete: producer_leases unusable ({e})"))?;
    Ok(())
}

/// The stored `CREATE TABLE` text of `table`, or `None` when it is absent.
fn table_sql(conn: &Connection, table: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// v116: producer kinds beyond the four (the CHECK list dropped; ProducerKind::parse gates rows) and inbox account state (THE-2214).
/// One transaction. The `producer_leases` rebuild runs only while its CHECK
/// still pins the original four kinds (`'pr_queue'` in the stored SQL), so a
/// second run is a no-op. No vacuum entry: the producer owner prunes
/// `inbox_account_state` rows for accounts no longer configured.
pub(crate) fn migrate_v116(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let pinned = table_sql(&tx, "producer_leases")?.is_some_and(|sql| sql.contains("'pr_queue'"));
    if pinned {
        tx.execute_batch(
            "DROP TABLE IF EXISTS producer_leases_v116;
             CREATE TABLE producer_leases_v116 (
               producer TEXT PRIMARY KEY CHECK (length(producer) BETWEEN 1 AND 32),
               holder TEXT NOT NULL,
               holder_pid INTEGER NOT NULL,
               acquired_at_ms INTEGER NOT NULL,
               expires_at_ms INTEGER NOT NULL
             );
             INSERT INTO producer_leases_v116
               (producer, holder, holder_pid, acquired_at_ms, expires_at_ms)
             SELECT producer, holder, holder_pid, acquired_at_ms, expires_at_ms
             FROM producer_leases;
             DROP TABLE producer_leases;
             ALTER TABLE producer_leases_v116 RENAME TO producer_leases;",
        )?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS inbox_account_state (
           account TEXT PRIMARY KEY,
           kind TEXT NOT NULL,
           config_digest TEXT NOT NULL DEFAULT '',
           cursor TEXT NOT NULL DEFAULT '',
           seen_json TEXT NOT NULL DEFAULT '[]',
           baselined INTEGER NOT NULL DEFAULT 0,
           last_poll_ms INTEGER NOT NULL DEFAULT 0,
           last_ok_ms INTEGER NOT NULL DEFAULT 0,
           last_error TEXT NOT NULL DEFAULT '',
           item_count INTEGER NOT NULL DEFAULT 0
         );",
    )?;
    tx.commit()?;
    Ok(())
}

/// The read-only half of [`verify_v116_schema`]: both tables are usable and
/// the stored `producer_leases` SQL no longer pins the four kinds. The fast
/// open path runs only this, so a plain open still takes no write lock.
pub(crate) fn verify_v116_shape(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT producer, holder, holder_pid, acquired_at_ms, expires_at_ms \
         FROM producer_leases LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v116 incomplete: producer_leases unusable ({e})"))?;
    conn.prepare(
        "SELECT account, kind, config_digest, cursor, seen_json, baselined, \
         last_poll_ms, last_ok_ms, last_error, item_count \
         FROM inbox_account_state LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v116 incomplete: inbox_account_state unusable ({e})"))?;
    if table_sql(conn, "producer_leases")?.is_some_and(|sql| sql.contains("'pr_queue'")) {
        bail!(
            "schema v116 incomplete: producer_leases still pins the four producer kinds and refuses an inbox lease"
        );
    }
    Ok(())
}

/// Verify v116: both tables are usable, and an `inbox` lease row is
/// insertable (probed inside a SAVEPOINT that is always rolled back). Run on
/// the migration path, which already holds write intent.
pub(crate) fn verify_v116_schema(conn: &Connection) -> Result<()> {
    verify_v116_shape(conn)?;
    conn.execute_batch("SAVEPOINT verify_v116")?;
    let probe = conn.execute(
        "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
         VALUES ('inbox', 'verify_v116', 0, 0, 0) \
         ON CONFLICT(producer) DO NOTHING",
        [],
    );
    conn.execute_batch("ROLLBACK TO verify_v116; RELEASE verify_v116")?;
    probe.map_err(|e| {
        anyhow::anyhow!("schema v116 incomplete: producer_leases refuses an inbox lease ({e})")
    })?;
    Ok(())
}

/// v117: pr_queue.admission_refusal + admission_refusal_head, the typed reason
/// the last PR-agent dispatch for a head was refused, and the head it
/// describes (THE-1991). Purely additive: a pre-v117 row reads back as no
/// refusal, which is exactly the pre-change behaviour, so no vacuum entry.
pub(crate) fn migrate_v117(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    for column in ["admission_refusal", "admission_refusal_head"] {
        if !present.iter().any(|name| name.as_str() == column) {
            let sql = format!("ALTER TABLE pr_queue ADD COLUMN {column} TEXT");
            conn.execute(&sql, [])?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v117_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pr_queue");
    for column in ["admission_refusal", "admission_refusal_head"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v117 migration did not add pr_queue.{column}");
        }
    }
    Ok(())
}

/// v118: `remote_health` (the sampler's latest and previous probe reading per
/// remote sandbox) and `remote_events` (bounded restart / OOM journal),
/// OpenSpec `remote-sandbox-visibility` (THE-2712). New tables only: a pre-v118
/// database simply has no readings yet.
pub(crate) fn migrate_v118(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS remote_health (
           sandbox_key TEXT PRIMARY KEY,
           sampled_at_ms INTEGER NOT NULL,
           sample TEXT,
           prev_sample TEXT,
           provider_state TEXT
         );
         CREATE TABLE IF NOT EXISTS remote_events (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           sandbox_key TEXT NOT NULL,
           at_ms INTEGER NOT NULL,
           kind TEXT NOT NULL,
           detail TEXT NOT NULL DEFAULT '{}'
         );
         CREATE INDEX IF NOT EXISTS idx_remote_events_key ON remote_events(sandbox_key, id);",
    )?;
    Ok(())
}

/// v119: normalize legacy pipeline roster issue ids and resolve unprefixed
/// aliases only when exactly one provider identity exists for that key.
pub(crate) fn migrate_v119(conn: &Connection) -> Result<Vec<String>> {
    use std::collections::{BTreeSet, HashMap};

    let mut stmt = conn.prepare("SELECT id, issue_id FROM agent_dispatches ORDER BY id")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut providers: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (_, issue_id) in &rows {
        if let Some((Some(provider), key)) = normalized_issue_parts(issue_id) {
            providers
                .entry(key.to_ascii_lowercase())
                .or_default()
                .insert(provider);
        }
    }

    let mut collisions = BTreeSet::new();
    let tx = conn.unchecked_transaction()?;
    for (id, issue_id) in rows {
        let Some((provider, key)) = normalized_issue_parts(&issue_id) else {
            continue;
        };
        let canonical = match provider {
            Some(provider) => format!("{provider}:{key}"),
            None => match providers.get(&key.to_ascii_lowercase()) {
                Some(candidates) if candidates.len() == 1 => {
                    format!("{}:{key}", candidates.first().expect("one provider"))
                }
                Some(candidates) if candidates.len() > 1 => {
                    collisions.insert(format!(
                        "{} (providers: {})",
                        key,
                        candidates.iter().cloned().collect::<Vec<_>>().join(", ")
                    ));
                    issue_id.clone()
                }
                _ => key,
            },
        };
        if canonical != issue_id {
            tx.execute(
                "UPDATE agent_dispatches SET issue_id=?1 WHERE id=?2",
                params![canonical, id],
            )?;
        }
    }
    tx.commit()?;
    Ok(collisions.into_iter().collect())
}

/// v120: legacy undo marks were keyed by `GitLoc::path()`. Keep only marks
/// whose key is still a registered host-side worktree key; remote sandbox
/// paths such as `/workspace` are ambiguous and cannot be safely reassigned.
pub(crate) fn migrate_v120(conn: &Connection) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM undo_marks
         WHERE worktree NOT IN (SELECT worktree FROM worktrees)",
        [],
    )?)
}

/// v121: retain the exact Lead lease proof that authorized each dispatch
/// claim, so later pipeline terminal work cannot borrow a replacement holder's
/// proof from the live lease row.
pub(crate) fn migrate_v121(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for (column, definition) in [
        ("lead_lease_owner", "TEXT"),
        ("lead_lease_generation", "INTEGER"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE agent_dispatches ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v121_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for column in ["lead_lease_owner", "lead_lease_generation"] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v121 migration did not add agent_dispatches.{column}");
        }
    }
    Ok(())
}

/// v141: persist the immutable client intent for a stage launch on its roster row.
pub(crate) fn migrate_v141(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for (column, definition) in [
        ("stage_launch_id", "TEXT"),
        ("stage_launch_run_gen", "INTEGER"),
        ("stage_launch_config_digest", "TEXT"),
        ("stage_launch_issuer", "TEXT"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE agent_dispatches ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_dispatch_stage_launch_id \
         ON agent_dispatches(stage_launch_id) WHERE stage_launch_id IS NOT NULL;",
    )?;
    Ok(())
}

pub(crate) fn verify_v141_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "agent_dispatches");
    for column in [
        "stage_launch_id",
        "stage_launch_run_gen",
        "stage_launch_config_digest",
        "stage_launch_issuer",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v141 migration did not add agent_dispatches.{column}");
        }
    }
    let index_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' \
             AND name='idx_agent_dispatch_stage_launch_id'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let normalized_index = index_sql.unwrap_or_default().to_ascii_lowercase();
    if !normalized_index.contains("create unique index")
        || !normalized_index.contains("on agent_dispatches(stage_launch_id)")
        || !normalized_index.contains("where stage_launch_id is not null")
    {
        bail!("schema v141 migration did not add the unique stage launch id index");
    }
    Ok(())
}

/// v123: quarantine legacy lease rows whose identity cannot pass the DB API's
/// printable non-whitespace ASCII and 128-byte contract, then enforce it in
/// SQLite as well. Quarantine stores the original identity bytes so malformed
/// UTF-8 does not need to be decoded or echoed into diagnostics.
pub(crate) fn migrate_v123(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS pipeline_lease_quarantine (
           legacy_rowid INTEGER PRIMARY KEY,
           name_bytes BLOB NOT NULL,
           owner_bytes BLOB NOT NULL,
           acquired_at_ms INTEGER NOT NULL,
           expires_at_ms INTEGER NOT NULL,
           generation INTEGER NOT NULL,
           quarantined_at_ms INTEGER NOT NULL
         );",
    )?;
    let constrained = table_sql(&tx, "pipeline_leases")?
        .is_some_and(|sql| sql.contains("lease_identity_bytes_v123"));
    if !constrained {
        tx.execute(
            "INSERT OR IGNORE INTO pipeline_lease_quarantine
               (legacy_rowid, name_bytes, owner_bytes, acquired_at_ms,
                expires_at_ms, generation, quarantined_at_ms)
             SELECT rowid, COALESCE(CAST(name AS BLOB), x''),
                    COALESCE(CAST(owner AS BLOB), x''), acquired_at_ms,
                    expires_at_ms, generation, ?1
             FROM pipeline_leases
             WHERE NOT (
               typeof(name)='text' AND length(CAST(name AS BLOB)) BETWEEN 1 AND 128
               AND name NOT GLOB '*[^!-~]*'
               AND instr(name, char(0)) = 0
               AND typeof(owner)='text' AND length(CAST(owner AS BLOB)) BETWEEN 1 AND 128
               AND owner NOT GLOB '*[^!-~]*'
               AND instr(owner, char(0)) = 0
             )",
            [crate::util::now_ms()],
        )?;
        tx.execute_batch(
            "DELETE FROM pipeline_leases
             WHERE NOT (
               typeof(name)='text' AND length(CAST(name AS BLOB)) BETWEEN 1 AND 128
               AND name NOT GLOB '*[^!-~]*'
               AND instr(name, char(0)) = 0
               AND typeof(owner)='text' AND length(CAST(owner AS BLOB)) BETWEEN 1 AND 128
               AND owner NOT GLOB '*[^!-~]*'
               AND instr(owner, char(0)) = 0
             );
             CREATE TABLE pipeline_leases_v123 (
               name TEXT PRIMARY KEY
                 CONSTRAINT lease_identity_bytes_v123 CHECK (
                   typeof(name)='text' AND length(CAST(name AS BLOB)) BETWEEN 1 AND 128
                   AND name NOT GLOB '*[^!-~]*'
                   AND instr(name, char(0)) = 0
                 ),
               owner TEXT NOT NULL CONSTRAINT lease_owner_bytes_v123 CHECK (
                 typeof(owner)='text' AND length(CAST(owner AS BLOB)) BETWEEN 1 AND 128
                 AND owner NOT GLOB '*[^!-~]*'
                 AND instr(owner, char(0)) = 0
               ),
               acquired_at_ms INTEGER NOT NULL,
               expires_at_ms INTEGER NOT NULL,
               generation INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO pipeline_leases_v123
               (name, owner, acquired_at_ms, expires_at_ms, generation)
             SELECT name, owner, acquired_at_ms, expires_at_ms, generation
             FROM pipeline_leases;
             DROP TABLE pipeline_leases;
             ALTER TABLE pipeline_leases_v123 RENAME TO pipeline_leases;
             CREATE INDEX idx_pipeline_leases_expiry
               ON pipeline_leases(expires_at_ms);",
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v123_schema(conn: &Connection) -> Result<()> {
    let sql = table_sql(conn, "pipeline_leases")?
        .ok_or_else(|| anyhow::anyhow!("schema v123 is missing pipeline_leases"))?;
    if !sql.contains("lease_identity_bytes_v123") || !sql.contains("lease_owner_bytes_v123") {
        bail!("schema v123 pipeline_leases is missing identity byte constraints");
    }
    conn.prepare(
        "SELECT legacy_rowid, name_bytes, owner_bytes, acquired_at_ms,
                expires_at_ms, generation, quarantined_at_ms
         FROM pipeline_lease_quarantine LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v123 quarantine table is unusable ({e})"))?;
    verify_v78_schema(conn)?;
    Ok(())
}

/// v124: durable lane queue rows and append-only lane event records.
pub(crate) fn migrate_v124(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS lanes (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           queue TEXT NOT NULL,
           issue TEXT NOT NULL,
           model TEXT,
           reviewer TEXT,
           base TEXT,
           worktree TEXT,
           branch TEXT,
           state TEXT NOT NULL CHECK(state IN
             ('queued','running','done','failed','rejected','interrupted')),
           dispatch_id INTEGER,
           pgid INTEGER,
           started_ms INTEGER,
           ended_ms INTEGER,
           attempt INTEGER NOT NULL DEFAULT 0 CHECK(attempt >= 0),
           brief_path TEXT,
           priority INTEGER NOT NULL DEFAULT 0,
           created_ms INTEGER NOT NULL,
           UNIQUE(queue, issue, attempt)
         );
         CREATE INDEX IF NOT EXISTS idx_lanes_queue_state_priority
           ON lanes(queue, state, priority DESC, id ASC);
         CREATE TABLE IF NOT EXISTS lane_events (
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           lane_id INTEGER NOT NULL REFERENCES lanes(id) ON DELETE CASCADE,
           at_ms INTEGER NOT NULL,
           kind TEXT NOT NULL,
           detail TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_lane_events_lane_time
           ON lane_events(lane_id, at_ms, id);",
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v124_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT id, queue, issue, model, reviewer, base, worktree, branch, state,
                dispatch_id, pgid, started_ms, ended_ms, attempt, brief_path,
                priority, created_ms FROM lanes LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v124 lanes table is unusable ({error})"))?;
    conn.prepare("SELECT id, lane_id, at_ms, kind, detail FROM lane_events LIMIT 0")
        .map_err(|error| anyhow::anyhow!("schema v124 lane_events table is unusable ({error})"))?;
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_lanes_queue_state_priority'",
        [],
        |_| Ok(()),
    )?;
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_lane_events_lane_time'",
        [],
        |_| Ok(()),
    )?;
    let unique_indexes = {
        let mut statement =
            conn.prepare("SELECT name FROM pragma_index_list('lanes') WHERE \"unique\"=1")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut has_attempt_key = false;
    for name in unique_indexes {
        let columns = {
            let mut statement =
                conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
            let rows = statement.query_map([name], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if columns == ["queue", "issue", "attempt"] {
            has_attempt_key = true;
            break;
        }
    }
    if !has_attempt_key {
        anyhow::bail!("schema v124 lanes table is missing UNIQUE(queue, issue, attempt)");
    }
    Ok(())
}

/// v125: retain verified failed-job names after the bounded CI-log cache evicts them.
pub(crate) fn migrate_v125(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_run_failed_jobs (
           worktree TEXT NOT NULL,
           run_id   TEXT NOT NULL,
           job_id   TEXT NOT NULL,
           job_name TEXT NOT NULL,
           PRIMARY KEY (worktree, run_id, job_id)
         );",
    )?;
    Ok(())
}

pub(crate) fn verify_v125_schema(conn: &Connection) -> Result<()> {
    conn.prepare("SELECT worktree, run_id, job_id, job_name FROM ci_run_failed_jobs LIMIT 0")
        .map_err(|error| {
            anyhow::anyhow!("schema v125 ci_run_failed_jobs table is unusable ({error})")
        })?;
    Ok(())
}

/// v126: cloud worker ledger and its append-only provider event log (THE-2877).
/// Purely additive new tables.
pub(crate) fn migrate_v126(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS cloud_workers (
           id TEXT PRIMARY KEY,
           env TEXT NOT NULL,
           provider TEXT NOT NULL,
           provider_account TEXT NOT NULL DEFAULT 'default',
           provider_ref TEXT,
           worktree TEXT NOT NULL DEFAULT '',
           base_sha TEXT NOT NULL DEFAULT '',
           state TEXT NOT NULL CHECK(state IN
             ('queued','starting','running','completed','failed','cancelled')),
           waiting_approval INTEGER NOT NULL DEFAULT 0,
           roster_id INTEGER,
           cost_usd REAL NOT NULL DEFAULT 0,
           events_cursor TEXT,
           collected INTEGER NOT NULL DEFAULT 0,
           archived INTEGER NOT NULL DEFAULT 0,
           cancel_pending INTEGER NOT NULL DEFAULT 0,
           note TEXT,
           created_ms INTEGER NOT NULL,
           updated_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS cloud_worker_events (
           seq INTEGER PRIMARY KEY AUTOINCREMENT,
           worker_id TEXT NOT NULL REFERENCES cloud_workers(id) ON DELETE CASCADE,
           provider_event_id TEXT NOT NULL,
           at_ms INTEGER NOT NULL,
           kind TEXT NOT NULL,
           detail TEXT NOT NULL DEFAULT '',
           approval_id TEXT,
           approval_summary TEXT,
           UNIQUE(worker_id, provider_event_id)
         );
         CREATE TABLE IF NOT EXISTS cloud_worker_event_ids (
           worker_id TEXT NOT NULL REFERENCES cloud_workers(id) ON DELETE CASCADE,
           provider_event_id TEXT NOT NULL,
           PRIMARY KEY(worker_id, provider_event_id)
         );
         CREATE TABLE IF NOT EXISTS cloud_worker_approvals (
           worker_id TEXT NOT NULL REFERENCES cloud_workers(id) ON DELETE CASCADE,
           request_id TEXT NOT NULL,
           summary TEXT NOT NULL DEFAULT '',
           resolved INTEGER NOT NULL DEFAULT 0,
           PRIMARY KEY(worker_id, request_id)
         );",
    )?;
    for (table, column, definition) in [
        (
            "cloud_workers",
            "provider_account",
            "TEXT NOT NULL DEFAULT 'default'",
        ),
        (
            "cloud_workers",
            "cancel_pending",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("cloud_worker_events", "approval_id", "TEXT"),
        ("cloud_worker_events", "approval_summary", "TEXT"),
    ] {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            rusqlite::params![table, column],
            |row| row.get(0),
        )?;
        if !exists {
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_cloud_workers_provider_scope_ref
           ON cloud_workers(env, provider, provider_account, provider_ref) WHERE provider_ref IS NOT NULL;",
    )?;
    tx.execute_batch(
        "DELETE FROM cloud_worker_approvals
          WHERE request_id = ''
            AND EXISTS (
              SELECT 1 FROM cloud_worker_events e
               WHERE e.worker_id = cloud_worker_approvals.worker_id
                 AND e.kind = 'approval_requested'
                 AND e.approval_id IS NULL
                 AND e.detail IS NOT NULL
                 AND e.detail <> ''
                 AND instr(e.detail, char(10)) = 0
                 AND COALESCE(e.approval_summary, e.detail) = cloud_worker_approvals.summary
            );
         INSERT OR IGNORE INTO cloud_worker_event_ids(worker_id, provider_event_id)
           SELECT worker_id, provider_event_id FROM cloud_worker_events;
         INSERT OR IGNORE INTO cloud_worker_approvals(worker_id, request_id, summary, resolved)
           SELECT worker_id,
                  COALESCE(approval_id,
                    CASE WHEN instr(detail, char(10)) > 0
                         THEN substr(detail, 1, instr(detail, char(10)) - 1)
                         ELSE COALESCE(detail, '') END),
                  COALESCE(approval_summary,
                    CASE WHEN instr(detail, char(10)) > 0
                         THEN substr(detail, instr(detail, char(10)) + 1)
                         ELSE '' END), 0
             FROM cloud_worker_events WHERE kind='approval_requested';
         UPDATE cloud_worker_approvals SET resolved=1 WHERE EXISTS (
           SELECT 1 FROM cloud_worker_events e WHERE e.worker_id=cloud_worker_approvals.worker_id
             AND e.kind='approval_resolved' AND COALESCE(e.approval_id,e.detail)=cloud_worker_approvals.request_id);",
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v126_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT id, env, provider, provider_account, provider_ref, worktree, base_sha, state,
                waiting_approval, roster_id, cost_usd, events_cursor, collected,
                archived, cancel_pending, note, created_ms, updated_ms FROM cloud_workers LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v126 cloud_workers table is unusable ({e})"))?;
    conn.prepare(
        "SELECT seq, worker_id, provider_event_id, at_ms, kind, detail
         FROM cloud_worker_events LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v126 cloud_worker_events table is unusable ({e})"))?;
    conn.prepare("SELECT worker_id, provider_event_id, approval_id, approval_summary FROM cloud_worker_events LIMIT 0")
        .map_err(|e| anyhow::anyhow!("schema v126 cloud_worker_events projection is unusable ({e})"))?;
    conn.prepare("SELECT worker_id, provider_event_id FROM cloud_worker_event_ids LIMIT 0")
        .map_err(|e| {
            anyhow::anyhow!("schema v126 cloud_worker_event_ids table is unusable ({e})")
        })?;
    conn.prepare(
        "SELECT worker_id, request_id, summary, resolved FROM cloud_worker_approvals LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v126 cloud_worker_approvals table is unusable ({e})"))?;
    let unique_indexes = {
        let mut statement = conn.prepare(
            "SELECT name FROM pragma_index_list('cloud_worker_events') WHERE \"unique\"=1",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut has_event_key = false;
    for name in unique_indexes {
        let mut statement =
            conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
        let rows = statement.query_map([name], |row| row.get::<_, String>(0))?;
        if rows.collect::<rusqlite::Result<Vec<_>>>()? == ["worker_id", "provider_event_id"] {
            has_event_key = true;
            break;
        }
    }
    if !has_event_key {
        anyhow::bail!(
            "schema v126 cloud_worker_events is missing UNIQUE(worker_id, provider_event_id)"
        );
    }
    Ok(())
}

/// v127: a bounded cache of the last successful sandbox backend per local
/// host/config/runtime identity.
pub(crate) fn migrate_v127(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sandbox_backend_hints (
           host_identity TEXT NOT NULL
             CHECK(length(CAST(host_identity AS BLOB)) BETWEEN 1 AND 256),
           config_fingerprint TEXT NOT NULL
             CHECK(length(CAST(config_fingerprint AS BLOB)) BETWEEN 1 AND 128),
           binary_identity TEXT NOT NULL
             CHECK(length(CAST(binary_identity AS BLOB)) BETWEEN 1 AND 256),
           backend TEXT NOT NULL
             CHECK(length(CAST(backend AS BLOB)) BETWEEN 1 AND 32),
           succeeded_at_ms INTEGER NOT NULL CHECK(succeeded_at_ms >= 0),
           generation INTEGER NOT NULL CHECK(generation > 0),
           PRIMARY KEY(host_identity, config_fingerprint, binary_identity)
         );
         CREATE INDEX IF NOT EXISTS idx_sandbox_backend_hints_age
           ON sandbox_backend_hints(succeeded_at_ms DESC, generation DESC);",
    )?;
    Ok(())
}

pub(crate) fn verify_v127_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT host_identity, config_fingerprint, binary_identity, backend,
                succeeded_at_ms, generation FROM sandbox_backend_hints LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v127 sandbox_backend_hints is unusable ({error})"))?;
    conn.query_row(
        "SELECT 1 FROM sqlite_master
         WHERE type='index' AND name='idx_sandbox_backend_hints_age'",
        [],
        |_| Ok(()),
    )?;
    let mut has_primary_key = false;
    for (index_name, origin) in {
        let mut statement = conn.prepare(
            "SELECT name, origin FROM pragma_index_list('sandbox_backend_hints') ORDER BY seq",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    } {
        if origin != "pk" {
            continue;
        }
        let columns = {
            let mut statement =
                conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
            let rows = statement.query_map([index_name], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if columns
            == vec![
                "host_identity".to_string(),
                "config_fingerprint".to_string(),
                "binary_identity".to_string(),
            ]
        {
            has_primary_key = true;
            break;
        }
    }
    if !has_primary_key {
        bail!("schema v127 sandbox_backend_hints is missing its composite primary key");
    }
    Ok(())
}

/// v128: retain the global sandbox hint generation fence after bounded-row
/// eviction.
pub(crate) fn migrate_v128(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sandbox_backend_hint_fence (
           id INTEGER PRIMARY KEY CHECK(id=1),
           last_generation INTEGER NOT NULL CHECK(last_generation >= 0)
         );
         INSERT OR IGNORE INTO sandbox_backend_hint_fence (id, last_generation)
           SELECT 1, COALESCE(MAX(generation), 0) FROM sandbox_backend_hints;",
    )?;
    Ok(())
}

pub(crate) fn verify_v128_schema(conn: &Connection) -> Result<()> {
    let generation: i64 = conn
        .query_row(
            "SELECT last_generation FROM sandbox_backend_hint_fence WHERE id=1",
            [],
            |row| row.get(0),
        )
        .map_err(|error| {
            anyhow::anyhow!("schema v128 sandbox backend hint fence is unusable ({error})")
        })?;
    if generation < 0 {
        bail!("schema v128 sandbox backend hint fence has a negative generation");
    }
    Ok(())
}

/// v129: persist exact-head lane review eligibility and verifier leases/results.
pub(crate) fn migrate_v129(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS lane_verifications (
           lane_id INTEGER PRIMARY KEY REFERENCES lanes(id) ON DELETE CASCADE,
           head_sha TEXT NOT NULL,
           reviewed_head_sha TEXT NOT NULL,
           commits_ahead INTEGER NOT NULL CHECK(commits_ahead >= 0),
           review_verdict TEXT NOT NULL,
           state TEXT NOT NULL CHECK(state IN ('reviewed','verifying','verified','verify-failed')),
           verifier_owner TEXT,
           claim_generation INTEGER NOT NULL DEFAULT 0 CHECK(claim_generation >= 0),
           lease_until_ms INTEGER,
           claimed_head_sha TEXT,
           result_exit_code INTEGER,
           diagnostic TEXT,
           completed_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_lane_verifications_reviewed
           ON lane_verifications(state, lane_id DESC);
         CREATE INDEX IF NOT EXISTS idx_lane_verifications_lease
           ON lane_verifications(state, lease_until_ms);",
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v129_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT lane_id, head_sha, reviewed_head_sha, commits_ahead, review_verdict, state,
                verifier_owner, claim_generation, lease_until_ms, claimed_head_sha, result_exit_code,
                diagnostic, completed_ms FROM lane_verifications LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v129 lane_verifications is unusable ({error})"))?;
    for (name, columns) in [
        ("idx_lane_verifications_reviewed", vec!["state", "lane_id"]),
        (
            "idx_lane_verifications_lease",
            vec!["state", "lease_until_ms"],
        ),
    ] {
        let actual = {
            let mut statement =
                conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
            let rows = statement.query_map([name], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        anyhow::ensure!(
            actual.iter().map(String::as_str).collect::<Vec<_>>() == columns,
            "schema v129 index {name} has unexpected columns"
        );
    }
    Ok(())
}

/// Add attempt, provider generation and row version to warm-pool rows.
/// Existing rows remain readable for reconciliation, but NULL identity fields
/// ensure they cannot be treated as generation-authoritative ownership.
pub(crate) fn migrate_v130(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "pool_spares");
    for (column, definition) in [
        ("provider_scope", "TEXT"),
        ("attempt_id", "TEXT"),
        ("resource_generation", "INTEGER"),
        ("row_version", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE pool_spares ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS pool_spares_validate_owner_insert;
         DROP TRIGGER IF EXISTS pool_spares_preserve_legacy_authority;
         DROP TRIGGER IF EXISTS pool_spares_require_versioned_update;
         DROP TRIGGER IF EXISTS pool_spares_require_versioned_delete;
         DROP TRIGGER IF EXISTS pool_spares_prevent_replacement;
         DROP TRIGGER IF EXISTS pool_spares_reject_reused_attempt;
         DROP TRIGGER IF EXISTS pool_spares_record_attempt;
         DROP TRIGGER IF EXISTS pool_spares_validate_delete_authorization;
         DROP TRIGGER IF EXISTS pool_spares_clear_delete_authorization;",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pool_spare_attempt_history (
             attempt_id TEXT PRIMARY KEY
           );
         CREATE TABLE IF NOT EXISTS pool_spare_delete_authorizations (
             sandbox_name TEXT PRIMARY KEY, attempt_id TEXT NOT NULL,
             resource_generation INTEGER NOT NULL, row_version INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO pool_spare_attempt_history(attempt_id)
           SELECT attempt_id FROM pool_spares WHERE attempt_id IS NOT NULL;
         CREATE TRIGGER IF NOT EXISTS pool_spares_prevent_replacement
           BEFORE INSERT ON pool_spares
           WHEN EXISTS (SELECT 1 FROM pool_spares WHERE sandbox_name=NEW.sandbox_name)
           BEGIN SELECT RAISE(ABORT, 'warm pool: existing spare row cannot be replaced'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_record_attempt
           AFTER INSERT ON pool_spares
           WHEN NEW.attempt_id IS NOT NULL
           BEGIN
             INSERT INTO pool_spare_attempt_history(attempt_id) VALUES(NEW.attempt_id);
           END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_reject_reused_attempt
           BEFORE INSERT ON pool_spares
           WHEN NEW.attempt_id IS NOT NULL AND EXISTS (
             SELECT 1 FROM pool_spare_attempt_history WHERE attempt_id=NEW.attempt_id
           )
           BEGIN SELECT RAISE(ABORT, 'warm pool: attempt ID was already used'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_validate_owner_insert
           BEFORE INSERT ON pool_spares
           WHEN NOT (
             (NEW.provider_scope IS NULL AND NEW.attempt_id IS NULL
                AND NEW.resource_generation IS NULL AND NEW.row_version=0) OR
             (typeof(NEW.provider_scope)='text'
                AND NEW.provider_scope=trim(NEW.provider_scope)
                AND NEW.provider_scope=replace(replace(replace(replace(
                    NEW.provider_scope,' ',''),char(9),''),char(10),''),char(13),'')
                AND instr(NEW.provider_scope, ':') > 1
                AND instr(substr(NEW.provider_scope, instr(NEW.provider_scope, ':') + 1), ':') > 1
                AND instr(substr(NEW.provider_scope,
                    instr(NEW.provider_scope, ':') +
                    instr(substr(NEW.provider_scope, instr(NEW.provider_scope, ':') + 1), ':') + 1), ':') = 0
                AND length(trim(substr(NEW.provider_scope, 1,
                    instr(NEW.provider_scope, ':') - 1))) > 0
                AND length(trim(substr(NEW.provider_scope,
                    instr(NEW.provider_scope, ':') + 1,
                    instr(substr(NEW.provider_scope, instr(NEW.provider_scope, ':') + 1), ':') - 1))) > 0
                AND length(trim(substr(NEW.provider_scope,
                    instr(NEW.provider_scope, ':') +
                    instr(substr(NEW.provider_scope, instr(NEW.provider_scope, ':') + 1), ':') + 1))) > 0
                AND typeof(NEW.attempt_id)='text' AND length(trim(NEW.attempt_id)) > 0
                AND typeof(NEW.resource_generation)='integer' AND NEW.resource_generation >= 0
                AND NEW.row_version=0)
           )
           BEGIN SELECT RAISE(ABORT, 'warm pool: incomplete ownership identity'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_preserve_legacy_authority
           BEFORE UPDATE ON pool_spares
           WHEN OLD.attempt_id IS NULL AND NEW.attempt_id IS NOT NULL
           BEGIN SELECT RAISE(ABORT, 'warm pool: legacy row cannot gain generation authority'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_require_versioned_update
           BEFORE UPDATE ON pool_spares
           WHEN OLD.attempt_id IS NOT NULL AND (
             NEW.attempt_id IS NOT OLD.attempt_id OR
             NEW.provider_scope IS NOT OLD.provider_scope OR
             NEW.resource_generation IS NOT OLD.resource_generation OR
             NEW.row_version != OLD.row_version + 1
           )
           BEGIN SELECT RAISE(ABORT, 'warm pool: owned spare requires exact versioned mutation'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_require_versioned_delete
           BEFORE DELETE ON pool_spares
           WHEN OLD.attempt_id IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM pool_spare_delete_authorizations
              WHERE sandbox_name=OLD.sandbox_name AND attempt_id=OLD.attempt_id
                AND resource_generation=OLD.resource_generation AND row_version=OLD.row_version
           )
           BEGIN SELECT RAISE(ABORT, 'warm pool: owned spare requires versioned delete'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_validate_delete_authorization
           BEFORE INSERT ON pool_spare_delete_authorizations
           WHEN NOT EXISTS (
             SELECT 1 FROM pool_spares
              WHERE sandbox_name=NEW.sandbox_name AND attempt_id=NEW.attempt_id
                AND resource_generation=NEW.resource_generation
                AND row_version=NEW.row_version AND state='deleting'
           )
           BEGIN SELECT RAISE(ABORT, 'warm pool: delete authorization does not match deleting row'); END;
         CREATE TRIGGER IF NOT EXISTS pool_spares_clear_delete_authorization
           AFTER DELETE ON pool_spares
           WHEN OLD.attempt_id IS NOT NULL
           BEGIN DELETE FROM pool_spare_delete_authorizations WHERE sandbox_name=OLD.sandbox_name; END;",
    )?;
    Ok(())
}

pub(crate) fn verify_v130_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT sandbox_name, repo_path, env_name, state, checkpoint_id, lock_hash,
                created_at, updated_at, provider_scope, attempt_id,
                resource_generation, row_version FROM pool_spares LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("warm-spare ownership schema is unusable ({error})"))?;
    let history_table: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='pool_spare_attempt_history'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if history_table.is_none() {
        bail!("warm-spare migration did not add durable attempt history");
    }
    for trigger in [
        "pool_spares_validate_owner_insert",
        "pool_spares_preserve_legacy_authority",
        "pool_spares_require_versioned_update",
        "pool_spares_require_versioned_delete",
        "pool_spares_prevent_replacement",
        "pool_spares_reject_reused_attempt",
        "pool_spares_record_attempt",
        "pool_spares_validate_delete_authorization",
        "pool_spares_clear_delete_authorization",
    ] {
        let present: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='trigger' AND name=?1",
                [trigger],
                |row| row.get(0),
            )
            .optional()?;
        if present.is_none() {
            bail!("warm-spare migration did not add {trigger}");
        }
    }
    Ok(())
}

pub(crate) fn verify_v134_schema(conn: &Connection) -> Result<()> {
    let columns = {
        let mut statement = conn.prepare("PRAGMA table_info(pr_file_views)")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let expected = [
        ("worktree", "TEXT", 1, 1),
        ("pr_number", "INTEGER", 1, 2),
        ("file_path", "TEXT", 1, 3),
        ("viewed_at", "INTEGER", 1, 0),
    ];
    if columns.len() != expected.len()
        || columns.iter().zip(expected).any(|(actual, expected)| {
            actual.0.as_str() != expected.0
                || !actual.1.eq_ignore_ascii_case(expected.1)
                || actual.2 != expected.2
                || actual.3 != expected.3
        })
    {
        anyhow::bail!("schema v134 pr_file_views table has an incompatible shape or primary key");
    }
    Ok(())
}

/// v132: retain why a warm-pool spare was quarantined so `thegn doctor` can
/// distinguish a missing provider resource from a provider/API failure.
pub(crate) fn migrate_v132(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pool_spares", "quarantine_reason") {
        conn.execute(
            "ALTER TABLE pool_spares ADD COLUMN quarantine_reason TEXT",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_v132_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "pool_spares", "quarantine_reason") {
        bail!("pool_spares.quarantine_reason is missing");
    }
    Ok(())
}

/// v135: physical root/common/admin directory identities for local merge enqueue snapshots.
pub(crate) fn migrate_v135(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in [
        "enqueue_root_identity",
        "enqueue_common_identity",
        "enqueue_admin_identity",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            conn.execute(
                &format!("ALTER TABLE merge_queue ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn verify_v135_schema(conn: &Connection) -> Result<()> {
    let present = table_columns(conn, "merge_queue");
    for column in [
        "enqueue_root_identity",
        "enqueue_common_identity",
        "enqueue_admin_identity",
    ] {
        if !present.iter().any(|name| name.as_str() == column) {
            bail!("schema v135 migration did not add merge_queue.{column}");
        }
    }
    Ok(())
}

/// v137: worker budgets and slots (THE-2879). Rebuilds `cloud_workers` so its
/// state CHECK admits `paused_budget` and adds the per-worker budget columns,
/// then adds the slot-lease and per-day spend tables. Idempotent.
pub(crate) fn migrate_v137(conn: &Connection) -> Result<()> {
    let sql = table_sql(conn, "cloud_workers")?.unwrap_or_default();
    if !sql.contains("paused_budget") {
        // The rebuild drops the parent of the event, approval and id tables.
        // With foreign keys on (the bundled default) that DROP would cascade
        // and delete every worker's event log, so switch them off for the
        // rebuild. The pragma is a no-op inside a transaction: refuse rather
        // than lose rows.
        let enforced: bool = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        conn.pragma_update(None, "foreign_keys", false)?;
        let still_enforced: bool = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        let rebuilt = if !still_enforced {
            rebuild_cloud_workers_v137(conn)
        } else {
            Err(anyhow::anyhow!(
                "schema v137 cannot rebuild cloud_workers inside a transaction"
            ))
        };
        conn.pragma_update(None, "foreign_keys", enforced)?;
        rebuilt?;
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_cloud_workers_provider_scope_ref
           ON cloud_workers(env, provider, provider_account, provider_ref) WHERE provider_ref IS NOT NULL;
         CREATE TABLE IF NOT EXISTS cloud_worker_slots (
           worker_id TEXT PRIMARY KEY REFERENCES cloud_workers(id) ON DELETE CASCADE,
           env TEXT NOT NULL,
           acquired_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_cloud_worker_slots_env ON cloud_worker_slots(env);
         CREATE TABLE IF NOT EXISTS cloud_worker_spend (
           day INTEGER NOT NULL,
           worker_id TEXT NOT NULL,
           billing TEXT NOT NULL CHECK(billing IN ('included','metered')),
           usd REAL NOT NULL DEFAULT 0,
           PRIMARY KEY(day, worker_id)
         );
         INSERT OR IGNORE INTO cloud_worker_slots(worker_id, env, acquired_ms)
           SELECT id, env, created_ms FROM cloud_workers
            WHERE state IN ('queued','starting','running','paused_budget');",
    )?;
    tx.commit()?;
    Ok(())
}

fn rebuild_cloud_workers_v137(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    {
        tx.execute_batch(
            "CREATE TABLE cloud_workers_v137 (
               id TEXT PRIMARY KEY,
               env TEXT NOT NULL,
               provider TEXT NOT NULL,
               provider_account TEXT NOT NULL DEFAULT 'default',
               provider_ref TEXT,
               worktree TEXT NOT NULL DEFAULT '',
               base_sha TEXT NOT NULL DEFAULT '',
               state TEXT NOT NULL CHECK(state IN
                 ('queued','starting','running','paused_budget','completed','failed','cancelled')),
               waiting_approval INTEGER NOT NULL DEFAULT 0,
               roster_id INTEGER,
               cost_usd REAL NOT NULL DEFAULT 0,
               events_cursor TEXT,
               collected INTEGER NOT NULL DEFAULT 0,
               archived INTEGER NOT NULL DEFAULT 0,
               cancel_pending INTEGER NOT NULL DEFAULT 0,
               note TEXT,
               created_ms INTEGER NOT NULL,
               updated_ms INTEGER NOT NULL,
               billing TEXT NOT NULL DEFAULT 'included' CHECK(billing IN ('included','metered')),
               budget_usd REAL,
               max_turns INTEGER,
               timeout_ms INTEGER,
               cost_reported_ms INTEGER
             );
             INSERT INTO cloud_workers_v137
               (id, env, provider, provider_account, provider_ref, worktree, base_sha, state,
                waiting_approval, roster_id, cost_usd, events_cursor, collected, archived,
                cancel_pending, note, created_ms, updated_ms)
             SELECT id, env, provider, provider_account, provider_ref, worktree, base_sha, state,
                waiting_approval, roster_id, cost_usd, events_cursor, collected, archived,
                cancel_pending, note, created_ms, updated_ms
             FROM cloud_workers;
             DROP TABLE cloud_workers;
             ALTER TABLE cloud_workers_v137 RENAME TO cloud_workers;",
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v137_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT billing, budget_usd, max_turns, timeout_ms, cost_reported_ms FROM cloud_workers LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v137 cloud_workers budget columns are unusable ({e})"))?;
    if !table_sql(conn, "cloud_workers")?
        .unwrap_or_default()
        .contains("paused_budget")
    {
        bail!("schema v137 cloud_workers does not admit the paused_budget state");
    }
    conn.prepare("SELECT worker_id, env, acquired_ms FROM cloud_worker_slots LIMIT 0")
        .map_err(|e| anyhow::anyhow!("schema v137 cloud_worker_slots is unusable ({e})"))?;
    conn.prepare("SELECT day, worker_id, billing, usd FROM cloud_worker_spend LIMIT 0")
        .map_err(|e| anyhow::anyhow!("schema v137 cloud_worker_spend is unusable ({e})"))?;
    Ok(())
}

/// v138: shared invalidation epoch for sandbox backend hints (THE-3109).
pub(crate) fn migrate_v138(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sandbox_backend_recheck_epoch (
           id INTEGER PRIMARY KEY CHECK(id=1),
           epoch INTEGER NOT NULL CHECK(epoch >= 0)
         );
         INSERT OR IGNORE INTO sandbox_backend_recheck_epoch (id, epoch) VALUES (1, 0);",
    )?;
    Ok(())
}

pub(crate) fn verify_v138_schema(conn: &Connection) -> Result<()> {
    let epoch: i64 = conn
        .query_row(
            "SELECT epoch FROM sandbox_backend_recheck_epoch WHERE id=1",
            [],
            |row| row.get(0),
        )
        .map_err(|error| {
            anyhow::anyhow!("schema v138 sandbox backend recheck epoch is unusable ({error})")
        })?;
    if epoch < 0 {
        bail!("schema v138 sandbox backend recheck epoch is negative");
    }
    Ok(())
}

/// v140: preserve separate CI log rows for each provider run attempt.
pub(crate) fn migrate_v140(conn: &Connection) -> Result<()> {
    if has_column(conn, "ci_log_cache", "attempt_key") {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE ci_log_cache_v140 (
           worktree TEXT NOT NULL,
           run_id TEXT NOT NULL,
           job_id TEXT NOT NULL,
           job_name TEXT NOT NULL,
           head_sha TEXT NOT NULL DEFAULT '',
           text TEXT NOT NULL,
           truncated INTEGER NOT NULL DEFAULT 0,
           redacted INTEGER NOT NULL DEFAULT 1,
           fetched_at INTEGER NOT NULL,
           context TEXT NOT NULL DEFAULT '',
           attempt INTEGER,
           redaction_changed INTEGER,
           attempt_key INTEGER NOT NULL DEFAULT -1,
           PRIMARY KEY (worktree, run_id, job_id, attempt_key)
         );
         INSERT INTO ci_log_cache_v140
           (worktree, run_id, job_id, job_name, head_sha, text, truncated, redacted,
            fetched_at, context, attempt, redaction_changed, attempt_key)
         SELECT worktree, run_id, job_id, job_name, head_sha, text, truncated, redacted,
                fetched_at, context, attempt, redaction_changed, COALESCE(attempt, -1)
         FROM ci_log_cache;
         DROP TABLE ci_log_cache;
         ALTER TABLE ci_log_cache_v140 RENAME TO ci_log_cache;
         CREATE INDEX IF NOT EXISTS idx_ci_log_cache_worktree
           ON ci_log_cache(worktree, fetched_at);",
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v140_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT worktree, run_id, job_id, job_name, head_sha, text, truncated, redacted,
                fetched_at, context, attempt, redaction_changed, attempt_key
         FROM ci_log_cache LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v140 ci_log_cache is unusable ({error})"))?;
    let mut statement = conn.prepare("PRAGMA table_info('ci_log_cache')")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
    })?;
    let primary_key = rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(_, position)| *position > 0)
        .collect::<Vec<_>>();
    if primary_key
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        != ["worktree", "run_id", "job_id", "attempt_key"]
    {
        anyhow::bail!("schema v140 ci_log_cache is missing its attempt-qualified primary key");
    }
    Ok(())
}

pub(crate) fn verify_v144_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT id, kind, label, secret_ref, scope_json, expires_at, verified_at, health, origin
         FROM credentials LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v144 credentials is unusable ({error})"))?;
    conn.prepare(
        "SELECT id, credential_id, worktree, sandbox, scope_json, issued_at, expires_at, revoked_at
         FROM credential_leases LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v144 credential_leases is unusable ({error})"))?;
    conn.prepare(
        "SELECT id, at, actor, action, credential_id, worktree, sandbox, outcome
         FROM credential_audit LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v144 credential_audit is unusable ({error})"))?;
    Ok(())
}

/// v147: index the remote event journal by timestamp so the global 30-day
/// age trim in `Db::add_remote_event` deletes an indexed range rather than
/// scanning the whole journal inside the write transaction.
pub(crate) fn migrate_v147(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_remote_events_at_ms ON remote_events(at_ms);",
    )?;
    Ok(())
}

pub(crate) fn verify_v147_schema(conn: &Connection) -> Result<()> {
    let index_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                        AND name='idx_remote_events_at_ms' AND tbl_name='remote_events')",
        [],
        |row| row.get(0),
    )?;
    if !index_exists {
        bail!("schema v147 missing idx_remote_events_at_ms on remote_events");
    }
    let columns = {
        let mut stmt = conn.prepare(
            "SELECT name FROM pragma_index_info('idx_remote_events_at_ms') ORDER BY seqno",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if columns.first().map(String::as_str) != Some("at_ms") {
        bail!("schema v147 idx_remote_events_at_ms does not lead with at_ms");
    }
    Ok(())
}

/// v148: `agent_dispatches.daemon_epoch`, the boot epoch of the daemon that
/// hosts the row's current run. A later daemon stamps the exit of a run whose
/// epoch is not running any more (THE-4042). Additive and idempotent: existing
/// rows read NULL, which means "host unknown" and is never treated as gone.
pub(crate) fn migrate_v148(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "daemon_epoch") {
        conn.execute(
            "ALTER TABLE agent_dispatches ADD COLUMN daemon_epoch TEXT",
            [],
        )?;
    }
    Ok(())
}

/// Verify the v148 column before the version stamp.
pub(crate) fn verify_v148_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "agent_dispatches", "daemon_epoch") {
        bail!("schema v148 migration did not add agent_dispatches.daemon_epoch");
    }
    Ok(())
}

/// v149: `cloud_workers.branch`, the branch a cloud session publishes its work
/// on (THE-4593). Additive and idempotent: existing rows read NULL, which
/// means "unknown".
pub(crate) fn migrate_v149(conn: &Connection) -> Result<()> {
    if !has_column(conn, "cloud_workers", "branch") {
        conn.execute("ALTER TABLE cloud_workers ADD COLUMN branch TEXT", [])?;
    }
    Ok(())
}

/// Verify the v149 column before the version stamp.
pub(crate) fn verify_v149_schema(conn: &Connection) -> Result<()> {
    if !has_column(conn, "cloud_workers", "branch") {
        bail!("schema v149 migration did not add cloud_workers.branch");
    }
    Ok(())
}

/// v151: `agent_dispatches.launch_backend` and `.launch_env`, the backend and
/// execution env names of the current run. They are written together with
/// `native_session_id` and only read when that is set (THE-4640). Names only,
/// never environment values. Additive and idempotent.
pub(crate) fn migrate_v151(conn: &Connection) -> Result<()> {
    for column in ["launch_backend", "launch_env"] {
        if !has_column(conn, "agent_dispatches", column) {
            conn.execute(
                &format!("ALTER TABLE agent_dispatches ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Verify the v151 columns before the version stamp.
pub(crate) fn verify_v151_schema(conn: &Connection) -> Result<()> {
    if let Some(column) =
        first_missing_column(conn, "agent_dispatches", &["launch_backend", "launch_env"])
    {
        bail!("schema v151 migration did not add agent_dispatches.{column}");
    }
    Ok(())
}

fn normalized_issue_parts(issue_id: &str) -> Option<(Option<String>, String)> {
    let canonical = crate::pipeline_identity::canonical_issue_id(issue_id).ok()?;
    let (provider, key) = crate::pipeline_identity::split_issue_id(&canonical);
    Some((provider.map(str::to_string), key.to_string()))
}

pub(crate) fn verify_v118_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT sandbox_key, sampled_at_ms, sample, prev_sample, provider_state \
         FROM remote_health LIMIT 0",
    )
    .map_err(|e| anyhow::anyhow!("schema v118 incomplete: remote_health unusable ({e})"))?;
    conn.prepare("SELECT id, sandbox_key, at_ms, kind, detail FROM remote_events LIMIT 0")
        .map_err(|e| anyhow::anyhow!("schema v118 incomplete: remote_events unusable ({e})"))?;
    Ok(())
}

/// Verify the v69 identity ledger before the schema version is stamped. A
/// missing column/table must never look like a completed migration.
pub(crate) fn verify_v69_schema(conn: &Connection) -> Result<()> {
    refuse_v69_rebuild_remnants(conn)?;
    if let Some(column) = first_missing_column(
        conn,
        "worktrees",
        &["instance_id", "identity_state", "quarantine_reason"],
    ) {
        bail!("schema v69 migration did not add worktrees.{column}");
    }
    if let Some(column) = first_missing_column(
        conn,
        "tab_groups",
        &["instance_id", "identity_state", "quarantine_reason"],
    ) {
        bail!("schema v69 migration did not add tab_groups.{column}");
    }
    let kind: Option<String> = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name='worktree_instances'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if kind.as_deref() != Some("table") {
        bail!("schema v69 migration did not create worktree_instances");
    }
    let columns: Vec<(String, String, i64, i64, Option<String>, i64)> = conn
        .prepare("PRAGMA table_info(worktree_instances)")?
        .query_map([], |row| {
            Ok((
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(5)?,
                row.get(4)?,
                row.get(0)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let expected = [
        ("instance_id", "BLOB", 1, 1, None, 0),
        ("generation", "BLOB", 1, 0, None, 1),
        ("repo_id", "BLOB", 1, 0, None, 2),
        ("common_dir", "BLOB", 1, 0, None, 3),
        ("admin_id", "BLOB", 1, 0, None, 4),
        ("branch_ref", "BLOB", 0, 0, None, 5),
        ("path", "BLOB", 1, 0, None, 6),
        ("owner", "BLOB", 1, 0, None, 7),
        ("state", "TEXT", 1, 0, None, 8),
        ("quarantine_reason", "TEXT", 0, 0, None, 9),
        ("operation_revision", "INTEGER", 1, 0, Some("0"), 10),
        ("created_at", "INTEGER", 1, 0, None, 11),
    ];
    if columns.len() != expected.len()
        || expected
            .iter()
            .any(|(name, kind, notnull, pk, default, ordinal)| {
                columns.get(*ordinal).is_none_or(|actual| {
                    actual.0 != *name
                        || actual.1.to_ascii_uppercase() != *kind
                        || actual.2 != *notnull
                        || actual.3 != *pk
                        || actual.4.as_deref() != *default
                })
            })
    {
        bail!("schema v69 worktree_instances columns are incomplete or incompatible");
    }
    // Only syntax outside quoted literals is case/space insensitive. In
    // particular, state='VERIFIED' must never pass for state='verified'.
    let compact_sql = |sql: &str| {
        let mut compact = String::with_capacity(sql.len());
        let mut quote = None;
        for ch in sql.chars() {
            if let Some(end) = quote {
                compact.push(ch);
                if ch == end {
                    quote = None;
                }
            } else if matches!(ch, '\'' | '"' | '`' | '[') {
                quote = Some(if ch == '[' { ']' } else { ch });
                compact.push(ch);
            } else if !ch.is_whitespace() {
                compact.push(ch.to_ascii_lowercase());
            }
        }
        compact
    };
    let table_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='worktree_instances'",
        [],
        |row| row.get(0),
    )?;
    if compact_sql(table_sql.trim_end_matches(';'))
        != compact_sql(V69_WORKTREE_INSTANCES_TABLE_DDL.trim_end_matches(';'))
    {
        bail!("schema v69 worktree_instances table DDL is not the canonical shape");
    }
    for index in [
        "idx_worktree_instances_path",
        "idx_worktree_instances_repo_admin",
        "idx_worktree_instances_repo",
        "idx_worktree_instances_state",
        "uq_worktree_instances_verified_path",
        "uq_worktree_instances_verified_repo_admin",
    ] {
        let found: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='index' AND name=?1",
                [index],
                |row| row.get(0),
            )
            .optional()?;
        if found.as_deref() != Some(index) {
            bail!("schema v69 is missing index {index}");
        }
    }
    let path_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type='index' AND name='uq_worktree_instances_verified_path'",
        [], |row| row.get(0),
    )?;
    let repo_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type='index' AND name='uq_worktree_instances_verified_repo_admin'",
        [], |row| row.get(0),
    )?;
    if compact_sql(&path_sql)
        != "createuniqueindexuq_worktree_instances_verified_pathonworktree_instances(path)wherestate='verified'"
        || compact_sql(&repo_sql)
            != "createuniqueindexuq_worktree_instances_verified_repo_adminonworktree_instances(repo_id,admin_id)wherestate='verified'"
    {
        bail!("schema v69 verified uniqueness indices are not partial");
    }
    let index_flags: std::collections::HashMap<String, (i64, i64)> = conn
        .prepare("PRAGMA index_list('worktree_instances')")?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                (row.get::<_, i64>(2)?, row.get::<_, i64>(4)?),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if index_flags.get("idx_worktree_instances_path") != Some(&(0, 0))
        || index_flags.get("idx_worktree_instances_repo_admin") != Some(&(0, 0))
        || index_flags.get("idx_worktree_instances_repo") != Some(&(0, 0))
        || index_flags.get("idx_worktree_instances_state") != Some(&(0, 0))
        || index_flags.get("uq_worktree_instances_verified_path") != Some(&(1, 1))
        || index_flags.get("uq_worktree_instances_verified_repo_admin") != Some(&(1, 1))
    {
        bail!("schema v69 worktree identity index flags are incompatible");
    }
    let index_columns = |name: &str| -> Result<Vec<String>> {
        Ok(conn
            .prepare(&format!("PRAGMA index_info({name})"))?
            .query_map([], |row| row.get(2))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    };
    if index_columns("idx_worktree_instances_path")?
        != vec![
            "path".to_string(),
            "created_at".to_string(),
            "instance_id".to_string(),
        ]
        || index_columns("idx_worktree_instances_repo_admin")?
            != vec![
                "repo_id".to_string(),
                "admin_id".to_string(),
                "created_at".to_string(),
                "instance_id".to_string(),
            ]
        || index_columns("idx_worktree_instances_repo")?
            != vec!["repo_id".to_string(), "created_at".to_string()]
        || index_columns("idx_worktree_instances_state")?
            != vec!["state".to_string(), "created_at".to_string()]
        || index_columns("uq_worktree_instances_verified_path")? != vec!["path".to_string()]
        || index_columns("uq_worktree_instances_verified_repo_admin")?
            != vec!["repo_id".to_string(), "admin_id".to_string()]
    {
        bail!("schema v69 worktree identity indices have an incompatible shape");
    }
    Ok(())
}

/// Declared column names of `table` in declaration order, or an empty list when
/// the table is absent — the base DDL will have created it in its current shape.
fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

/// First column in `columns` that `table` does not declare, or `None` when it
/// has them all. Probes `PRAGMA table_info` once instead of once per column.
fn first_missing_column(
    conn: &Connection,
    table: &str,
    columns: &[&'static str],
) -> Option<&'static str> {
    let present = table_columns(conn, table);
    columns
        .iter()
        .copied()
        .find(|column| !present.iter().any(|name| name.as_str() == *column))
}

/// Does `table` have a column named `col`? The probe for migrations that can't
/// be expressed as an idempotent `ALTER` (a primary-key change forces a
/// rebuild-and-copy, which must run exactly once). Returns false when the table
/// doesn't exist — the base DDL will have created it in its current shape.
fn has_column(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    rows.flatten().any(|name| name == col)
}

/// The legacy additive ladder is intentionally best-effort for cache-only
/// tables, but v61 adds the storage contract used by the report/note commands.
/// Verify that contract before `Db::init` stamps the schema version; otherwise
/// a disk/lock/schema error swallowed by the historical ladder would make a
/// broken upgrade look complete on the next open.
pub(crate) fn verify_v61_schema(conn: &Connection) -> Result<()> {
    // Preparing the projection catches a missing `report` column without
    // reading any user payload.
    conn.prepare("SELECT report FROM agent_dispatches LIMIT 0")?;

    let notes_table: Option<String> = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name='agent_dispatch_notes'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if notes_table.as_deref() != Some("table") {
        anyhow::bail!("schema v61 migration did not create agent_dispatch_notes");
    }

    let notes_index: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_dispatch_notes_dispatch'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if notes_index.is_none() {
        anyhow::bail!("schema v61 migration did not create the dispatch notes index");
    }
    Ok(())
}

/// Verify the v62 cache tables before `user_version` is stamped. This keeps a
/// swallowed best-effort DDL failure from making a partial upgrade look done.
pub(crate) fn verify_v67_schema(conn: &Connection) -> Result<()> {
    verify_v61_schema(conn)?;
    for table in ["ci_log_cache", "ci_autofix_dedupe"] {
        let kind: Option<String> = conn
            .query_row(
                "SELECT type FROM sqlite_master WHERE name=?1",
                [table],
                |r| r.get(0),
            )
            .optional()?;
        if kind.as_deref() != Some("table") {
            anyhow::bail!("schema v67 migration did not create {table}");
        }
    }
    conn.prepare("SELECT worktree, run_id, job_id, job_name, head_sha, text, truncated, redacted, fetched_at FROM ci_log_cache LIMIT 0")?;
    conn.prepare(
        "SELECT worktree, run_id, job_id, head_sha, claimed_at FROM ci_autofix_dedupe LIMIT 0",
    )?;
    let index: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_ci_log_cache_worktree'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if index.is_none() {
        anyhow::bail!("schema v67 migration did not create the CI log index");
    }
    Ok(())
}

/// Verify the v62 cache shape before stamping the schema version. The cache is
/// intentionally metadata-only: preparing this projection also protects the
/// no-recipe contract from an incomplete upgrade.
pub(crate) fn verify_v62_schema(conn: &Connection) -> Result<()> {
    verify_v61_schema(conn)?;
    conn.prepare(
        "SELECT child_id, source_kind, source_id, harness, worktree, created_at
         FROM session_forks LIMIT 0",
    )?;
    let index: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master
             WHERE type='index' AND name='idx_session_forks_source'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if index.is_none() {
        anyhow::bail!("schema v62 migration did not create the session forks index");
    }
    Ok(())
}

/// Verify the v63 review-cache table after the best-effort additive ladder and
/// before `Db::init` stamps the new schema version.
pub(crate) fn verify_v63_schema(conn: &Connection) -> Result<()> {
    verify_v62_schema(conn)?;
    let table_type: Option<String> = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name='pr_review_cache'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if table_type.as_deref() != Some("table") {
        anyhow::bail!("schema v63 migration did not create pr_review_cache");
    }
    let mut stmt = conn.prepare("PRAGMA table_info(pr_review_cache)")?;
    let columns: Vec<(String, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(1)?, r.get(3)?, r.get(5)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let expected = [
        ("worktree", 0, 1),
        ("branch", 1, 0),
        ("pr_number", 1, 0),
        ("head_oid", 1, 0),
        ("json", 1, 0),
        ("fetched_at", 1, 0),
    ];
    if columns.len() != expected.len()
        || expected.iter().any(|wanted| {
            !columns
                .iter()
                .any(|column| column.0 == wanted.0 && column.1 == wanted.1 && column.2 == wanted.2)
        })
    {
        anyhow::bail!("schema v63 pr_review_cache has an invalid shape");
    }
    // This build's additive pair rides the same verifier: the exit columns and
    // the ownership lease. Losing either silently returns the supervisor to the
    // exited-vs-running conflation that caused the 2026-08-29 runaway.
    if let Some(col) =
        first_missing_column(conn, "agent_dispatches", &["exit_code", "exited_at_ms"])
    {
        anyhow::bail!(
            "schema v63 incomplete: agent_dispatches.{col} is missing after the additive pass"
        );
    }
    conn.prepare("SELECT name, owner, expires_at_ms FROM pipeline_leases LIMIT 0")
        .map_err(|e| anyhow::anyhow!("schema v63 incomplete: pipeline_leases unusable ({e})"))?;
    Ok(())
}

/// Verify the v64 automation tables/indexes before the version stamp. A DDL
/// failure must not make a broken admission/audit store look current.
pub(crate) fn verify_v64_schema(conn: &Connection) -> Result<()> {
    verify_v63_schema(conn)?;
    conn.prepare(
        "SELECT rule_id, enabled_override, last_fired_at, recent_fires_json, \
                action_fires_json, once_keys_json, updated_at \
         FROM automation_state LIMIT 0",
    )?;
    conn.prepare(
        "SELECT rule_id, event_id, event_key, trigger_kind, event_summary, \
                action_cap, action_summary, outcome, skip_reason, error, \
                started_at, finished_at FROM automation_runs LIMIT 0",
    )?;
    for index in [
        "idx_automation_runs_rule_time",
        "idx_automation_runs_outcome_time",
    ] {
        let present: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1",
                [index],
                |row| row.get(0),
            )
            .optional()?;
        if present.is_none() {
            anyhow::bail!("schema v64 migration did not create {index}");
        }
    }
    Ok(())
}

/// Verify THE-22's additive roster columns and dedupe index before stamping
/// schema v65. Preparing the typed projection catches a partial ALTER ladder.
pub(crate) fn verify_v65_schema(conn: &Connection) -> Result<()> {
    verify_v64_schema(conn)?;
    conn.prepare(
        "SELECT task_kind, source_key, source_revision, content_revision, prompt,
                expected_head_oid, pending_source_revision,
                pending_content_revision, pending_prompt,
                pending_expected_head_oid, pending_role, pending_worktree_path,
                forge_action_attempts,
                next_forge_action_at_ms
         FROM agent_dispatches LIMIT 0",
    )?;
    let index: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master
             WHERE type='index' AND name='idx_agent_dispatch_review_source'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if index.is_none() {
        anyhow::bail!("schema v65 migration did not create review-task dedupe index");
    }
    Ok(())
}

/// Verify THE-56's additive autopilot journal before stamping schema v66.
/// Chaining through v65 keeps every previously landed migration contract
/// checked during a reconciled upgrade.
pub(crate) fn verify_v66_schema(conn: &Connection) -> Result<()> {
    verify_v65_schema(conn)?;
    conn.prepare("SELECT provider, account, issue_id, state FROM autopilot_runs LIMIT 0")?;
    let table: Option<String> = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name='autopilot_runs'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if table.as_deref() != Some("table") {
        anyhow::bail!("schema v66 migration did not create autopilot_runs");
    }
    let unique: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='index' AND name LIKE 'sqlite_autoindex_autopilot_runs_%' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if unique.is_none() {
        anyhow::bail!("schema v66 migration did not create the autopilot claim index");
    }
    for index in [
        "idx_autopilot_runs_repo_state",
        "idx_autopilot_runs_repo_pr",
    ] {
        let present: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1",
                [index],
                |row| row.get(0),
            )
            .optional()?;
        if present.is_none() {
            anyhow::bail!("schema v66 migration did not create {index}");
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::{
        V69_WORKTREE_INSTANCES_TABLE_DDL, has_column, migrate_v69, refuse_v69_rebuild_remnants,
        verify_v69_schema,
    };
    use crate::autopilot::AutopilotIssueKey;
    use crate::db::Db;
    use crate::store::{
        AutopilotStore, CalendarRow, CalendarStore, ClaimOutcome, NotificationStore,
        SessionForkStore, WorkspaceStore, WorktreeAuxStore,
    };
    use rusqlite::{Connection, params};

    #[test]
    fn v71_adds_run_gen_idempotently_and_preserves_active_rows() {
        // A pre-v71 roster table with an active, un-exited row.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL, status TEXT NOT NULL,
                 session_id TEXT, exit_code INTEGER, exited_at_ms INTEGER);
             INSERT INTO agent_dispatches (issue_id, status, session_id)
                 VALUES ('linear:G-1', 'running', 'sess-g');",
        )
        .unwrap();
        assert!(super::verify_v71_schema(&conn).is_err());
        super::migrate_v71(&conn).unwrap();
        super::migrate_v71(&conn).unwrap(); // a second pass is a no-op
        super::verify_v71_schema(&conn).unwrap();
        assert!(has_column(&conn, "agent_dispatches", "run_gen"));
        let (status, run_gen, exited): (String, i64, Option<i64>) = conn
            .query_row(
                "SELECT status, run_gen, exited_at_ms FROM agent_dispatches",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(run_gen, 0);
        assert_eq!(exited, None, "no exit fact is manufactured");
    }

    #[test]
    fn v119_resolves_only_unambiguous_legacy_issue_aliases() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL);
             INSERT INTO agent_dispatches (id, issue_id) VALUES
                 (1, ' LINEAR:THE-74 '),
                 (2, 'THE-74'),
                 (3, 'linear:THE-75'),
                 (4, 'jira:THE-75'),
                 (5, 'THE-75');",
        )
        .unwrap();

        let collisions = super::migrate_v119(&conn).unwrap();
        assert_eq!(
            collisions,
            vec!["THE-75 (providers: jira, linear)".to_string()]
        );
        let mut stmt = conn
            .prepare("SELECT id, issue_id FROM agent_dispatches ORDER BY id")
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (1, "linear:THE-74".to_string()),
                (2, "linear:THE-74".to_string()),
                (3, "linear:THE-75".to_string()),
                (4, "jira:THE-75".to_string()),
                (5, "THE-75".to_string()),
            ]
        );
    }

    #[test]
    fn v72_adds_native_session_id_idempotently_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL, status TEXT NOT NULL,
                 session_id TEXT, run_gen INTEGER NOT NULL DEFAULT 0);
             INSERT INTO agent_dispatches (issue_id, status, session_id, run_gen)
                 VALUES ('linear:H-1', 'running', 'sess-h', 3);",
        )
        .unwrap();
        assert!(super::verify_v72_schema(&conn).is_err());
        super::migrate_v72(&conn).unwrap();
        super::migrate_v72(&conn).unwrap();
        super::verify_v72_schema(&conn).unwrap();
        let (status, sid, gen_, native): (String, String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, session_id, run_gen, native_session_id FROM agent_dispatches",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (status.as_str(), sid.as_str(), gen_),
            ("running", "sess-h", 3)
        );
        assert_eq!(native, None, "no native id is manufactured");
    }

    #[test]
    fn v73_stamps_every_status_write_and_honours_explicit_stamp() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL, status TEXT NOT NULL);
             INSERT INTO agent_dispatches (issue_id, status) VALUES ('linear:H-1', 'running');",
        )
        .unwrap();
        assert!(super::verify_v73_schema(&conn).is_err());
        super::migrate_v73(&conn).unwrap();
        super::migrate_v73(&conn).unwrap();
        super::verify_v73_schema(&conn).unwrap();
        let stamp = |c: &Connection| -> Option<i64> {
            c.query_row(
                "SELECT status_changed_at_ms FROM agent_dispatches",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(stamp(&conn), None, "no stamp is manufactured for old rows");
        conn.execute("UPDATE agent_dispatches SET status='spawning'", [])
            .unwrap();
        assert!(stamp(&conn).unwrap() > 1_600_000_000_000);
        conn.execute(
            "UPDATE agent_dispatches SET status='running', status_changed_at_ms=5",
            [],
        )
        .unwrap();
        assert_eq!(stamp(&conn), Some(5), "an explicit stamp wins");
    }

    #[test]
    fn v74_adds_ci_rerun_reservation_idempotently_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE pr_queue (
                 key TEXT PRIMARY KEY, last_head_oid TEXT, status TEXT NOT NULL);
             INSERT INTO pr_queue(key,last_head_oid,status)
                 VALUES ('/repo#7','head-a','watching');",
        )
        .unwrap();
        assert!(super::verify_v74_schema(&conn).is_err());
        super::migrate_v74(&conn).unwrap();
        super::migrate_v74(&conn).unwrap();
        super::verify_v74_schema(&conn).unwrap();
        let (head, status, rerun): (String, String, Option<String>) = conn
            .query_row(
                "SELECT last_head_oid,status,ci_rerun_head FROM pr_queue WHERE key='/repo#7'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (head.as_str(), status.as_str(), rerun),
            ("head-a", "watching", None)
        );
    }

    #[test]
    fn v80_adds_pr_url_and_holds_unbound_rows_once() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE pr_queue (key TEXT PRIMARY KEY, number INTEGER NOT NULL,
                 status TEXT NOT NULL, detail TEXT);
             INSERT INTO pr_queue VALUES
                 ('/repo#7',7,'watching',NULL),('/repo#8',8,'merged',NULL),
                 ('/repo#9',9,'needs_human','already held');",
        )
        .unwrap();
        assert!(super::verify_v80_schema(&conn).is_err());
        super::migrate_v80(&conn).unwrap();
        conn.execute(
            "UPDATE pr_queue SET status='watching' WHERE key='/repo#7'",
            [],
        )
        .unwrap();
        super::migrate_v80(&conn).unwrap();
        super::verify_v80_schema(&conn).unwrap();
        let rows = {
            let mut stmt = conn
                .prepare("SELECT key,status,detail,pr_url FROM pr_queue ORDER BY key")
                .unwrap();
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        assert_eq!(rows[0].1, "watching", "the hold is applied only once");
        assert_eq!(rows[1].1, "merged", "terminal rows remain untouched");
        assert_eq!(rows[2].1, "needs_human");
        assert!(rows.iter().all(|row| row.3.is_none()));
        assert!(rows[0].2.as_deref().unwrap().contains("--pr 7"));
    }

    #[test]
    fn v80_failed_hold_rolls_back_and_remains_retryable() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE pr_queue (key TEXT PRIMARY KEY, number INTEGER NOT NULL,
                 status TEXT NOT NULL, detail TEXT);
             INSERT INTO pr_queue VALUES ('/repo#7', 7, 'watching', NULL);
             CREATE TRIGGER block_v80_update BEFORE UPDATE ON pr_queue
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
        assert!(super::migrate_v80(&conn).is_err());
        conn.execute_batch("DROP TRIGGER block_v80_update;")
            .unwrap();
        assert!(
            !super::has_column(&conn, "pr_queue", "pr_url"),
            "a failed hold must roll back the column that gates the retry"
        );
        super::migrate_v80(&conn).unwrap();
        super::verify_v80_schema(&conn).unwrap();
        let (status, detail): (String, Option<String>) = conn
            .query_row(
                "SELECT status, detail FROM pr_queue WHERE key='/repo#7'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "needs_human");
        assert!(detail.as_deref().unwrap().contains("--pr 7"));
    }

    #[test]
    fn v81_adds_share_generation_once() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE shares (
                 worktree TEXT NOT NULL, local_port INTEGER NOT NULL,
                 provider TEXT NOT NULL, public_url TEXT, state TEXT NOT NULL,
                 created_at INTEGER NOT NULL, PRIMARY KEY(worktree,local_port));
             INSERT INTO shares VALUES ('/wt/a',3000,'bore','https://share.test','up',1);",
        )
        .unwrap();
        assert!(super::verify_v81_schema(&conn).is_err());
        super::migrate_v81(&conn).unwrap();
        super::migrate_v81(&conn).unwrap();
        super::verify_v81_schema(&conn).unwrap();
        let generation: i64 = conn
            .query_row(
                "SELECT generation FROM shares WHERE worktree='/wt/a' AND local_port=3000",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(generation, 0);
    }

    #[test]
    fn v75_adds_calendar_href_idempotently_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE calendar_events (
                 account TEXT NOT NULL, uid TEXT NOT NULL, calendar TEXT NOT NULL,
                 start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
                 recurring INTEGER NOT NULL, json TEXT NOT NULL, fetched_at INTEGER NOT NULL,
                 PRIMARY KEY(account, uid));
             INSERT INTO calendar_events VALUES ('a','abc','','1','2',0,'{}',3);
             CREATE TABLE calendar_sync (
                 account TEXT PRIMARY KEY, provider TEXT NOT NULL,
                 sync_token TEXT NOT NULL DEFAULT ''
             );
             INSERT INTO calendar_sync VALUES ('caldav-account','caldav','token-1');
             INSERT INTO calendar_sync VALUES ('ics-account','ics_url','etag-1');",
        )
        .unwrap();
        assert!(super::verify_v75_schema(&conn).is_err());
        super::migrate_v75(&conn).unwrap();
        super::migrate_v75(&conn).unwrap();
        super::verify_v75_schema(&conn).unwrap();
        let (uid, href): (String, Option<String>) = conn
            .query_row(
                "SELECT uid, href FROM calendar_events WHERE account='a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(uid, "abc");
        assert_eq!(href, None);
        let caldav_token: String = conn
            .query_row(
                "SELECT sync_token FROM calendar_sync WHERE account='caldav-account'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let ics_token: String = conn
            .query_row(
                "SELECT sync_token FROM calendar_sync WHERE account='ics-account'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(caldav_token.is_empty(), "v75 forces a CalDAV snapshot");
        assert_eq!(ics_token, "etag-1", "non-CalDAV cursors are preserved");
    }

    #[test]
    fn v84_rebuilds_calendar_key_idempotently_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL;
             VACUUM;
             CREATE TABLE calendar_events (
                 account TEXT NOT NULL, uid TEXT NOT NULL, calendar TEXT NOT NULL DEFAULT '',
                 start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
                 recurring INTEGER NOT NULL DEFAULT 0, json TEXT NOT NULL,
                 fetched_at INTEGER NOT NULL, href TEXT,
                 PRIMARY KEY(account, uid));
             CREATE INDEX calendar_events_span ON calendar_events(start_ms, end_ms);
             CREATE INDEX calendar_events_recurring ON calendar_events(recurring);
             CREATE INDEX calendar_events_href ON calendar_events(account, href);
             INSERT INTO calendar_events VALUES ('a','one','','1','2',0,'{}',3,NULL);
             INSERT INTO calendar_events VALUES ('a','two','','4','5',1,'{}',6,'/cal/two.ics');
             CREATE TABLE calendar_sync (
                 account TEXT PRIMARY KEY, provider TEXT NOT NULL DEFAULT '',
                 sync_token TEXT NOT NULL DEFAULT '', fetched_at INTEGER NOT NULL DEFAULT 0);
             INSERT INTO calendar_sync VALUES ('caldav','caldav','cursor-1',77);
             INSERT INTO calendar_sync VALUES ('ics','ics_url','etag-1',88);",
        )
        .unwrap();
        assert!(super::verify_v84_schema(&conn).is_err());

        super::migrate_v84(&conn).unwrap();
        super::migrate_v84(&conn).unwrap();
        super::verify_v84_schema(&conn).unwrap();
        let freelist_count: i64 = conn
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(freelist_count, 0, "v84 migration leaves no rebuild pages");
        let rows: Vec<(String, String, String)> = {
            let mut stmt = conn
                .prepare("SELECT uid, rid, json FROM calendar_events ORDER BY uid")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ("one".into(), String::new(), "{}".into()));
        assert_eq!(rows[1], ("two".into(), String::new(), "{}".into()));
        let sync: Vec<(String, i64)> = {
            let mut stmt = conn
                .prepare("SELECT sync_token, fetched_at FROM calendar_sync ORDER BY account")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(sync, vec![(String::new(), 0), (String::new(), 0)]);
    }

    #[test]
    fn v84_failure_rolls_back_calendar_rebuild() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE calendar_events (
                 account TEXT NOT NULL, uid TEXT NOT NULL, calendar TEXT NOT NULL DEFAULT '',
                 start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
                 recurring INTEGER NOT NULL DEFAULT 0, json TEXT NOT NULL,
                 fetched_at INTEGER NOT NULL, href TEXT,
                 PRIMARY KEY(account, uid));
             INSERT INTO calendar_events VALUES ('a','one','','1','2',0,'{}',3,NULL);",
        )
        .unwrap();

        assert!(super::migrate_v84(&conn).is_err());
        assert!(conn.is_autocommit());
        assert!(!super::has_column(&conn, "calendar_events", "rid"));
        let uid: String = conn
            .query_row("SELECT uid FROM calendar_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(uid, "one");
    }

    #[test]
    fn v84_master_and_overrides_survive_full_incremental_and_reload() {
        let row = |rid: &str, start: i64| CalendarRow {
            uid: "standup@x".into(),
            recurrence_key: rid.into(),
            start_ms: start,
            end_ms: start + 1,
            recurring: rid.is_empty(),
            json: format!("{{\"uid\":\"standup@x\",\"rid\":\"{rid}\"}}"),
            href: Some("/cal/random-server-key.ics".into()),
            ..Default::default()
        };
        let ordered = [row("", 1), row("20261013T070000Z", 2), row("20261014", 3)];
        let reversed = [row("20261014", 3), row("20261013T070000Z", 2), row("", 1)];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calendar.sqlite");
        let db = Db::open_at(&path).unwrap();
        db.replace_calendar_account("a", &ordered).unwrap();
        let full = db.get_calendar_events(0, 10, &[]).unwrap();
        assert_eq!(full.len(), 3);
        db.replace_calendar_account("b", &reversed).unwrap();
        assert_eq!(
            db.get_calendar_events(0, 10, &["b".into()]).unwrap(),
            full.iter()
                .map(|(_, json)| ("b".to_string(), json.clone()))
                .collect::<Vec<_>>()
        );

        db.put_calendar_events("a", &[row("", 1), row("20261013T070000Z", 2)])
            .unwrap();
        let incremental = db.get_calendar_events(0, 10, &["a".into()]).unwrap();
        assert_eq!(incremental.len(), 2);
        drop(db);
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_calendar_events(0, 10, &["a".into()]).unwrap(),
            incremental
        );
        db.delete_calendar_events("a", &["standup@x".into()])
            .unwrap();
        assert!(
            db.get_calendar_events(0, 10, &["a".into()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn v85_adds_forced_completion_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v85_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, status TEXT NOT NULL);
             PRAGMA user_version = 84;",
        )
        .unwrap();
        for column in ["override_kind", "override_reason", "override_at_ms"] {
            assert!(!has_column(&conn, "agent_dispatches", column));
        }
        assert!(super::verify_v85_schema(&conn).is_err());
        super::migrate_v85(&conn).unwrap();
        super::migrate_v85(&conn).unwrap();
        super::verify_v85_schema(&conn).unwrap();
        for column in ["override_kind", "override_reason", "override_at_ms"] {
            assert!(has_column(&conn, "agent_dispatches", column));
        }
    }

    #[test]
    fn v86_adds_retry_budget_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v86_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, status TEXT NOT NULL);
             PRAGMA user_version = 85;",
        )
        .unwrap();
        for column in ["retry_attempt", "retry_counted_gen", "retry_last_class"] {
            assert!(!has_column(&conn, "agent_dispatches", column));
        }
        assert!(super::verify_v86_schema(&conn).is_err());
        super::migrate_v86(&conn).unwrap();
        super::migrate_v86(&conn).unwrap();
        super::verify_v86_schema(&conn).unwrap();
        for column in ["retry_attempt", "retry_counted_gen", "retry_last_class"] {
            assert!(has_column(&conn, "agent_dispatches", column));
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v85.db");
        {
            let db = Db::open_at(&path).unwrap();
            // No index, view, or trigger references these columns, so SQLite can drop them here.
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN retry_last_class;
                     ALTER TABLE agent_dispatches DROP COLUMN retry_counted_gen;
                     ALTER TABLE agent_dispatches DROP COLUMN retry_attempt;
                     PRAGMA user_version=85;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v86_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v89_creates_gate_attestations_append_only_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v89_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v89_schema(&conn).is_err());
        super::migrate_v89(&conn).unwrap();
        super::migrate_v89(&conn).unwrap();
        super::verify_v89_schema(&conn).unwrap();
        conn.execute("INSERT INTO pipeline_gate_attestations(dispatch_id,repo,worktree,branch_ref,commit_oid,tree_oid,command,started_ms,ended_ms,outcome,log_path,runner) VALUES(1,'r','w','b','a','t','cmd',1,2,'passed','log','lead_runner')", []).unwrap();
        let error = conn
            .execute(
                "UPDATE pipeline_gate_attestations SET reason='changed' WHERE id=1",
                [],
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("gate attestations are append-only")
        );

        conn.execute_batch("DROP INDEX idx_pipeline_gate_attestations_dispatch;")
            .unwrap();
        assert!(super::verify_v89_schema(&conn).is_err());
        super::migrate_v89(&conn).unwrap();
        conn.execute_batch("DROP TRIGGER pipeline_gate_attestations_append_only;")
            .unwrap();
        assert!(super::verify_v89_schema(&conn).is_err());
        super::migrate_v89(&conn).unwrap();
        super::verify_v89_schema(&conn).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v88.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn().execute_batch("DROP TRIGGER pipeline_gate_attestations_append_only; DROP INDEX idx_pipeline_gate_attestations_dispatch; DROP TABLE pipeline_gate_attestations; PRAGMA user_version=88;").unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v89_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v90_adds_dispatch_lead_lease_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v90_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY); PRAGMA user_version=89;",
        )
        .unwrap();
        assert!(super::verify_v90_schema(&conn).is_err());
        super::migrate_v90(&conn).unwrap();
        super::migrate_v90(&conn).unwrap();
        super::verify_v90_schema(&conn).unwrap();

        conn.execute_batch("ALTER TABLE agent_dispatches DROP COLUMN lead_lease;")
            .unwrap();
        assert!(super::verify_v90_schema(&conn).is_err());
        super::migrate_v90(&conn).unwrap();
        super::verify_v90_schema(&conn).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v89.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN lead_lease; PRAGMA user_version=89;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v90_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v121_adds_claim_time_lead_proof_columns_idempotently() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v121_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY); PRAGMA user_version=120;",
        )
        .unwrap();
        assert!(super::verify_v121_schema(&conn).is_err());
        super::migrate_v121(&conn).unwrap();
        super::migrate_v121(&conn).unwrap();
        super::verify_v121_schema(&conn).unwrap();
    }

    #[test]
    fn v91_adds_pr_agent_claim_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v91_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE pr_queue (key TEXT PRIMARY KEY); PRAGMA user_version=90;")
            .unwrap();
        assert!(super::verify_v91_schema(&conn).is_err());
        super::migrate_v91(&conn).unwrap();
        super::migrate_v91(&conn).unwrap();
        super::verify_v91_schema(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE pr_queue DROP COLUMN agent_claim_owner; PRAGMA user_version=90;",
        )
        .unwrap();
        assert!(super::verify_v91_schema(&conn).is_err());
        super::migrate_v91(&conn).unwrap();
        super::verify_v91_schema(&conn).unwrap();
    }

    #[test]
    fn v92_creates_and_seeds_reminder_claims_idempotently() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v92_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA user_version=91;").unwrap();
        assert!(super::verify_v92_schema(&conn).is_err());
        conn.execute_batch(
            "CREATE TABLE notifications (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind TEXT NOT NULL,
                 issue_id TEXT NOT NULL,
                 message TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 read INTEGER NOT NULL DEFAULT 0,
                 worktree_path TEXT NOT NULL DEFAULT ''
             );
             INSERT INTO notifications(kind, issue_id, message, created_at_ms)
             VALUES ('calendar_reminder', 'cal:acct/series@1000+10', 'first', 20),
                    ('calendar_reminder', 'cal:acct/series@1000+10', 'second', 10),
                    ('ci_failed', 'ci:run', 'failure', 5);",
        )
        .unwrap();
        super::migrate_v92(&conn).unwrap();
        super::migrate_v92(&conn).unwrap();
        super::verify_v92_schema(&conn).unwrap();
        let seeded: Vec<(String, i64)> = {
            let mut statement = conn
                .prepare("SELECT source_ref, claimed_ms FROM calendar_reminder_claims")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(seeded, vec![("cal:acct/series@1000+10".to_owned(), 10)]);

        let without_notifications = Connection::open_in_memory().unwrap();
        super::migrate_v92(&without_notifications).unwrap();
        super::verify_v92_schema(&without_notifications).unwrap();
    }

    #[test]
    fn v93_adds_the_dispatch_order_index_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v93_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY,
                 dispatched_at_ms INTEGER NOT NULL
             );",
        )
        .unwrap();
        assert!(super::verify_v93_schema(&conn).is_err());
        super::migrate_v93(&conn).unwrap();
        super::migrate_v93(&conn).unwrap();
        super::verify_v93_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_agent_dispatches_dispatched;
             CREATE INDEX idx_agent_dispatches_dispatched ON agent_dispatches(id);",
        )
        .unwrap();
        let error = super::verify_v93_schema(&conn).unwrap_err().to_string();
        assert_eq!(
            error,
            "schema v93 index idx_agent_dispatches_dispatched has columns [\"id\"], expected [\"dispatched_at_ms\", \"id\"]; drop or rename the colliding index"
        );
    }

    #[test]
    fn v93_upgrades_a_large_v92_roster_and_keeps_page_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v92.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP INDEX idx_agent_dispatches_dispatched;
                     PRAGMA user_version=92;
                     WITH RECURSIVE n(i) AS (
                         SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000
                     )
                     INSERT INTO agent_dispatches(
                         issue_id, worktree_path, agent_name, dispatched_at_ms, status
                     )
                     SELECT 'THE-' || i, '/wt/large', 'codex', i % 997, 'done' FROM n;",
                )
                .unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        super::verify_v93_schema(db.conn()).unwrap();
        let version: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);

        let expected = db
            .list_dispatches()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        let mut actual = Vec::new();
        let mut before = None;
        loop {
            let (page, truncated) = db.dispatch_history_page(before, 4096).unwrap();
            before = page.last().map(|row| row.id);
            actual.extend(page.into_iter().map(|row| row.id));
            if !truncated {
                assert_eq!(actual.len(), 20_000, "final page must be complete");
                break;
            }
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn v87_adds_merge_candidate_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v87_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE merge_queue (worktree TEXT PRIMARY KEY, branch TEXT NOT NULL);
             PRAGMA user_version = 86;",
        )
        .unwrap();
        for column in ["branch_ref", "candidate_oid"] {
            assert!(!has_column(&conn, "merge_queue", column));
        }
        assert!(super::verify_v87_schema(&conn).is_err());
        super::migrate_v87(&conn).unwrap();
        super::migrate_v87(&conn).unwrap();
        super::verify_v87_schema(&conn).unwrap();
        for column in ["branch_ref", "candidate_oid"] {
            assert!(has_column(&conn, "merge_queue", column));
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v86.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE merge_queue DROP COLUMN candidate_oid;
                     ALTER TABLE merge_queue DROP COLUMN branch_ref;
                     PRAGMA user_version=86;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v87_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v94_adds_merge_enqueue_identity_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v94_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE merge_queue (worktree TEXT PRIMARY KEY, branch TEXT NOT NULL);
             PRAGMA user_version = 93;",
        )
        .unwrap();
        for column in ["enqueue_common_dir", "enqueue_admin_dir"] {
            assert!(!has_column(&conn, "merge_queue", column));
        }
        assert!(super::verify_v94_schema(&conn).is_err());
        super::migrate_v94(&conn).unwrap();
        super::migrate_v94(&conn).unwrap();
        super::verify_v94_schema(&conn).unwrap();
        for column in ["enqueue_common_dir", "enqueue_admin_dir"] {
            assert!(has_column(&conn, "merge_queue", column));
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v93.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.enqueue_merge_candidate(
                "/private/repo/feature",
                "feature",
                "main",
                &crate::store::MergeCandidate {
                    branch_ref: "refs/heads/feature".into(),
                    candidate_oid: "a".repeat(40),
                },
            )
            .unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE merge_queue DROP COLUMN enqueue_admin_dir;
                     ALTER TABLE merge_queue DROP COLUMN enqueue_common_dir;
                     PRAGMA user_version=93;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v94_schema(upgraded.conn()).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(
            upgraded.merge_candidate("/private/repo/feature").unwrap(),
            Some(crate::store::MergeCandidate {
                branch_ref: "refs/heads/feature".into(),
                candidate_oid: "a".repeat(40),
            })
        );
        assert_eq!(
            upgraded
                .merge_enqueue_identity("/private/repo/feature")
                .unwrap(),
            None
        );
    }

    #[test]
    fn v135_adds_physical_merge_enqueue_identities_idempotently() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v135_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE merge_queue (worktree TEXT PRIMARY KEY, branch TEXT NOT NULL);
             PRAGMA user_version = 134;",
        )
        .unwrap();
        let columns = [
            "enqueue_root_identity",
            "enqueue_common_identity",
            "enqueue_admin_identity",
        ];
        for column in columns {
            assert!(!has_column(&conn, "merge_queue", column));
        }
        assert!(super::verify_v135_schema(&conn).is_err());
        super::migrate_v135(&conn).unwrap();
        super::migrate_v135(&conn).unwrap();
        super::verify_v135_schema(&conn).unwrap();
        for column in columns {
            assert!(has_column(&conn, "merge_queue", column));
        }
    }

    #[test]
    fn populated_v124_path_only_enqueue_remains_legacy_until_reenqueue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v124.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.enqueue_merge_candidate(
                "/legacy/repo/feature",
                "feature",
                "main",
                &crate::store::MergeCandidate {
                    branch_ref: "refs/heads/feature".into(),
                    candidate_oid: "a".repeat(40),
                },
            )
            .unwrap();
            db.conn()
                .execute(
                    "UPDATE merge_queue SET enqueue_common_dir='/legacy/repo/.git', \
                     enqueue_admin_dir='/legacy/repo/.git/worktrees/feature' \
                     WHERE worktree='/legacy/repo/feature'",
                    [],
                )
                .unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE merge_queue DROP COLUMN enqueue_root_identity;
                     ALTER TABLE merge_queue DROP COLUMN enqueue_common_identity;
                     ALTER TABLE merge_queue DROP COLUMN enqueue_admin_identity;
                     PRAGMA user_version=134;",
                )
                .unwrap();
        }
        {
            let upgraded = Db::open_at(&path).unwrap();
            assert_eq!(
                upgraded
                    .merge_enqueue_identity("/legacy/repo/feature")
                    .unwrap(),
                None
            );
            let identity = crate::store::MergeEnqueueIdentity {
                common_dir: "/legacy/repo/.git".into(),
                common_dir_identity: "common-instance".into(),
                admin_dir: "/legacy/repo/.git/worktrees/feature".into(),
                admin_dir_identity: "admin-instance".into(),
                worktree_root_identity: "root-instance".into(),
            };
            upgraded
                .enqueue_merge_candidate_with_identity(
                    "/legacy/repo/feature",
                    "feature",
                    "main",
                    &crate::store::MergeCandidate {
                        branch_ref: "refs/heads/feature".into(),
                        candidate_oid: "b".repeat(40),
                    },
                    &identity,
                )
                .unwrap();
        }
        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(
            reopened
                .merge_enqueue_identity("/legacy/repo/feature")
                .unwrap(),
            Some(crate::store::MergeEnqueueIdentity {
                common_dir: "/legacy/repo/.git".into(),
                common_dir_identity: "common-instance".into(),
                admin_dir: "/legacy/repo/.git/worktrees/feature".into(),
                admin_dir_identity: "admin-instance".into(),
                worktree_root_identity: "root-instance".into(),
            })
        );
    }

    #[test]
    fn v95_compacts_duplicate_usage_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v94.db");
        let old = crate::util::now_ms() - 8 * 24 * 3600 * 1000;
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP INDEX idx_usage_alert_claims_window;
                     DROP INDEX idx_usage_alert_claims_claimed;
                     DROP TABLE usage_alert_claims;
                     PRAGMA user_version=94;",
                )
                .unwrap();
            for n in 0..20 {
                db.conn().execute(
                    "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read) VALUES('usage_limit','claude#a',?1,?2,0)",
                    // Insert order differs from event time: v95 must retain the
                    // newest timestamp, not simply the last inserted row.
                    params![format!("legacy {n}"), old + (19 - n)],
                ).unwrap();
            }
            db.conn()
                .execute(
                    "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read) \
                 VALUES('usage_limit','claude#b','old survivor',?1,0), \
                       ('usage_limit','model-proxy-budget:scope','proxy',?1,0)",
                    [old],
                )
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read) \
                     VALUES('process_failed','shell','preserved',?1,0)",
                    [old],
                )
                .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        super::migrate_v95(db.conn(), false).unwrap();
        super::verify_v95_schema(db.conn()).unwrap();
        let mut statement = db
            .conn()
            .prepare("SELECT issue_id, read, COUNT(*), (SELECT message FROM notifications AS newest WHERE newest.kind=notifications.kind AND newest.issue_id=notifications.issue_id ORDER BY newest.created_at_ms DESC, newest.id DESC LIMIT 1) FROM notifications WHERE kind='usage_limit' GROUP BY issue_id ORDER BY issue_id")
            .unwrap();
        let rows: Vec<(String, i64, i64, String)> = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            ("claude#a".to_string(), 1, 1, "legacy 0".to_string())
        );
        assert_eq!(
            rows[1],
            ("claude#b".to_string(), 1, 1, "old survivor".to_string())
        );
        assert_eq!(
            rows[2],
            (
                "model-proxy-budget:scope".to_string(),
                0,
                1,
                "proxy".to_string()
            )
        );
        let preserved: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM notifications \
                 WHERE kind='process_failed' AND issue_id='shell' \
                   AND message='preserved' AND read=0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 1);
        let version: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
    }

    #[test]
    fn v95_schema_verification_rejects_a_missing_claim_table() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v95_schema(&conn).is_err());
    }

    #[test]
    fn v95_schema_verification_rejects_a_misbound_index() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v95(&conn, false).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_usage_alert_claims_window;
             CREATE INDEX idx_usage_alert_claims_window ON usage_alert_claims(claim_key);",
        )
        .unwrap();
        assert!(super::verify_v95_schema(&conn).is_err());
    }

    #[test]
    fn v96_adds_merge_queue_events_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v96_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v96_schema(&conn).is_err());
        super::migrate_v96(&conn).unwrap();
        super::migrate_v96(&conn).unwrap();
        super::verify_v96_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_merge_queue_events_worktree;\nDROP TABLE merge_queue_events;",
        )
        .unwrap();
        assert!(super::verify_v96_schema(&conn).is_err());
        super::migrate_v96(&conn).unwrap();
        super::verify_v96_schema(&conn).unwrap();
    }

    fn count_table_info_probes(
        conn: &mut Connection,
    ) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::Ordering;
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&probes);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Pragma {
                pragma_name: "table_info",
                ..
            } = ctx.action
            {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();
        probes
    }

    #[test]
    fn column_verification_probes_each_table_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE merge_queue_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 worktree TEXT NOT NULL,
                 operation TEXT NOT NULL,
                 outcome TEXT NOT NULL,
                 old_status TEXT NOT NULL,
                 new_status TEXT,
                 row_updated_at INTEGER NOT NULL,
                 candidate_oid TEXT,
                 result_oid TEXT,
                 actor TEXT NOT NULL,
                 at_ms INTEGER NOT NULL
             );
             CREATE INDEX idx_merge_queue_events_worktree
                 ON merge_queue_events(worktree, id);",
        )
        .unwrap();
        let probes = count_table_info_probes(&mut conn);

        super::verify_v96_schema(&conn).unwrap();
        assert_eq!(
            probes.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "verify_v96_schema must probe merge_queue_events once, not once per column"
        );
    }

    #[test]
    fn column_migrations_probe_each_table_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE merge_queue (worktree TEXT PRIMARY KEY);")
            .unwrap();
        let probes = count_table_info_probes(&mut conn);

        super::migrate_v83(&conn).unwrap();
        assert_eq!(
            probes.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "migrate_v83 must probe merge_queue once, not once per added column"
        );
        assert!(has_column(&conn, "merge_queue", "claim_owner"));
        assert!(has_column(&conn, "merge_queue", "claim_diagnostic"));
    }

    #[test]
    fn v96_upgrades_a_real_v95_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v95.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.enqueue_merge("/private/v96-worktree", "feature", "main")
                .unwrap();
            db.conn()
                .execute_batch(
                    "DROP INDEX idx_merge_queue_events_worktree;\n\
                     DROP TABLE merge_queue_events;\n\
                     PRAGMA user_version=95;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(upgraded.list_merge_queue().unwrap().len(), 1);
        super::verify_v96_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v97_adds_merge_queue_events_target_base_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v97_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v96(&conn).unwrap();
        assert!(super::verify_v97_schema(&conn).is_err());
        super::migrate_v97(&conn).unwrap();
        super::migrate_v97(&conn).unwrap();
        super::verify_v97_schema(&conn).unwrap();
    }

    #[test]
    fn v97_upgrades_a_real_v96_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v96.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.enqueue_merge("/private/v97-worktree", "feature", "main")
                .unwrap();
            db.remove_merge_entry("/private/v97-worktree").unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE merge_queue_events DROP COLUMN target_base_oid;\n\
                     PRAGMA user_version=96;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let events = upgraded
            .merge_queue_events("/private/v97-worktree", 10)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].target_base_oid, None);
        super::verify_v97_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v98_adds_pipeline_lease_generation_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v98_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v63_leases(&conn).unwrap();
        assert!(super::verify_v98_schema(&conn).is_err());
        super::migrate_v98(&conn).unwrap();
        super::migrate_v98(&conn).unwrap();
        super::verify_v98_schema(&conn).unwrap();
        let generation: i64 = conn
            .query_row(
                "SELECT last_generation FROM pipeline_lease_fence WHERE id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(generation, 0);
    }

    #[test]
    fn v98_upgrades_a_real_v97_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v97.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.acquire_pipeline_lease("repo:linear:A-1", "lead-a", 300)
                .unwrap()
                .unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE pipeline_leases DROP COLUMN generation;\n\
                     DROP TABLE pipeline_lease_fence;\n\
                     PRAGMA user_version=97;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(
            upgraded
                .pipeline_lease_generation("repo:linear:A-1")
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            upgraded
                .acquire_pipeline_lease_fenced("repo:linear:A-1", "lead-a", 300)
                .unwrap(),
            Ok(1)
        );
        super::verify_v98_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v99_adds_ci_cache_context_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v99_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v67(&conn).unwrap();
        assert!(super::verify_v99_schema(&conn).is_err());
        super::migrate_v99(&conn).unwrap();
        super::migrate_v99(&conn).unwrap();
        super::verify_v99_schema(&conn).unwrap();
    }

    #[test]
    fn v99_upgrades_a_real_v98_database() {
        use crate::ci_log::{CiLogCandidate, CiLogEntry};
        use crate::store::CacheStore;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v98.db");
        {
            let db = Db::open_at(&path).unwrap();
            let mut entry = CiLogEntry::new("/wt/v98", "run", "job", "tests", "log", 10, 1024, 1);
            entry.head_sha = "sha".into();
            db.put_ci_log(&entry).unwrap();
            let candidate = CiLogCandidate {
                worktree: "/wt/v98".into(),
                run_id: "run".into(),
                job_id: "job".into(),
                head_sha: "sha".into(),
                context: String::new(),
                attempt: None,
            };
            assert!(db.claim_ci_autofix(&candidate).unwrap());
            db.conn()
                .execute_batch(
                    "ALTER TABLE ci_log_cache DROP COLUMN context;\n\
                 ALTER TABLE ci_autofix_dedupe DROP COLUMN context;\n\
                 PRAGMA user_version=98;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(
            upgraded
                .get_ci_log("/wt/v98", "run", "job")
                .unwrap()
                .unwrap()
                .context,
            ""
        );
        let legacy = CiLogCandidate {
            worktree: "/wt/v98".into(),
            run_id: "run".into(),
            job_id: "job".into(),
            head_sha: "sha".into(),
            context: "github:github.com/o/a".into(),
            attempt: None,
        };
        assert!(!upgraded.claim_ci_autofix(&legacy).unwrap());
        super::verify_v99_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v100_creates_calendar_diagnostics_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v100_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v100_schema(&conn).is_err());
        super::migrate_v100(&conn).unwrap();
        super::migrate_v100(&conn).unwrap();
        super::verify_v100_schema(&conn).unwrap();
    }

    #[test]
    fn v100_upgrades_a_real_v99_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v99.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.put_calendar_sync("work", "ics", "etag-1", 0, 0).unwrap();
            db.conn()
                .execute_batch("DROP TABLE calendar_diagnostics;\nPRAGMA user_version=99;")
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(
            upgraded
                .get_calendar_sync("work")
                .unwrap()
                .unwrap()
                .sync_token,
            "etag-1"
        );
        assert!(upgraded.calendar_diagnostics().unwrap().is_empty());
        let counts = crate::store::CalendarDiagnosticCounts {
            quarantined_events: 1,
            ..Default::default()
        };
        upgraded.put_calendar_diagnostics("work", &counts).unwrap();
        assert_eq!(upgraded.calendar_diagnostics().unwrap()[0].counts, counts);
        super::verify_v100_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v101_adds_share_owner_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v101_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE shares (worktree TEXT NOT NULL, local_port INTEGER NOT NULL, provider TEXT NOT NULL,
             public_url TEXT, state TEXT NOT NULL, created_at INTEGER NOT NULL,
             generation INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (worktree, local_port))",
        )
        .unwrap();
        assert!(super::verify_v101_schema(&conn).is_err());
        super::migrate_v101(&conn).unwrap();
        super::migrate_v101(&conn).unwrap();
        super::verify_v101_schema(&conn).unwrap();
    }

    #[test]
    fn v101_upgrades_a_real_v100_database() {
        use crate::models::ShareOwner;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v100.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.upsert_share("/wt/v100", 3000, 7, "bore", Some("https://x.test"), "up")
                .unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE shares DROP COLUMN owner_pid;
                     ALTER TABLE shares DROP COLUMN owner_start_ticks;
                     PRAGMA user_version=100;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let rows = upgraded.list_shares().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].owner, None);
        let owner = ShareOwner {
            pid: 4242,
            start_ticks: 99,
        };
        assert!(
            upgraded
                .set_share_owner("/wt/v100", 3000, 7, owner)
                .unwrap()
        );
        assert_eq!(upgraded.list_shares().unwrap()[0].owner, Some(owner));
        super::verify_v101_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v102_adds_issue_link_account_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v102_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issue_links (worktree_path TEXT NOT NULL, issue_id TEXT NOT NULL,
             linked_at INTEGER NOT NULL, PRIMARY KEY (worktree_path, issue_id))",
        )
        .unwrap();
        assert!(super::verify_v102_schema(&conn).is_err());
        super::migrate_v102(&conn).unwrap();
        super::migrate_v102(&conn).unwrap();
        super::verify_v102_schema(&conn).unwrap();
    }

    #[test]
    fn v102_upgrades_a_real_v101_database() {
        use crate::issue::IssueRef;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v101.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.link_issue("/wt/v101", "linear:ENG-1").unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE issue_links DROP COLUMN provider;
                     ALTER TABLE issue_links DROP COLUMN account;
                     PRAGMA user_version=101;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(
            upgraded.linked_issue_refs("/wt/v101").unwrap(),
            vec![("linear:ENG-1".to_string(), None)]
        );
        let issue_ref = IssueRef::new("linear", "work", "linear:ENG-1").unwrap();
        upgraded.link_issue_ref("/wt/v101", &issue_ref).unwrap();
        assert_eq!(
            upgraded.linked_issue_refs("/wt/v101").unwrap(),
            vec![("linear:ENG-1".to_string(), Some(issue_ref))]
        );
        super::verify_v102_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v103_adds_ci_log_attempt_and_redaction_changed_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v103_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ci_log_cache (worktree TEXT NOT NULL, run_id TEXT NOT NULL,
             job_id TEXT NOT NULL, job_name TEXT NOT NULL, text TEXT NOT NULL,
             fetched_at INTEGER NOT NULL, PRIMARY KEY (worktree, run_id, job_id))",
        )
        .unwrap();
        assert!(super::verify_v103_schema(&conn).is_err());
        super::migrate_v103(&conn).unwrap();
        super::migrate_v103(&conn).unwrap();
        super::verify_v103_schema(&conn).unwrap();
    }

    #[test]
    fn v103_upgrades_a_real_v102_database() {
        use crate::ci_log::CiLogEntry;
        use crate::store::CacheStore;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v102.db");
        {
            let db = Db::open_at(&path).unwrap();
            let mut entry = CiLogEntry::new("/wt/v102", "7", "9", "job", "ordinary\n", 20, 1024, 5);
            entry.head_sha = "sha".into();
            db.put_ci_log(&entry).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE ci_log_cache DROP COLUMN attempt;
                     ALTER TABLE ci_log_cache DROP COLUMN redaction_changed;
                     PRAGMA user_version=102;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let legacy = upgraded.get_ci_log("/wt/v102", "7", "9").unwrap().unwrap();
        assert_eq!(legacy.attempt, None);
        assert_eq!(legacy.redaction_changed, None);
        assert_eq!(legacy.text, "ordinary\n");
        assert_eq!(legacy.head_sha, "sha");
        let mut current = CiLogEntry::new("/wt/v102", "7", "9", "job", "ordinary\n", 20, 1024, 6);
        current.head_sha = "sha".into();
        current.attempt = Some(2);
        current.redaction_changed = Some(false);
        upgraded.put_ci_log(&current).unwrap();
        let stored = upgraded
            .get_ci_log_for_attempt("/wt/v102", "7", "9", Some(2))
            .unwrap()
            .unwrap();
        assert_eq!(stored.attempt, Some(2));
        assert_eq!(stored.redaction_changed, Some(false));
        let legacy = upgraded
            .get_ci_log_for_attempt("/wt/v102", "7", "9", None)
            .unwrap()
            .unwrap();
        assert_eq!(legacy.attempt, None);
        assert_eq!(upgraded.list_ci_logs("/wt/v102").unwrap().len(), 2);
        super::verify_v103_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v104_adds_the_daemons_scope_heartbeat_index_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v104_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE daemons (daemon_id TEXT PRIMARY KEY, scope TEXT NOT NULL, heartbeat_at INTEGER NOT NULL)",
        )
        .unwrap();
        assert!(super::verify_v104_schema(&conn).is_err());
        super::migrate_v104(&conn).unwrap();
        super::migrate_v104(&conn).unwrap();
        super::verify_v104_schema(&conn).unwrap();

        let wrong = Connection::open_in_memory().unwrap();
        wrong.execute_batch(
            "CREATE TABLE daemons (daemon_id TEXT PRIMARY KEY, scope TEXT NOT NULL, heartbeat_at INTEGER NOT NULL);
             CREATE INDEX idx_daemons_scope_heartbeat ON daemons(heartbeat_at);",
        )
        .unwrap();
        assert!(super::verify_v104_schema(&wrong).is_err());
    }

    #[test]
    fn v104_upgrades_a_real_v103_database() {
        use crate::store::ControlStore;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v103.db");
        {
            let db = Db::open_at(&path).unwrap();
            for (daemon_id, heartbeat_at) in [("older", 5), ("newer", 9)] {
                db.put_daemon(&crate::store::DaemonRow {
                    daemon_id: daemon_id.into(),
                    pid: 1,
                    scope: "/s".into(),
                    endpoint: "/run/x.sock".into(),
                    tcp_addr: None,
                    control_origin: None,
                    hostname: "h".into(),
                    version: "0".into(),
                    started_at: 1,
                    heartbeat_at,
                })
                .unwrap();
            }
            db.conn()
                .execute_batch("DROP INDEX idx_daemons_scope_heartbeat; PRAGMA user_version=103;")
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert_eq!(upgraded.daemons().unwrap().len(), 2);
        assert_eq!(
            upgraded.daemons_in_scope_newest("/s", 1).unwrap()[0].daemon_id,
            "newer"
        );
        super::verify_v104_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v105_rebuilds_ci_autofix_dedupe_with_the_attempt_key_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v105_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL;
             VACUUM;
             CREATE TABLE ci_autofix_dedupe (
                 worktree TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 job_id TEXT NOT NULL,
                 head_sha TEXT NOT NULL,
                 claimed_at INTEGER NOT NULL,
                 context TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY (worktree, run_id, job_id, head_sha)
             );
             INSERT INTO ci_autofix_dedupe
                 (worktree, run_id, job_id, head_sha, claimed_at, context)
             VALUES ('/wt/legacy', 'run', 'job', 'sha', 5, 'github:github.com/o/a');",
        )
        .unwrap();
        assert!(super::verify_v105_schema(&conn).is_err());
        super::migrate_v105(&conn).unwrap();
        super::migrate_v105(&conn).unwrap();
        super::verify_v105_schema(&conn).unwrap();
        let freelist_count: i64 = conn
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(freelist_count, 0, "v105 migration leaves no rebuild pages");
        let attempt: i64 = conn
            .query_row(
                "SELECT attempt FROM ci_autofix_dedupe WHERE worktree='/wt/legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attempt, -1);

        let wrong = Connection::open_in_memory().unwrap();
        wrong
            .execute_batch(
                "CREATE TABLE ci_autofix_dedupe (
                 worktree TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 job_id TEXT NOT NULL,
                 head_sha TEXT NOT NULL,
                 claimed_at INTEGER NOT NULL,
                 context TEXT NOT NULL DEFAULT '',
                 attempt INTEGER NOT NULL DEFAULT -1,
                 PRIMARY KEY (worktree, run_id, job_id, head_sha)
             );",
            )
            .unwrap();
        assert!(super::verify_v105_schema(&wrong).is_err());
    }

    #[test]
    fn v105_upgrades_a_real_v104_database() {
        use crate::ci_log::CiLogCandidate;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v104.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP TABLE ci_autofix_dedupe;
                     CREATE TABLE ci_autofix_dedupe (
                         worktree TEXT NOT NULL,
                         run_id TEXT NOT NULL,
                         job_id TEXT NOT NULL,
                         head_sha TEXT NOT NULL,
                         claimed_at INTEGER NOT NULL,
                         context TEXT NOT NULL DEFAULT '',
                         PRIMARY KEY (worktree, run_id, job_id, head_sha)
                     );
                     INSERT INTO ci_autofix_dedupe
                         (worktree, run_id, job_id, head_sha, claimed_at, context)
                     VALUES ('/wt/v104', 'run', 'job', 'sha', 5, 'github:github.com/o/a');
                     PRAGMA user_version=104;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let legacy: (i64, String, i64) = upgraded
            .conn()
            .query_row(
                "SELECT attempt, context, claimed_at FROM ci_autofix_dedupe WHERE worktree='/wt/v104'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(legacy, (-1, "github:github.com/o/a".into(), 5));
        let unknown = CiLogCandidate {
            worktree: "/wt/v104".into(),
            run_id: "run".into(),
            job_id: "job".into(),
            head_sha: "sha".into(),
            context: "github:github.com/o/a".into(),
            attempt: None,
        };
        assert!(!upgraded.claim_ci_autofix(&unknown).unwrap());
        let known = CiLogCandidate {
            attempt: Some(2),
            ..unknown
        };
        assert!(upgraded.claim_ci_autofix(&known).unwrap());
        assert!(!upgraded.claim_ci_autofix(&known).unwrap());
        super::verify_v105_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v106_creates_workspace_clone_provenance_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v106_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v106_schema(&conn).is_err());
        super::migrate_v106(&conn).unwrap();
        super::migrate_v106(&conn).unwrap();
        super::verify_v106_schema(&conn).unwrap();
        conn.execute_batch("DROP INDEX idx_workspace_clone_provenance_started;")
            .unwrap();
        assert!(super::verify_v106_schema(&conn).is_err());
        super::migrate_v106(&conn).unwrap();
        super::verify_v106_schema(&conn).unwrap();
        assert!(
            conn.execute(
                "INSERT INTO workspace_clone_provenance
                (dest, canonical_origin, label, state, thegn_version, started_at)
             VALUES ('/a','ssh://h/o/r','r','bogus','0',1)",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn v106_upgrades_a_real_v105_database() {
        use crate::db_clone_provenance::NewCloneProvenance;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v105.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch("DROP TABLE workspace_clone_provenance; PRAGMA user_version=105;")
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v106_schema(upgraded.conn()).unwrap();
        assert!(
            upgraded
                .begin_clone_provenance(
                    &NewCloneProvenance {
                        dest: "/ws/r",
                        canonical_origin: "https://example.com/o/r",
                        label: "r",
                        clone_pid: 7,
                        thegn_version: "0",
                    },
                    &|_| false,
                )
                .unwrap()
        );
    }

    #[test]
    fn v107_adds_merge_queue_landed_oids_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v107_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v107_schema(&conn).is_err());
        conn.execute_batch(
            "CREATE TABLE merge_queue (worktree TEXT PRIMARY KEY, branch TEXT NOT NULL);",
        )
        .unwrap();
        super::migrate_v107(&conn).unwrap();
        super::migrate_v107(&conn).unwrap();
        super::verify_v107_schema(&conn).unwrap();
        conn.execute_batch("ALTER TABLE merge_queue DROP COLUMN landed_target_base_oid;")
            .unwrap();
        assert!(super::verify_v107_schema(&conn).is_err());
        super::migrate_v107(&conn).unwrap();
        super::verify_v107_schema(&conn).unwrap();
    }

    #[test]
    fn v107_upgrades_a_real_v106_database() {
        use crate::db_merge_landed::MergeLandedProvenance;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v106.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO merge_queue
                       (worktree, branch, target_branch, status, queued_at, updated_at, result_oid)
                     VALUES ('/wt','b','main','landed',1,1,'abc');
                     ALTER TABLE merge_queue DROP COLUMN landed_source_oid;
                     ALTER TABLE merge_queue DROP COLUMN landed_target_base_oid;
                     PRAGMA user_version=106;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v107_schema(upgraded.conn()).unwrap();
        assert_eq!(
            upgraded.merge_landed_provenance("/wt").unwrap(),
            Some(MergeLandedProvenance {
                source_oid: None,
                target_base_oid: None,
                result_oid: "abc".into(),
            })
        );
    }

    #[test]
    fn v108_adds_pr_queue_agent_outcome_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v108_schema(fresh.conn()).unwrap();

        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v108_schema(&conn).is_err());
        conn.execute_batch("CREATE TABLE pr_queue (key TEXT PRIMARY KEY, status TEXT NOT NULL);")
            .unwrap();
        super::migrate_v108(&conn).unwrap();
        super::migrate_v108(&conn).unwrap();
        super::verify_v108_schema(&conn).unwrap();
        conn.execute_batch("ALTER TABLE pr_queue DROP COLUMN agent_outcome_at;")
            .unwrap();
        assert!(super::verify_v108_schema(&conn).is_err());
        super::migrate_v108(&conn).unwrap();
        super::verify_v108_schema(&conn).unwrap();
    }

    #[test]
    fn v108_upgrades_a_real_v107_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v107.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE pr_queue DROP COLUMN agent_outcome;
                     ALTER TABLE pr_queue DROP COLUMN agent_outcome_gen;
                     ALTER TABLE pr_queue DROP COLUMN agent_outcome_at;
                     PRAGMA user_version=107;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v108_schema(upgraded.conn()).unwrap();
        assert_eq!(upgraded.pr_agent_outcome("missing").unwrap(), None);
    }

    #[test]
    fn v109_adds_worktrees_sandbox_profile_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v109_schema(fresh.conn()).unwrap();
        let version: i64 = fresh
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(
            version,
            crate::db::SCHEMA_VERSION,
            "v109 pins the additive worktree column migration"
        );
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v109_schema(&conn).is_err());
        conn.execute_batch("CREATE TABLE worktrees (worktree TEXT PRIMARY KEY);")
            .unwrap();
        super::migrate_v109(&conn).unwrap();
        super::migrate_v109(&conn).unwrap();
        super::verify_v109_schema(&conn).unwrap();
        conn.execute_batch("ALTER TABLE worktrees DROP COLUMN sandbox_profile;")
            .unwrap();
        assert!(super::verify_v109_schema(&conn).is_err());
        super::migrate_v109(&conn).unwrap();
        super::verify_v109_schema(&conn).unwrap();
    }

    #[test]
    fn v109_upgrades_a_real_v108_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v108.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.put_worktree("repo/wt", "/repo", "/wt", "topic", None, None)
                .unwrap();
            db.set_worktree_sandbox_profile("/wt", Some(crate::config::SandboxProfile::Sealed))
                .unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE worktrees DROP COLUMN sandbox_profile;
                 PRAGMA user_version=108;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v109_schema(upgraded.conn()).unwrap();
        let rows: i64 = upgraded
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM worktrees WHERE worktree='/wt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1, "v109 keeps the existing v108 worktree row");
        let stored: Option<String> = upgraded
            .conn()
            .query_row(
                "SELECT sandbox_profile FROM worktrees WHERE worktree='/wt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, None);
    }

    #[test]
    fn v110_adds_dispatch_kind_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v110_schema(fresh.conn()).unwrap();
        let version: i64 = fresh
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        assert!(version >= 110, "v110 is part of every current schema");
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v110_schema(&conn).is_err());
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, stage TEXT, artifact_path TEXT);",
        )
        .unwrap();
        super::migrate_v110(&conn).unwrap();
        super::migrate_v110(&conn).unwrap();
        super::verify_v110_schema(&conn).unwrap();
        conn.execute_batch("ALTER TABLE agent_dispatches DROP COLUMN dispatch_kind;")
            .unwrap();
        assert!(super::verify_v110_schema(&conn).is_err());
        super::migrate_v110(&conn).unwrap();
        super::verify_v110_schema(&conn).unwrap();
    }

    #[test]
    fn v110_backfill_matches_the_rust_classifier_for_unicode_whitespace() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, stage TEXT, artifact_path TEXT, dispatch_kind TEXT);
             INSERT INTO agent_dispatches (id, stage, artifact_path) VALUES
                 (1, char(9), 'a.md'),
                 (2, 'code', char(10)),
                 (3, char(160), NULL),
                 (4, 'code', 'a.md'),
                 (5, NULL, NULL);",
        )
        .unwrap();
        super::migrate_v110(&conn).unwrap();
        let rows = {
            let mut stmt = conn
                .prepare("SELECT id, dispatch_kind FROM agent_dispatches ORDER BY id")
                .unwrap();
            stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        assert_eq!(
            rows,
            vec![
                (1, "plain".to_string()),
                (2, "legacy_held".to_string()),
                (3, "plain".to_string()),
                (4, "stage".to_string()),
                (5, "plain".to_string()),
            ]
        );
    }

    #[test]
    fn v110_backfill_tolerates_malformed_legacy_pipeline_fields() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, stage TEXT, artifact_path TEXT, dispatch_kind TEXT);
             INSERT INTO agent_dispatches (id, stage, artifact_path) VALUES
                 (1, NULL, CAST(X'FF' AS TEXT)),
                 (2, 'code', X'FF'),
                 (3, CAST(X'FF' AS TEXT), 'a.md'),
                 (4, X'FF', 'a.md'),
                 (5, 'code', 'a.md'),
                 (6, 'code', NULL);",
        )
        .unwrap();
        let raw_rows = |conn: &Connection| -> Vec<(i64, String, String, String, String)> {
            let mut stmt = conn
                .prepare(
                    "SELECT id, typeof(stage), COALESCE(hex(stage), ''),
                            typeof(artifact_path), COALESCE(hex(artifact_path), '')
                     FROM agent_dispatches ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let before = raw_rows(&conn);
        super::migrate_v110(&conn).unwrap();
        assert_eq!(
            raw_rows(&conn),
            before,
            "malformed legacy fields must be preserved verbatim"
        );
        let kinds = {
            let mut stmt = conn
                .prepare("SELECT id, dispatch_kind FROM agent_dispatches ORDER BY id")
                .unwrap();
            stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        assert_eq!(
            kinds,
            vec![
                (1, "plain".to_string()),
                (2, "legacy_held".to_string()),
                (3, "legacy_held".to_string()),
                (4, "legacy_held".to_string()),
                (5, "stage".to_string()),
                (6, "legacy_held".to_string()),
            ]
        );
    }

    #[test]
    fn v111_creates_automation_rules_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v111_schema(fresh.conn()).unwrap();
        let version: i64 = fresh
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v111_schema(&conn).is_err());
        conn.execute_batch(
            "CREATE TABLE existing_cache (id INTEGER PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO existing_cache VALUES (1, 'kept');",
        )
        .unwrap();
        super::migrate_v111(&conn).unwrap();
        super::migrate_v111(&conn).unwrap();
        super::verify_v111_schema(&conn).unwrap();
        let kept: String = conn
            .query_row("SELECT value FROM existing_cache WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, "kept", "v111 is additive");
        // Only Lead-authored rows may live in the table.
        assert!(
            conn.execute(
                "INSERT INTO automation_rules (id, origin, body_json, created_at, updated_at)
                 VALUES ('x', 'config', '{}', 1, 1)",
                [],
            )
            .is_err()
        );
        conn.execute(
            "INSERT INTO automation_rules (id, origin, body_json, created_at, updated_at)
             VALUES ('lead:x', 'lead', '{}', 1, 1)",
            [],
        )
        .unwrap();
        let (enabled, author): (i64, String) = conn
            .query_row(
                "SELECT enabled, author FROM automation_rules WHERE id='lead:x'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((enabled, author.as_str()), (1, ""));
    }

    #[test]
    fn v112_adds_autonomy_columns_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v112_schema(fresh.conn()).unwrap();
        let version: i64 = fresh
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, issue_id TEXT);
             CREATE TABLE automation_runs (id INTEGER PRIMARY KEY, rule_id TEXT);
             INSERT INTO agent_dispatches (id, issue_id) VALUES (1, 'kept');
             INSERT INTO automation_runs (id, rule_id) VALUES (1, 'r');",
        )
        .unwrap();
        assert!(super::verify_v112_schema(&conn).is_err());
        super::migrate_v112(&conn).unwrap();
        super::migrate_v112(&conn).unwrap();
        super::verify_v112_schema(&conn).unwrap();
        let (kept, autonomy): (String, Option<String>) = conn
            .query_row(
                "SELECT issue_id, autonomy FROM agent_dispatches WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, "kept", "v112 is additive");
        assert_eq!(autonomy, None, "existing rows carry no autonomy");
    }

    #[test]
    fn v112_upgrades_a_real_v111_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v111.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN autonomy;
                     ALTER TABLE automation_runs DROP COLUMN autonomy;
                     PRAGMA user_version=111;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v112_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v113_adds_rule_column_and_tables_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v113_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, issue_id TEXT);
             INSERT INTO agent_dispatches (id, issue_id) VALUES (1, 'kept');",
        )
        .unwrap();
        assert!(super::verify_v113_schema(&conn).is_err());
        super::migrate_v113(&conn).unwrap();
        super::migrate_v113(&conn).unwrap();
        super::verify_v113_schema(&conn).unwrap();
        let (kept, rule): (String, Option<String>) = conn
            .query_row(
                "SELECT issue_id, automation_rule FROM agent_dispatches WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, "kept", "v113 is additive");
        assert_eq!(rule, None, "manual rows carry no rule");
        let bad_state = conn.execute(
            "INSERT INTO automation_proposals (approval_issue, approval_stage, approval_sha, rule_id, \
             repo_root, issue_id, provider, account, stage, base_sha, created_at_ms, expires_at_ms, state) \
             VALUES ('i','start.s','sha','r','/r','i','p','a','s','b',1,2,'bogus')",
            [],
        );
        assert!(bad_state.is_err(), "state is CHECK-constrained");
    }

    #[test]
    fn v113_upgrades_a_real_v112_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v112.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN automation_rule;
                     DROP TABLE automation_proposals;
                     DROP TABLE approval_push_nonces;
                     PRAGMA user_version=112;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v113_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v114_adds_producer_leases_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v114_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v114_schema(&conn).is_err());
        super::migrate_v114(&conn).unwrap();
        conn.execute(
            "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
             VALUES ('tracker','daemon',1,1,2)",
            [],
        )
        .unwrap();
        super::migrate_v114(&conn).unwrap();
        super::verify_v114_schema(&conn).unwrap();
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM producer_leases", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 1, "re-running v114 keeps existing leases");
        let bad = conn.execute(
            "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
             VALUES ('bogus','daemon',1,1,2)",
            [],
        );
        assert!(bad.is_err(), "producer is CHECK-constrained");
    }

    const V114_LEASES: &str = "DROP TABLE producer_leases;
         CREATE TABLE producer_leases (
           producer TEXT PRIMARY KEY
             CHECK (producer IN ('tracker','pr_poll','mentions','pr_queue')),
           holder TEXT NOT NULL,
           holder_pid INTEGER NOT NULL,
           acquired_at_ms INTEGER NOT NULL,
           expires_at_ms INTEGER NOT NULL
         );";

    #[test]
    fn v116_fresh_database_takes_inbox_leases_and_state() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v116_shape(fresh.conn()).unwrap();
        super::verify_v116_schema(fresh.conn()).unwrap();
        fresh
            .conn()
            .execute(
                "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
                 VALUES ('inbox','daemon',1,1,2)",
                [],
            )
            .unwrap();
        let too_long = fresh.conn().execute(
            "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
             VALUES (?1,'daemon',1,1,2)",
            params!["x".repeat(33)],
        );
        assert!(too_long.is_err(), "producer length stays bounded");
        let empty = fresh.conn().execute(
            "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
             VALUES ('','daemon',1,1,2)",
            [],
        );
        assert!(empty.is_err(), "an empty producer name is refused");
    }

    #[test]
    fn v116_verify_refuses_a_v114_lease_table_and_leaves_no_probe_row() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v114(&conn).unwrap();
        assert!(
            super::verify_v116_schema(&conn).is_err(),
            "no inbox_account_state yet"
        );
        conn.execute_batch(
            "CREATE TABLE inbox_account_state (account TEXT PRIMARY KEY, kind TEXT NOT NULL,
               config_digest TEXT NOT NULL DEFAULT '', cursor TEXT NOT NULL DEFAULT '',
               seen_json TEXT NOT NULL DEFAULT '[]', baselined INTEGER NOT NULL DEFAULT 0,
               last_poll_ms INTEGER NOT NULL DEFAULT 0, last_ok_ms INTEGER NOT NULL DEFAULT 0,
               last_error TEXT NOT NULL DEFAULT '', item_count INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        let err = super::verify_v116_schema(&conn).unwrap_err().to_string();
        assert!(err.contains("inbox lease"), "{err}");
        super::migrate_v116(&conn).unwrap();
        super::verify_v116_schema(&conn).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM producer_leases", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "the verify probe is rolled back");
    }

    #[test]
    fn v116_upgrades_a_v114_database_keeping_live_leases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v114.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(&format!(
                    "{V114_LEASES}
                     DROP TABLE inbox_account_state;
                     INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms)
                       VALUES ('tracker','daemon',42,10,9999999999999);
                     PRAGMA user_version=114;"
                ))
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let conn = upgraded.conn();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v116_schema(conn).unwrap();
        let (holder, pid, expires): (String, i64, i64) = conn
            .query_row(
                "SELECT holder, holder_pid, expires_at_ms FROM producer_leases WHERE producer='tracker'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (holder.as_str(), pid, expires),
            ("daemon", 42, 9_999_999_999_999)
        );
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='producer_leases'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!sql.contains("'pr_queue'"), "the kind list is gone: {sql}");
        conn.execute(
            "INSERT INTO producer_leases (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
             VALUES ('inbox','daemon',42,10,20)",
            [],
        )
        .unwrap();
        // A second run is a no-op: rows and state survive.
        conn.execute(
            "INSERT INTO inbox_account_state (account, kind) VALUES ('work','command')",
            [],
        )
        .unwrap();
        super::migrate_v116(conn).unwrap();
        super::verify_v116_schema(conn).unwrap();
        let leases: i64 = conn
            .query_row("SELECT COUNT(*) FROM producer_leases", [], |row| row.get(0))
            .unwrap();
        assert_eq!(leases, 2);
        let states: i64 = conn
            .query_row("SELECT COUNT(*) FROM inbox_account_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(states, 1);
    }

    #[test]
    fn v118_adds_the_remote_health_tables_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v117.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP TABLE remote_health; DROP TABLE remote_events;
                     PRAGMA user_version=117;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let conn = upgraded.conn();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v118_schema(conn).unwrap();
        conn.execute(
            "INSERT INTO remote_events(sandbox_key, at_ms, kind) VALUES('e/s', 1, 'restart')",
            [],
        )
        .unwrap();
        super::migrate_v118(conn).unwrap(); // a second pass keeps rows
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM remote_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn v120_keeps_registered_host_marks_and_drops_ambiguous_sandbox_marks() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (worktree TEXT PRIMARY KEY);
             CREATE TABLE undo_marks (
               worktree TEXT NOT NULL, sha TEXT NOT NULL, ts INTEGER NOT NULL,
               PRIMARY KEY (worktree, sha)
             );
             INSERT INTO worktrees(worktree) VALUES('/host/checkout');
             INSERT INTO undo_marks VALUES('/host/checkout', 'local-oid', 1);
             INSERT INTO undo_marks VALUES('/workspace', 'ambiguous-oid', 2);",
        )
        .unwrap();

        assert_eq!(super::migrate_v120(&conn).unwrap(), 1);
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT worktree, sha FROM undo_marks")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, vec![("/host/checkout".into(), "local-oid".into())]);
        assert_eq!(super::migrate_v120(&conn).unwrap(), 0);
    }

    #[test]
    fn v117_adds_the_typed_refusal_columns_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v116.db");
        {
            let db = Db::open_at(&path).unwrap();
            // Roll the row back to the v116 shape: the refusal columns are new.
            db.conn()
                .execute_batch(
                    "ALTER TABLE pr_queue DROP COLUMN admission_refusal;
                     ALTER TABLE pr_queue DROP COLUMN admission_refusal_head;
                     PRAGMA user_version=116;",
                )
                .unwrap();
            assert!(!super::has_column(
                db.conn(),
                "pr_queue",
                "admission_refusal"
            ));
        }
        let upgraded = Db::open_at(&path).unwrap();
        let conn = upgraded.conn();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v117_schema(conn).unwrap();
        // A row written in the pre-v117 column shape reads back as no refusal:
        // the upgrade is additive and backfills nothing.
        conn.execute(
            "INSERT INTO pr_queue
               (key,repo_root,number,branch,base_branch,forge,status,agent_attempts,
                queued_at,updated_at)
             VALUES ('/repo#7','/repo',7,'feat','main','github','blocked_ci',2,1,1)",
            [],
        )
        .unwrap();
        let (status, attempts, refusal, head): (String, i64, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status,agent_attempts,admission_refusal,admission_refusal_head \
                 FROM pr_queue WHERE key='/repo#7'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), attempts), ("blocked_ci", 2));
        assert_eq!(refusal, None, "a pre-v117 row reads back as no refusal");
        assert_eq!(head, None);
        super::migrate_v117(conn).unwrap(); // a second pass is a no-op
        super::verify_v117_schema(conn).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM pr_queue", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1, "the migration preserves rows");
    }

    #[test]
    fn v114_upgrades_a_real_v113_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v113.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP TABLE producer_leases;
                     PRAGMA user_version=113;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v114_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v111_upgrades_a_real_v110_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v110.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch("DROP TABLE automation_rules; PRAGMA user_version=110;")
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v111_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v110_upgrades_a_real_v109_database_and_classifies_legacy_rows_conservatively() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v109.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN dispatch_kind;
                 PRAGMA user_version=109;
                 INSERT INTO agent_dispatches (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path)
                   VALUES ('k-a','/wt','claude',1,'running','code','a.md');
                 INSERT INTO agent_dispatches (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path)
                   VALUES ('k-b','/wt','claude',1,'running','code',NULL);
                 INSERT INTO agent_dispatches (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path)
                   VALUES ('k-c','/wt','claude',1,'running',NULL,NULL);
                 INSERT INTO agent_dispatches (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path)
                   VALUES ('k-d','/wt','claude',1,'running','code','  ');",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v110_schema(upgraded.conn()).unwrap();
        let kinds = |db: &Db| -> Vec<(Option<String>, String)> {
            let mut stmt = db
                .conn()
                .prepare("SELECT dispatch_kind, status FROM agent_dispatches ORDER BY issue_id")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let expect: Vec<(Option<String>, String)> =
            ["stage", "legacy_held", "plain", "legacy_held"]
                .iter()
                .map(|k| (Some((*k).to_string()), "running".to_string()))
                .collect();
        assert_eq!(kinds(&upgraded), expect);
        super::migrate_v110(upgraded.conn()).unwrap();
        assert_eq!(kinds(&upgraded), expect, "the backfill is idempotent");
    }

    #[test]
    fn v88_creates_dispatch_capabilities_idempotently_and_verifies() {
        let fresh = Db::open_memory().unwrap();
        super::verify_v88_schema(fresh.conn()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        assert!(super::verify_v88_schema(&conn).is_err());
        super::migrate_v88(&conn).unwrap();
        super::migrate_v88(&conn).unwrap();
        super::verify_v88_schema(&conn).unwrap();
        let index_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_dispatch_capabilities_dispatch'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(index_exists, 1);
        conn.execute_batch("DROP INDEX idx_dispatch_capabilities_dispatch;")
            .unwrap();
        assert!(super::verify_v88_schema(&conn).is_err());
        super::migrate_v88(&conn).unwrap();
        super::verify_v88_schema(&conn).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade-v87.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch("DROP TABLE dispatch_capabilities; PRAGMA user_version=87;")
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v88_schema(upgraded.conn()).unwrap();
    }

    #[test]
    fn v76_adds_report_head_binding_idempotently_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL, report TEXT);
             INSERT INTO agent_dispatches(issue_id, report) VALUES ('linear:H-76', 'PASS');",
        )
        .unwrap();
        assert!(super::verify_v76_schema(&conn).is_err());
        super::migrate_v76(&conn).unwrap();
        super::migrate_v76(&conn).unwrap();
        super::verify_v76_schema(&conn).unwrap();
        let (issue, report, head): (String, String, Option<String>) = conn
            .query_row(
                "SELECT issue_id, report, report_head_oid FROM agent_dispatches",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (issue.as_str(), report.as_str(), head),
            ("linear:H-76", "PASS", None)
        );
    }

    #[test]
    fn v77_adds_chunk_scope_snapshot_idempotently_and_preserves_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL, report TEXT);
             INSERT INTO agent_dispatches(issue_id, report) VALUES ('linear:THE-214', 'PASS');",
        )
        .unwrap();
        assert!(super::verify_v77_schema(&conn).is_err());
        super::migrate_v77(&conn).unwrap();
        super::migrate_v77(&conn).unwrap();
        super::verify_v77_schema(&conn).unwrap();
        let (issue, report, scope): (String, String, Option<String>) = conn
            .query_row(
                "SELECT issue_id, report, chunk_scope FROM agent_dispatches",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (issue.as_str(), report.as_str(), scope),
            ("linear:THE-214", "PASS", None)
        );
    }

    #[test]
    fn v78_bounds_legacy_lease_expiry_and_indexes_cleanup_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        let now = crate::util::now_ms();
        let acquired_48h_ago = now - 172_800_000;
        conn.execute_batch(
            "CREATE TABLE pipeline_leases (
                 name TEXT PRIMARY KEY, owner TEXT NOT NULL,
                 acquired_at_ms INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL);
             INSERT INTO pipeline_leases VALUES ('long','monitor',1000,9223372036854775807);
             INSERT INTO pipeline_leases VALUES ('dead','monitor',2000,2000);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pipeline_leases VALUES ('recent','monitor',?1,9223372036854775807)",
            [acquired_48h_ago],
        )
        .unwrap();
        assert!(super::verify_v78_schema(&conn).is_err());
        super::migrate_v78(&conn).unwrap();
        super::migrate_v78(&conn).unwrap();
        super::verify_v78_schema(&conn).unwrap();
        let expiry: i64 = conn
            .query_row(
                "SELECT expires_at_ms FROM pipeline_leases WHERE name='long'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let max_ttl_ms = crate::db::MAX_LEASE_TTL_SECS * 1000;
        assert!(expiry > now, "a live legacy lease must remain live");
        assert!(
            expiry <= now + max_ttl_ms + 5_000,
            "a migrated lease must be bounded relative to migration time"
        );
        let recent_expiry: i64 = conn
            .query_row(
                "SELECT expires_at_ms FROM pipeline_leases WHERE name='recent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(recent_expiry > now, "a live legacy lease must remain live");
        assert!(
            recent_expiry <= now + max_ttl_ms + 5_000,
            "a migrated lease must be bounded relative to migration time"
        );
        let dead_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pipeline_leases WHERE name='dead'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dead_count, 0);
    }

    #[test]
    fn v78_verification_rejects_same_named_index_on_wrong_table_or_column() {
        for (table_sql, index_sql) in [
            (
                "CREATE TABLE pipeline_leases (expires_at_ms INTEGER);
                 CREATE TABLE other (expires_at_ms INTEGER);",
                "CREATE INDEX idx_pipeline_leases_expiry ON other(expires_at_ms);",
            ),
            (
                "CREATE TABLE pipeline_leases (owner TEXT);",
                "CREATE INDEX idx_pipeline_leases_expiry ON pipeline_leases(owner);",
            ),
        ] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(table_sql).unwrap();
            conn.execute_batch(index_sql).unwrap();
            assert!(super::verify_v78_schema(&conn).is_err());
        }
    }

    #[test]
    fn v123_quarantines_legacy_identity_bytes_and_constrains_new_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE pipeline_leases (
                 name TEXT PRIMARY KEY, owner TEXT NOT NULL,
                 acquired_at_ms INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL,
                 generation INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX idx_pipeline_leases_expiry ON pipeline_leases(expires_at_ms);
             INSERT INTO pipeline_leases VALUES ('repo:THE-506','lead-a',10,20,7);
             INSERT INTO pipeline_leases VALUES ('bad name','lead-b',10,20,8);
             INSERT INTO pipeline_leases VALUES ('bad-owner','lead name',10,20,9);
             INSERT INTO pipeline_leases VALUES ('unicode-☃','lead-c',10,20,10);
             INSERT INTO pipeline_leases VALUES (CAST(x'ff' AS TEXT),'lead-d',10,20,11);
             INSERT INTO pipeline_leases VALUES ('nul'||char(0)||'name','lead-e',10,20,12);
             INSERT INTO pipeline_leases VALUES ('nul-owner','lead'||char(0)||'e',10,20,13);",
        )
        .unwrap();

        super::migrate_v123(&conn).unwrap();
        super::migrate_v123(&conn).unwrap();
        super::verify_v123_schema(&conn).unwrap();
        let row: (String, String, i64) = conn
            .query_row(
                "SELECT name, owner, generation FROM pipeline_leases",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("repo:THE-506".into(), "lead-a".into(), 7));
        let quarantined: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pipeline_lease_quarantine",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(quarantined, 6);
        let raw_invalid_utf8: Vec<u8> = conn
            .query_row(
                "SELECT name_bytes FROM pipeline_lease_quarantine
                 WHERE name_bytes=x'ff'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw_invalid_utf8, [0xff]);
        let raw_nul_name: Vec<u8> = conn
            .query_row(
                "SELECT name_bytes FROM pipeline_lease_quarantine
                 WHERE name_bytes=x'6e756c006e616d65'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw_nul_name, b"nul\0name");

        let oversized = "n".repeat(129);
        let oversized_owner = "o".repeat(129);
        for (name, owner) in [
            ("", "owner"),
            ("a b", "owner"),
            ("☃", "owner"),
            ("nul\0name", "owner"),
            (oversized.as_str(), "owner"),
            ("valid", ""),
            ("valid", "owner name"),
            ("valid", "nul\0owner"),
            ("valid", oversized_owner.as_str()),
        ] {
            assert!(
                conn.execute(
                    "INSERT INTO pipeline_leases(name, owner, acquired_at_ms, expires_at_ms)
                     VALUES (?1, ?2, 10, 20)",
                    rusqlite::params![name, owner],
                )
                .is_err(),
                "schema accepted invalid identity {name:?}/{owner:?}"
            );
        }
        conn.execute(
            "INSERT INTO pipeline_leases(name, owner, acquired_at_ms, expires_at_ms)
             VALUES (?1, ?2, 10, 20)",
            rusqlite::params!["n".repeat(128), "o".repeat(128)],
        )
        .unwrap();
    }

    #[test]
    fn v79_trims_statuses_and_creates_admission_indexes_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL,
                 worktree_path TEXT NOT NULL, status TEXT NOT NULL,
                 status_changed_at_ms INTEGER);
             INSERT INTO agent_dispatches VALUES
                 (1, 'linear:THE-259', '/wt/a', ' running ', 1234),
                 (2, 'linear:THE-259', '/wt/b', char(9)||'running'||char(10), 5678);",
        )
        .unwrap();
        super::migrate_v73(&conn).unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET status_changed_at_ms=1234 WHERE id=1",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET status_changed_at_ms=5678 WHERE id=2",
            [],
        )
        .unwrap();
        assert!(super::verify_v79_schema(&conn).is_err());
        super::migrate_v79(&conn).unwrap();
        super::migrate_v79(&conn).unwrap();
        super::verify_v79_schema(&conn).unwrap();
        let (status, stamp): (String, Option<i64>) = conn
            .query_row(
                "SELECT status, status_changed_at_ms FROM agent_dispatches WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(stamp, Some(1234));
        let (unicode_status, unicode_stamp): (String, Option<i64>) = conn
            .query_row(
                "SELECT status, status_changed_at_ms FROM agent_dispatches WHERE id=2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(unicode_status, "running");
        assert_eq!(unicode_stamp, Some(5678));
    }

    #[test]
    fn v79_failed_stamp_restore_rolls_back_the_status_normalization() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agent_dispatches (
                 id INTEGER PRIMARY KEY, issue_id TEXT NOT NULL,
                 worktree_path TEXT NOT NULL, status TEXT NOT NULL,
                 status_changed_at_ms INTEGER);
             INSERT INTO agent_dispatches VALUES
                 (1, 'linear:THE-259', '/wt/a', ' running ', 1234);",
        )
        .unwrap();
        super::migrate_v73(&conn).unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET status_changed_at_ms=1234 WHERE id=1",
            [],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER block_v79_stamp_restore BEFORE UPDATE ON agent_dispatches
             WHEN NEW.status = OLD.status AND NEW.status_changed_at_ms = 1234
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .unwrap();
        assert!(super::migrate_v79(&conn).is_err());
        conn.execute_batch("DROP TRIGGER block_v79_stamp_restore;")
            .unwrap();
        super::migrate_v79(&conn).unwrap();
        super::verify_v79_schema(&conn).unwrap();
        let (status, stamp): (String, Option<i64>) = conn
            .query_row(
                "SELECT status, status_changed_at_ms FROM agent_dispatches WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(stamp, Some(1234));
    }

    #[test]
    fn v79_verification_rejects_same_named_indexes_on_wrong_table_or_columns() {
        for (tables_sql, indexes_sql) in [
            (
                "CREATE TABLE agent_dispatches (status TEXT, issue_id TEXT, worktree_path TEXT);
                 CREATE TABLE other (status TEXT);",
                "CREATE INDEX idx_agent_dispatches_status ON other(status);
                 CREATE INDEX idx_agent_dispatches_issue_worktree
                     ON agent_dispatches(issue_id, worktree_path);",
            ),
            (
                "CREATE TABLE agent_dispatches (status TEXT, issue_id TEXT, worktree_path TEXT);",
                "CREATE INDEX idx_agent_dispatches_status ON agent_dispatches(status);
                 CREATE INDEX idx_agent_dispatches_issue_worktree
                     ON agent_dispatches(worktree_path, issue_id);",
            ),
        ] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(tables_sql).unwrap();
            conn.execute_batch(indexes_sql).unwrap();
            assert!(super::verify_v79_schema(&conn).is_err());
        }
    }

    #[test]
    fn calendar_href_delete_removes_resource_components_and_only_legacy_uid_fallback() {
        let db = Db::open_memory().unwrap();
        db.put_calendar_events(
            "a",
            &[
                CalendarRow {
                    uid: "abc".into(),
                    href: Some("/cal/opaque-123.ics".into()),
                    json: r#"{"uid":"abc","href":"/cal/opaque-123.ics"}"#.into(),
                    ..Default::default()
                },
                CalendarRow {
                    uid: "opaque-123".into(),
                    href: Some("/cal/other.ics".into()),
                    json: r#"{"uid":"opaque-123","href":"/cal/other.ics"}"#.into(),
                    ..Default::default()
                },
                CalendarRow {
                    uid: "gone".into(),
                    href: None,
                    json: r#"{"uid":"gone"}"#.into(),
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        db.delete_calendar_events_by_href(
            "a",
            &[
                ("/cal/opaque-123.ics".into(), "opaque-123".into()),
                ("/cal/gone.ics".into(), "gone".into()),
            ],
        )
        .unwrap();
        let mut stmt = db
            .conn()
            .prepare("SELECT uid, href FROM calendar_events WHERE account='a'")
            .unwrap();
        let survivor: Vec<(String, Option<String>)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            survivor,
            [("opaque-123".to_owned(), Some("/cal/other.ics".to_owned()))],
            "only the unrelated resource survives; abc and gone are deleted"
        );
    }

    #[test]
    fn opening_pre_v73_db_migrates_stamp_and_stale_query_falls_back_to_dispatch_time() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        let id;
        let dispatched_at_ms;
        {
            let db = Db::open_at(&path).unwrap();
            let wt = dir.path().join("wt");
            std::fs::create_dir(&wt).unwrap();
            id = db
                .put_agent_dispatch(crate::issue::NewDispatch {
                    issue_id: "linear:THE-739",
                    worktree_path: wt.to_str().unwrap(),
                    agent_name: "worker",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: Some("dead-session"),
                    artifact_path: Some("handoff.md"),
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, crate::issue::AgentDispatchStatus::Spawning)
                .unwrap();
            dispatched_at_ms = db
                .conn()
                .query_row(
                    "SELECT dispatched_at_ms FROM agent_dispatches WHERE id=?1",
                    [id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap();
            // Model a v72 on-disk schema and version stamp. Reopening below
            // exercises Db::open_at's actual migration ladder.
            db.conn()
                .execute_batch(
                    "DROP TRIGGER agent_dispatches_status_stamp;
                 ALTER TABLE agent_dispatches DROP COLUMN status_changed_at_ms;
                 PRAGMA user_version=72;",
                )
                .unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        super::verify_v73_schema(db.conn()).unwrap();
        let stamp: Option<i64> = db
            .conn()
            .query_row(
                "SELECT status_changed_at_ms FROM agent_dispatches WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stamp, None, "migration leaves old rows unstamped");
        let candidates = db.spawning_run_refs(dispatched_at_ms + 1).unwrap();
        let (run, changed_at_ms) = candidates
            .iter()
            .find(|(run, _)| run.id == id)
            .expect("NULL status stamp falls back to dispatched_at_ms");
        assert_eq!(changed_at_ms, &dispatched_at_ms);
        assert_eq!(run.session_id, "dead-session");
    }

    #[test]
    fn detect_newer_schema_flags_only_a_newer_db() {
        // Older / equal on-disk versions are fine; only a strictly-newer DB
        // (written by a different-schema branch build) is flagged.
        assert_eq!(super::detect_newer_schema(5, 10), None);
        assert_eq!(super::detect_newer_schema(10, 10), None);
        assert_eq!(super::detect_newer_schema(12, 10), Some(12));
    }

    #[test]
    fn v61_schema_verifier_rejects_an_incomplete_upgrade() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY, report TEXT);")
            .unwrap();
        let err = super::verify_v61_schema(&conn).unwrap_err();
        assert!(err.to_string().contains("agent_dispatch_notes"), "{err}");
    }

    #[test]
    fn pre_v66_db_gains_autopilot_journal_without_dropping_rows() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE repos (path TEXT PRIMARY KEY, name TEXT NOT NULL);
                 INSERT INTO repos (path,name) VALUES ('/repo/a', 'a');
                 PRAGMA user_version = 65;",
            )
            .unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        let claim = db
            .claim_autopilot(
                &AutopilotIssueKey::new("linear", "work", "THE-56"),
                "/repo/a",
                1,
                1,
                66,
            )
            .unwrap();
        let id = match claim {
            ClaimOutcome::Claimed(row) => row.id,
            other => panic!("expected first autopilot claim, got {other:?}"),
        };
        assert!(db.get_autopilot_run(id).unwrap().is_some());
        let name: String = db
            .conn()
            .query_row("SELECT name FROM repos WHERE path='/repo/a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(name, "a");
        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        drop(db);

        let reopened = Db::open_at(&path).unwrap();
        assert!(reopened.get_autopilot_run(id).unwrap().is_some());
        super::migrate_v66(reopened.conn()).unwrap();
        super::verify_v66_schema(reopened.conn()).unwrap();
    }

    #[test]
    fn pre_v63_db_gains_review_cache_without_resetting_user_data() {
        let dir = std::env::temp_dir().join(format!("thegn-mig-v63-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE repos (path TEXT PRIMARY KEY, name TEXT NOT NULL);
                 INSERT INTO repos (path,name) VALUES ('/repo/a', 'a');
                 PRAGMA user_version = 61;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let name: String = db
            .conn()
            .query_row("SELECT name FROM repos WHERE path='/repo/a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(name, "a");
        let snapshot = crate::review::PrReviewSnapshot {
            worktree_key: "/wt/a".into(),
            branch: "feature".into(),
            pr_number: 27,
            head_oid: "head".into(),
            ..Default::default()
        };
        crate::store::CacheStore::put_pr_review_cache(&db, &snapshot).unwrap();
        assert!(
            crate::store::CacheStore::get_pr_review_cache(&db, "/wt/a")
                .unwrap()
                .is_some()
        );
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v61_db_gains_review_task_roster_without_changing_pipeline_rows() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE agent_dispatches (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   issue_id TEXT NOT NULL,
                   worktree_path TEXT NOT NULL,
                   agent_name TEXT NOT NULL,
                   dispatched_at_ms INTEGER NOT NULL,
                   status TEXT NOT NULL DEFAULT 'queued',
                   report TEXT
                 );
                 INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,report)
                 VALUES ('THE-1','/wt/old','coder',1700000000000,'running','ok');
                 PRAGMA user_version = 61;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let old: (Option<String>, Option<String>, i64) = db
            .conn()
            .query_row(
                "SELECT task_kind, source_key, forge_action_attempts
                 FROM agent_dispatches WHERE issue_id='THE-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(old, (None, None, 0));
        db.conn()
            .execute(
                "INSERT INTO agent_dispatches
                 (issue_id,worktree_path,agent_name,dispatched_at_ms,status,
                  task_kind,source_key,source_revision,prompt,expected_head_oid)
                 VALUES ('pr:x','/wt/r','coder',1,'queued','pr_review','source','r1','p','h')",
                [],
            )
            .unwrap();
        let duplicate = db.conn().execute(
            "INSERT INTO agent_dispatches
             (issue_id,worktree_path,agent_name,dispatched_at_ms,status,
              task_kind,source_key,source_revision,prompt,expected_head_oid)
             VALUES ('pr:x','/wt/r','coder',2,'queued','pr_review','source','r2','p2','h2')",
            [],
        );
        assert!(
            duplicate.is_err(),
            "partial unique index must reject duplicates"
        );
        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
    }

    #[test]
    fn review_cache_migration_is_idempotent_and_preserves_rows() {
        let db = Db::open_memory().unwrap();
        let snapshot = crate::review::PrReviewSnapshot {
            worktree_key: "/wt/a".into(),
            branch: "feature".into(),
            pr_number: 27,
            head_oid: "head".into(),
            ..Default::default()
        };
        crate::store::CacheStore::put_pr_review_cache(&db, &snapshot).unwrap();
        super::additive_schema(db.conn()).unwrap();
        super::additive_schema(db.conn()).unwrap();
        let got = crate::store::CacheStore::get_pr_review_cache(&db, "/wt/a")
            .unwrap()
            .unwrap();
        assert_eq!(got.pr_number, 27);
        let tables: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='pr_review_cache'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn v131_adds_notification_identity_index_to_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP INDEX idx_notifications_kind_issue_id;\nPRAGMA user_version=130;",
                )
                .unwrap();
        }

        let migrated = Db::open_at(&path).unwrap();
        let indexes: i64 = migrated
            .conn()
            .query_row(
                r#"SELECT COUNT(*) FROM sqlite_master
                   WHERE type='index' AND name='idx_notifications_kind_issue_id'"#,
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 1);
        assert_eq!(
            migrated.schema_version().unwrap(),
            crate::db::SCHEMA_VERSION
        );
    }

    #[test]
    fn pre_v62_db_gains_session_fork_lineage_cache_without_recipes() {
        let dir = std::env::temp_dir().join(format!("thegn-mig-v62-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA user_version = 61;").unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        db.put_session_fork(&crate::session_fork::ForkRecord {
            child_id: "child-v62".into(),
            source_kind: crate::session_fork::ForkSourceKind::Daemon,
            source_id: "parent-v62".into(),
            harness: None,
            worktree: Some("/wt".into()),
            created_at: 62,
        })
        .unwrap();
        assert_eq!(db.session_forks().unwrap().len(), 1);
        let columns: Vec<String> = db
            .conn()
            .prepare("PRAGMA table_info(session_forks)")
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            columns,
            vec![
                "child_id",
                "source_kind",
                "source_id",
                "harness",
                "worktree",
                "created_at"
            ]
        );
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v52_db_gains_calendar_tables_without_touching_user_data() {
        use crate::store::{CalendarRow, CalendarStore};
        // A v51-shaped DB carrying real user data. The migration is purely
        // additive, so both the repo row and the notification must survive —
        // thegn never resets a user's DB to pick up a schema change.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v52-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE repos (path TEXT PRIMARY KEY, name TEXT NOT NULL);
                 INSERT INTO repos (path,name) VALUES ('/repo/a', 'a');
                 PRAGMA user_version = 51;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();

        // The pre-existing table and its row are untouched.
        let name: String = db
            .conn()
            .query_row("SELECT name FROM repos WHERE path='/repo/a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(name, "a");

        // The new tables exist and are writable.
        assert!(!db.has_calendar_events("work").unwrap());
        db.replace_calendar_account(
            "work",
            &[CalendarRow {
                uid: "e1".into(),
                calendar: "Work".into(),
                start_ms: 1_800_000_000_000,
                end_ms: 1_800_003_600_000,
                recurring: false,
                json: "{}".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        assert!(db.has_calendar_events("work").unwrap());
        let got = db
            .get_calendar_events(1_799_000_000_000, 1_801_000_000_000, &[])
            .unwrap();
        assert_eq!(got, vec![("work".to_string(), "{}".to_string())]);

        db.put_calendar_sync("work", "ics", "etag-1", 0, 0).unwrap();
        assert_eq!(
            db.get_calendar_sync("work").unwrap().unwrap().sync_token,
            "etag-1"
        );

        // And the stamp advanced.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v56_db_gains_the_dispatch_pipeline_columns_without_resetting_anything() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};
        use crate::store::NotificationStore;
        // A v55-shaped `agent_dispatches` (the six original scalar columns)
        // carrying a real in-flight roster row. The v56 migration is four
        // idempotent ALTERs, so the row must survive with its pipeline columns
        // reading NULL — thegn never resets a user's DB to pick up a schema
        // change.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v56-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE agent_dispatches (
                   id               INTEGER PRIMARY KEY AUTOINCREMENT,
                   issue_id         TEXT    NOT NULL,
                   worktree_path    TEXT    NOT NULL,
                   agent_name       TEXT    NOT NULL,
                   dispatched_at_ms INTEGER NOT NULL,
                   status           TEXT    NOT NULL DEFAULT 'queued'
                 );
                 INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status)
                   VALUES ('linear:OLD-1','/wt/old','claude',1000,'running');
                 PRAGMA user_version = 55;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();

        // The pre-existing row is untouched and now reads the new columns as
        // `None` — exactly the pre-change behaviour.
        let rows = db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].issue_id, "linear:OLD-1");
        assert_eq!(rows[0].status, S::Running);
        assert_eq!(rows[0].stage, None);
        assert_eq!(rows[0].parent_id, None);
        assert_eq!(rows[0].session_id, None);
        assert_eq!(rows[0].artifact_path, None);
        // A legacy row still answers the exit lookup (it is active), and the
        // new columns are writable on a fresh row.
        assert!(matches!(
            db.dispatch_for_exit("/wt/old", None).unwrap(),
            crate::issue::ExitAttribution::Legacy(run)
                if run.id == rows[0].id && run.issue_id == "linear:OLD-1" && run.run_gen == 0
        ));
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("review"),
                session_id: Some("sess-v56"),
                ..NewDispatch::new("linear:NEW-1", "/wt/old", "reviewer")
            })
            .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().stage.as_deref(),
            Some("review")
        );

        // And the stamp advanced.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v59_db_gains_the_dispatch_note_column_without_resetting_anything() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};
        use crate::store::NotificationStore;
        // A v58-shaped `agent_dispatches` (through the v56 pipeline columns,
        // before v59's `note`) carrying a real in-flight roster row. The v59
        // migration is one idempotent ALTER, so the row must survive with the
        // new column reading NULL — thegn never resets a user's DB to pick up
        // a schema change.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v59-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE agent_dispatches (
                   id               INTEGER PRIMARY KEY AUTOINCREMENT,
                   issue_id         TEXT    NOT NULL,
                   worktree_path    TEXT    NOT NULL,
                   agent_name       TEXT    NOT NULL,
                   dispatched_at_ms INTEGER NOT NULL,
                   status           TEXT    NOT NULL DEFAULT 'queued',
                   stage            TEXT,
                   parent_id        INTEGER,
                   session_id       TEXT,
                   artifact_path    TEXT
                 );
                 INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage)
                   VALUES ('linear:OLD-2','/wt/old','claude',1000,'running','code');
                 PRAGMA user_version = 58;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();

        // The pre-existing row is untouched and now reads the new column as
        // `None` — exactly the pre-change behaviour.
        let rows = db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].issue_id, "linear:OLD-2");
        assert_eq!(rows[0].status, S::Running);
        assert_eq!(rows[0].note, None);

        // The new column is writable on a fresh row and stamps back onto the
        // migrated one (the observer's write path).
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("review"),
                ..NewDispatch::new("linear:NEW-2", "/wt/old", "reviewer")
            })
            .unwrap();
        db.stamp_dispatch_note(rows[0].id, "transport: connection error. (attempt 1/3)")
            .unwrap();
        assert_eq!(
            db.get_dispatch(rows[0].id)
                .unwrap()
                .unwrap()
                .note
                .as_deref(),
            Some("transport: connection error. (attempt 1/3)")
        );
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().note, None);

        // And the stamp advanced.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v60_db_gains_the_dispatch_chunk_path_column_without_resetting_anything() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};
        use crate::store::NotificationStore;
        // A v59-shaped `agent_dispatches` (through v59's `note`, before
        // v60's `chunk_path`) carrying a real in-flight roster row. The v60
        // migration is one idempotent ALTER, so the row must survive with the
        // new column reading NULL — thegn never resets a user's DB to pick up
        // a schema change.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v60-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE agent_dispatches (
                   id               INTEGER PRIMARY KEY AUTOINCREMENT,
                   issue_id         TEXT    NOT NULL,
                   worktree_path    TEXT    NOT NULL,
                   agent_name       TEXT    NOT NULL,
                   dispatched_at_ms INTEGER NOT NULL,
                   status           TEXT    NOT NULL DEFAULT 'queued',
                   stage            TEXT,
                   parent_id        INTEGER,
                   session_id       TEXT,
                   artifact_path    TEXT,
                   note             TEXT
                 );
                 INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,note)
                   VALUES ('linear:OLD-3','/wt/old','claude',1000,'running','code',
                           'transport: connection error. (attempt 1/3)');
                 PRAGMA user_version = 59;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();

        // The pre-existing row is untouched and now reads the new column as
        // `None` — exactly the pre-change behaviour, note included.
        let rows = db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].issue_id, "linear:OLD-3");
        assert_eq!(rows[0].status, S::Running);
        assert_eq!(
            rows[0].note.as_deref(),
            Some("transport: connection error. (attempt 1/3)")
        );
        assert_eq!(rows[0].chunk_path, None);

        // The new column is writable on a fresh row (the roster records the
        // pointer, never the payload).
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("review"),
                ..NewDispatch::new("linear:NEW-3", "/wt/old", "reviewer")
            })
            .unwrap();
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().chunk_path, None);

        // And the stamp advanced.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v61_db_gains_report_column_and_notes_table_without_resetting_anything() {
        use crate::issue::AgentDispatchStatus as S;
        use crate::store::NotificationStore;
        // A v60-shaped `agent_dispatches` (through v60's `chunk_path`, before
        // v61's `report` + `agent_dispatch_notes`) carrying a real in-flight
        // roster row. The v61 migration is one idempotent ALTER plus a
        // CREATE TABLE IF NOT EXISTS, so the row must survive with the new
        // column reading NULL and notes must be appendable.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v61-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE agent_dispatches (
                   id               INTEGER PRIMARY KEY AUTOINCREMENT,
                   issue_id         TEXT    NOT NULL,
                   worktree_path    TEXT    NOT NULL,
                   agent_name       TEXT    NOT NULL,
                   dispatched_at_ms INTEGER NOT NULL,
                   status           TEXT    NOT NULL DEFAULT 'queued',
                   stage            TEXT,
                   parent_id        INTEGER,
                   session_id       TEXT,
                   artifact_path    TEXT,
                   note             TEXT,
                   chunk_path       TEXT
                 );
                 INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,note,chunk_path)
                   VALUES ('linear:OLD-4','/wt/old','claude',1000,'running','code',
                           'transport: retry 2/3', 'code/chunk-1.md');
                 PRAGMA user_version = 60;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();

        // The pre-existing row is untouched and now reads the new column as
        // `None` — exactly the pre-change behaviour.
        let rows = db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].issue_id, "linear:OLD-4");
        assert_eq!(rows[0].status, S::Running);
        assert_eq!(rows[0].note.as_deref(), Some("transport: retry 2/3"));
        assert_eq!(rows[0].chunk_path.as_deref(), Some("code/chunk-1.md"));
        assert_eq!(rows[0].report, None);

        // The notes table is empty but writable.
        let note_id = db
            .append_dispatch_note(rows[0].id, "stage progress: linting")
            .unwrap();
        assert!(note_id > 0);
        let notes = db.dispatch_notes(rows[0].id, None, 0).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].text, "stage progress: linting");

        // The report column is writable.
        db.set_dispatch_report(rows[0].id, "verdict: done").unwrap();
        let reloaded = db.get_dispatch(rows[0].id).unwrap().unwrap();
        assert_eq!(reloaded.report.as_deref(), Some("verdict: done"));

        // And the stamp advanced.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v67_db_gains_ci_log_tables_without_resetting_run_cache() {
        use crate::store::CacheStore;
        let dir = std::env::temp_dir().join(format!("thegn-mig-v67-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ci_runs_cache (
                   worktree TEXT PRIMARY KEY, branch TEXT, json TEXT, fetched_at INTEGER
                 );
                 INSERT INTO ci_runs_cache VALUES ('/wt/old','main','[]',42);
                 PRAGMA user_version = 66;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let old = db.get_ci_cache("/wt/old").unwrap().unwrap();
        assert_eq!(old, ("[]".into(), 42));
        let entry =
            crate::ci_log::CiLogEntry::new("/wt/old", "run", "job", "tests", "ok\n", 10, 1024, 7);
        db.put_ci_log(&entry).unwrap();
        assert!(db.get_ci_log("/wt/old", "run", "job").unwrap().is_some());
        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn calendar_cache_round_trips_and_scopes_by_account() {
        use crate::store::{CalendarRow, CalendarStore};
        let dir = std::env::temp_dir().join(format!("thegn-cal-db-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_at(&dir.join("thegn.db")).unwrap();

        let row = |uid: &str, start: i64, recurring: bool| CalendarRow {
            uid: uid.into(),
            calendar: String::new(),
            start_ms: start,
            end_ms: start + 3_600_000,
            recurring,
            json: format!("{{\"uid\":\"{uid}\"}}"),
            ..Default::default()
        };
        db.replace_calendar_account("a", &[row("a1", 1_000_000, false)])
            .unwrap();
        db.replace_calendar_account("b", &[row("b1", 1_000_000, false)])
            .unwrap();

        // The account filter scopes the query.
        let only_a = db
            .get_calendar_events(0, 9_000_000, &["a".to_string()])
            .unwrap();
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].0, "a");
        // An empty filter means every account.
        assert_eq!(db.get_calendar_events(0, 9_000_000, &[]).unwrap().len(), 2);

        // A recurrence master is returned even when its own span misses the
        // window — an old DTSTART still generates today's occurrences.
        db.put_calendar_events("a", &[row("master", 0, true)])
            .unwrap();
        let far_future = db
            .get_calendar_events(500_000_000_000, 500_000_100_000, &[])
            .unwrap();
        assert_eq!(far_future.len(), 1, "only the master: {far_future:?}");
        assert!(far_future[0].1.contains("master"));

        // A one-shot event outside the window is not.
        assert!(
            !db.get_calendar_events(500_000_000_000, 500_000_100_000, &[])
                .unwrap()
                .iter()
                .any(|(_, j)| j.contains("a1"))
        );

        // Upsert replaces rather than duplicating.
        db.put_calendar_events("a", &[row("a1", 2_000_000, false)])
            .unwrap();
        let a_rows = db
            .get_calendar_events(0, 9_000_000, &["a".to_string()])
            .unwrap();
        assert_eq!(a_rows.len(), 2, "a1 + master, not three rows");

        // Tombstones delete only the named uids, only in that account.
        db.delete_calendar_events("a", &["a1".to_string()]).unwrap();
        assert!(
            !db.get_calendar_events(0, 9_000_000, &["a".to_string()])
                .unwrap()
                .iter()
                .any(|(_, j)| j.contains("a1"))
        );
        assert!(db.has_calendar_events("b").unwrap(), "b is untouched");

        // A full replace clears the account's prior rows, master included.
        db.replace_calendar_account("a", &[row("a2", 3_000_000, false)])
            .unwrap();
        let a_rows = db
            .get_calendar_events(0, 9_000_000, &["a".to_string()])
            .unwrap();
        assert_eq!(a_rows.len(), 1);
        assert!(a_rows[0].1.contains("a2"));

        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn calendar_cache_overlap_uses_half_open_boundaries() {
        use crate::store::{CalendarRow, CalendarStore};
        let dir = std::env::temp_dir().join(format!("thegn-cal-boundary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_at(&dir.join("thegn.db")).unwrap();
        let row = |uid: &str, start: i64, end: i64| CalendarRow {
            uid: uid.into(),
            calendar: String::new(),
            start_ms: start,
            end_ms: end,
            recurring: false,
            json: format!("{{\"uid\":\"{uid}\"}}"),
            ..Default::default()
        };
        db.replace_calendar_account(
            "a",
            &[
                row("ends-at-start", 0, 100),
                row("overlaps", 99, 101),
                row("starts-at-end", 200, 300),
            ],
        )
        .unwrap();
        let rows = db.get_calendar_events(100, 200, &[]).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].1.contains("overlaps"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn calendar_sync_errors_do_not_disturb_the_cached_events() {
        use crate::store::{CalendarRow, CalendarStore};
        // THE don't-clobber rule at the storage layer: recording a failure must
        // leave both the events and the resume cursor alone.
        let dir = std::env::temp_dir().join(format!("thegn-cal-err-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_at(&dir.join("thegn.db")).unwrap();

        db.replace_calendar_account(
            "work",
            &[CalendarRow {
                uid: "e1".into(),
                calendar: String::new(),
                start_ms: 1_000_000,
                end_ms: 2_000_000,
                recurring: false,
                json: "{}".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        db.put_calendar_sync("work", "ics_url", "etag-1", 10, 20)
            .unwrap();

        db.set_calendar_error("work", "connection refused").unwrap();
        let sync = db.get_calendar_sync("work").unwrap().unwrap();
        assert_eq!(sync.last_error, "connection refused");
        assert_eq!(sync.sync_token, "etag-1", "the resume cursor survives");
        assert!(db.has_calendar_events("work").unwrap(), "events survive");

        // A later success clears the error, so a one-off blip isn't reported
        // forever.
        db.put_calendar_sync("work", "ics_url", "etag-2", 10, 20)
            .unwrap();
        let sync = db.get_calendar_sync("work").unwrap().unwrap();
        assert!(sync.last_error.is_empty());
        assert_eq!(sync.sync_token, "etag-2");

        // An error for an account with no prior sync row still records.
        db.set_calendar_error("fresh", "boom").unwrap();
        assert_eq!(
            db.get_calendar_sync("fresh").unwrap().unwrap().last_error,
            "boom"
        );
        assert!(db.get_calendar_sync("never-seen").unwrap().is_none());

        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_spares_recurrence_masters() {
        use crate::store::{CalendarRow, CalendarStore};
        let dir = std::env::temp_dir().join(format!("thegn-cal-prune-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_at(&dir.join("thegn.db")).unwrap();

        let row = |uid: &str, recurring: bool| CalendarRow {
            uid: uid.into(),
            calendar: String::new(),
            start_ms: 1_000,
            end_ms: 2_000,
            recurring,
            json: format!("{{\"uid\":\"{uid}\"}}"),
            ..Default::default()
        };
        db.replace_calendar_account("a", &[row("old", false), row("weekly", true)])
            .unwrap();

        let removed = db.prune_calendar_events(10_000).unwrap();
        assert_eq!(removed, 1, "only the finished one-shot event");
        let left = db.get_calendar_events(0, 500_000, &[]).unwrap();
        assert_eq!(left.len(), 1);
        assert!(
            left[0].1.contains("weekly"),
            "an old DTSTART still generates today's occurrences"
        );
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v50_attention_acks_gain_episode_and_composite_key() {
        use crate::attention::{AttentionAck, AttentionReason};
        use crate::store::NotificationStore;
        // A v49-shaped attention_acks table (worktree_path PRIMARY KEY, no
        // `episode`) with a real ack in it. The rebuild must COPY that row, not
        // drop it: an ack the user already made must not re-nag just because the
        // app upgraded.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v50-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        let reason = serde_json::to_string(&AttentionReason::CiFailed).unwrap();
        // A recent stamp: `Db::open` also runs the 90-day size sweep, and an
        // ancient row is correctly reclaimed by it rather than migrated.
        let acked_at = crate::util::now() - 3600;
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE attention_acks (
                   worktree_path TEXT PRIMARY KEY, reason TEXT NOT NULL,
                   since INTEGER, acked_at INTEGER);
                 INSERT INTO attention_acks (worktree_path,reason,since,acked_at)
                   VALUES ('/wt/a', '{reason}', NULL, {acked_at}),
                          ('/wt/ancient', '{reason}', NULL, 77);
                 PRAGMA user_version = 49;"
            ))
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let rows = db.list_attention_acks().unwrap();
        assert_eq!(
            rows.len(),
            1,
            "the pre-v50 ack must survive the rebuild (and only the ancient row \
             is swept)"
        );
        assert_eq!(rows[0].worktree_path, "/wt/a");
        assert_eq!(rows[0].since, None);
        assert_eq!(rows[0].episode, 0, "migrated rows carry the 0 sentinel");
        assert_eq!(
            rows[0].acked_at, acked_at,
            "the original stamp is preserved"
        );
        // And it still suppresses the signal it was made against.
        let migrated = AttentionAck {
            reason: AttentionReason::CiFailed,
            since: None,
            episode: 0,
        };
        assert_eq!(
            serde_json::from_str::<AttentionReason>(&rows[0].reason).unwrap(),
            migrated.reason
        );

        // The composite key is live: a second reason on the same worktree now
        // coexists instead of overwriting the first (the pre-v50 behavior that
        // made acking the most-urgent signal destroy the ack for the one it
        // outranked).
        let other = serde_json::to_string(&AttentionReason::AgentNeedsInput).unwrap();
        db.put_attention_ack("/wt/a", &other, Some(5), 0).unwrap();
        assert_eq!(db.list_attention_acks().unwrap().len(), 2);
        // UPSERT still replaces same-(worktree, reason) with the newer episode.
        db.put_attention_ack("/wt/a", &reason, None, 9).unwrap();
        let rows = db.list_attention_acks().unwrap();
        assert_eq!(rows.len(), 2, "UPSERT, not a third row");
        assert_eq!(
            rows.iter().find(|r| r.reason == reason).map(|r| r.episode),
            Some(9)
        );
        // Targeted delete drops one reason and leaves the other.
        db.delete_attention_ack("/wt/a", Some(&reason)).unwrap();
        let rows = db.list_attention_acks().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].reason, other);
        // Un-targeted delete clears the worktree (the `del_worktree` cascade).
        db.delete_attention_ack("/wt/a", None).unwrap();
        assert!(db.list_attention_acks().unwrap().is_empty());
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v49_merge_queue_gains_agent_attempts_defaulting_to_zero() {
        use crate::store::WorktreeAuxStore;
        // A merge_queue table shaped like v48 (no agent_attempts), with a row in
        // it, must survive the additive migration and read back as 0 attempts —
        // which is the pre-change behavior for that row's next drain.
        let dir = std::env::temp_dir().join(format!("thegn-mig-v49-{}", std::process::id()));
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("thegn.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE merge_queue (
                   worktree TEXT PRIMARY KEY, branch TEXT NOT NULL,
                   target_branch TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'queued',
                   queued_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                   result_oid TEXT, conflict_paths TEXT, error_detail TEXT, location TEXT);
                 INSERT INTO merge_queue
                   (worktree,branch,target_branch,status,queued_at,updated_at)
                   VALUES ('/wt/a','feat','main','gate_failed',1,1);
                 PRAGMA user_version = 48;",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1, "the pre-v49 row must survive");
        assert_eq!(rows[0].branch, "feat");
        assert_eq!(rows[0].agent_attempts, 0);
        // And the new column is writable on that migrated row.
        db.set_merge_agent_attempts("/wt/a", 2).unwrap();
        assert_eq!(db.list_merge_queue().unwrap()[0].agent_attempts, 2);
        // Held-only `retry` clears both the status and the budget.
        assert_eq!(
            db.retry_held_merge_entry("/wt/a").unwrap(),
            crate::store::MergeRetryOutcome::Rearmed
        );
        let r = &db.list_merge_queue().unwrap()[0];
        assert_eq!(r.status, "queued");
        assert_eq!(r.agent_attempts, 0);
        assert_eq!(
            db.retry_held_merge_entry("/wt/nope").unwrap(),
            crate::store::MergeRetryOutcome::NotQueued
        );
        // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fresh_db_reports_no_schema_mismatch() {
        // A DB this build just created is at its own version — never a mismatch.
        assert_eq!(Db::open_memory().unwrap().schema_mismatch(), None);
    }

    #[test]
    fn terminal_row_roundtrips_sandbox_and_env() {
        let db = Db::open_memory().unwrap();
        db.put_terminal("local", "local", "", None).unwrap();
        db.set_terminal_sandbox("local", "bwrap").unwrap();
        db.set_terminal_env("local", "dev").unwrap();
        let t = db
            .terminals()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "local")
            .unwrap();
        assert_eq!(t.sandbox_backend, "bwrap");
        assert_eq!(t.env_name, "dev");

        // A fresh terminal has empty sandbox/env (COALESCE default), so the
        // sidebar/chip render as an uncontained local shell.
        db.put_terminal("plain", "local", "", None).unwrap();
        let p = db
            .terminals()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "plain")
            .unwrap();
        assert_eq!(p.sandbox_backend, "");
        assert_eq!(p.env_name, "");
    }

    #[test]
    fn v68_population_migrates_duplicate_legacy_claims_without_selecting_a_winner() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT, branch TEXT);
             CREATE TABLE tab_groups (name TEXT, worktree TEXT);
             INSERT INTO worktrees VALUES ('/same', 'one'), ('/same', 'two');",
        )
        .unwrap();
        migrate_v69(&conn).unwrap();
        verify_v69_schema(&conn).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM worktrees WHERE path='/same'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn malformed_preexisting_v69_ledger_fails_closed() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT);
             CREATE TABLE tab_groups (name TEXT);
             CREATE TABLE worktree_instances (instance_id BLOB PRIMARY KEY);",
        )
        .unwrap();
        assert!(migrate_v69(&conn).is_err());
    }

    #[test]
    fn failed_v69_ledger_rebuild_cannot_hide_claims_on_retry() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT);
             CREATE TABLE tab_groups (name TEXT);
             CREATE TABLE worktree_instances (
               instance_id BLOB PRIMARY KEY,
               generation BLOB NOT NULL,
               repo_id BLOB NOT NULL,
               common_dir BLOB NOT NULL,
               admin_id BLOB NOT NULL,
               branch_ref BLOB,
               path BLOB NOT NULL,
               owner BLOB NOT NULL,
               state TEXT NOT NULL,
               quarantine_reason TEXT,
               created_at INTEGER NOT NULL
             );
             INSERT INTO worktree_instances
               VALUES (zeroblob(1), zeroblob(1), zeroblob(1), zeroblob(1),
                       zeroblob(1), NULL, zeroblob(1), zeroblob(1),
                       'legacy', NULL, 0);",
        )
        .unwrap();

        // The copy into the v69 CHECK-constrained table fails. A retry must
        // not accept an empty/partial replacement while the old claims remain
        // stranded in worktree_instances_v69_legacy.
        assert!(migrate_v69(&conn).is_err());
        assert!(
            migrate_v69(&conn).is_err(),
            "a failed rebuild must remain refused until the old claims are recovered"
        );
        let count: i64 = conn
            .query_row("SELECT count(*) FROM worktree_instances", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            count, 1,
            "failed migration must preserve the original claim"
        );
        assert!(!has_column(
            &conn,
            "worktree_instances",
            "operation_revision"
        ));
        refuse_v69_rebuild_remnants(&conn).unwrap();
        // After explicit repair of the malformed legacy row, the very same
        // migration completes and retains it. Refusal is recoverable.
        conn.execute(
            "UPDATE worktree_instances SET instance_id=zeroblob(32), generation=zeroblob(16), repo_id=zeroblob(32)",
            [],
        ).unwrap();
        migrate_v69(&conn).unwrap();
        verify_v69_schema(&conn).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM worktree_instances", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        assert!(has_column(
            &conn,
            "worktree_instances",
            "operation_revision"
        ));
    }

    #[test]
    fn v69_unique_index_failure_rolls_back_rebuild_and_preserves_both_claims() {
        // Two old-ledger rows both claim `verified` for the same path. The
        // copy succeeds, but the verified-path partial unique index cannot be
        // created. The whole rebuild must roll back: the old table (without
        // `operation_revision`) and both claims survive, no rebuild remnant is
        // left, and a retry refuses the same way rather than accepting a
        // half-built replacement.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT);
             CREATE TABLE tab_groups (name TEXT);
             CREATE TABLE worktree_instances (
               instance_id BLOB PRIMARY KEY,
               generation BLOB NOT NULL,
               repo_id BLOB NOT NULL,
               common_dir BLOB NOT NULL,
               admin_id BLOB NOT NULL,
               branch_ref BLOB,
               path BLOB NOT NULL,
               owner BLOB NOT NULL,
               state TEXT NOT NULL,
               quarantine_reason TEXT,
               created_at INTEGER NOT NULL
             );
             INSERT INTO worktree_instances VALUES
               (randomblob(32), randomblob(16), zeroblob(32), X'2f72', X'61', NULL,
                X'2f722f77', X'74', 'verified', NULL, 1),
               (randomblob(32), randomblob(16), zeroblob(32), X'2f72', X'62', NULL,
                X'2f722f77', X'74', 'verified', NULL, 2);",
        )
        .unwrap();
        for attempt in 0..2 {
            assert!(
                migrate_v69(&conn).is_err(),
                "attempt {attempt}: colliding verified claims must refuse"
            );
            let count: i64 = conn
                .query_row("SELECT count(*) FROM worktree_instances", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 2, "both original claims survive the rollback");
            assert!(!has_column(
                &conn,
                "worktree_instances",
                "operation_revision"
            ));
            assert!(!has_column(&conn, "worktrees", "instance_id"));
            refuse_v69_rebuild_remnants(&conn).unwrap();
        }
    }

    #[test]
    fn v69_migration_is_idempotent_over_a_valid_old_ledger() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT);
             CREATE TABLE tab_groups (name TEXT);
             CREATE TABLE worktree_instances (
               instance_id BLOB PRIMARY KEY,
               generation BLOB NOT NULL,
               repo_id BLOB NOT NULL,
               common_dir BLOB NOT NULL,
               admin_id BLOB NOT NULL,
               branch_ref BLOB,
               path BLOB NOT NULL,
               owner BLOB NOT NULL,
               state TEXT NOT NULL,
               quarantine_reason TEXT,
               created_at INTEGER NOT NULL
             );
             INSERT INTO worktree_instances VALUES
               (randomblob(32), randomblob(16), zeroblob(32), X'2f72', X'61', X'62',
                X'2f722f77', X'74', 'legacy', NULL, 1);",
        )
        .unwrap();
        migrate_v69(&conn).unwrap();
        migrate_v69(&conn).unwrap();
        verify_v69_schema(&conn).unwrap();
        let (count, revision): (i64, i64) = conn
            .query_row(
                "SELECT count(*), max(operation_revision) FROM worktree_instances",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, revision), (1, 0));
    }

    #[test]
    fn v69_stale_rebuild_is_refused_even_with_a_complete_replacement() {
        let conn = fresh_v69_connection();
        conn.execute_batch(
            "CREATE TABLE worktree_instances_v69_legacy AS SELECT * FROM worktree_instances;",
        )
        .unwrap();
        assert!(verify_v69_schema(&conn).is_err());
        assert!(migrate_v69(&conn).is_err());
        assert!(refuse_v69_rebuild_remnants(&conn).is_err());
    }

    #[test]
    fn v69_verifier_preserves_partial_predicate_literal_case_and_spaces() {
        for state in ["VERIFIED", "ver ified", " verified", "verified "] {
            let conn = fresh_v69_connection();
            conn.execute_batch(&format!(
                "DROP INDEX uq_worktree_instances_verified_path;
                 CREATE UNIQUE INDEX uq_worktree_instances_verified_path
                   ON worktree_instances(path) WHERE state='{state}';",
            ))
            .unwrap();
            // These are real duplicate verified-path claims: the malformed
            // predicate permits both, which is why DDL comparison must refuse.
            for id in [1u8, 2] {
                conn.execute(
                    "INSERT INTO worktree_instances VALUES
                       (?1, zeroblob(16), zeroblob(32), x'00', ?1, NULL,
                        x'00', x'00', 'verified', NULL, 0, 0)",
                    params![vec![id; 32]],
                )
                .unwrap();
            }
            assert!(verify_v69_schema(&conn).is_err(), "accepted {state:?}");
        }
    }

    #[test]
    fn v69_verifier_preserves_check_literal_case_and_spaces() {
        for state in ["VERIFIED", "ver ified"] {
            let conn = fresh_v69_connection();
            conn.execute_batch("DROP TABLE worktree_instances").unwrap();
            conn.execute_batch(
                &V69_WORKTREE_INSTANCES_TABLE_DDL.replace("'verified'", &format!("'{state}'")),
            )
            .unwrap();
            assert!(migrate_v69(&conn).is_err(), "accepted {state:?}");
            assert!(verify_v69_schema(&conn).is_err());
        }
    }

    #[test]
    fn v69_verifier_checks_types_checks_and_partial_unique_flags() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT);
             CREATE TABLE tab_groups (name TEXT);",
        )
        .unwrap();
        migrate_v69(&conn).unwrap();
        verify_v69_schema(&conn).unwrap();

        conn.execute_batch(
            "DROP INDEX uq_worktree_instances_verified_path;
             CREATE UNIQUE INDEX uq_worktree_instances_verified_path
               ON worktree_instances(path) WHERE state='legacy';",
        )
        .unwrap();
        assert!(verify_v69_schema(&conn).is_err());
    }

    fn fresh_v69_connection() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE worktrees (path TEXT);
             CREATE TABLE tab_groups (name TEXT);",
        )
        .unwrap();
        migrate_v69(&conn).unwrap();
        verify_v69_schema(&conn).unwrap();
        conn
    }

    #[test]
    fn v69_verifier_rejects_wrong_ledger_column_type() {
        let conn = fresh_v69_connection();
        conn.execute_batch(
            "DROP TABLE worktree_instances;
             CREATE TABLE worktree_instances (
               instance_id TEXT NOT NULL PRIMARY KEY CHECK(length(instance_id)=32),
               generation BLOB NOT NULL CHECK(length(generation)=16),
               repo_id BLOB NOT NULL CHECK(length(repo_id)=32),
               common_dir BLOB NOT NULL, admin_id BLOB NOT NULL, branch_ref BLOB,
               path BLOB NOT NULL, owner BLOB NOT NULL,
               state TEXT NOT NULL CHECK(state IN ('verified','legacy','quarantined','split')),
               quarantine_reason TEXT,
               operation_revision INTEGER NOT NULL DEFAULT 0 CHECK(operation_revision >= 0),
               created_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        assert!(verify_v69_schema(&conn).is_err());
    }

    #[test]
    fn v69_verifier_rejects_nonunique_supporting_claim_index() {
        let conn = fresh_v69_connection();
        conn.execute_batch(
            "DROP INDEX uq_worktree_instances_verified_path;
             CREATE INDEX uq_worktree_instances_verified_path
               ON worktree_instances(path) WHERE state='verified';",
        )
        .unwrap();
        assert!(verify_v69_schema(&conn).is_err());
    }

    #[test]
    fn v69_verifier_rejects_wrong_partial_index_predicate() {
        let conn = fresh_v69_connection();
        conn.execute_batch(
            "DROP INDEX uq_worktree_instances_verified_path;
             CREATE UNIQUE INDEX uq_worktree_instances_verified_path
               ON worktree_instances(path) WHERE state='legacy';",
        )
        .unwrap();
        assert!(verify_v69_schema(&conn).is_err());
    }

    #[test]
    fn v69_verifier_rejects_check_text_hidden_in_a_comment() {
        let conn = fresh_v69_connection();
        conn.execute_batch(
            "DROP TABLE worktree_instances;
             CREATE TABLE worktree_instances (
               instance_id BLOB NOT NULL PRIMARY KEY /* CHECK(length(instance_id)=32) */,
               generation BLOB NOT NULL /* CHECK(length(generation)=16) */,
               repo_id BLOB NOT NULL /* CHECK(length(repo_id)=32) */,
               common_dir BLOB NOT NULL, admin_id BLOB NOT NULL, branch_ref BLOB,
               path BLOB NOT NULL, owner BLOB NOT NULL,
               state TEXT NOT NULL /* CHECK(state IN ('verified','legacy','quarantined','split')) */,
               quarantine_reason TEXT,
               operation_revision INTEGER NOT NULL DEFAULT 0 /* CHECK(operation_revision >= 0) */,
               created_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        assert!(verify_v69_schema(&conn).is_err());
    }

    #[test]
    fn v82_rekeys_bound_rows_holds_ambiguous_rows_once_and_verifies_index() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE pr_queue(key TEXT PRIMARY KEY,repo_root TEXT NOT NULL,number INTEGER NOT NULL,forge TEXT,status TEXT NOT NULL,blocker TEXT,detail TEXT,pr_url TEXT);
            INSERT INTO pr_queue VALUES('r#7','r',7,'github','watching',NULL,NULL,'https://github.com/Acme/Repo/pull/7');
            INSERT INTO pr_queue VALUES('r#8','r',8,'github','watching',NULL,NULL,NULL);
            INSERT INTO pr_queue VALUES('r#9','r',9,'github','merged',NULL,NULL,NULL);
            INSERT INTO pr_queue VALUES('r#10','r',10,'github','needs_human',NULL,'old v80 hint',NULL);
            INSERT INTO pr_queue VALUES('r#11','r',11,'github','watching',NULL,NULL,'https://github.com/acme/repo/pull/12');").unwrap();
        assert!(super::verify_v82_schema(&conn).is_err());
        super::migrate_v82(&conn).unwrap();
        super::migrate_v82(&conn).unwrap();
        super::verify_v82_schema(&conn).unwrap();
        let bound: (String, Option<String>, Option<String>, i64) = conn
            .query_row(
                "SELECT key,forge_host,project,checkout_gen FROM pr_queue WHERE number=7",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            bound,
            (
                "r#github:github.com/acme/repo#7".into(),
                Some("github.com".into()),
                Some("acme/repo".into()),
                0
            )
        );
        let held: (String, String) = conn
            .query_row(
                "SELECT status,detail FROM pr_queue WHERE number=8",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(held.0, "needs_human");
        assert!(held.1.contains("thegn pr queue rebind --pr 8"));
        let settled: String = conn
            .query_row("SELECT status FROM pr_queue WHERE number=9", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(settled, "merged");
        let held_detail: String = conn
            .query_row("SELECT detail FROM pr_queue WHERE number=10", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(held_detail.contains("thegn pr queue rebind --pr 10"));
        let mismatch: (String, String) = conn
            .query_row(
                "SELECT status,detail FROM pr_queue WHERE number=11",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(mismatch.0, "needs_human");
        assert!(mismatch.1.contains("thegn pr queue rebind --pr 11"));
    }

    #[test]
    fn v82_drops_legacy_row_that_collides_with_identity_key() {
        // THE-3457: an older build (allow-old-build override) wrote a legacy
        // "{root}#{n}" row for a PR that already has an identity-keyed row.
        // Re-keying it used to hit the PRIMARY KEY and fail every init.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE pr_queue(key TEXT PRIMARY KEY,repo_root TEXT NOT NULL,number INTEGER NOT NULL,forge TEXT,status TEXT NOT NULL,blocker TEXT,detail TEXT,pr_url TEXT);
            INSERT INTO pr_queue VALUES('r#github:github.com/acme/repo#7','r',7,'github','watching',NULL,'identity','https://github.com/acme/repo/pull/7');
            INSERT INTO pr_queue VALUES('r#7','r',7,'github','watching',NULL,'legacy','https://github.com/acme/repo/pull/7');").unwrap();
        super::migrate_v82(&conn).unwrap();
        super::migrate_v82(&conn).unwrap();
        super::verify_v82_schema(&conn).unwrap();
        let rows: Vec<(String, Option<String>)> = {
            let mut stmt = conn
                .prepare("SELECT key,detail FROM pr_queue WHERE number=7")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            rows,
            vec![(
                "r#github:github.com/acme/repo#7".to_string(),
                Some("identity".to_string())
            )]
        );
    }

    #[test]
    fn v83_adds_claim_columns_once_and_keeps_rows_unclaimed() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE merge_queue(worktree TEXT PRIMARY KEY,branch TEXT NOT NULL,target_branch TEXT NOT NULL,status TEXT NOT NULL,queued_at INTEGER NOT NULL,updated_at INTEGER NOT NULL,result_oid TEXT,conflict_paths TEXT,error_detail TEXT,location TEXT,agent_attempts INTEGER NOT NULL DEFAULT 0);
            INSERT INTO merge_queue(worktree,branch,target_branch,status,queued_at,updated_at) VALUES('/wt','feature','main','queued',1,1);").unwrap();
        assert!(super::verify_v83_schema(&conn).is_err());
        super::migrate_v83(&conn).unwrap();
        super::migrate_v83(&conn).unwrap();
        super::verify_v83_schema(&conn).unwrap();
        let claim: (Option<String>, i64, String) = conn.query_row(
            "SELECT claim_owner,claim_generation,claim_phase FROM merge_queue WHERE worktree='/wt'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(claim, (None, 0, "unclaimed".into()));
    }

    #[test]
    fn v126_creates_cloud_worker_tables_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v126(&conn).unwrap();
        super::migrate_v126(&conn).unwrap();
        super::verify_v126_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO cloud_workers (id, env, provider, state, created_ms, updated_ms)
             VALUES ('w1', 'build-host-1', 'fake-worker', 'queued', 1, 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO cloud_workers (id, env, provider, state, created_ms, updated_ms)
                 VALUES ('w2', 'e', 'p', 'bogus', 1, 1)",
                [],
            )
            .is_err(),
            "state is a closed set"
        );
    }

    #[test]
    fn v126_backfills_legacy_approval_events_with_and_without_a_summary_line() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v126(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO cloud_workers (id, env, provider, state, created_ms, updated_ms)
               VALUES ('w1', 'build-host-1', 'fake-worker', 'running', 1, 1);
             INSERT INTO cloud_worker_events (worker_id, provider_event_id, at_ms, kind, detail)
               VALUES ('w1', 'evt-1', 1, 'approval_requested', 'req-1'),
                      ('w1', 'evt-2', 2, 'approval_requested',
                       'req-2' || char(10) || 'run it'),
                      ('w1', 'evt-3', 3, 'approval_resolved', 'req-1');
             INSERT INTO cloud_worker_approvals (worker_id, request_id, summary, resolved)
               VALUES ('w1', '', 'req-1', 0),
                      ('w1', 'req-2', 'run it', 0),
                      ('w1', 'genuine', 'operator hold', 0);",
        )
        .unwrap();
        let ledger = |conn: &Connection| -> Vec<(String, String, i64)> {
            let mut stmt = conn
                .prepare(
                    "SELECT request_id, summary, resolved FROM cloud_worker_approvals
                     WHERE worker_id='w1' ORDER BY request_id",
                )
                .unwrap();
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let open = |conn: &Connection| -> Vec<String> {
            let mut stmt = conn
                .prepare(
                    "SELECT request_id FROM cloud_worker_approvals
                     WHERE worker_id='w1' AND resolved=0 ORDER BY request_id",
                )
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let expected = vec![
            ("genuine".to_string(), "operator hold".to_string(), 0),
            ("req-1".to_string(), String::new(), 1),
            ("req-2".to_string(), "run it".to_string(), 0),
        ];
        let expected_open = vec!["genuine".to_string(), "req-2".to_string()];
        for _ in 0..2 {
            super::migrate_v126(&conn).unwrap();
            assert_eq!(ledger(&conn), expected);
            assert_eq!(
                open(&conn),
                expected_open,
                "the old empty-ID projection must not remain outstanding"
            );
        }
    }

    #[test]
    fn v137_rebuild_keeps_worker_events_and_admits_paused_budget() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        super::migrate_v126(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO cloud_workers (id, env, provider, state, created_ms, updated_ms)
               VALUES ('live', 'build-host-1', 'fake-worker', 'running', 1, 1),
                      ('done', 'build-host-1', 'fake-worker', 'completed', 2, 2);
             INSERT INTO cloud_worker_events (worker_id, provider_event_id, at_ms, kind)
               VALUES ('live', 'e1', 1, 'output');
             INSERT INTO cloud_worker_event_ids (worker_id, provider_event_id) VALUES ('live', 'e1');
             INSERT INTO cloud_worker_approvals (worker_id, request_id) VALUES ('live', 'a1');",
        )
        .unwrap();
        assert!(super::verify_v137_schema(&conn).is_err());
        super::migrate_v137(&conn).unwrap();
        super::migrate_v137(&conn).unwrap();
        super::verify_v137_schema(&conn).unwrap();
        super::verify_v126_schema(&conn).unwrap();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert_eq!(
            count("cloud_worker_events"),
            1,
            "the rebuild must not cascade"
        );
        assert_eq!(count("cloud_worker_event_ids"), 1);
        assert_eq!(count("cloud_worker_approvals"), 1);
        let enforced: bool = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert!(enforced, "foreign keys are restored after the rebuild");
        let slots: Vec<String> = conn
            .prepare("SELECT worker_id FROM cloud_worker_slots")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(slots, ["live"], "live workers keep a slot lease");
        conn.execute(
            "UPDATE cloud_workers SET state='paused_budget' WHERE id='live'",
            [],
        )
        .unwrap();
        let billing: String = conn
            .query_row(
                "SELECT billing FROM cloud_workers WHERE id='done'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(billing, "included");
    }

    #[test]
    fn v124_creates_durable_lane_queue_and_event_tables_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v124(&conn).unwrap();
        super::migrate_v124(&conn).unwrap();
        super::verify_v124_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
             VALUES ('default', 'THE-2963', 'queued', 0, 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
                 VALUES ('default', 'THE-2963', 'queued', 0, 2)",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
                 VALUES ('default', 'THE-2964', 'unknown', 0, 2)",
                [],
            )
            .is_err()
        );
        conn.execute(
            "INSERT INTO lane_events (lane_id, at_ms, kind) VALUES (1, 1, 'queued')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn v129_creates_exact_head_lane_verification_state_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v124(&conn).unwrap();
        super::migrate_v129(&conn).unwrap();
        super::migrate_v129(&conn).unwrap();
        super::verify_v129_schema(&conn).unwrap();
        let columns = {
            let mut statement = conn
                .prepare("SELECT name FROM pragma_table_info('lane_verifications') ORDER BY cid")
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert!(columns.contains(&"claim_generation".to_owned()));
        assert!(columns.contains(&"claimed_head_sha".to_owned()));
        assert!(columns.contains(&"diagnostic".to_owned()));
    }

    #[test]
    fn v130_preserves_legacy_spares_without_generation_authority() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE pool_spares (
               sandbox_name TEXT PRIMARY KEY, repo_path TEXT NOT NULL,
               env_name TEXT NOT NULL, state TEXT NOT NULL, checkpoint_id TEXT,
               lock_hash TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
             );
             INSERT INTO pool_spares
               VALUES ('legacy-spare', '/repo', 'sprites', 'ready', 'cp-legacy',
                       'lock-legacy', 10, 20);",
        )
        .unwrap();

        super::migrate_v130(&conn).unwrap();
        super::migrate_v130(&conn).unwrap();
        super::verify_v130_schema(&conn).unwrap();

        let legacy: (String, Option<String>, Option<String>, Option<i64>, i64) = conn
            .query_row(
                "SELECT state, provider_scope, attempt_id, resource_generation, row_version
                   FROM pool_spares WHERE sandbox_name='legacy-spare'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(legacy, ("ready".into(), None, None, None, 0));
        let checkpoint: Option<String> = conn
            .query_row(
                "SELECT checkpoint_id FROM pool_spares WHERE sandbox_name='legacy-spare'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(checkpoint.as_deref(), Some("cp-legacy"));

        conn.execute(
            "INSERT INTO pool_spares
               (sandbox_name,repo_path,env_name,state,created_at,updated_at,
                provider_scope,attempt_id,resource_generation,row_version)
             VALUES ('owned-spare','/repo','sprites','provisioning',30,30,
                     'sprites:account-fp:identity-template','attempt-125',9,0)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO pool_spares
               (sandbox_name,repo_path,env_name,state,created_at,updated_at,
                provider_scope,attempt_id,resource_generation,row_version)
             VALUES ('bad-scope','/repo','sprites','provisioning',30,30,'scope','attempt-bad',9,0)",
                [],
            )
            .is_err(),
            "the database rejects noncanonical scope labels"
        );
        assert!(
            conn.execute(
                "INSERT OR REPLACE INTO pool_spares
               (sandbox_name,repo_path,env_name,state,created_at,updated_at)
             VALUES ('owned-spare','/repo','sprites','ready',40,40)",
                [],
            )
            .is_err(),
            "the historical writer cannot replace an owned row"
        );
        let preserved: (String, Option<String>, Option<String>, Option<i64>, i64) = conn
            .query_row(
                "SELECT state,provider_scope,attempt_id,resource_generation,row_version
                   FROM pool_spares WHERE sandbox_name='owned-spare'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            preserved,
            (
                "provisioning".into(),
                Some("sprites:account-fp:identity-template".into()),
                Some("attempt-125".into()),
                Some(9),
                0,
            )
        );
        assert!(
            conn.execute(
                "DELETE FROM pool_spares WHERE sandbox_name='owned-spare'",
                [],
            )
            .is_err(),
            "name-only delete is refused for an owned row"
        );
        let after_legacy_delete: (Option<String>, Option<String>, Option<i64>, i64) = conn
            .query_row(
                "SELECT provider_scope,attempt_id,resource_generation,row_version
                   FROM pool_spares WHERE sandbox_name='owned-spare'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            after_legacy_delete,
            (
                Some("sprites:account-fp:identity-template".into()),
                Some("attempt-125".into()),
                Some(9),
                0,
            ),
            "a refused legacy delete preserves ownership identity"
        );
        assert!(
            conn.execute(
                "UPDATE pool_spares SET state='ready' WHERE sandbox_name='owned-spare'",
                [],
            )
            .is_err(),
            "a legacy name-only writer is fenced by the migrated schema"
        );
        assert_eq!(
            conn.execute(
                "UPDATE pool_spares SET state='ready',row_version=row_version+1
                   WHERE sandbox_name='owned-spare' AND attempt_id='attempt-125'
                     AND resource_generation=10 AND row_version=0 AND state='provisioning'",
                [],
            )
            .unwrap(),
            0,
            "wrong provider generation cannot transition the row"
        );
        assert_eq!(
            conn.execute(
                "UPDATE pool_spares SET state='ready',row_version=row_version+1
                   WHERE sandbox_name='owned-spare' AND attempt_id='attempt-125'
                     AND resource_generation=9 AND row_version=1 AND state='provisioning'",
                [],
            )
            .unwrap(),
            0,
            "stale row version cannot transition the row"
        );
        assert_eq!(
            conn.execute(
                "UPDATE pool_spares SET state='ready',row_version=row_version+1
                   WHERE sandbox_name='owned-spare' AND attempt_id='attempt-125'
                     AND resource_generation=9 AND row_version=0 AND state='provisioning'",
                [],
            )
            .unwrap(),
            1,
            "the exact attempt, generation, state and version can transition"
        );
        conn.execute(
            "UPDATE pool_spares SET state='deleting',row_version=row_version+1
               WHERE sandbox_name='owned-spare' AND attempt_id='attempt-125'
                 AND resource_generation=9 AND row_version=1 AND state='ready'",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "DELETE FROM pool_spares WHERE sandbox_name='owned-spare'",
                [],
            )
            .is_err(),
            "name-only delete is refused even in deleting state"
        );
        let deleting_identity: (String, Option<String>, Option<i64>, i64) = conn
            .query_row(
                "SELECT state,attempt_id,resource_generation,row_version
                   FROM pool_spares WHERE sandbox_name='owned-spare'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            deleting_identity,
            ("deleting".into(), Some("attempt-125".into()), Some(9), 2)
        );
        conn.execute(
            "INSERT INTO pool_spare_delete_authorizations
               (sandbox_name,attempt_id,resource_generation,row_version)
             SELECT sandbox_name,attempt_id,resource_generation,row_version
               FROM pool_spares WHERE sandbox_name='owned-spare'
                 AND attempt_id='attempt-125' AND resource_generation=9 AND row_version=2",
            [],
        )
        .unwrap();
        assert_eq!(
            conn.execute(
                "DELETE FROM pool_spares WHERE sandbox_name='owned-spare'
                   AND attempt_id='attempt-125' AND resource_generation=9 AND row_version=2",
                [],
            )
            .unwrap(),
            1,
            "the exact-match delete authorization removes the owned row"
        );
    }

    #[test]
    fn v50_failed_attention_acks_rebuild_leaves_no_open_transaction() {
        // A legacy attention_acks the rebuild's copy cannot read (no
        // `acked_at`): the copy fails part-way. It must report the migration
        // failure and roll back rather than leave the connection in a transaction.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE merge_queue (worktree TEXT PRIMARY KEY);
             CREATE TABLE notifications (kind TEXT, issue_id TEXT);
             CREATE TABLE attention_acks (
                 worktree_path TEXT PRIMARY KEY, reason TEXT NOT NULL, since INTEGER);
             INSERT INTO attention_acks VALUES ('/wt/a', 'ci', NULL);",
        )
        .unwrap();
        let error = super::additive_schema(&conn).unwrap_err();
        assert!(error.to_string().contains("schema v50"));
        assert!(
            conn.is_autocommit(),
            "a failed v50 rebuild must not leave a transaction open"
        );
        assert!(!has_column(&conn, "attention_acks", "episode"));
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM attention_acks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            kept, 1,
            "the legacy table and its rows survive the rollback"
        );
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='attention_acks_v50'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0, "no half-built rebuild table survives");
        // Later ladder steps can still open their own transactions.
        conn.unchecked_transaction().unwrap().commit().unwrap();
    }

    #[test]
    fn v50_failed_attention_acks_rebuild_does_not_advance_file_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE attention_acks (
                 worktree_path TEXT PRIMARY KEY, reason TEXT NOT NULL, since INTEGER);
             INSERT INTO attention_acks VALUES ('/wt/a', 'ci', 42);
             PRAGMA user_version = 123;",
        )
        .unwrap();
        drop(conn);

        let error = Db::open_at(&path)
            .err()
            .expect("a failed v50 migration must fail database open");
        assert!(error.to_string().contains("schema v50"));

        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 123, "failed migrations must remain retryable");
        let row: (String, String, Option<i64>) = conn
            .query_row(
                "SELECT worktree_path, reason, since FROM attention_acks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("/wt/a".into(), "ci".into(), Some(42)));
    }

    #[test]
    fn v75_rerun_keeps_caldav_cursors_written_after_the_upgrade() {
        // Full init re-runs every migration on each schema bump. The v75
        // cursor reset belongs to the rows that predate `href`; a later
        // upgrade must not discard a cursor the sync wrote since then.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE calendar_events (
                 account TEXT NOT NULL, uid TEXT NOT NULL, calendar TEXT NOT NULL,
                 start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
                 recurring INTEGER NOT NULL, json TEXT NOT NULL, fetched_at INTEGER NOT NULL,
                 PRIMARY KEY(account, uid));
             CREATE TABLE calendar_sync (
                 account TEXT PRIMARY KEY, provider TEXT NOT NULL,
                 sync_token TEXT NOT NULL DEFAULT '');
             INSERT INTO calendar_sync VALUES ('caldav-account','caldav','token-1');",
        )
        .unwrap();
        super::migrate_v75(&conn).unwrap();
        let token = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT sync_token FROM calendar_sync WHERE account='caldav-account'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(token(&conn), "", "the first v75 pass forces a snapshot");
        conn.execute(
            "UPDATE calendar_sync SET sync_token='token-2' WHERE account='caldav-account'",
            [],
        )
        .unwrap();
        super::migrate_v75(&conn).unwrap();
        super::verify_v75_schema(&conn).unwrap();
        assert_eq!(
            token(&conn),
            "token-2",
            "a re-run on a later upgrade keeps the post-v75 cursor"
        );
    }

    #[test]
    fn v6_active_tab_remap_reads_the_original_tab_name_once() {
        // Legacy tab names can themselves carry a " ·N" suffix: tab "a ·2 ·3"
        // belongs to group "a ·2", while tab "a ·2" belongs to group "a".
        // With "a ·2 ·3" active, group "a ·2" is the active group. The remap
        // must not re-read session_state after rewriting it to "a ·2" and then
        // match that group name against group "a"'s tab "a ·2".
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE tab_layout (
                 session_name TEXT, tab_name TEXT, kind TEXT, worktree TEXT,
                 pane_tree TEXT, ordinal INTEGER, focused_pane INTEGER);
               CREATE TABLE session_state (
                 session_name TEXT PRIMARY KEY, active_tab TEXT, updated_at INTEGER);
               CREATE TABLE tab_groups (
                 session_name TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
                 worktree TEXT NOT NULL, ordinal INTEGER NOT NULL,
                 active_tab INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (session_name, name));
               CREATE TABLE group_tabs (
                 session_name TEXT NOT NULL, group_name TEXT NOT NULL,
                 ordinal INTEGER NOT NULL, title TEXT NOT NULL, pane_tree TEXT NOT NULL,
                 focused_pane INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (session_name, group_name, ordinal));
               INSERT INTO tab_layout VALUES
                 ('/r', 'a ·2 ·3', 'branch', '/r/a2', '{"leaf":0}', 0, 0),
                 ('/r', 'a',       'branch', '/r/a',  '{"leaf":1}', 1, 0),
                 ('/r', 'a ·2',    'branch', '/r/a',  '{"leaf":2}', 2, 0);
               INSERT INTO session_state VALUES ('/r', 'a ·2 ·3', 0);"#,
        )
        .unwrap();
        super::migrate_tab_layout_v6(&conn);
        let active: String = conn
            .query_row(
                "SELECT active_tab FROM session_state WHERE session_name='/r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            active, "a ·2",
            "the active marker names the active tab's group"
        );
        let group_a_active: i64 = conn
            .query_row(
                "SELECT active_tab FROM tab_groups WHERE session_name='/r' AND name='a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(group_a_active, 0, "group a's active tab is its first tab");
    }

    #[test]
    fn v132_adds_pool_quarantine_reason_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE pool_spares (sandbox_name TEXT PRIMARY KEY)",
            [],
        )
        .unwrap();

        assert!(super::verify_v132_schema(&conn).is_err());
        super::migrate_v132(&conn).unwrap();
        super::migrate_v132(&conn).unwrap();
        super::verify_v132_schema(&conn).unwrap();
    }

    #[test]
    fn v140_preserves_ci_log_attempt_and_rekeys_cache_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ci_log_cache (
               worktree TEXT NOT NULL, run_id TEXT NOT NULL, job_id TEXT NOT NULL,
               job_name TEXT NOT NULL, head_sha TEXT NOT NULL DEFAULT '', text TEXT NOT NULL,
               truncated INTEGER NOT NULL DEFAULT 0, redacted INTEGER NOT NULL DEFAULT 1,
               fetched_at INTEGER NOT NULL, context TEXT NOT NULL DEFAULT '', attempt INTEGER,
               redaction_changed INTEGER, PRIMARY KEY (worktree, run_id, job_id)
             );
             CREATE INDEX idx_ci_log_cache_worktree ON ci_log_cache(worktree, fetched_at);
             INSERT INTO ci_log_cache
               (worktree, run_id, job_id, job_name, text, fetched_at, attempt)
             VALUES ('/wt/ci', 'run', 'job', 'tests', 'attempt three', 1, 3);",
        )
        .unwrap();

        super::migrate_v140(&conn).unwrap();
        super::migrate_v140(&conn).unwrap();
        super::verify_v140_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO ci_log_cache
             (worktree, run_id, job_id, job_name, text, fetched_at, attempt, attempt_key)
             VALUES ('/wt/ci', 'run', 'job', 'tests', 'attempt four', 2, 4, 4)",
            [],
        )
        .unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ci_log_cache WHERE worktree='/wt/ci' AND run_id='run' AND job_id='job'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        let legacy_attempt_key: i64 = conn
            .query_row(
                "SELECT attempt_key FROM ci_log_cache WHERE attempt=3",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_attempt_key, 3);
    }

    #[test]
    fn v141_adds_immutable_stage_launch_identity_columns_and_unique_id() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE agent_dispatches (id INTEGER PRIMARY KEY);")
            .unwrap();
        assert!(super::verify_v141_schema(&conn).is_err());
        super::migrate_v141(&conn).unwrap();
        super::migrate_v141(&conn).unwrap();
        super::verify_v141_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO agent_dispatches (id, stage_launch_id) VALUES (1, 'launch-1')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO agent_dispatches (id, stage_launch_id) VALUES (2, 'launch-1')",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn v147_adds_the_remote_event_age_index_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE remote_events (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               sandbox_key TEXT NOT NULL,
               at_ms INTEGER NOT NULL,
               kind TEXT NOT NULL,
               detail TEXT NOT NULL DEFAULT '{}'
             );
             CREATE INDEX idx_remote_events_key ON remote_events(sandbox_key, id);",
        )
        .unwrap();
        assert!(super::verify_v147_schema(&conn).is_err());
        super::migrate_v147(&conn).unwrap();
        super::migrate_v147(&conn).unwrap();
        super::verify_v147_schema(&conn).unwrap();
    }

    #[test]
    fn open_at_upgrades_a_v149_roster_without_launch_facts() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        let row_id = {
            let db = Db::open_at(&path).unwrap();
            let row_id = db
                .put_agent_dispatch(crate::issue::NewDispatch::new(
                    "linear:THE-4640",
                    "/wt/legacy",
                    "claude",
                ))
                .unwrap();
            assert!(db.bind_dispatch_session(row_id, "s-legacy").unwrap());
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN launch_backend;
                     ALTER TABLE agent_dispatches DROP COLUMN launch_env;
                     PRAGMA user_version=149;",
                )
                .unwrap();
            assert!(super::verify_v151_schema(db.conn()).is_err());
            row_id
        };

        let upgraded = Db::open_at(&path).unwrap();
        super::verify_v151_schema(upgraded.conn()).unwrap();
        super::migrate_v151(upgraded.conn()).unwrap();
        let run = upgraded.dispatch_run_ref(row_id).unwrap().unwrap();
        assert_eq!(upgraded.dispatch_resume_command(&run).unwrap(), None);
    }

    #[test]
    fn open_at_upgrades_a_v147_roster_with_an_unknown_daemon_epoch() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        let row_id = {
            let db = Db::open_at(&path).unwrap();
            let row_id = db
                .put_agent_dispatch(crate::issue::NewDispatch::new(
                    "linear:THE-4042",
                    "/wt/legacy",
                    "claude",
                ))
                .unwrap();
            assert!(db.bind_dispatch_session(row_id, "s-legacy").unwrap());
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN daemon_epoch;
                     PRAGMA user_version=147;",
                )
                .unwrap();
            assert!(super::verify_v148_schema(db.conn()).is_err());
            row_id
        };

        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::verify_v148_schema(upgraded.conn()).unwrap();
        super::migrate_v148(upgraded.conn()).unwrap();
        assert_eq!(upgraded.dispatch_daemon_epoch(row_id).unwrap(), None);
        // No recorded host is not evidence that the worker is gone.
        let none = std::collections::HashSet::new();
        assert_eq!(
            upgraded
                .reconcile_dispatch_epochs("new", &none, &none)
                .unwrap(),
            Default::default()
        );
        let row = upgraded.get_dispatch(row_id).unwrap().unwrap();
        assert_eq!(row.session_id.as_deref(), Some("s-legacy"));
        assert_eq!(row.exited_at_ms, None);
    }

    #[test]
    fn open_at_upgrades_a_v148_worker_ledger_with_an_unknown_branch() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO cloud_workers (id, env, provider, state, created_ms, updated_ms)
                       VALUES ('legacy', 'cloud', 'fake-worker', 'running', 1, 1);
                     ALTER TABLE cloud_workers DROP COLUMN branch;
                     PRAGMA user_version=148;",
                )
                .unwrap();
            assert!(super::verify_v149_schema(db.conn()).is_err());
        }

        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        super::migrate_v149(upgraded.conn()).unwrap();
        super::verify_v149_schema(upgraded.conn()).unwrap();
        let row = upgraded.cloud_worker("legacy").unwrap().unwrap();
        assert_eq!(row.branch, None);
        assert_eq!(row.state, crate::worker::WorkerState::Running);
    }

    #[test]
    fn open_at_upgrades_populated_v124_database_and_enforces_unique_launch_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        let db = Db::open_at(&path).unwrap();
        let row_id = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:THE-272",
                "/wt/legacy",
                "claude",
            ))
            .unwrap();
        db.conn()
            .execute_batch(
                "DROP INDEX idx_agent_dispatch_stage_launch_id;
                 ALTER TABLE agent_dispatches DROP COLUMN stage_launch_issuer;
                 ALTER TABLE agent_dispatches DROP COLUMN stage_launch_config_digest;
                 ALTER TABLE agent_dispatches DROP COLUMN stage_launch_run_gen;
                 ALTER TABLE agent_dispatches DROP COLUMN stage_launch_id;
                 PRAGMA user_version=124;",
            )
            .unwrap();
        drop(db);

        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let legacy: (String, String, String) = upgraded
            .conn()
            .query_row(
                "SELECT issue_id, worktree_path, agent_name FROM agent_dispatches WHERE id=?1",
                [row_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            legacy,
            (
                "linear:THE-272".into(),
                "/wt/legacy".into(),
                "claude".into()
            )
        );
        upgraded
            .conn()
            .execute(
                "UPDATE agent_dispatches SET stage_launch_id='launch-1' WHERE id=?1",
                [row_id],
            )
            .unwrap();
        assert!(
            upgraded
                .conn()
                .execute(
                    "INSERT INTO agent_dispatches (issue_id, worktree_path, agent_name, \
                 dispatched_at_ms, status, stage_launch_id) \
                 VALUES ('linear:THE-273', '/wt/other', 'codex', 1, 'queued', 'launch-1')",
                    [],
                )
                .is_err()
        );
    }
}
