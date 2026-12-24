# Home-manager module for thegn.
#
# `self` is the flake, so the default package resolves without an overlay.
# Imported as:  imports = [ inputs.thegn.homeManagerModules.default ];
self: {
  config,
  pkgs,
  lib,
  ...
}: let
  cfg = config.programs.thegn;

  # Keep the newly exposed notification containers within config_budget.rs.
  # The Rust scanner permits 16,384 members per array and 4,096 tables and
  # decoded strings up to 64 KiB. Notification rules and modes each add tables
  # beneath the notifications table, so leave room for their parent tables.
  configBudget = {
    maxMembers = 16384;
    maxTables = 4096;
    maxStringBytes = 65536;
    maxNotificationTables = 4094;
  };
  boundedString = lib.types.addCheck lib.types.str (value: builtins.stringLength value <= configBudget.maxStringBytes);
  boundedList = max: itemType:
    lib.types.addCheck (lib.types.listOf itemType) (values: builtins.length values <= max);
  boundedAttrsOf = max: itemType:
    lib.types.addCheck (lib.types.attrsOf itemType) (values: let
      names = builtins.attrNames values;
    in
      builtins.length names <= max && builtins.all (name: builtins.stringLength name <= configBudget.maxStringBytes) names);

  agentSubmodule = lib.types.submodule {
    options = {
      name = lib.mkOption {
        type = lib.types.str;
        description = "Display name shown in the picker.";
      };
      command = lib.mkOption {
        type = lib.types.str;
        description = "Command to run in the worktree (e.g. \"claude\" or \"aider --model sonnet\"). Use \"__shell__\" for a plain login shell.";
      };
    };
  };

  remoteSubmodule = lib.types.submodule {
    options = {
      host = lib.mkOption {
        type = lib.types.nullOr (lib.types.str);
        default = null;
        example = "user@devbox";
        description = "Remote ssh target to run worktrees on. Empty = local. Unset (null) = the binary's default.";
      };
      port = lib.mkOption {
        type = lib.types.nullOr (lib.types.port);
        default = null;
        description = "ssh port for the remote. Unset (null) = the binary's default.";
      };
      transport = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["mosh" "ssh"]);
        default = null;
        description = "Interactive pane transport (control plane always uses ssh). Unset (null) = the binary's default.";
      };
      mode = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["remote" "local_exec" "sshfs"]);
        default = null;
        description = "Where the remote worktree lives. Unset (null) = the binary's default.";
      };
      remoteDir = lib.mkOption {
        type = lib.types.nullOr (lib.types.str);
        default = null;
        description = "Where remote worktrees live (mode = remote). Unset (null) = the binary's default.";
      };
      forwardAgent = lib.mkOption {
        type = lib.types.nullOr (lib.types.bool);
        default = null;
        description = "ssh -A so remote git push reuses the host ssh-agent. Unset (null) = the binary's default.";
      };
    };
  };

  sandboxSubmodule = lib.types.submodule {
    options = {
      enabled = lib.mkOption {
        type = lib.types.nullOr (lib.types.bool);
        default = null;
        description = "Run each worktree's interactive process in a container/sandbox. Unset (null) = the binary's default.";
      };
      backend = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["auto" "podman" "docker" "bwrap" "systemd" "apple" "none"]);
        default = null;
        description = "Sandbox backend; \"auto\" walks backendChain. Unset (null) = the binary's default.";
      };
      backendChain = lib.mkOption {
        type = lib.types.nullOr (lib.types.listOf lib.types.str);
        # "apple" is macOS's `container` CLI and is probed only on macOS; the
        # win/linux-native entries are likewise inert off their own OS.
        default = null;
        description = "Auto-detection order; add \"host\" only together with [sandbox] isolation_floor = \"off\" in config.toml. Unset (null) = the binary's default.";
      };
      image = lib.mkOption {
        type = lib.types.nullOr (lib.types.str);
        default = null;
        example = "ghcr.io/you/devbox:latest";
        description = "OCI image. Empty = host-toolchain mode (bwrap/systemd). Unset (null) = the binary's default.";
      };
      network = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["nat" "host" "none" "allowlist"]);
        default = null;
        description = "Sandbox network mode (agents need egress). Unset (null) = the binary's default.";
      };
      envPassthrough = lib.mkOption {
        type = lib.types.nullOr (lib.types.listOf lib.types.str);
        default = null;
        description = "Host env vars forwarded into the sandbox. Unset (null) = the binary's default.";
      };
      mounts = lib.mkOption {
        type = lib.types.nullOr (lib.types.listOf lib.types.str);
        default = null;
        description = "Extra bind mounts (\"host\", \"host:ro|rw|cache\", \"host:dest\", \"host:dest:ro|rw|cache\"). Unset (null) = the binary's default.";
      };
      initScript = lib.mkOption {
        type = lib.types.nullOr (lib.types.str);
        default = null;
        description = "Shell run inside the sandbox before the agent/shell. Unset (null) = the binary's default.";
      };
      devenv = lib.mkOption {
        type = lib.types.nullOr (lib.types.bool);
        default = null;
        description = "Wrap the inner command in `devenv shell --`. Unset (null) = the binary's default.";
      };
      nixDaemon = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Host Nix daemon access for local panes. Unset (null) = the binary's local NixOS default; false opts out, true explicitly enables.";
      };
      onMissing = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["warn" "prompt" "fail"]);
        default = null;
        description = "What to do when no backend is available. Unset (null) = the binary's default.";
      };
      remote = lib.mkOption {
        type = remoteSubmodule;
        default = {};
        description = "Run worktrees on a remote machine over mosh/ssh.";
      };
    };
  };

  logSubmodule = lib.types.submodule {
    options = {
      level = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["error" "warn" "info" "debug" "trace"]);
        default = null;
        description = "Default log verbosity (THEGN_LOG can refine per-module). Unset (null) = the binary's default.";
      };
      file = lib.mkOption {
        type = lib.types.nullOr (lib.types.bool);
        default = null;
        description = "Mirror diagnostics to a rotating log file under `dir`. Unset (null) = the binary's default.";
      };
      dir = lib.mkOption {
        type = lib.types.nullOr (lib.types.str);
        default = null;
        description = "Log directory (empty = $XDG_STATE_HOME/thegn/logs). Unset (null) = the binary's default.";
      };
      rotationSizeMb = lib.mkOption {
        type = lib.types.nullOr (lib.types.ints.unsigned);
        default = null;
        description = "Rotate the active log once it exceeds this many MiB. Unset (null) = the binary's default.";
      };
      maxFiles = lib.mkOption {
        type = lib.types.nullOr (lib.types.ints.unsigned);
        default = null;
        description = "How many rotated log files to keep. Unset (null) = the binary's default.";
      };
      stderrCapMb = lib.mkOption {
        type = lib.types.nullOr (lib.types.ints.unsigned);
        default = null;
        description = "Cap captured stderr retention across restarts, in MiB. Unset (null) = the binary's default.";
      };
      format = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["text" "json"]);
        default = null;
        description = "Log file encoding. Unset (null) = the binary's default.";
      };
    };
  };

  actionSubmodule = lib.types.submodule {
    options = {
      name = lib.mkOption {
        type = lib.types.str;
        description = "Stable id + default menu/hint label.";
      };
      key = lib.mkOption {
        type = lib.types.str;
        example = "Alt D";
        description = "Key chord (e.g. \"Alt D\").";
      };
      run = lib.mkOption {
        type = lib.types.str;
        description = "Shell command run via `sh -c`.";
      };
      menu = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Surface this action in the Cmd+K palette.";
      };
      hint = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Short statusbar hint (defaults to name).";
      };
    };
  };

  # Threshold pair shared by `stats.alerts.<metric>` and `usage.alerts.used`.
  # Option names are the TOML keys, so the rendered attrset maps 1:1.
  alertRuleSubmodule = lib.types.submodule {
    options = {
      warn = lib.mkOption {
        type = lib.types.nullOr lib.types.number;
        default = null;
        description = "Warn threshold. 0 disables this level. Unset (null) = the binary's default.";
      };
      critical = lib.mkOption {
        type = lib.types.nullOr lib.types.number;
        default = null;
        description = "Critical threshold. 0 disables this level. Unset (null) = the binary's default.";
      };
    };
  };

  # Whole-second counts inside the alert submodules (u32 in the Rust schema).
  alertSecs = lib.types.nullOr lib.types.ints.u32;

  statsAlertsSubmodule = lib.types.submodule {
    options = {
      enabled = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Master switch for these alerts. Unset (null) = the binary's default.";
      };
      toast = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Pop a transient in-app toast when an alert fires. Unset (null) = the binary's default.";
      };
      notify = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Also record alerts to the notification inbox. Unset (null) = the binary's default.";
      };
      sustain_secs = lib.mkOption {
        type = alertSecs;
        default = null;
        description = "Seconds past a threshold before an alert fires. Unset (null) = the binary's default.";
      };
      repeat_secs = lib.mkOption {
        type = alertSecs;
        default = null;
        description = "Minimum seconds between repeats of a standing alert. Unset (null) = the binary's default.";
      };
      clear_margin = lib.mkOption {
        type = lib.types.nullOr lib.types.number;
        default = null;
        description = "Fractional retreat past the threshold required before an alert clears. Unset (null) = the binary's default.";
      };
      notify_clear = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Emit an event when an alert clears. Unset (null) = the binary's default.";
      };
      cpu = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for cpu. Unset (null) = the binary's default.";
      };
      mem = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for mem. Unset (null) = the binary's default.";
      };
      swap = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for swap. Unset (null) = the binary's default.";
      };
      gpu = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for gpu. Unset (null) = the binary's default.";
      };
      temp = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for temp. Unset (null) = the binary's default.";
      };
      load = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for load. Unset (null) = the binary's default.";
      };
      disk_free = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for disk_free. Unset (null) = the binary's default.";
      };
      battery = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for battery. Unset (null) = the binary's default.";
      };
      reclaim = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for reclaim. Unset (null) = the binary's default.";
      };
      disk_eta = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for disk_eta. Unset (null) = the binary's default.";
      };
    };
  };

  usageAlertsSubmodule = lib.types.submodule {
    options = {
      enabled = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Master switch for these alerts. Unset (null) = the binary's default.";
      };
      notify = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Also record alerts to the notification inbox. Unset (null) = the binary's default.";
      };
      sustain_secs = lib.mkOption {
        type = alertSecs;
        default = null;
        description = "Seconds past a threshold before an alert fires. Unset (null) = the binary's default.";
      };
      repeat_secs = lib.mkOption {
        type = alertSecs;
        default = null;
        description = "Minimum seconds between repeats of a standing alert. Unset (null) = the binary's default.";
      };
      clear_margin = lib.mkOption {
        type = lib.types.nullOr lib.types.number;
        default = null;
        description = "Fractional retreat past the threshold required before an alert clears. Unset (null) = the binary's default.";
      };
      notify_clear = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Emit an event when an alert clears. Unset (null) = the binary's default.";
      };
      used = lib.mkOption {
        type = lib.types.nullOr alertRuleSubmodule;
        default = null;
        description = "Warn/critical thresholds for used. Unset (null) = the binary's default.";
      };
    };
  };

  # Rule sound overrides are omitted because legacy values can contain shell
  # commands that would be copied into the Nix store.
  notificationRuleSubmodule = lib.types.submodule {
    options = {
      name = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Optional rule label.";
      };
      kind = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Match one notification kind.";
      };
      kinds = lib.mkOption {
        type = lib.types.nullOr (boundedList configBudget.maxMembers boundedString);
        default = null;
        description = "Match any listed notification kind.";
      };
      worktree = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Match a glob over the worktree path.";
      };
      source = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Match a notification source prefix.";
      };
      message = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Match a regular expression against the notification message.";
      };
      min_priority = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["info" "notice" "alert"]);
        default = null;
        description = "Minimum notification priority for this rule.";
      };
      modes = lib.mkOption {
        type = lib.types.nullOr (boundedList configBudget.maxMembers boundedString);
        default = null;
        description = "Limit the rule to these named notification modes.";
      };
      profile = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Match a notification profile.";
      };
      set_priority = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["info" "notice" "alert"]);
        default = null;
        description = "Set the matching notification priority.";
      };
      route = lib.mkOption {
        type = lib.types.nullOr (boundedList configBudget.maxMembers (lib.types.enum ["inbox" "desktop" "toast" "sound"]));
        default = null;
        description = "Replace delivery channels with local channels. An empty list disables delivery.";
      };
      mute = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Suppress desktop, toast, push, and sound delivery for matching notifications.";
      };
      drop = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Drop matching notifications.";
      };
      stop = lib.mkOption {
        type = lib.types.nullOr lib.types.bool;
        default = null;
        description = "Stop evaluating later rules after this match.";
      };
    };
  };

  notificationModeSubmodule = lib.types.submodule {
    options = {
      label = lib.mkOption {
        type = lib.types.nullOr boundedString;
        default = null;
        description = "Display label for this user-named notification mode.";
      };
    };
  };

  tomlFormat = pkgs.formats.toml {};

  pruneNulls = lib.filterAttrsRecursive (_: v: v != null);
  pruneEmpty = let
    # A mode without a label is still defined by its name.
    modesPath = ["notifications" "modes"];
    prune = path: value:
      if builtins.isAttrs value && path != modesPath
      then
        lib.filterAttrs (name: v: v != {} || path ++ [name] == modesPath)
        (lib.mapAttrs (name: prune (path ++ [name])) value)
      else value;
  in
    prune [];

  # Rendered to ~/.config/thegn/config.toml; keys match the Rust serde struct.
  configFile = tomlFormat.generate "thegn-config.toml" (pruneEmpty (pruneNulls {
    worktrees_dir = cfg.worktreesDir;
    projects_dir =
      if cfg.projectsDir != null
      then cfg.projectsDir
      else cfg.workspacesDir;
    repo_roots = cfg.repoRoots;
    repo_scan_depth = cfg.repoScanDepth;
    base_branch = cfg.baseBranch;
    branch_prefix = cfg.branchPrefix;
    picker = cfg.picker;
    worktree_mode = cfg.worktreeMode;
    name_scheme = cfg.nameScheme;
    auto_remove_worktree = cfg.autoRemoveWorktree;
    confirm_delete = cfg.confirmDelete;
    agents =
      if cfg.agents == null
      then null
      else map (a: {inherit (a) name command;}) cfg.agents;
    tools =
      if cfg.tools == null
      then null
      else map (t: {inherit (t) name command;}) cfg.tools;
    keybinds = cfg.keybinds;
    actions =
      if cfg.actions == null
      then null
      else map (a: lib.filterAttrs (_: v: v != null) {inherit (a) name key run menu hint;}) cfg.actions;
    theme.accent = cfg.themeAccent;
    theme.preset = cfg.themePreset;
    theme.focus_border = cfg.themeFocusBorder;
    theme.pane_padding = cfg.themePanePadding;
    theme.undercurl = cfg.themeUndercurl;
    theme.color = cfg.themeColor;
    theme.glyphs = cfg.themeGlyphs;
    theme.agent_glyphs = cfg.themeAgentGlyphs;
    theme.mascot = cfg.themeMascot;
    theme.mascot_motion = cfg.themeMascotMotion;
    ui.confirm_delete_project = cfg.uiConfirmDeleteProject;
    ui.confirm_quit = cfg.uiConfirmQuit;
    ui.full_mode_chip = cfg.uiFullModeChip;
    ui.tab_title_from_terminal = cfg.uiTabTitleFromTerminal;
    ui.dismiss_overlay_on_click_outside = cfg.uiDismissOverlayOnClickOutside;
    ui.sidebar_freeze_sort = cfg.uiSidebarFreezeSort;
    ui.sidebar_nav_skips_collapsed = cfg.uiSidebarNavSkipsCollapsed;
    ui.sidebar_dividers = cfg.uiSidebarDividers;
    ui.fullscreen_keep_masthead = cfg.uiFullscreenKeepMasthead;
    ui.fullscreen_keep_statusbar = cfg.uiFullscreenKeepStatusbar;
    ui.sidebar_show_status_icon = cfg.uiSidebarShowStatusIcon;
    ui.sidebar_show_diff_stat = cfg.uiSidebarShowDiffStat;
    ui.sidebar_show_ahead_behind = cfg.uiSidebarShowAheadBehind;
    ui.sidebar_show_commits = cfg.uiSidebarShowCommits;
    ui.sidebar_show_behind_base = cfg.uiSidebarShowBehindBase;
    ui.sidebar_commit_badge = cfg.uiSidebarCommitBadge;
    ui.sidebar_behind_badge = cfg.uiSidebarBehindBadge;
    ui.sidebar_detail_fields = cfg.uiSidebarDetailFields;
    ui.sidebar_detail_when = cfg.uiSidebarDetailWhen;
    ui.sidebar_show_pr_chip = cfg.uiSidebarShowPrChip;
    ui.sidebar_show_jj = cfg.uiSidebarShowJj;
    ui.sidebar_show_submodules = cfg.uiSidebarShowSubmodules;
    ui.sidebar_detail_branch = cfg.uiSidebarDetailBranch;
    ui.sidebar_detail_branch_stat = cfg.uiSidebarDetailBranchStat;
    ui.sidebar_detail_pr = cfg.uiSidebarDetailPr;
    ui.sidebar_project_sort = cfg.uiSidebarProjectSort;
    ui.sidebar_terminals_section = cfg.uiSidebarTerminalsSection;
    ui.sidebar_focus_detail = cfg.uiSidebarFocusDetail;
    ui.language = cfg.uiLanguage;
    ui.sidebar_icon_ahead = cfg.uiSidebarIconAhead;
    ui.sidebar_icon_behind = cfg.uiSidebarIconBehind;
    ui.sidebar_icon_status = cfg.uiSidebarIconStatus;
    ui.sidebar_external_worktrees = cfg.uiSidebarExternalWorktrees;
    ui.sidebar_other_group_label = cfg.uiSidebarOtherGroupLabel;
    ui.sidebar_other_group_collapsed = cfg.uiSidebarOtherGroupCollapsed;
    ui.sidebar_group_row_limit = cfg.uiSidebarGroupRowLimit;
    ui.sidebar_group_row_limits = cfg.uiSidebarGroupRowLimits;
    ui.sidebar_batch_group_min = cfg.uiSidebarBatchGroupMin;
    ui.sidebar_finished_pipeline_days = cfg.uiSidebarFinishedPipelineDays;
    search.max_results = cfg.searchMaxResults;
    search.respect_gitignore = cfg.searchRespectGitignore;
    search.include_hidden = cfg.searchIncludeHidden;
    search.structural = cfg.searchStructural;
    palette.content_max_results = cfg.paletteContentMaxResults;
    palette.file_max_results = cfg.paletteFileMaxResults;
    palette.symbol_max_results = cfg.paletteSymbolMaxResults;
    palette.content_search_hidden = cfg.paletteContentSearchHidden;
    palette.atuin_history = cfg.paletteAtuinHistory;
    session.scrollback_lines = cfg.sessionScrollbackLines;
    session.restore_grace_secs = cfg.sessionRestoreGraceSecs;
    session.focus_on_create = cfg.sessionFocusOnCreate;
    session.resident_pool_limit = cfg.sessionResidentPoolLimit;
    clipboard.image_paste = cfg.clipboardImagePaste;
    clipboard.copy_pane = cfg.clipboardCopyPane;
    clipboard.max_image_bytes = cfg.clipboardMaxImageBytes;
    clipboard.remote_dir = cfg.clipboardRemoteDir;
    clipboard.keep_hours = cfg.clipboardKeepHours;
    clipboard.persist_registers = cfg.clipboardPersistRegisters;
    clipboard.allow_pane_writes = cfg.clipboardAllowPaneWrites;
    clipboard.copy_on_select = cfg.clipboardCopyOnSelect;
    clipboard.word_separators = cfg.clipboardWordSeparators;
    loc.enabled = cfg.locEnabled;
    loc.scan_interval_secs = cfg.locScanIntervalSecs;
    loc.max_scan_per_round = cfg.locMaxScanPerRound;
    loc.watch_invalidate_secs = cfg.locWatchInvalidateSecs;
    replay.enabled = cfg.replayEnabled;
    replay.max_bytes_per_pane = cfg.replayMaxBytesPerPane;
    replay.max_duration_secs = cfg.replayMaxDurationSecs;
    replay.keyframe_interval_ms = cfg.replayKeyframeIntervalMs;
    replay.keyframe_interval_bytes = cfg.replayKeyframeIntervalBytes;
    replay.idle_threshold_ms = cfg.replayIdleThresholdMs;
    replay.persist = cfg.replayPersist;
    drawer.command = cfg.drawerCommand;
    drawer.config_home = cfg.drawerConfigHome;
    drawer.height = cfg.drawerHeight;
    drawer.width = cfg.drawerWidth;
    drawer.image_previews = cfg.drawerImagePreviews;
    drawer.git_status = cfg.drawerGitStatus;
    drawer.contain = cfg.drawerContain;
    drawer.memory_max = cfg.drawerMemoryMax;
    drawer.memory_swap_max = cfg.drawerMemorySwapMax;
    drawer.cpu_quota = cfg.drawerCpuQuota;
    drawer.pool_limit = cfg.drawerPoolLimit;
    drawer.prewarm = cfg.drawerPrewarm;
    strip.visible = cfg.stripVisible;
    git.backend = cfg.gitBackend;
    git.override_gpg = cfg.gitOverrideGpg;
    git.merge_guard = cfg.gitMergeGuard;
    git.auto_fetch = cfg.gitAutoFetch;
    git.auto_fetch_interval_secs = cfg.gitAutoFetchIntervalSecs;
    git.auto_fetch_min_interval_secs = cfg.gitAutoFetchMinIntervalSecs;
    git.auto_fetch_notify = cfg.gitAutoFetchNotify;
    git.structural_diff = cfg.gitStructuralDiff;
    git.auto_fetch_colocated = cfg.gitAutoFetchColocated;
    git.submodules = cfg.gitSubmodules;
    stats.refresh_secs = cfg.statsRefreshSecs;
    stats.refresh_rates = cfg.statsRefreshRates;
    stats.cpu_icon = cfg.statsCpuIcon;
    stats.mem_icon = cfg.statsMemIcon;
    stats.net_icon = cfg.statsNetIcon;
    stats.gpu_icon = cfg.statsGpuIcon;
    stats.temp_icon = cfg.statsTempIcon;
    stats.swap_icon = cfg.statsSwapIcon;
    stats.freq_icon = cfg.statsFreqIcon;
    stats.load_icon = cfg.statsLoadIcon;
    stats.uptime_icon = cfg.statsUptimeIcon;
    stats.battery_icon = cfg.statsBatteryIcon;
    stats.battery_charging_icon = cfg.statsBatteryChargingIcon;
    stats.battery_warn = cfg.statsBatteryWarn;
    stats.disk_icon = cfg.statsDiskIcon;
    stats.disk_free_warn = cfg.statsDiskFreeWarn;
    stats.disk_free_critical = cfg.statsDiskFreeCritical;
    stats.disk_path = cfg.statsDiskPath;
    stats.alerts = {
      enabled = cfg.statsAlerts.enabled or null;
      toast = cfg.statsAlerts.toast or null;
      notify = cfg.statsAlerts.notify or null;
      sustain_secs = cfg.statsAlerts.sustain_secs or null;
      repeat_secs = cfg.statsAlerts.repeat_secs or null;
      clear_margin = cfg.statsAlerts.clear_margin or null;
      notify_clear = cfg.statsAlerts.notify_clear or null;
      cpu = {
        warn = cfg.statsAlerts.cpu.warn or null;
        critical = cfg.statsAlerts.cpu.critical or null;
      };
      mem = {
        warn = cfg.statsAlerts.mem.warn or null;
        critical = cfg.statsAlerts.mem.critical or null;
      };
      swap = {
        warn = cfg.statsAlerts.swap.warn or null;
        critical = cfg.statsAlerts.swap.critical or null;
      };
      gpu = {
        warn = cfg.statsAlerts.gpu.warn or null;
        critical = cfg.statsAlerts.gpu.critical or null;
      };
      temp = {
        warn = cfg.statsAlerts.temp.warn or null;
        critical = cfg.statsAlerts.temp.critical or null;
      };
      load = {
        warn = cfg.statsAlerts.load.warn or null;
        critical = cfg.statsAlerts.load.critical or null;
      };
      disk_free = {
        warn = cfg.statsAlerts.disk_free.warn or null;
        critical = cfg.statsAlerts.disk_free.critical or null;
      };
      battery = {
        warn = cfg.statsAlerts.battery.warn or null;
        critical = cfg.statsAlerts.battery.critical or null;
      };
      reclaim = {
        warn = cfg.statsAlerts.reclaim.warn or null;
        critical = cfg.statsAlerts.reclaim.critical or null;
      };
      disk_eta = {
        warn = cfg.statsAlerts.disk_eta.warn or null;
        critical = cfg.statsAlerts.disk_eta.critical or null;
      };
    };
    notifications.desktop = cfg.notificationsDesktop;
    notifications.surface_self_log_errors = cfg.notificationsSurfaceSelfLogErrors;
    notifications.github_mentions = cfg.notificationsGithubMentions;
    notifications.agent_attention_inbox = cfg.notificationsAgentAttentionInbox;
    notifications.merge_queue_hold_desktop = cfg.notificationsMergeQueueHoldDesktop;
    notifications.dnd.enabled = cfg.notificationsDndEnabled;
    notifications.dnd.allow_priority = cfg.notificationsDndAllowPriority;
    notifications.dnd.windows = cfg.notificationsDndWindows;
    notifications.desktop_min_urgency = cfg.notificationsDesktopMinUrgency;
    notifications.process_exit = cfg.notificationsProcessExit;
    notifications.priority = cfg.notificationsPriority;
    notifications.rules =
      if cfg.notificationsRules == null
      then null
      else map (rule: lib.filterAttrs (_: value: value != null) rule) cfg.notificationsRules;
    notifications.modes = cfg.notificationsModes;
    notifications.active_mode = cfg.notificationsActiveMode;
    notifications.agent_error_signatures = cfg.notificationsAgentErrorSignatures;
    notifications.sound.mode = cfg.notificationsSoundMode;
    notifications.sound.always_kinds = cfg.notificationsSoundAlwaysKinds;
    notifications.sound.mute = cfg.notificationsSoundMute;
    notifications.sound.suppress_focused = cfg.notificationsSoundSuppressFocused;
    notifications.sound.volume = cfg.notificationsSoundVolume;
    notifications.sound.min_priority = cfg.notificationsSoundMinPriority;
    notifications.sound.per_kind = cfg.notificationsSoundPerKind;
    notifications.sound.pack = cfg.notificationsSoundPack;
    notifications.sound.chime_file = cfg.notificationsSoundChimeFile;
    activity.enabled = cfg.activityEnabled;
    activity.red_requires_agent = cfg.activityRedRequiresAgent;
    activity.agent_programs = cfg.activityAgentPrograms;
    activity.cpu_percent = cfg.activityCpuPercent;
    activity.runaway_core_fraction = cfg.activityRunawayCoreFraction;
    activity.runaway_secs = cfg.activityRunawaySecs;
    activity.quiet_grace_secs = cfg.activityQuietGraceSecs;
    activity.resume_grace_secs = cfg.activityResumeGraceSecs;
    activity.spawn_grace_secs = cfg.activitySpawnGraceSecs;
    activity.unsolicited_gap_secs = cfg.activityUnsolicitedGapSecs;
    activity.output_hint_ttl_secs = cfg.activityOutputHintTtlSecs;
    recording.dir = cfg.recordingDir;
    recording.max_bytes = cfg.recordingMaxBytes;
    media.enabled = cfg.mediaEnabled;
    media.backend = cfg.mediaBackend;
    media.default_action = cfg.mediaDefaultAction;
    media.show_art = cfg.mediaShowArt;
    media.overlay_on_badge_click = cfg.mediaOverlayOnBadgeClick;
    media.seek_step_secs = cfg.mediaSeekStepSecs;
    media.seek_step_video_secs = cfg.mediaSeekStepVideoSecs;
    media.poll_interval_secs = cfg.mediaPollIntervalSecs;
    media.players_priority = cfg.mediaPlayersPriority;
    media.volume_step = cfg.mediaVolumeStep;
    media.mpv.socket = cfg.mediaMpvSocket;
    media.mpd.socket = cfg.mediaMpdSocket;
    monitor = {
      system = cfg.monitorSystem;
      gpu = cfg.monitorGpu;
      proc_rows = cfg.monitorProcRows;
      processes = cfg.monitorProcesses;
      process_io = cfg.monitorProcessIo;
    };
    pr.ttl_secs = cfg.prTtlSecs;
    watch.pr_interval_secs = cfg.watchPrIntervalSecs;
    limits.test_cpu_quota = cfg.limitsTestCpuQuota;
    limits.test_mem_max = cfg.limitsTestMemMax;
    limits.test_max_parallel = cfg.limitsTestMaxParallel;
    limits.test_timeout_secs = cfg.limitsTestTimeoutSecs;
    limits.discover_timeout_secs = cfg.limitsDiscoverTimeoutSecs;
    limits.test_nice = cfg.limitsTestNice;
    limits.isolated_target_dir = cfg.limitsIsolatedTargetDir;
    weather.enabled = cfg.weatherEnabled;
    weather.provider = cfg.weatherProvider;
    weather.location = cfg.weatherLocation;
    weather.units = cfg.weatherUnits;
    weather.refresh_interval_secs = cfg.weatherRefreshIntervalSecs;
    weather.stale_after_secs = cfg.weatherStaleAfterSecs;
    weather.hard_expiry_secs = cfg.weatherHardExpirySecs;
    weather.show_forecast = cfg.weatherShowForecast;
    weather.forecast_days = cfg.weatherForecastDays;
    weather.timeout_secs = cfg.weatherTimeoutSecs;
    diagnostics.crash_reports = cfg.diagnosticsCrashReports;
    diagnostics.crash_retention = cfg.diagnosticsCrashRetention;
    diagnostics.ring_size = cfg.diagnosticsRingSize;
    disk.show_sizes = cfg.diskShowSizes;
    disk.warn_threshold_gb = cfg.diskWarnThresholdGb;
    disk.scan_interval_secs = cfg.diskScanIntervalSecs;
    disk.max_scan_per_round = cfg.diskMaxScanPerRound;
    disk.auto_clean_on_merge = cfg.diskAutoCleanOnMerge;
    disk.clean_on_pr_closed = cfg.diskCleanOnPrClosed;
    disk.idle_clean_days = cfg.diskIdleCleanDays;
    disk.generation_min_age_days = cfg.diskGenerationMinAgeDays;
    disk.reclaim_on_low_disk = cfg.diskReclaimOnLowDisk;
    disk.sccache = cfg.diskSccache;
    daemon.enabled = cfg.daemonEnabled;
    daemon.idle_exit_secs = cfg.daemonIdleExitSecs;
    daemon.lease_grace_secs = cfg.daemonLeaseGraceSecs;
    daemon.stream_gap_window_secs = cfg.daemonStreamGapWindowSecs;
    daemon.input_hold_quiet_secs = cfg.daemonInputHoldQuietSecs;
    daemon.input_hold_cap_secs = cfg.daemonInputHoldCapSecs;
    network.mode = cfg.networkMode;
    network.offline_after_failures = cfg.networkOfflineAfterFailures;
    network.recovery_probe_secs = cfg.networkRecoveryProbeSecs;
    preview.enabled = cfg.previewEnabled;
    preview.fetch_timeout_ms = cfg.previewFetchTimeoutMs;
    preview.max_body_bytes = cfg.previewMaxBodyBytes;
    usage.enabled = cfg.usageEnabled;
    usage.statusbar = cfg.usageStatusbar;
    usage.statusbar_window = cfg.usageStatusbarWindow;
    usage.statusbar_account = cfg.usageStatusbarAccount;
    usage.discover_profiles = cfg.usageDiscoverProfiles;
    usage.token_rollups = cfg.usageTokenRollups;
    usage.history_days = cfg.usageHistoryDays;
    usage.poll_interval_secs = cfg.usagePollIntervalSecs;
    usage.warn_percent = cfg.usageWarnPercent;
    usage.crit_percent = cfg.usageCritPercent;
    usage.providers = cfg.usageProviders;
    usage.profile_roots = cfg.usageProfileRoots;
    usage.alerts = {
      enabled = cfg.usageAlerts.enabled or null;
      notify = cfg.usageAlerts.notify or null;
      sustain_secs = cfg.usageAlerts.sustain_secs or null;
      repeat_secs = cfg.usageAlerts.repeat_secs or null;
      clear_margin = cfg.usageAlerts.clear_margin or null;
      notify_clear = cfg.usageAlerts.notify_clear or null;
      used = {
        warn = cfg.usageAlerts.used.warn or null;
        critical = cfg.usageAlerts.used.critical or null;
      };
    };
    lsp.enabled = cfg.lspEnabled;
    lsp.hover = cfg.lspHover;
    lsp.require_containment = cfg.lspRequireContainment;
    semantic.worktree_index = cfg.semanticWorktreeIndex;
    semantic.index_max_files = cfg.semanticIndexMaxFiles;
    semantic.map_budget_lines = cfg.semanticMapBudgetLines;
    host_discovery.tailnet.enabled = cfg.hostDiscoveryTailnetEnabled;
    host_discovery.tailnet.online_only = cfg.hostDiscoveryTailnetOnlineOnly;
    log = {
      inherit (cfg.log) level file dir format;
      rotation_size_mb = cfg.log.rotationSizeMb;
      max_files = cfg.log.maxFiles;
      stderr_cap_mb = cfg.log.stderrCapMb;
    };
    sandbox = {
      inherit (cfg.sandbox) enabled backend image network mounts devenv;
      backend_chain = cfg.sandbox.backendChain;
      env_passthrough = cfg.sandbox.envPassthrough;
      init_script = cfg.sandbox.initScript;
      nix_daemon = cfg.sandbox.nixDaemon;
      on_missing = cfg.sandbox.onMissing;
      limits = {
        heavy_slots = cfg.limitsHeavySlots;
        max_load = cfg.limitsMaxLoad;
      };
      remote = {
        inherit (cfg.sandbox.remote) host port transport mode;
        remote_dir = cfg.sandbox.remote.remoteDir;
        forward_agent = cfg.sandbox.remote.forwardAgent;
      };
    };
  }));
