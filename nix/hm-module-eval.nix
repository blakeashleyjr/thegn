{
  pkgs,
  lib,
  self,
  thegn,
}: let
  # This stand-in covers only the two Home Manager options written by the
  # module. It evaluates the thegn module itself, not Home Manager.
  stub = {lib, ...}: {
    options.home.packages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [];
    };
    options.xdg.configFile = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options.source = lib.mkOption {
          type = lib.types.path;
        };
      });
      default = {};
    };
    options.xdg.stateFile = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options.text = lib.mkOption {type = lib.types.str;};
        options.force = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
      });
      default = {};
    };
    options.assertions = lib.mkOption {
      type = lib.types.listOf (lib.types.submodule {
        options = {
          assertion = lib.mkOption {type = lib.types.bool;};
          message = lib.mkOption {type = lib.types.str;};
        };
      });
      default = [];
    };
  };

  minimal = lib.evalModules {
    modules = [
      stub
      (import ./hm-module.nix self)
      {
        programs.thegn = {
          enable = true;
          package = thegn;
        };
      }
    ];
    specialArgs = {inherit pkgs;};
  };

  maximal = lib.evalModules {
    modules = [
      stub
      (import ./hm-module.nix self)
      {
        programs.thegn = {
          enable = true;
          package = thegn;
          worktreesDir = "/tmp/thegn-hm/worktrees";
          projectsDir = "/tmp/thegn-hm/projects";
          workspacesDir = "/tmp/thegn-hm/workspaces";
          repoRoots = ["/tmp/thegn-hm/repos"];
          repoScanDepth = 3;
          baseBranch = "main";
          branchPrefix = "hm/";
          picker = "auto";
          worktreeMode = "global";
          nameScheme = "words";
          autoRemoveWorktree = true;
          confirmDelete = false;
          themeAccent = "#f083ba";
          themePreset = "storm";
          themeFocusBorder = "#6ee7d8";
          themePanePadding = 1;
          themeUndercurl = "auto";
          themeColor = "256";
          themeGlyphs = "unicode";
          themeAgentGlyphs = "symbol";
          themeMascot = "knight";
          themeMascotMotion = "still";
          uiConfirmDeleteProject = false;
          uiFullModeChip = false;
          uiDismissOverlayOnClickOutside = false;
          uiSidebarFreezeSort = false;
          uiSidebarNavSkipsCollapsed = false;
          uiSidebarDividers = false;
          uiFullscreenKeepMasthead = false;
          uiFullscreenKeepStatusbar = false;
          uiSidebarShowStatusIcon = false;
          uiSidebarShowDiffStat = false;
          uiSidebarShowAheadBehind = false;
          uiSidebarShowPrChip = false;
          uiSidebarShowJj = false;
          uiSidebarShowSubmodules = false;
          uiSidebarDetailBranch = false;
          uiSidebarDetailBranchStat = false;
          uiSidebarDetailPr = false;
          uiSidebarProjectSort = "attention";
          uiSidebarTerminalsSection = "nonempty";
          uiSidebarFocusDetail = "all";
          uiLanguage = "auto";
          uiSidebarIconAhead = "+";
          uiSidebarIconBehind = "-";
          uiSidebarIconStatus = "*";
          searchMaxResults = 500;
          searchRespectGitignore = false;
          searchIncludeHidden = true;
          searchStructural = "none";
          paletteContentMaxResults = 250;
          paletteFileMaxResults = 100;
          paletteSymbolMaxResults = 50;
          paletteContentSearchHidden = true;
          sessionScrollbackLines = 200;
          sessionRestoreGraceSecs = 120;
          sessionFocusOnCreate = false;
          sessionResidentPoolLimit = 4;
          clipboardImagePaste = false;
          clipboardMaxImageBytes = 1048576;
          clipboardAllowPaneWrites = true;
          clipboardCopyOnSelect = false;
          clipboardWordSeparators = " ,;";
          clipboardRemoteDir = "~/.cache/thegn/paste-hm";
          clipboardKeepHours = 12;
          clipboardPersistRegisters = true;
          locEnabled = false;
          locScanIntervalSecs = 1800;
          locMaxScanPerRound = 4;
          locWatchInvalidateSecs = 120;
          replayEnabled = true;
          replayMaxBytesPerPane = 4194304;
          replayMaxDurationSecs = 300;
          replayKeyframeIntervalMs = 2000;
          replayKeyframeIntervalBytes = 65536;
          replayIdleThresholdMs = 1500;
          replayPersist = false;
          drawerCommand = "yazi";
          drawerConfigHome = "system";
          drawerHeight = "40%";
          drawerWidth = "center";
          drawerImagePreviews = true;
          drawerGitStatus = false;
          drawerContain = false;
          drawerMemoryMax = "1G";
          drawerMemorySwapMax = "256M";
          drawerCpuQuota = "150%";
          drawerPoolLimit = 2;
          drawerPrewarm = false;
          stripVisible = false;
          gitBackend = "cli";
          gitOverrideGpg = true;
          gitMergeGuard = false;
          gitAutoFetch = false;
          gitAutoFetchIntervalSecs = 600;
          gitAutoFetchMinIntervalSecs = 120;
          gitAutoFetchNotify = true;
          gitStructuralDiff = "difft";
          gitAutoFetchColocated = true;
          gitSubmodules = "off";
          statsRefreshSecs = 1.5;
          statsRefreshRates = [0.5 1.5 5 10];
          statsCpuIcon = "C";
          statsMemIcon = "M";
          statsNetIcon = "N";
          statsGpuIcon = "G";
          statsTempIcon = "T";
          statsSwapIcon = "S";
          statsFreqIcon = "F";
          statsLoadIcon = "L";
          statsUptimeIcon = "U";
          statsBatteryIcon = "B";
          statsBatteryChargingIcon = "BC";
          statsBatteryWarn = 30;
          statsDiskIcon = "D";
          statsDiskFreeWarn = 20;
          statsDiskFreeCritical = 5;
          statsDiskPath = "~";
          notificationsDesktop = false;
          notificationsSurfaceSelfLogErrors = true;
          notificationsGithubMentions = false;
          notificationsAgentAttentionInbox = true;
          notificationsMergeQueueHoldDesktop = true;
          notificationsDndEnabled = true;
          notificationsSoundMute = true;
          notificationsSoundMode = "chime";
          notificationsSoundAlwaysKinds = ["agent_blocked"];
          notificationsSoundSuppressFocused = false;
          notificationsSoundVolume = 0.5;
          notificationsDndAllowPriority = "notice";
          notificationsSoundMinPriority = "notice";
          notificationsSoundPerKind = {agent_blocked = "bell";};
          notificationsRules = [
            {
              name = "agent completion";
              kind = "agent_done";
              kinds = ["agent_done"];
              worktree = "feature/example";
              source = "build-host-1";
              message = "finished";
              min_priority = "notice";
              modes = ["silent"];
              profile = "quiet";
              set_priority = "alert";
              route = ["inbox" "desktop" "toast" "sound"];
              mute = false;
              drop = false;
              stop = true;
            }
            {
              kind = "agent_failed";
              kinds = [];
              worktree = "";
              source = "";
              message = "";
              modes = [];
              route = [];
              mute = false;
              drop = false;
              stop = false;
            }
          ];
          notificationsModes.quiet.label = "Quiet";
          notificationsModes.silent = {};
          notificationsActiveMode = "silent";
          activityEnabled = false;
          activityRedRequiresAgent = false;
          activityAgentPrograms = ["claude" "my-agent"];
          activityCpuPercent = 5.5;
          activityRunawayCoreFraction = 0.75;
          activityRunawaySecs = 1800;
          activityQuietGraceSecs = 2.5;
          activityResumeGraceSecs = 4;
          activitySpawnGraceSecs = 1.5;
          activityUnsolicitedGapSecs = 30;
          activityOutputHintTtlSecs = 0.5;
          monitorSystem = "htop";
          monitorGpu = "nvtop";
          recordingDir = "/tmp/thegn-hm/recordings";
          recordingMaxBytes = 1048576;
          mediaEnabled = true;
          mediaBackend = "mpris";
          mediaDefaultAction = "next";
          mediaShowArt = false;
          mediaOverlayOnBadgeClick = false;
          mediaSeekStepSecs = 5;
          mediaSeekStepVideoSecs = 20;
          mediaPollIntervalSecs = 4;
          mediaPlayersPriority = ["mpv" "spotify"];
          mediaVolumeStep = 0.1;
          monitorProcRows = 15;
          monitorProcesses = true;
          monitorProcessIo = true;
          limitsTestCpuQuota = "200%";
          limitsTestMemMax = "2G";
          limitsHeavySlots = 2;
          limitsMaxLoad = 4.5;
          limitsTestMaxParallel = 2;
          limitsTestTimeoutSecs = 900;
          limitsDiscoverTimeoutSecs = 30;
          limitsIsolatedTargetDir = false;
          diagnosticsCrashReports = true;
          diagnosticsCrashRetention = 5;
          diagnosticsRingSize = 128;
          diskShowSizes = false;
          diskWarnThresholdGb = 200;
          diskScanIntervalSecs = 60;
          diskMaxScanPerRound = 8;
          diskAutoCleanOnMerge = false;
          diskCleanOnPrClosed = true;
          diskIdleCleanDays = 30;
          diskGenerationMinAgeDays = 21;
          diskReclaimOnLowDisk = false;
          diskSccache = true;
          daemonEnabled = true;
          daemonIdleExitSecs = 600;
          daemonLeaseGraceSecs = 30;
          daemonStreamGapWindowSecs = 300;
          networkMode = "offline";
          networkOfflineAfterFailures = 3;
          networkRecoveryProbeSecs = 15;
          previewEnabled = false;
          previewFetchTimeoutMs = 1000;
          previewMaxBodyBytes = 4096;
          usageEnabled = true;
          usageStatusbar = false;
          usageDiscoverProfiles = true;
          usageTokenRollups = true;
          usageHistoryDays = 30;
          usagePollIntervalSecs = 600;
          usageWarnPercent = 70.5;
          usageCritPercent = 95;
          lspEnabled = false;
          lspHover = false;
          lspRequireContainment = true;
          semanticWorktreeIndex = false;
          semanticIndexMaxFiles = 7000;
          semanticMapBudgetLines = 500;
          hostDiscoveryTailnetEnabled = true;
          hostDiscoveryTailnetOnlineOnly = false;
          agents = [
            {
              name = "shell";
              command = "__shell__";
            }
          ];
          tools = [
            {
              name = "deploy";
              command = "just deploy";
            }
          ];
          prTtlSecs = 3600;
          watchPrIntervalSecs = 60;
          log = {
            level = "info";
            file = true;
            dir = "/tmp/thegn-hm/logs";
            rotationSizeMb = 8;
            maxFiles = 4;
            stderrCapMb = 12;
            format = "text";
          };
          keybinds = {new-worktree = "Ctrl w";};
          actions = [
            {
              name = "deploy";
              key = "Alt D";
              run = "just deploy";
              menu = true;
              hint = "Deploy";
            }
          ];
          sandbox = {
            enabled = true;
            backend = "podman";
            backendChain = ["podman"];
            image = "ghcr.io/you/devbox:latest";
            network = "nat";
            envPassthrough = ["PATH"];
            mounts = ["/tmp/thegn-hm:/tmp/thegn-hm:ro"];
            initScript = "true";
            devenv = false;
            onMissing = "warn";
            remote = {
              host = "user@devbox";
              port = 22;
              transport = "ssh";
              mode = "remote";
              remoteDir = "/tmp/thegn-hm/remote";
              forwardAgent = true;
            };
          };
        };
      }
    ];
    specialArgs = {inherit pkgs;};
  };

  evalWithOptions = options:
    lib.evalModules {
      modules = [
        stub
        (import ./hm-module.nix self)
        {
          programs.thegn =
            {
              enable = true;
              package = thegn;
            }
            // options;
        }
      ];
      specialArgs = {inherit pkgs;};
    };

  invalidThemeColor = evalWithOptions {themeColor = "24bit";};
  oversizedThemePanePadding = evalWithOptions {themePanePadding = 65536;};
  undersizedPreviewFetchTimeout = evalWithOptions {previewFetchTimeoutMs = 99;};
  oversizedPreviewMaxBodyBytes = evalWithOptions {previewMaxBodyBytes = 16777217;};
  undersizedUsagePollInterval = evalWithOptions {usagePollIntervalSecs = 59;};
  oversizedUsageHistoryDays = evalWithOptions {usageHistoryDays = 3651;};
  zeroSemanticIndexMaxFiles = evalWithOptions {semanticIndexMaxFiles = 0;};
  zeroSemanticMapBudgetLines = evalWithOptions {semanticMapBudgetLines = 0;};
  oversizedMediaVolumeStep = evalWithOptions {mediaVolumeStep = 1.5;};
  undersizedStatsRefreshRates = evalWithOptions {statsRefreshRates = [1 0.1];};
  oversizedNotificationsSoundVolume = evalWithOptions {notificationsSoundVolume = 1.5;};
  oversizedUsageCritPercent = evalWithOptions {usageCritPercent = 100.5;};
  oversizedActivityRunawayCoreFraction = evalWithOptions {activityRunawayCoreFraction = 1.5;};
  negativeActivityQuietGraceSecs = evalWithOptions {activityQuietGraceSecs = -1;};
  invalidNotificationRulePriority = evalWithOptions {
    notificationsRules = [{min_priority = "urgent";}];
  };
  invalidNotificationRuleRoute = evalWithOptions {
    notificationsRules = [{route = ["push:missing"];}];
  };
  invalidNotificationRuleLocalRoute = evalWithOptions {
    notificationsRules = [{route = ["webhook"];}];
  };
  oversizedNotificationRuleCollection = evalWithOptions {
    notificationsRules = builtins.genList (_: {}) 4096;
  };
  oversizedNotificationRuleString = evalWithOptions {
    notificationsRules = [{name = builtins.concatStringsSep "" (builtins.genList (_: "x") 65537);}];
  };
  oversizedCombinedNotificationTables = evalWithOptions {
    notificationsRules = builtins.genList (_: {}) 2500;
    notificationsModes = builtins.listToAttrs (builtins.genList (index: {
        name = "mode-${builtins.toString index}";
        value = {};
      })
      2000);
  };
  omittedNotificationRuleSound = evalWithOptions {
    notificationsRules = [{sound = "bell";}];
  };
  unmanagedConfig = evalWithOptions {manageConfig = false;};

  minimalConfig = minimal.config.xdg.configFile."thegn/config.toml".source;
  maximalConfig = maximal.config.xdg.configFile."thegn/config.toml".source;
