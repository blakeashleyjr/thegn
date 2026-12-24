use super::*;

fn account(name: &str, provider: CalendarProviderKind) -> CalendarAccount {
    CalendarAccount {
        name: name.into(),
        provider,
        ..Default::default()
    }
}

#[test]
fn defaults_are_inert_but_useful() {
    let c = CalendarConfig::default();
    // No accounts configured ⇒ no ticker slot ⇒ a user without a calendar pays
    // nothing for the feature existing.
    assert!(c.poll_secs().is_none());
    assert!(c.active_accounts().is_empty());
    assert!(c.active_clocks(false).is_empty());
    assert!(c.home_zone().is_none(), "empty means the system zone");
    // The grid and clocks need no provider, so the display side is on.
    assert!(c.enabled);
    assert!(c.show_six_weeks, "a fixed-height popup doesn't jitter");
    assert!(c.show_agenda);
    assert_eq!(c.week_start, WeekStart::Auto);
    assert_eq!(c.time_format, TimeFormat::Auto);
    assert!(validate_calendar(&c).is_empty());
}

#[test]
fn remote_calendar_urls_are_parsed_normalized_and_redacted() {
    assert_eq!(
        normalize_remote_calendar_url(" WEBCAL://calendar.example/a.ics?sig=secret ", true)
            .unwrap(),
        "https://calendar.example/a.ics?sig=secret"
    );
    assert!(normalize_remote_calendar_url("ftp://calendar.example/a", true).is_err());
    assert!(normalize_remote_calendar_url("webcal://calendar.example/a", false).is_err());
    assert!(normalize_remote_calendar_url("https://user:secret@calendar.example/a", true).is_err());
    assert!(normalize_remote_calendar_url("https://calendar.example/a#secret", true).is_err());
}

#[test]
fn validation_dispatches_remote_url_policy_for_each_http_provider() {
    let cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                provider: CalendarProviderKind::IcsUrl,
                url: "ftp://calendar.example/feed.ics".into(),
                ..account("ics", CalendarProviderKind::IcsUrl)
            },
            CalendarAccount {
                provider: CalendarProviderKind::CalDav,
                url: "webcal://calendar.example/dav".into(),
                ..account("dav", CalendarProviderKind::CalDav)
            },
        ],
        ..CalendarConfig::default()
    };
    let errors = validate_calendar(&cfg);
    assert_eq!(errors.len(), 2, "both remote providers must validate URLs");
    assert!(errors.iter().all(|error| error.contains("url")));
}

#[test]
fn remote_url_validation_never_echoes_subscription_credentials() {
    let cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            name: "secret-feed".into(),
            provider: CalendarProviderKind::IcsUrl,
            url: "ftp://user:password@example.invalid/feed?token=opaque".into(),
            ..Default::default()
        }],
        ..CalendarConfig::default()
    };
    let diagnostics = validate_calendar(&cfg).join("\n");
    assert!(!diagnostics.contains("password"));
    assert!(!diagnostics.contains("opaque"));
    assert!(diagnostics.contains("http://") && diagnostics.contains("https://"));
}