in {
  options.programs.thegn = {
    enable = lib.mkEnableOption "thegn terminal-native worktree IDE";

    package = lib.mkOption {
      type = lib.types.package;
      # `pkgs.system` is deprecated (renamed to stdenv.hostPlatform.system) and
      # warns on every evaluation. On darwin this resolves to the plain host
      # binary — the adjacent static-musl bridge is x86_64-linux-only.
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "thegn.packages.\${system}.default";
      description = "The thegn package to use.";
    };

    manageConfig = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Render ~/.config/thegn/config.toml from these options. Set false to keep a hand-written config (the package and desktop entry are still installed).";
    };

    worktreesDir = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Base directory for git worktrees (grouped per repo). Unset (null) = the binary's default.";
    };

    projectsDir = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description =
        "Where project repositories are cloned."
        + " Canonical replacement for workspacesDir. Unset (null) = the binary's default.";
    };

    workspacesDir = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Deprecated compatibility alias for projectsDir; removed after three stable releases. Unset (null) = the binary's default.";
    };

    repoRoots = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = lib.literalExpression ''[ "/home/you/code" "/home/you/src" ]'';
      description = "Directories scanned by the project repo picker. Unset (null) = the binary's default.";
    };

    repoScanDepth = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Max directory depth when scanning repoRoots for git repos. Unset (null) = the binary's default.";
    };

    baseBranch = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Base ref for new worktrees. \"auto\" = current branch, else the repo default. Unset (null) = the binary's default.";
    };

    branchPrefix = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Prefix for generated branch names. Unset (null) = the binary's default.";
    };

    picker = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "gum" "fzf" "select"]);
      default = null;
      description = "TUI used for the agent/tool picker. Unset (null) = the binary's default.";
    };

    worktreeMode = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["global" "in_repo"]);
      default = null;
      description = "Where worktrees live: a global dir, or <repo>/.worktrees. Unset (null) = the binary's default.";
    };

    nameScheme = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["words" "numbered"]);
      default = null;
      description = "Auto branch naming: readable words (tg/brisk-otter) or numbered (tg/pane-1). Unset (null) = the binary's default.";
    };

    autoRemoveWorktree = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Remove the worktree automatically when its pane is closed. Unset (null) = the binary's default.";
    };

    confirmDelete = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Ask before destructive worktree actions (deleting a worktree from disk via the sidebar). Unset (null) = the binary's default.";
    };

    themeAccent = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "#f083ba";
      description = "Focus accent color (#rrggbb) for every thegn surface. Unset (null) = the binary's default.";
    };

    themePreset = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "storm";
      description = "Built-in palette preset name (for example, prism, storm or nord) or a local theme name from $XDG_CONFIG_HOME/thegn/themes. Unset (null) = the binary's default.";
    };

    themeFocusBorder = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "#6ee7d8";
      description = "Frame color (#rrggbb) of the focused pane, tab and chrome edge. Unset (null) = the binary's default.";
    };

    themePanePadding = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u16);
      default = null;
      description = "Horizontal cells between a pane's frame and its content, each side. Unset (null) = the binary's default.";
    };

    themeUndercurl = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "on" "off"]);
      default = null;
      description = "Curly-underline support mode. Unset (null) = the binary's default.";
    };

    themeColor = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "truecolor" "256" "16" "none"]);
      default = null;
      description = "Color fidelity mode. Unset (null) = the binary's default.";
    };

    themeGlyphs = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "unicode" "ascii"]);
      default = null;
      description = "Glyph fidelity mode. Unset (null) = the binary's default.";
    };

    themeAgentGlyphs = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["letter" "symbol" "auto"]);
      default = null;
      description = "Sidebar agent marker style. Unset (null) = the binary's default.";
    };

    themeMascot = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["owl" "knight" "off"]);
      default = null;
      description = "Loading-splash mascot. Unset (null) = the binary's default.";
    };

    themeMascotMotion = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["blink" "still"]);
      default = null;
      description = "Splash-mascot motion. Unset (null) = the binary's default.";
    };

    uiConfirmDeleteProject = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Ask before destructive project worktree actions. Unset (null) = the binary's default.";
    };

    uiConfirmQuit = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Ask before Ctrl+Q / quit closes thegn (panes in the daemon keep running). Unset (null) = the binary's default (true).";
    };

    uiFullModeChip = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether to display the full word for the mode chip. Unset (null) = the binary's default.";
    };

    uiTabTitleFromTerminal = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Label tabs with the focused pane's terminal title instead of a number. Unset (null) = the binary's default (true).";
    };

    uiDismissOverlayOnClickOutside = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Dismiss a detail popup when the user left-clicks outside it, like Escape. Unset (null) = the binary's default.";
    };

    uiSidebarFreezeSort = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Hold the sidebar's worktree order steady while you are navigating it. Unset (null) = the binary's default.";
    };

    uiSidebarNavSkipsCollapsed = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Shift+Alt+↑/↓ steps past workspaces and terminal hosts you have collapsed. Unset (null) = the binary's default.";
    };

    uiSidebarDividers = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Separate one workspace's block from the next in the sidebar. Unset (null) = the binary's default.";
    };

    uiFullscreenKeepMasthead = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "In full-window pane fullscreen, keep the top masthead bar visible. Unset (null) = the binary's default.";
    };

    uiFullscreenKeepStatusbar = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "In full-window pane fullscreen, keep the bottom status bar visible. Unset (null) = the binary's default.";
    };

    uiSidebarShowStatusIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the dirty status icon in a worktree row's right cluster. Unset (null) = the binary's default.";
    };

    uiSidebarShowDiffStat = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the uncommitted working-tree line stat in a worktree row's right cluster. Unset (null) = the binary's default.";
    };

    uiSidebarShowAheadBehind = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the upstream ahead and behind counts in a worktree row. Unset (null) = the binary's default.";
    };

    uiSidebarShowPrChip = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the compact open-PR chip in a worktree row's right cluster. Unset (null) = the binary's default.";
    };

    uiSidebarShowJj = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the jujutsu-colocation marker when the repo has a .jj/ beside .git/. Unset (null) = the binary's default.";
    };

    uiSidebarShowSubmodules = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show a separate indicator when a submodule pointer or checkout is dirty. Unset (null) = the binary's default.";
    };

    uiSidebarShowCommits = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the commits-ahead badge on worktree rows. Unset (null) = the binary's default.";
    };

    uiSidebarShowBehindBase = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the commits-behind-default-branch badge on worktree rows. Unset (null) = the binary's default.";
    };

    uiSidebarCommitBadge = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Template for the commits-ahead badge; {n} is replaced by the count. Unset (null) = the binary's default.";
    };

    uiSidebarBehindBadge = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Template for the commits-behind badge; {n} is replaced by the count. Unset (null) = the binary's default.";
    };

    uiSidebarDetailFields = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = ["branch" "commits" "dirty" "branch_stat" "pr" "ci" "issue" "author" "stash" "subject" "age" "upstream" "env" "sandbox" "devcontainer" "hibernated" "mq" "unread" "disk"];
      description = "Ordered sidebar detail field names. The default matches the binary's default.";
    };

    uiSidebarDetailWhen = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["focused" "always"]);
      default = null;
      description = "Whether sidebar detail remains visible when unfocused. Unset (null) = the binary's default.";
    };

    uiSidebarDetailBranch = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Lead the focused detail line with the branch name. Unset (null) = the binary's default.";
    };

    uiSidebarDetailBranchStat = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the total branch-vs-default-branch line stat on the focused detail line. Unset (null) = the binary's default.";
    };

    uiSidebarDetailPr = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the open PR number on the focused detail line. Unset (null) = the binary's default.";
    };

    uiSidebarProjectSort = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["manual" "attention"]);
      default = null;
      description = "Sidebar project ordering: keep the manual order, or bubble the most-urgent project to the top. Unset (null) = the binary's default.";
    };

    uiSidebarTerminalsSection = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["always" "nonempty"]);
      default = null;
      description = "Sidebar TERMINALS section visibility. Unset (null) = the binary's default.";
    };

    uiSidebarFocusDetail = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["all" "cursor" "off"]);
      default = null;
      description = "Which rows expand to a detail line; the default is all rows. Unset (null) = the binary's default.";
    };

    uiLanguage = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "auto";
      description = "Language code, or auto to detect from system. Unset (null) = the binary's default.";
    };

    uiSidebarIconAhead = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Override glyph for the ahead marker; empty uses the built-in glyph. Unset (null) = the binary's default.";
    };

    uiSidebarIconBehind = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Override glyph for the behind marker; empty uses the built-in glyph. Unset (null) = the binary's default.";
    };

    uiSidebarIconStatus = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Override glyph for the dirty status marker; empty uses the built-in glyph. Unset (null) = the binary's default.";
    };

    uiSidebarExternalWorktrees = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["show" "group" "hide"]);
      default = null;
      description = "Where a project's external worktrees (git worktrees thegn did not create) go: group under one collapsible Other row, show inline, or hide. Unset (null) = the binary's default.";
    };

    uiSidebarOtherGroupLabel = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Label of the sidebar group row holding external worktrees. Unset (null) = the binary's default.";
    };

    uiSidebarOtherGroupCollapsed = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether the external-worktree group starts collapsed. Unset (null) = the binary's default.";
    };

    uiSidebarGroupRowLimit = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Rows a sidebar group shows before show-more; 0 means no limit. Unset (null) = the binary's default.";
    };

    uiSidebarGroupRowLimits = lib.mkOption {
      type = lib.types.nullOr (lib.types.attrsOf lib.types.ints.unsigned);
      default = null;
      example = lib.literalExpression "{ Other = 5; }";
      description = "Per-group overrides of the sidebar group row limit, keyed by the folder or group label; 0 means no limit. Unset (null) = the binary's default.";
    };

    uiSidebarBatchGroupMin = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Loose worktrees sharing a batch token fold into one sidebar row once this many share it; 0 = off. Unset (null) = the binary's default.";
    };

    uiSidebarFinishedPipelineDays = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Days a finished pipeline stays in the sidebar Pipelines section before it ages out; 0 = never. The worktree is never deleted. Unset (null) = the binary's default.";
    };

    searchMaxResults = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum results per search (pane-history list and workspace search stream). Unset (null) = the binary's default.";
    };

    searchRespectGitignore = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether the workspace search walker honors .gitignore. Unset (null) = the binary's default.";
    };

    searchIncludeHidden = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether the workspace search walker descends hidden files and directories. Unset (null) = the binary's default.";
    };

    searchStructural = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["ast-grep" "none"]);
      default = null;
      description = "Structural (AST) search tier: ast-grep, or none to disable it. Unset (null) = the binary's default.";
    };

    paletteContentMaxResults = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum content-search matches in the Search Everywhere palette. Unset (null) = the binary's default.";
    };

    paletteFileMaxResults = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum file-path results after fuzzy ranking. Unset (null) = the binary's default.";
    };

    paletteSymbolMaxResults = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum symbol matches returned. Unset (null) = the binary's default.";
    };

    paletteContentSearchHidden = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Include dotfiles in content search while honoring ignore rules. Unset (null) = the binary's default.";
    };

    paletteAtuinHistory = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable the local Atuin history source in Search Everywhere. Unset (null) = the binary's default.";
    };

    sessionScrollbackLines = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Maximum plain-text scrollback lines captured per pane on snapshot and repainted on restore; 0 disables capture. Unset (null) = the binary's default.";
    };

    sessionRestoreGraceSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Restore-time grace (seconds) after which a persisted active or running activity dot is downgraded to a settled state. Unset (null) = the binary's default.";
    };

    sessionFocusOnCreate = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether creating a worktree jumps to its new tab instead of opening it in the background. Unset (null) = the binary's default.";
    };

    sessionResidentPoolLimit = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum parked workspaces kept resident for instant switch-back; 0 reaps panes on every switch. Unset (null) = the binary's default.";
    };

    clipboardImagePaste = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Master switch for clipboard image paste; text paste is unaffected. Unset (null) = the binary's default.";
    };

    clipboardCopyPane = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum [ "screen" "scrollback" ]);
      default = null;
      description = "Copy visible screen or full retained scrollback history with copy-pane. Unset (null) = screen.";
    };

    clipboardMaxImageBytes = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Refuse a clipboard image larger than this many bytes (0 restores the default). Unset (null) = the binary's default.";
    };

    clipboardRemoteDir = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "~/.cache/thegn/paste";
      description = "Remote drop directory for pasted images (a leading ~ is expanded through the remote $HOME). Unset (null) = the binary's default.";
    };

    clipboardKeepHours = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Age in hours past which a pasted-image drop file is swept on the next paste. Unset (null) = the binary's default.";
    };

    clipboardPersistRegisters = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Keep yanked text in the state database across restarts (default off: registers stay in memory). Unset (null) = the binary's default.";
    };

    clipboardAllowPaneWrites = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Allow pane OSC 52 sets to write the outer terminal clipboard (default off; reads remain disabled). Unset (null) = the binary's default.";
    };

    clipboardCopyOnSelect = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Copy text as soon as a mouse selection ends; false only highlights it. Unset (null) = the binary's default.";
    };

    clipboardWordSeparators = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Characters that end a word when a double click selects one. Unset (null) = the binary's default.";
    };

    locEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Count lines of code at all; false hides the LOC chip, its detail table and the Files-footer count and runs no tokei walk. Unset (null) = the binary's default.";
    };

    locScanIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "Re-count TTL in seconds for the active worktree and the scan pump cadence; background worktrees are re-counted only when their git state moved. 0 counts every pump. Unset (null) = the binary's default.";
    };

    locMaxScanPerRound = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Worktrees walked (tokei) per background round, not rows examined; 0 = unlimited. Unset (null) = the binary's default.";
    };

    locWatchInvalidateSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Shortest gap in seconds between content-driven recounts of the active worktree; 0 disables them. Unset (null) = the binary's default.";
    };

    replayEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Master switch for the per-pane replay ring; off allocates no ring. Unset (null) = the binary's default.";
    };

    replayMaxBytesPerPane = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Per-pane byte budget for the replay ring; oldest events are evicted past it. Unset (null) = the binary's default.";
    };

    replayMaxDurationSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Per-pane duration budget in seconds; older events are evicted. Unset (null) = the binary's default.";
    };

    replayKeyframeIntervalMs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000000);
      default = null;
      description = "Capture a keyframe marker after this many milliseconds of activity. Unset (null) = the binary's default.";
    };

    replayKeyframeIntervalBytes = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Capture a keyframe marker after this many bytes, whichever comes first. Unset (null) = the binary's default.";
    };

    replayIdleThresholdMs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000000);
      default = null;
      description = "During playback a gap larger than this many milliseconds is collapsed to a short constant. Unset (null) = the binary's default.";
    };

    replayPersist = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Mirror each pane's replay ring to disk so scrubbing reaches into the previous run after a restart (the one replay feature with real disk cost). Unset (null) = the binary's default.";
    };

    drawerCommand = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "File manager to run; empty runs the bundled pinned yazi; a non-empty value with no explicit kind selects the custom provider. Unset (null) = the binary's default.";
    };

    drawerConfigHome = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "yazi config dir (YAZI_CONFIG_HOME); empty = private thegn config home, \"system\" = your own yazi config. Unset (null) = the binary's default.";
    };

    drawerHeight = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "35%";
      description = "Drawer height as a percentage or a row count. Unset (null) = the binary's default.";
    };

    drawerWidth = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "full";
      description = "Drawer width: full or center. Unset (null) = the binary's default.";
    };

    drawerImagePreviews = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether drawer image previews are enabled. Unset (null) = the binary's default.";
    };

    drawerGitStatus = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether the drawer shows git status. Unset (null) = the binary's default.";
    };

    drawerContain = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether drawer launches use a systemd scope. Unset (null) = the binary's default.";
    };

    drawerMemoryMax = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "MemoryMax for the drawer scope; empty omits the property. Unset (null) = the binary's default.";
    };

    drawerMemorySwapMax = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "MemorySwapMax for the drawer scope; empty omits the property. Unset (null) = the binary's default.";
    };

    drawerCpuQuota = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "CPUQuota for the drawer scope. Unset (null) = the binary's default.";
    };

    drawerPoolLimit = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum hidden drawers kept alive; 0 disables pooling. Unset (null) = the binary's default.";
    };

    drawerPrewarm = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether the active worktree's drawer is prewarmed. Unset (null) = the binary's default.";
    };

    stripVisible = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Whether the pinned-program strip is shown when it has at least one pin. Unset (null) = the binary's default.";
    };

    gitBackend = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "gix" "cli"]);
      default = null;
      description = "Git read engine: auto, gix, or cli. Unset (null) = the binary's default.";
    };

    gitOverrideGpg = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Pass `-c commit.gpgSign=false -c tag.gpgSign=false` to history-rewriting operations so a gpg prompt cannot hang a background op. Unset (null) = the binary's default.";
    };

    gitMergeGuard = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Offer the pre-merge-commit hook (installed only after a once-per-repo yes) that refuses a merge into the canonical checkout from inside a thegn sandbox. Unset (null) = the binary's default.";
    };

    gitAutoFetch = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Poll the remote in the background with `git fetch --prune` (never a merge). Unset (null) = the binary's default.";
    };

    gitAutoFetchIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "Background-fetch cadence in seconds; 0 disables the periodic poll. Unset (null) = the binary's default.";
    };

    gitAutoFetchMinIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "Floor between two background fetches of the same repo. Unset (null) = the binary's default.";
    };

    gitAutoFetchNotify = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Also raise an inbox notification when a background fetch finds new upstream commits. Unset (null) = the binary's default.";
    };

    gitStructuralDiff = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["off" "auto" "difft"]);
      default = null;
      description = "Read-only diff renderer: off, auto, or difft. Unset (null) = the binary's default.";
    };

    gitAutoFetchColocated = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Also run background auto-fetch in repos colocated with jujutsu. Unset (null) = the binary's default.";
    };

    gitSubmodules = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "off"]);
      default = null;
      description = "Submodule lifecycle mode: auto or off. Unset (null) = the binary's default.";
    };

    statsRefreshSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 2678400);
      default = null;
      description = "Masthead stats polling interval in seconds (fractions allowed). Unset (null) = the binary's default.";
    };

    statsRefreshRates = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf (lib.types.numbers.between 0.5 315360000));
      default = null;
      description = "Refresh rates in seconds (0.5 through 315360000) cycled by the stats refresh keybind; an empty list disables cycling. Unset (null) = the binary's default.";
    };

    statsCpuIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "CPU masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsMemIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Memory masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsNetIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Network masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsGpuIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "GPU masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsTempIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Temperature masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsSwapIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Swap masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsFreqIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Frequency masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsLoadIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Load masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsUptimeIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Uptime masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsBatteryIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Battery masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsBatteryChargingIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Battery-charging masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsBatteryWarn = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u8);
      default = null;
      description = "Battery percentage at/below which the widget turns red. Unset (null) = the binary's default.";
    };

    statsDiskIcon = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Disk masthead stats-widget icon; text or a symbol. Unset (null) = the binary's default.";
    };

    statsDiskFreeWarn = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u8);
      default = null;
      description = "Free-disk percentage at/below which the disk widget turns amber. Unset (null) = the binary's default.";
    };

    statsDiskFreeCritical = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u8);
      default = null;
      description = "Free-disk percentage at/below which the disk widget turns red. Unset (null) = the binary's default.";
    };

    statsDiskPath = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Filesystem the disk masthead widget measures; empty = the filesystem holding the worktrees directory. Unset (null) = the binary's default.";
    };

    notificationsDesktop = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable desktop notifications. Unset (null) = the binary's default.";
    };

    notificationsSurfaceSelfLogErrors = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Surface thegn's own log errors as notifications. Unset (null) = the binary's default.";
    };

    notificationsGithubMentions = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable notifications for GitHub mentions. Unset (null) = the binary's default.";
    };

    notificationsAgentAttentionInbox = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Route agent-attention events to the inbox. Unset (null) = the binary's default.";
    };

    notificationsMergeQueueHoldDesktop = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show merge-queue hold notifications on desktop sinks. Unset (null) = the binary's default.";
    };

    notificationsDndEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable do-not-disturb notification handling. Unset (null) = the binary's default.";
    };

    notificationsDndAllowPriority = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["info" "notice" "alert"]);
      default = null;
      description = "Lowest notification priority that still gets through do-not-disturb. Unset (null) = the binary's default.";
    };

    notificationsPriority = lib.mkOption {
      type = lib.types.nullOr (lib.types.attrsOf (lib.types.enum ["info" "notice" "alert"]));
      default = null;
      example = lib.literalExpression ''{ agent_done = "alert"; }'';
      description = "Per-kind attention priority overrides. Keys are notification kind names; unknown kinds are reported by `thegn config validate`. Unset (null) = the binary's default.";
    };

    notificationsRules = lib.mkOption {
      type = lib.types.nullOr (boundedList configBudget.maxNotificationTables notificationRuleSubmodule);
      default = null;
      description = "Ordered notification routing rules. Rule sound overrides are omitted because they may contain shell commands.";
    };

    notificationsModes = lib.mkOption {
      type = lib.types.nullOr (boundedAttrsOf configBudget.maxNotificationTables notificationModeSubmodule);
      default = null;
      description = "Named notification modes; each optional label is keyed by the mode name.";
    };

    notificationsActiveMode = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Name of the active notification mode. The modes themselves are defined in TOML (`notifications.modes`); a name with no matching mode is reported by `thegn config validate`. Unset (null) = the binary's default.";
    };

    notificationsAgentErrorSignatures = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = "Substrings that mark an agent log line as an error. Empty entries are reported by `thegn config validate`. Unset (null) = the binary's default.";
    };

    notificationsSoundMode = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["off" "chime" "bell" "command"]);
      default = null;
      description = "Notification sound mode. For shell commands, use a private config.toml with manageConfig disabled. Unset (null) = the binary's default.";
    };

    notificationsSoundAlwaysKinds = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = "Notification kinds that always sound. Each entry must be a valid notification kind name; invalid entries are refused at load. Unset (null) = the binary's default.";
    };

    notificationsSoundMute = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Mute notification sounds. Unset (null) = the binary's default.";
    };

    notificationsSoundSuppressFocused = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Suppress sounds for focused notifications. Unset (null) = the binary's default.";
    };

    notificationsSoundVolume = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 1);
      default = null;
      description = "Notification sound volume (0.0 through 1.0). Unset (null) = the binary's default.";
    };

    notificationsSoundMinPriority = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["info" "notice" "alert"]);
      default = null;
      description = "Lowest notification priority that plays a sound. Unset (null) = the binary's default.";
    };

    notificationsSoundPerKind = lib.mkOption {
      type = lib.types.nullOr (lib.types.attrsOf lib.types.str);
      default = null;
      example = lib.literalExpression ''{ agent_blocked = "bell"; }'';
      description = "Per-kind sound overrides. Keys are notification kind names, values are sound references; invalid entries are refused at load. Unset (null) = the binary's default.";
    };

    activityEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Track activity dots. Unset (null) = the binary's default.";
    };

    activityRedRequiresAgent = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Require a real agent before a worktree can show a needs-you dot. Unset (null) = the binary's default.";
    };

    activityAgentPrograms = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = "Additional agent CLI program names. Unset (null) = the binary's default.";
    };

    activityCpuPercent = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 100);
      default = null;
      description = "Worktree CPU share (0 through 100, percent of one core) that counts as working. Unset (null) = the binary's default.";
    };

    activityRunawayCoreFraction = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 1);
      default = null;
      description = "Fraction of one core (0.0 through 1.0) a single process must hold to be a runaway candidate; 0 disables the check. Unset (null) = the binary's default.";
    };

    activityRunawaySecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 315360000);
      default = null;
      description = "Seconds a process must hold the runaway core fraction continuously before it is reported; 0 disables the check. Unset (null) = the binary's default.";
    };

    activityQuietGraceSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 315360000);
      default = null;
      description = "Seconds a working worktree must stay quiet before its dot says needs you. Unset (null) = the binary's default.";
    };

    activityResumeGraceSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 315360000);
      default = null;
      description = "Seconds work must be continuous before a needs-you dot goes back to working. Unset (null) = the binary's default.";
    };

    activitySpawnGraceSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 315360000);
      default = null;
      description = "Ignore pane output younger than this many seconds (spawn banners, prompt paint, reattach replay). Unset (null) = the binary's default.";
    };

    activityUnsolicitedGapSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 315360000);
      default = null;
      description = "Output within this many seconds of a keystroke is echo, not agent work. Unset (null) = the binary's default.";
    };

    activityOutputHintTtlSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 315360000);
      default = null;
      description = "Floor (seconds) on the output-freshness window. Unset (null) = the binary's default.";
    };

    monitorSystem = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "htop";
      description = ''
        CPU/RAM resource monitor opened from the top-bar stats widget
        (highlight CPU or MEM with Super+Alt+Up, then Enter). Default is `btm`
        (ClementTsang/bottom); run in an embedded tiled pane. Unset (null) = the binary's default.
      '';
    };

    monitorGpu = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      example = "nvtop";
      description = ''
        GPU resource monitor opened from the top-bar stats widget (highlight
        GPU with Super+Alt+Up, then Enter). Run in an embedded tiled pane. Unset (null) = the binary's default.
      '';
    };

    recordingDir = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Directory for session recordings (empty = the per-profile default). Unset (null) = the binary's default.";
    };

    recordingMaxBytes = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Cap on a recording file in bytes (0 = no cap). Unset (null) = the binary's default.";
    };

    mediaEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable the media controls. Unset (null) = the binary's default.";
    };

    mediaBackend = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "none" "mpris" "mpv" "mpd" "smtc" "applescript"]);
      default = null;
      description = "Media backend (auto picks per OS). Unset (null) = the binary's default.";
    };

    mediaDefaultAction = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["play_pause" "next" "previous" "volume_up" "volume_down"]);
      default = null;
      description = "Action bound to a bare media key. Unset (null) = the binary's default.";
    };

    mediaShowArt = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show album art in the media overlay. Unset (null) = the binary's default.";
    };

    mediaOverlayOnBadgeClick = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Open the media overlay when the badge is clicked. Unset (null) = the binary's default.";
    };

    mediaSeekStepSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seek step in seconds for audio. Unset (null) = the binary's default.";
    };

    mediaSeekStepVideoSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seek step in seconds for video. Unset (null) = the binary's default.";
    };

    mediaPollIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "Media player poll interval in seconds. Unset (null) = the binary's default.";
    };

    mediaPlayersPriority = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = "Preferred media players, highest priority first. Unset (null) = the binary's default.";
    };

    mediaVolumeStep = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 1);
      default = null;
      description = "Volume step (0.0 through 1.0) applied by the media volume actions. Unset (null) = the binary's default.";
    };

    mediaMpvSocket = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "mpv JSON-IPC socket path (the --input-ipc-server path; absolute, ~ is not expanded). Unset (null) = the binary's default (/tmp/mpvsocket).";
    };

    mediaMpdSocket = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "MPD address: host:port or an absolute unix-socket path (~ is not expanded). Unset (null) = the binary's default (127.0.0.1:6600; $MPD_HOST/$MPD_PORT apply then).";
    };

    monitorProcRows = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Rows shown in the monitor process table. Unset (null) = the binary's default.";
    };

    monitorProcesses = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Sample processes in the monitor. Unset (null) = the binary's default.";
    };

    monitorProcessIo = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Sample per-process I/O in the monitor. Unset (null) = the binary's default.";
    };

    limitsTestCpuQuota = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "CPU quota (systemd CPUQuota, such as 150%) for test runs. Unset (null) = the binary's default.";
    };

    limitsTestMemMax = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Memory ceiling (systemd MemoryMax, such as 4G) for test runs. Unset (null) = the binary's default.";
    };

    limitsHeavySlots = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum concurrent heavyweight gates on this host. Unset (null) = the binary's default.";
    };

    limitsMaxLoad = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.nonnegative);
      default = null;
      description = "One-minute load-average ceiling for heavyweight gates. Unset (null) = the binary's default.";
    };

    limitsTestMaxParallel = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Maximum parallel test jobs. Unset (null) = the binary's default.";
    };

    limitsTestTimeoutSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Test run timeout in seconds. Unset (null) = the binary's default.";
    };

    limitsDiscoverTimeoutSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Test discovery timeout in seconds. Unset (null) = the binary's default.";
    };

    limitsTestNice = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.s32);
      default = null;
      description = "Nice value for test runs (signed; negative raises priority). Rust does not validate a narrower range. Unset (null) = the binary's default.";
    };

    weatherEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Master switch and consent step for the weather reading ([weather]); false means no network activity. Unset (null) = the binary's default.";
    };

    weatherProvider = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["none" "wttr_in"]);
      default = null;
      description = "Weather backend. The reserved keyed providers are not offered. Unset (null) = the binary's default.";
    };

    weatherLocation = lib.mkOption {
      type = lib.types.nullOr (lib.types.str);
      default = null;
      description = "Location to ask about (city, postcode or lat,lon); empty lets the provider infer one from the request IP. Unset (null) = the binary's default.";
    };

    weatherUnits = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "metric" "imperial"]);
      default = null;
      description = "Measurement system. Unset (null) = the binary's default.";
    };

    weatherRefreshIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "Seconds between weather refreshes (floored by the binary). Unset (null) = the binary's default.";
    };

    weatherStaleAfterSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Age in seconds after which the reading is dimmed and dated. Unset (null) = the binary's default.";
    };

    weatherHardExpirySecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Age in seconds after which the reading is hidden (0 disables expiry). Unset (null) = the binary's default.";
    };

    weatherShowForecast = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the day strip in the calendar popup. Unset (null) = the binary's default.";
    };

    weatherForecastDays = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Days in the forecast strip (capped by the provider). Unset (null) = the binary's default.";
    };

    weatherTimeoutSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seconds before a weather fetch is abandoned (clamped to 3..=60 at use). Unset (null) = the binary's default.";
    };

    limitsIsolatedTargetDir = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Give test runs an isolated build target directory. Unset (null) = the binary's default.";
    };

    diagnosticsCrashReports = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Write crash reports. Unset (null) = the binary's default.";
    };

    diagnosticsCrashRetention = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Number of crash reports to keep. Unset (null) = the binary's default.";
    };

    diagnosticsRingSize = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Entries held in the in-memory diagnostics ring. Unset (null) = the binary's default.";
    };

    diskShowSizes = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show per-worktree disk sizes. Unset (null) = the binary's default.";
    };

    diskWarnThresholdGb = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.unsigned);
      default = null;
      description = "Total GB above which `thegn disk` reports a warning. Unset (null) = the binary's default.";
    };

    diskScanIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "Per-worktree size TTL in seconds; the scan pump has a fixed ten-minute quiet backstop. The active worktree is measured at most every 120 s. Unset (null) = the binary's default.";
    };

    diskMaxScanPerRound = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Maximum worktrees measured (`du` walks) per scan round, not rows examined. Unset (null) = the binary's default.";
    };

    diskAutoCleanOnMerge = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Clean a worktree's build output when its branch merges. Unset (null) = the binary's default.";
    };

    diskCleanOnPrClosed = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Clean a worktree's build output when its PR closes. Unset (null) = the binary's default.";
    };

    diskIdleCleanDays = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Days a worktree sits idle before its build output is reclaimed. Unset (null) = the binary's default.";
    };

    diskGenerationMinAgeDays = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Minimum age in days before an old build generation is pruned. Unset (null) = the binary's default.";
    };

    diskReclaimOnLowDisk = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Reclaim least-recently-touched build output under disk pressure. Unset (null) = the binary's default.";
    };

    diskSccache = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Wire sccache into the dev shell. Unset (null) = the binary's default.";
    };

    daemonEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Route new panes through the pane daemon so they survive quitting the UI; false restores in-process panes that die with the compositor. Unset (null) = the binary's default.";
    };

    daemonIdleExitSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seconds with no live sessions before the pane daemon exits; 0 never exits. Unset (null) = the binary's default.";
    };

    daemonLeaseGraceSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seconds a detached session's PTY stays warm; 0 never reaps. Unset (null) = the binary's default.";
    };

    daemonStreamGapWindowSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seconds of repeated attach-stream sequence gaps before a pane is ended; 0 never ends it. Unset (null) = the binary's default.";
    };

    daemonInputHoldQuietSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "Seconds without user input before an injected send may enter an unfinished draft. Unset (null) = the binary's default.";
    };

    daemonInputHoldCapSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 240);
      default = null;
      description = "Maximum seconds an injected send can wait for a draft to become quiet. Unset (null) = the binary's default.";
    };

    networkOfflineAfterFailures = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.u32);
      default = null;
      description = "Consecutive transient network failures before the app concludes it is offline (auto mode). Unset (null) = the binary's default.";
    };

    networkMode = lib.mkOption {
      type = lib.types.nullOr (lib.types.enum ["auto" "online" "offline"]);
      default = null;
      description = "Offline-detection mode. Unset (null) = the binary's default.";
    };

    networkRecoveryProbeSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "While offline, re-probe for connectivity at most this often (seconds). Unset (null) = the binary's default.";
    };

    previewEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable frontend preview discovery and surfaces. This never launches a dev server. Unset (null) = the binary's default.";
    };

    previewFetchTimeoutMs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 100 30000);
      default = null;
      description = "Wall-clock limit for one bounded preview HTTP fetch (milliseconds). Unset (null) = the binary's default.";
    };

    previewMaxBodyBytes = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 1 16777216);
      default = null;
      description = "Maximum response bytes retained by one preview fetch. Unset (null) = the binary's default.";
    };

    statsAlerts = lib.mkOption {
      type = lib.types.nullOr statsAlertsSubmodule;
      default = null;
      example = lib.literalExpression ''{ cpu = { warn = 85; critical = 95; }; sustain_secs = 30; }'';
      description = "Resource threshold alerts ([stats.alerts]). Option names are the TOML keys; each metric takes a warn/critical pair where 0 disables that level. Inverted pairs are ignored with a load warning. Unset (null) = the binary's default.";
    };

    usageAlerts = lib.mkOption {
      type = lib.types.nullOr usageAlertsSubmodule;
      default = null;
      example = lib.literalExpression ''{ used = { warn = 80; critical = 95; }; }'';
      description = "Usage quota alerts ([usage.alerts]). Option names are the TOML keys. Unset (null) = the binary's default.";
    };

    notificationsSoundPack = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "~/.config/thegn/sounds";
      description = "Sound pack directory: a file path as text; ~ is expanded by thegn. Kept as a string so Nix never copies it into the store. Unset (null) = the binary's default.";
    };

    notificationsSoundChimeFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "~/.config/thegn/chime.ogg";
      description = "Chime sound file: a file path as text; ~ is expanded by thegn. Kept as a string so Nix never copies it into the store. Unset (null) = the binary's default.";
    };

    notificationsDndWindows = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = lib.literalExpression ''[ "22:00-07:00" "sat,sun 00:00-08:00" ]'';
      description = "Do-not-disturb windows: \"HH:MM-HH:MM\" with optional leading weekdays (\"mon-fri 09:00-17:00\", \"sat,sun 00:00-08:00\"). Only applied while notificationsDndEnabled = true. Invalid entries are ignored with a load warning. Unset (null) = the binary's default.";
    };

    notificationsDesktopMinUrgency = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "critical";
      description = "Minimum urgency for a desktop notification: low, normal or critical (case-insensitive). Unknown values fall back to normal with a load warning. Unset (null) = the binary's default.";
    };

    notificationsProcessExit = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "failures";
      description = "How non-agent pane exits route into notifications: off, failures, failures_and_tasks or all (case-insensitive). Unknown values fall back to failures_and_tasks with a load warning. Unset (null) = the binary's default.";
    };

    usageProviders = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = lib.literalExpression ''[ "codex" "claude" "antigravity" ]'';
      description = "Provider ids the usage tracker polls (codex, claude, antigravity). Unknown ids are ignored with a load warning. Unset (null) = the binary's default.";
    };

    usageProfileRoots = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      example = lib.literalExpression ''[ "/home/you/.claude-profiles" ]'';
      description = "Directories scanned for extra AI-account profiles by the usage tracker. Unset (null) = the binary's default.";
    };

    usageEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable the AI-account usage tracker. Unset (null) = the binary's default.";
    };

    usageStatusbar = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show the usage badge in the statusbar. Unset (null) = the binary's default.";
    };

    usageStatusbarWindow = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "general";
      description = "Window label used by the usage statusbar gauge (general, worst, or an exact provider label). Unset (null) = the binary's default.";
    };

    usageStatusbarAccount = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "work";
      description = "Account label pinned to the usage statusbar gauge. Unset (null) = the first Claude account.";
    };

    usageDiscoverProfiles = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Discover additional provider credential profiles. Unset (null) = the binary's default.";
    };

    usageTokenRollups = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Aggregate host-wide token counts from local transcripts. Unset (null) = the binary's default.";
    };

    usageHistoryDays = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 3650);
      default = null;
      description = "Days of usage history to retain (0 disables history). Unset (null) = the binary's default.";
    };

    # Rust floors values below 60 at use; keep the Nix option stricter.
    usagePollIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 60 2678400);
      default = null;
      description = "Usage polling cadence in seconds (minimum 60). Unset (null) = the binary's default.";
    };

    usageWarnPercent = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 100);
      default = null;
      description = "Usage percentage at which the usage badge shows its warning tone. Unset (null) = the binary's default.";
    };

    usageCritPercent = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0 100);
      default = null;
      description = "Usage percentage at which the usage badge shows its critical tone; below the warn percentage it is treated as warn. Unset (null) = the binary's default.";
    };

    lspEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable language-server integration. Unset (null) = the binary's default.";
    };

    lspHover = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Show language-server hover and signature previews. Unset (null) = the binary's default.";
    };

    lspRequireContainment = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Refuse language servers that cannot join the shared resource slice. Unset (null) = the binary's default.";
    };

    semanticWorktreeIndex = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Enable the worktree-wide semantic entity index. Unset (null) = the binary's default.";
    };

    semanticIndexMaxFiles = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.positive);
      default = null;
      description = "Maximum number of files parsed by the semantic index. Unset (null) = the binary's default.";
    };

    semanticMapBudgetLines = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.positive);
      default = null;
      description = "Default line budget for the semantic repo map. Unset (null) = the binary's default.";
    };

    hostDiscoveryTailnetEnabled = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Offer tailnet host discovery. Unset (null) = the binary's default.";
    };

    hostDiscoveryTailnetOnlineOnly = lib.mkOption {
      type = lib.types.nullOr (lib.types.bool);
      default = null;
      description = "Limit tailnet discovery to online peers. Unset (null) = the binary's default.";
    };

    agents = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf agentSubmodule);
      default = null;
      example = lib.literalExpression ''
        [
          { name = "claude"; command = "claude"; }
          { name = "aider";  command = "aider --model sonnet"; }
          { name = "shell";  command = "__shell__"; }
        ]
      '';
      description = "Coding agents offered in the new-worktree picker. Unset (null) = the binary's default.";
    };

    tools = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf agentSubmodule);
      default = null;
      description = "Per-worktree tools (also bound to Alt-g/y/e//). Unset (null) = the binary's default.";
    };

    prTtlSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 315360000);
      default = null;
      description = "PR-status cache TTL (seconds) before a live `gh` re-fetch. Unset (null) = the binary's default.";
    };

    watchPrIntervalSecs = lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between 0 2678400);
      default = null;
      description = "PR refresh interval (seconds) for the per-session watch daemon. Unset (null) = the binary's default.";
    };

    log = lib.mkOption {
      type = logSubmodule;
      default = {};
      description = "Logging: level, optional rotating file sink, format.";
    };

    keybinds = lib.mkOption {
      type = lib.types.nullOr (lib.types.attrsOf lib.types.str);
      default = null;
      example = lib.literalExpression ''{ new-worktree = "Ctrl w"; }'';
      description = "Rebind built-in actions by id (see `thegn keys list`). Unset (null) = the binary's default.";
    };

    actions = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf actionSubmodule);
      default = null;
      example = lib.literalExpression ''[ { name = "deploy"; key = "Alt D"; run = "just deploy"; menu = true; } ]'';
      description = "User-defined keybind actions (chord → shell command). Unset (null) = the binary's default.";
    };

    sandbox = lib.mkOption {
      type = sandboxSubmodule;
      default = {};
      example = lib.literalExpression ''
        {
          backend = "podman";
          image = "ghcr.io/you/devbox:latest";
          nixDaemon = false;
          remote = { host = "user@devbox"; transport = "mosh"; };
        }
      '';
      description = "Per-worktree container/sandbox settings (see README \"Sandboxing worktrees\").";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          (
            if cfg.notificationsRules == null
            then 0
            else builtins.length cfg.notificationsRules
          )
          + (
            if cfg.notificationsModes == null
            then 0
            else builtins.length (builtins.attrNames cfg.notificationsModes)
          )
          <= configBudget.maxNotificationTables;
        message = "programs.thegn notification rules and modes exceed the TOML table admission budget";
      }
    ];
    home.packages = [cfg.package];

    # thegn reads this TOML config. The native host owns its own chrome
    # (sidebar/panel/tabbar/statusbar) in-process — there are no WASM plugins to
    # deploy and no permissions to pre-grant.
    xdg.configFile."thegn/config.toml" = lib.mkIf cfg.manageConfig {
      source = configFile;
    };

    # Mark the default state root as an installed instance's, so debug builds
    # refuse it (`root_marker` in instance-layout.txt). `just update stable` may
    # have written the same marker as a plain file, hence `force`.
    xdg.stateFile."thegn.instance" = {
      text = "stable\n";
      force = true;
    };
  };
}