in
  assert !(builtins.tryEval (builtins.deepSeq invalidThemeColor.config.programs.thegn.themeColor true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedThemePanePadding.config.programs.thegn.themePanePadding true)).success;
  assert !(builtins.tryEval (builtins.deepSeq undersizedPreviewFetchTimeout.config.programs.thegn.previewFetchTimeoutMs true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedPreviewMaxBodyBytes.config.programs.thegn.previewMaxBodyBytes true)).success;
  assert !(builtins.tryEval (builtins.deepSeq undersizedUsagePollInterval.config.programs.thegn.usagePollIntervalSecs true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedUsageHistoryDays.config.programs.thegn.usageHistoryDays true)).success;
  assert !(builtins.tryEval (builtins.deepSeq zeroSemanticIndexMaxFiles.config.programs.thegn.semanticIndexMaxFiles true)).success;
  assert !(builtins.tryEval (builtins.deepSeq zeroSemanticMapBudgetLines.config.programs.thegn.semanticMapBudgetLines true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedMediaVolumeStep.config.programs.thegn.mediaVolumeStep true)).success;
  assert !(builtins.tryEval (builtins.deepSeq undersizedStatsRefreshRates.config.programs.thegn.statsRefreshRates true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedNotificationsSoundVolume.config.programs.thegn.notificationsSoundVolume true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedUsageCritPercent.config.programs.thegn.usageCritPercent true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedActivityRunawayCoreFraction.config.programs.thegn.activityRunawayCoreFraction true)).success;
  assert !(builtins.tryEval (builtins.deepSeq negativeActivityQuietGraceSecs.config.programs.thegn.activityQuietGraceSecs true)).success;
  assert !(builtins.tryEval (builtins.deepSeq invalidNotificationRulePriority.config.programs.thegn.notificationsRules true)).success;
  assert !(builtins.tryEval (builtins.deepSeq invalidNotificationRuleRoute.config.programs.thegn.notificationsRules true)).success;
  assert !(builtins.tryEval (builtins.deepSeq invalidNotificationRuleLocalRoute.config.programs.thegn.notificationsRules true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedNotificationRuleCollection.config.programs.thegn.notificationsRules true)).success;
  assert !(builtins.tryEval (builtins.deepSeq oversizedNotificationRuleString.config.programs.thegn.notificationsRules true)).success;
  assert !(builtins.all (entry: entry.assertion) oversizedCombinedNotificationTables.config.assertions);
  assert !(builtins.tryEval (builtins.deepSeq omittedNotificationRuleSound.config.programs.thegn.notificationsRules true)).success;
  assert minimal.config.home.packages == [thegn];
  assert maximal.config.home.packages == [thegn];
  assert !(builtins.tryEval (builtins.deepSeq unmanagedConfig.config.xdg.configFile."thegn/config.toml" true)).success;
    pkgs.runCommand "thegn-hm-module-eval" {} ''
      set -euo pipefail
      export HOME="$TMPDIR"
      export XDG_STATE_HOME="$TMPDIR/state"
      export XDG_CONFIG_HOME="$TMPDIR/config"
      export THEGN_NO_MIGRATE=1
      unset THEGN_LOG
      mkdir -p "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"

      for config in ${minimalConfig} ${maximalConfig}; do
        cat "$config"
        ${thegn}/bin/thegn --config "$config" config validate
      done

      ${pkgs.python3}/bin/python3 - ${minimalConfig} ${maximalConfig} <<'PY'
      import sys
      import tomllib

      with open(sys.argv[1], "rb") as file:
          assert "notifications" not in tomllib.load(file)
      with open(sys.argv[2], "rb") as file:
          notifications = tomllib.load(file)["notifications"]
      assert notifications["rules"] == [
          {
              "name": "agent completion",
              "kind": "agent_done",
              "kinds": ["agent_done"],
              "worktree": "feature/example",
              "source": "build-host-1",
              "message": "finished",
              "min_priority": "notice",
              "modes": ["silent"],
              "profile": "quiet",
              "set_priority": "alert",
              "route": ["inbox", "desktop", "toast", "sound"],
              "mute": False,
              "drop": False,
              "stop": True,
          },
          {
              "kind": "agent_failed",
              "kinds": [],
              "worktree": "",
              "source": "",
              "message": "",
              "modes": [],
              "route": [],
              "mute": False,
              "drop": False,
              "stop": False,
          },
      ]
      assert all("sound" not in rule for rule in notifications["rules"])
      assert notifications["modes"] == {"quiet": {"label": "Quiet"}, "silent": {}}
      assert notifications["active_mode"] == "silent"
      PY
      touch $out
    ''