#[test]
fn calendar_account_debug_redacts_url_userinfo_and_token() {
    let account = CalendarAccount {
        url: "https://calendar.example/feed?token=debug-secret".into(),
        username: "debug-user".into(),
        token: "debug-token".into(),
        ..account("private", CalendarProviderKind::IcsUrl)
    };
    let debug = format!("{account:?}");
    assert!(!debug.contains("debug-secret"));
    assert!(!debug.contains("debug-user"));
    assert!(!debug.contains("debug-token"));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn calendar_account_debug_redacts_command_env_values_and_arguments() {
    let account = CalendarAccount {
        command: vec![
            "khal-thegn".into(),
            "--token".into(),
            "argv-sentinel-7f3".into(),
        ],
        env: BTreeMap::from([("KHAL_TOKEN".to_string(), "env-sentinel-9c1".to_string())]),
        ..account("plugin", CalendarProviderKind::Command)
    };

    let debug = format!("{account:?}");
    assert!(!debug.contains("argv-sentinel-7f3"), "{debug}");
    assert!(!debug.contains("env-sentinel-9c1"), "{debug}");
    assert!(debug.contains("khal-thegn"), "{debug}");
    assert!(debug.contains("KHAL_TOKEN"), "{debug}");
}

#[test]
fn calendar_config_debug_redacts_every_account_secret() {
    let command = CalendarAccount {
        command: vec![
            "khal-thegn".into(),
            "--token".into(),
            "argv-sentinel-7f3".into(),
        ],
        env: BTreeMap::from([("KHAL_TOKEN".to_string(), "env-sentinel-9c1".to_string())]),
        ..account("plugin", CalendarProviderKind::Command)
    };
    let remote = CalendarAccount {
        url: "https://calendar.example/feed?sig=url-sentinel-2b8".into(),
        username: "user-sentinel-5d0".into(),
        token: "token-sentinel-4e6".into(),
        ..account("remote", CalendarProviderKind::IcsUrl)
    };
    let cfg = CalendarConfig {
        accounts: vec![remote, command],
        ..Default::default()
    };

    let debug = format!("{cfg:?}");
    for sentinel in [
        "url-sentinel-2b8",
        "user-sentinel-5d0",
        "token-sentinel-4e6",
        "argv-sentinel-7f3",
        "env-sentinel-9c1",
    ] {
        assert!(!debug.contains(sentinel), "{sentinel} leaked in {debug}");
    }
}

#[test]
fn a_misconfigured_refresh_interval_can_never_spin() {
    // THE guard: 0 and 1 must both resolve to the floor, in the accessor, so
    // every caller inherits it rather than each remembering to clamp.
    let cfg = CalendarConfig::default();
    // A small-but-explicit interval is floored. (0 is not in this list: it
    // means "inherit the table default", covered below.)
    for raw in [1, 5, 59] {
        let a = CalendarAccount {
            refresh_interval_secs: raw,
            ..account("x", CalendarProviderKind::Ics)
        };
        assert_eq!(
            a.refresh_secs(&cfg),
            MIN_REFRESH_SECS,
            "{raw}s must be floored"
        );
    }
    // Above the floor, the account's own value is honored.
    let a = CalendarAccount {
        refresh_interval_secs: 3600,
        ..account("x", CalendarProviderKind::Ics)
    };
    assert_eq!(a.refresh_secs(&cfg), 3600);
    // 0 inherits the table default...
    let a = account("x", CalendarProviderKind::Ics);
    assert_eq!(a.refresh_secs(&cfg), 900);
    // ...which is itself floored.
    let low = CalendarConfig {
        refresh_interval_secs: 0,
        ..CalendarConfig::default()
    };
    assert_eq!(a.refresh_secs(&low), MIN_REFRESH_SECS);
}

#[test]
fn poll_secs_takes_the_shortest_configured_interval() {
    let cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                refresh_interval_secs: 3600,
                ..account("slow", CalendarProviderKind::Ics)
            },
            CalendarAccount {
                refresh_interval_secs: 120,
                ..account("fast", CalendarProviderKind::IcsUrl)
            },
        ],
        ..CalendarConfig::default()
    };
    // One pass serves every account, so it must tick as often as the keenest.
    assert_eq!(cfg.poll_secs(), Some(120));
}

#[test]
fn disabled_accounts_and_the_master_switch_both_silence_the_ticker() {
    let mut cfg = CalendarConfig {
        accounts: vec![account("work", CalendarProviderKind::Ics)],
        ..CalendarConfig::default()
    };
    assert_eq!(cfg.active_accounts().len(), 1);
    assert!(cfg.poll_secs().is_some());

    cfg.accounts[0].enabled = false;
    assert!(cfg.active_accounts().is_empty());
    assert!(cfg.poll_secs().is_none());

    cfg.accounts[0].enabled = true;
    cfg.enabled = false;
    assert_eq!(
        cfg.active_account_refs().size_hint(),
        (0, Some(0)),
        "master switch off must not walk the populated account list"
    );
    assert!(cfg.active_accounts().is_empty(), "master switch wins");

    // A "none" provider is configuration in progress, not a source.
    cfg.enabled = true;
    cfg.accounts[0].provider = CalendarProviderKind::None;
    assert!(cfg.active_accounts().is_empty());
}

#[test]
fn has_active_accounts_agrees_with_the_owning_accessor() {
    let mut cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                enabled: false,
                ..account("off", CalendarProviderKind::Ics)
            },
            account("draft", CalendarProviderKind::None),
        ],
        ..CalendarConfig::default()
    };
    // Neither a disabled account nor a provider-less one is a source.
    assert!(!cfg.has_active_accounts());
    assert!(cfg.active_accounts().is_empty());
    assert_eq!(cfg.poll_secs(), None);

    cfg.accounts.push(CalendarAccount {
        refresh_interval_secs: 900,
        ..account("work", CalendarProviderKind::Ics)
    });
    assert!(cfg.has_active_accounts());
    assert_eq!(cfg.active_accounts().len(), 1);
    assert_eq!(cfg.active_accounts()[0].name, "work");
    // Inactive accounts never set the cadence, however short their interval.
    cfg.accounts[0].refresh_interval_secs = MIN_REFRESH_SECS;
    assert_eq!(cfg.poll_secs(), Some(900));

    cfg.enabled = false;
    assert!(!cfg.has_active_accounts(), "master switch wins");
    assert!(cfg.active_accounts().is_empty());
    assert_eq!(cfg.poll_secs(), None);
}

#[test]
fn duplicate_account_names_are_each_reported_once_at_the_repeat() {
    // Every repeat is reported at its own index, the first use never is, and
    // distinct names stay silent, including repeats separated by many others.
    let mut accounts: Vec<CalendarAccount> = (0..2_000)
        .map(|i| CalendarAccount {
            path: "/a.ics".into(),
            ..account(&format!("acct-{i}"), CalendarProviderKind::Ics)
        })
        .collect();
    for name in ["acct-0", "acct-1999", "acct-0"] {
        accounts.push(CalendarAccount {
            path: "/a.ics".into(),
            ..account(name, CalendarProviderKind::Ics)
        });
    }
    let cfg = CalendarConfig {
        accounts,
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    let duplicates: Vec<&String> = errs.iter().filter(|e| e.contains("duplicate")).collect();
    assert_eq!(duplicates.len(), 3, "{errs:?}");
    assert!(duplicates[0].starts_with("calendar.accounts[2000].name: duplicate \"acct-0\""));
    assert!(duplicates[1].starts_with("calendar.accounts[2001].name: duplicate \"acct-1999\""));
    assert!(duplicates[2].starts_with("calendar.accounts[2002].name: duplicate \"acct-0\""));
    assert_eq!(errs.len(), 3, "{errs:?}");
}

#[test]
fn only_url_backed_providers_are_gated_offline() {
    // Unlike issues/PRs, a calendar account can be a local file or a
    // subprocess — those must keep syncing with the network down.
    assert!(account("a", CalendarProviderKind::IcsUrl).is_network_backed());
    assert!(account("a", CalendarProviderKind::CalDav).is_network_backed());
    assert!(!account("a", CalendarProviderKind::Ics).is_network_backed());
    assert!(!account("a", CalendarProviderKind::Command).is_network_backed());
}

#[test]
fn an_unknown_clock_zone_is_dropped_not_fatal() {
    let cfg = CalendarConfig {
        clocks: vec![
            WorldClock {
                zone: "Asia/Tokyo".into(),
                ..Default::default()
            },
            WorldClock {
                zone: "Mars/Olympus_Mons".into(),
                ..Default::default()
            },
            WorldClock {
                zone: "america/new_york".into(),
                ..Default::default()
            },
        ],
        ..CalendarConfig::default()
    };
    let active = cfg.active_clocks(false);
    assert_eq!(
        active.len(),
        2,
        "the bogus zone is skipped, the rest survive"
    );
    assert_eq!(active[0].zone, chrono_tz::Tz::Asia__Tokyo);
    assert_eq!(
        active[1].zone,
        chrono_tz::Tz::America__New_York,
        "lookup is case-insensitive"
    );
}

#[test]
fn a_disabled_clock_is_skipped() {
    let cfg = CalendarConfig {
        clocks: vec![WorldClock {
            zone: "UTC".into(),
            enabled: false,
            ..Default::default()
        }],
        ..CalendarConfig::default()
    };
    assert!(cfg.active_clocks(false).is_empty());
}

#[test]
fn active_clocks_resolve_mixed_formats_and_show_date() {
    let cfg = CalendarConfig {
        clocks: vec![
            WorldClock {
                zone: "UTC".into(),
                format: String::new(),
                show_date: true,
                ..Default::default()
            },
            WorldClock {
                zone: "Asia/Kathmandu".into(),
                format: "%I:%M %p".into(),
                show_date: false,
                ..Default::default()
            },
        ],
        ..CalendarConfig::default()
    };
    let clocks = cfg.active_clocks(true);
    assert_eq!(clocks[0].format, ClockFormat::H12);
    assert!(clocks[0].show_date);
    assert_eq!(clocks[1].format, ClockFormat::Custom("%I:%M %p".into()));
    assert!(!clocks[1].show_date);
}

#[test]
fn seconds_and_invalid_row_formats_are_rejected_or_normalized() {
    for format in [
        "%S", "%T", "%r", "%X", "%s", "%f", "%.3f", "%.6f", "%.9f", "%3f", "%6f", "%9f",
    ] {
        let cfg = CalendarConfig {
            clocks: vec![WorldClock {
                zone: "UTC".into(),
                format: format.into(),
                ..Default::default()
            }],
            ..CalendarConfig::default()
        };
        let errors = validate_calendar(&cfg);
        assert_eq!(errors.len(), 1, "{format}: {errors:?}");
        assert!(errors[0].contains("configured cadence"), "{errors:?}");
    }

    let cfg = CalendarConfig {
        clocks: vec![
            WorldClock {
                zone: "UTC".into(),
                format: "%T".into(),
                ..Default::default()
            },
            WorldClock {
                zone: "UTC".into(),
                format: "%Q".into(),
                ..Default::default()
            },
            WorldClock {
                zone: "UTC".into(),
                format: "%%S".into(),
                ..Default::default()
            },
        ],
        ..CalendarConfig::default()
    };
    let errors = validate_calendar(&cfg);
    assert_eq!(errors.len(), 2);
    assert!(errors[0].contains("%S") && errors[0].contains("configured cadence"));
    assert!(errors[1].contains("invalid strftime"));
    assert_eq!(
        cfg.active_clocks(false)[2].format,
        ClockFormat::Custom("%%S".into())
    );
}

#[test]
fn an_unknown_home_zone_falls_back_to_local() {
    let cfg = CalendarConfig {
        home_zone: "Mars/Olympus_Mons".into(),
        ..CalendarConfig::default()
    };
    assert!(
        cfg.home_zone().is_none(),
        "falls back rather than panicking"
    );
    let ok = CalendarConfig {
        home_zone: "Europe/Berlin".into(),
        ..CalendarConfig::default()
    };
    assert_eq!(ok.home_zone(), Some(chrono_tz::Tz::Europe__Berlin));
}

#[test]
fn the_effective_home_zone_is_the_configured_one_else_the_system_zone() {
    let ok = CalendarConfig {
        home_zone: "Europe/Berlin".into(),
        ..CalendarConfig::default()
    };
    assert_eq!(ok.effective_home_zone(), chrono_tz::Tz::Europe__Berlin);
    assert_eq!(
        CalendarConfig::default().effective_home_zone(),
        crate::calendar::tz::system_zone()
    );
}

#[test]
fn a_miscased_zone_is_accepted_rather_than_reported() {
    // Case is not a mistake worth failing over — the lookup normalizes it.
    let cfg = CalendarConfig {
        clocks: vec![WorldClock {
            zone: "america/new_york".into(),
            ..Default::default()
        }],
        ..CalendarConfig::default()
    };
    assert!(validate_calendar(&cfg).is_empty());
}

#[test]
fn validation_reports_an_unknown_zone_with_a_did_you_mean() {
    // A transposition can't be recovered by substring matching, so this is the
    // case that proves the fuzzy fallback is wired up.
    let cfg = CalendarConfig {
        clocks: vec![WorldClock {
            zone: "America/New_Yrok".into(),
            ..Default::default()
        }],
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    assert_eq!(errs.len(), 1);
    assert!(errs[0].contains("calendar.clocks[0].zone"));
    assert!(
        errs[0].contains("America/New_York"),
        "the fix must be in the message, got: {}",
        errs[0]
    );
}

#[test]
fn validation_requires_the_field_each_provider_actually_needs() {
    let cfg = CalendarConfig {
        accounts: vec![
            account("a", CalendarProviderKind::Ics),
            account("b", CalendarProviderKind::IcsUrl),
            account("c", CalendarProviderKind::CalDav),
            account("d", CalendarProviderKind::Command),
        ],
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    assert_eq!(errs.len(), 4, "one per under-specified account: {errs:?}");
    assert!(errs[0].contains("path"));
    assert!(errs[1].contains("url"));
    assert!(errs[2].contains("url"));
    assert!(errs[3].contains("command"));

    // Fully specified accounts validate clean.
    let ok = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                path: "/tmp/work.ics".into(),
                ..account("a", CalendarProviderKind::Ics)
            },
            CalendarAccount {
                url: "https://example.com/c.ics".into(),
                ..account("b", CalendarProviderKind::IcsUrl)
            },
            CalendarAccount {
                command: vec!["khal-thegn".into()],
                ..account("d", CalendarProviderKind::Command)
            },
        ],
        ..CalendarConfig::default()
    };
    assert!(
        validate_calendar(&ok).is_empty(),
        "{:?}",
        validate_calendar(&ok)
    );
}

#[test]
fn validation_rejects_command_account_with_blank_program() {
    // THE-3349: `command = [""]` used to pass validation and then fail every
    // sync at spawn time with an opaque OS error.
    for argv in [vec![""], vec!["  "], vec!["", "--flag"]] {
        let cfg = CalendarConfig {
            accounts: vec![CalendarAccount {
                command: argv.iter().map(|s| (*s).to_string()).collect(),
                ..account("d", CalendarProviderKind::Command)
            }],
            ..CalendarConfig::default()
        };
        let errs = validate_calendar(&cfg);
        assert_eq!(errs.len(), 1, "{argv:?}: {errs:?}");
        assert!(
            errs[0].contains("command: required for provider \"command\""),
            "{argv:?}: {errs:?}"
        );
    }
}

#[test]
fn validation_rejects_duplicate_and_missing_account_names() {
    // Names are cache keys — two accounts sharing one would clobber each
    // other's rows on every sync.
    let cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                path: "/a.ics".into(),
                ..account("work", CalendarProviderKind::Ics)
            },
            CalendarAccount {
                path: "/b.ics".into(),
                ..account("work", CalendarProviderKind::Ics)
            },
            CalendarAccount {
                path: "/c.ics".into(),
                ..account("", CalendarProviderKind::Ics)
            },
        ],
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    assert!(errs.iter().any(|e| e.contains("duplicate")), "{errs:?}");
    assert!(
        errs.iter().any(|e| e.contains("name: required")),
        "{errs:?}"
    );
}

#[test]
fn validation_rejects_a_malformed_capability_grant() {
    let cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            command: vec!["p".into()],
            capabilities: vec!["run:khal".into(), "justnetwork".into()],
            ..account("p", CalendarProviderKind::Command)
        }],
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    assert_eq!(errs.len(), 1);
    assert!(errs[0].contains("kind:target"), "{}", errs[0]);
}

#[test]
fn validation_rejects_every_grant_the_command_backend_would_drop() {
    // The command backend keeps only grants `Capability::parse` accepts and
    // silently drops the rest, relying on validation to report them.
    let malformed = ["run:", ":khal", ":", "run:dummy-secret\u{7}"];
    let cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            command: vec!["p".into()],
            capabilities: std::iter::once("run:khal")
                .chain(malformed)
                .map(String::from)
                .collect(),
            ..account("p", CalendarProviderKind::Command)
        }],
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    assert_eq!(errs.len(), malformed.len(), "{errs:?}");
    assert!(errs.iter().all(|e| e.contains("kind:target")), "{errs:?}");
    assert!(
        errs.iter()
            .all(|e| e.contains("calendar.accounts[0].capabilities")),
        "{errs:?}"
    );
    assert!(
        errs.iter().all(|e| !e.contains("dummy-secret")),
        "configured capability values must not be reported: {errs:?}"
    );
}

#[test]
fn validation_rejects_a_clock_format_that_would_panic_at_render_time() {
    let cfg = CalendarConfig {
        clocks: vec![WorldClock {
            zone: "UTC".into(),
            format: "%Q".into(),
            ..Default::default()
        }],
        ..CalendarConfig::default()
    };
    let errs = validate_calendar(&cfg);
    assert_eq!(errs.len(), 1);
    assert!(errs[0].contains("calendar.clocks[0].format"), "{}", errs[0]);
}

#[test]
fn provider_and_display_enums_round_trip_their_canonical_strings() {
    for (s, want) in [
        ("none", CalendarProviderKind::None),
        ("ics", CalendarProviderKind::Ics),
        ("ics_url", CalendarProviderKind::IcsUrl),
        ("webcal", CalendarProviderKind::IcsUrl),
        ("url", CalendarProviderKind::IcsUrl),
        ("caldav", CalendarProviderKind::CalDav),
        ("command", CalendarProviderKind::Command),
        ("exec", CalendarProviderKind::Command),
        ("subprocess", CalendarProviderKind::Command),
    ] {
        assert_eq!(
            CalendarProviderKind::from_str_validated(s).unwrap(),
            want,
            "{s}"
        );
    }
    // Canonical strings survive a serialize round trip.
    assert_eq!(CalendarProviderKind::IcsUrl.as_str(), "ics_url");
    assert!(CalendarProviderKind::from_str_validated("nope").is_err());

    for (s, want) in [
        ("auto", WeekStart::Auto),
        ("monday", WeekStart::Monday),
        ("mon", WeekStart::Monday),
        ("sunday", WeekStart::Sunday),
        ("sat", WeekStart::Saturday),
    ] {
        assert_eq!(WeekStart::from_str_validated(s).unwrap(), want, "{s}");
    }
    for (s, want) in [
        ("auto", TimeFormat::Auto),
        ("12", TimeFormat::H12),
        ("12h", TimeFormat::H12),
        ("24", TimeFormat::H24),
        ("h24", TimeFormat::H24),
    ] {
        assert_eq!(TimeFormat::from_str_validated(s).unwrap(), want, "{s}");
    }
}

#[test]
fn display_prefs_translate_to_the_pure_domain_types() {
    let mut c = CalendarConfig::default();
    assert_eq!(c.week_start_pref(), None, "auto defers to the locale");
    assert_eq!(c.twelve_hour_pref(), None);

    c.week_start = WeekStart::Sunday;
    c.time_format = TimeFormat::H12;
    assert_eq!(c.week_start_pref(), Some(chrono::Weekday::Sun));
    assert_eq!(c.twelve_hour_pref(), Some(true));

    c.week_start = WeekStart::Saturday;
    c.time_format = TimeFormat::H24;
    assert_eq!(c.week_start_pref(), Some(chrono::Weekday::Sat));
    assert_eq!(c.twelve_hour_pref(), Some(false));

    c.week_start = WeekStart::Monday;
    assert_eq!(c.week_start_pref(), Some(chrono::Weekday::Mon));
}

#[test]
fn account_identity_and_color_resolution() {
    let a = account("work", CalendarProviderKind::Ics);
    assert_eq!(a.source_id().as_str(), "ics:work");
    assert!(a.hue().is_none(), "no color configured");

    let colored = CalendarAccount {
        color: "Amber".into(),
        ..a.clone()
    };
    assert_eq!(colored.hue(), Some(crate::theme::Hue::Amber));
    let bogus = CalendarAccount {
        color: "chartreuse".into(),
        ..a
    };
    assert!(bogus.hue().is_none(), "an unknown name is not a hue");
}

#[test]
fn default_reminders_come_from_the_table() {
    let c = CalendarConfig::default();
    assert_eq!(
        c.default_reminders(),
        vec![crate::calendar::Reminder { minutes_before: 10 }]
    );
    let none = CalendarConfig {
        reminder_default_mins: vec![],
        ..CalendarConfig::default()
    };
    assert!(none.default_reminders().is_empty());
}

#[test]
fn the_whole_family_round_trips_through_toml() {
    let cfg = CalendarConfig {
        week_start: WeekStart::Sunday,
        home_zone: "Europe/Berlin".into(),
        clocks: vec![WorldClock {
            label: "tokyo".into(),
            zone: "Asia/Tokyo".into(),
            ..Default::default()
        }],
        accounts: vec![CalendarAccount {
            path: "/tmp/work.ics".into(),
            ..account("work", CalendarProviderKind::Ics)
        }],
        ..CalendarConfig::default()
    };
    let s = toml::to_string(&cfg).unwrap();
    let back: CalendarConfig = toml::from_str(&s).unwrap();
    assert_eq!(back.week_start, WeekStart::Sunday);
    assert_eq!(back.home_zone, "Europe/Berlin");
    assert_eq!(back.clocks, cfg.clocks);
    assert_eq!(back.accounts, cfg.accounts);
}

#[test]
fn an_entry_that_omits_enabled_still_counts() {
    // serde container `default` fills missing fields from `Default`, so the
    // common minimal TOML entry must come out enabled.
    let c: WorldClock = toml::from_str(r#"zone = "Asia/Tokyo""#).unwrap();
    assert!(c.enabled);
    let a: CalendarAccount =
        toml::from_str("name = \"work\"\nprovider = \"ics\"\npath = \"/w.ics\"").unwrap();
    assert!(a.enabled);
    assert_eq!(a.provider, CalendarProviderKind::Ics);
    assert_eq!(a.timeout_secs, 20);
}

#[test]
fn calendar_display_labels_warn_without_rejecting_legacy_config() {
    let body = "[[calendar.clocks]]\nzone = 'UTC'\nlabel = \"hostile\\nlabel\"\n";
    let diagnostics = crate::config_validate::validate_diagnostics(body);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("calendar.clocks[0].label")
                && d.severity == crate::config_validate::ValidationSeverity::Warning)
    );
    assert!(crate::config_validate::validate_str(body).is_empty());
    let cfg: CalendarConfig =
        toml::from_str("[[clocks]]\nzone = 'UTC'\nlabel = '👩‍💻 中文'\n").unwrap();
    assert!(display_warnings(&cfg).is_empty());
}

#[test]
fn calendar_display_warns_for_trimmed_control_only_labels() {
    let cfg: CalendarConfig =
        toml::from_str("[[clocks]]\nzone = 'UTC'\nlabel = \"\\n\"\n").unwrap();
    assert_eq!(display_warnings(&cfg).len(), 1);
    assert!(
        validate_calendar(&cfg).is_empty(),
        "display warnings must not become errors"
    );
}

#[test]
fn max_events_is_a_nonzero_bounded_admission_budget() {
    use crate::calendar::admission::{DEFAULT_MAX_EVENTS, MAX_MAX_EVENTS};
    let with = |n| CalendarConfig {
        max_events: n,
        ..CalendarConfig::default()
    };
    assert_eq!(CalendarConfig::default().max_events, DEFAULT_MAX_EVENTS);
    for ok in [1, DEFAULT_MAX_EVENTS, MAX_MAX_EVENTS] {
        assert!(validate_calendar(&with(ok)).is_empty(), "{ok} is valid");
        assert_eq!(with(ok).admission_budget().max_events(), ok);
    }
    // Zero is a safety cap misread as "off" — rejected, never unlimited.
    let zero = validate_calendar(&with(0)).join("\n");
    assert!(zero.contains("calendar.max_events"), "{zero}");
    assert!(zero.contains("0 does not mean unlimited"), "{zero}");
    // A legacy 0 (it used to mean unlimited) runs at the default budget.
    assert_eq!(with(0).admission_budget().max_events(), DEFAULT_MAX_EVENTS);
    // Above the ceiling is rejected and clamped at runtime.
    assert!(!validate_calendar(&with(MAX_MAX_EVENTS + 1)).is_empty());
    assert_eq!(
        with(usize::MAX).admission_budget().max_events(),
        MAX_MAX_EVENTS
    );
}

#[test]
fn horizons_are_bounded_at_admission_and_never_collapse() {
    let max = crate::time_policy::MAX_DURATION_DAYS as u32;
    let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 21).unwrap();
    let defaults = CalendarConfig::default();
    assert!(validate_calendar(&defaults).is_empty());
    assert_eq!(
        defaults.sync_horizon(today).unwrap(),
        (
            today - chrono::Days::new(90),
            today + chrono::Days::new(365)
        )
    );
    let at_max = CalendarConfig {
        horizon_past_days: max,
        horizon_future_days: max,
        ..CalendarConfig::default()
    };
    assert!(validate_calendar(&at_max).is_empty());
    assert!(at_max.sync_horizon(today).is_ok());
    for (past, future, key) in [
        (max + 1, 1, "horizon_past_days"),
        (1, max + 1, "horizon_future_days"),
        (u32::MAX, 1, "horizon_past_days"),
        (1, u32::MAX, "horizon_future_days"),
    ] {
        let cfg = CalendarConfig {
            horizon_past_days: past,
            horizon_future_days: future,
            ..CalendarConfig::default()
        };
        let errors = validate_calendar(&cfg);
        assert!(errors.iter().any(|e| e.contains(key)), "{errors:?}");
        assert!(cfg.sync_horizon(today).is_err());
    }
    // Chrono's own bounds are the backstop when the day count is in range.
    let ok = CalendarConfig::default();
    assert!(ok.sync_horizon(chrono::NaiveDate::MIN).is_err());
    assert!(ok.sync_horizon(chrono::NaiveDate::MAX).is_err());
}

#[test]
fn a_default_reminder_lead_beyond_the_horizon_is_a_validation_error() {
    use crate::calendar::reminders::MAX_LEAD_MINS;
    let ok = CalendarConfig {
        reminder_default_mins: vec![10, MAX_LEAD_MINS],
        ..CalendarConfig::default()
    };
    assert!(validate_calendar(&ok).is_empty());
    let bad = CalendarConfig {
        reminder_default_mins: vec![10, MAX_LEAD_MINS + 1],
        ..CalendarConfig::default()
    };
    let errors = validate_calendar(&bad);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("reminder_default_mins[1]"), "{errors:?}");
}

#[test]
fn a_deprecated_read_only_key_is_accepted_warned_and_ignored() {
    let toml = |line: &str| {
        format!(
            "[[calendar.accounts]]\nname = \"work\"\nprovider = \"ics\"\npath = \"/tmp/work.ics\"\n{line}"
        )
    };
    let plain = crate::config_compat::normalize(&toml("")).unwrap();
    assert!(plain.diagnostics.is_empty(), "{:?}", plain.diagnostics);
    for value in ["true", "false"] {
        let source = toml(&format!("read_only = {value}\n"));
        let normalized = crate::config_compat::normalize(&source).unwrap();
        assert_eq!(normalized.body, plain.body, "the value has no effect");

        let diagnostics = crate::config_validate::validate_diagnostics(&source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].severity,
            crate::config_validate::ValidationSeverity::Warning
        );
        let message = &diagnostics[0].message;
        assert!(
            message.contains("`calendar.accounts[0].read_only`") && message.contains("(line 5"),
            "{message}"
        );
    }
}
