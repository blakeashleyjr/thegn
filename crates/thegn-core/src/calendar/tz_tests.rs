use super::{
    VtzRules, WINDOWS_TZ_ALIASES, nth_weekday, parse_vtz_offset, parse_vtz_yearly_rule,
    resolve_tzid, resolve_zone,
};

#[test]
fn windows_alias_targets_are_valid_iana_zones() {
    for (alias, target) in WINDOWS_TZ_ALIASES {
        assert!(
            resolve_zone(target).is_some(),
            "invalid alias target: {target}"
        );
        assert_eq!(
            resolve_tzid(alias).map(|zone| zone.name()),
            Some(*target),
            "alias does not resolve to its target: {alias}"
        );
    }
}

#[test]
fn resolves_windows_aliases_and_vendor_paths_but_not_unknown_names() {
    assert_eq!(
        resolve_tzid("Eastern Standard Time").map(|zone| zone.name()),
        Some("America/New_York")
    );
    assert_eq!(
        resolve_tzid("W. Europe Standard Time").map(|zone| zone.name()),
        Some("Europe/Berlin")
    );
    assert_eq!(
        resolve_tzid("/mozilla.org/20050126_1/America/New_York").map(|zone| zone.name()),
        Some("America/New_York")
    );
    assert_eq!(resolve_tzid("Nowhere/Land"), None);
    assert_eq!(resolve_tzid("Mars/Olympus_Mons"), None);
}

#[test]
fn vendor_path_tzid_resolution_is_linear_in_hostile_input() {
    // The suffix search only needs IANA-depth candidates; this pins the
    // depth assumption the bound relies on.
    assert!(
        chrono_tz::TZ_VARIANTS
            .iter()
            .all(|zone| zone.name().split('/').count() <= super::MAX_IANA_SEGMENTS)
    );
    // A remote feed controls the TZID parameter on DTSTART/DTEND up to the
    // 1 MiB line cap. Rebuilding every suffix of a slash-dense path made
    // this quadratic: hundreds of gigabytes of copying for one property.
    let hostile = format!("/{}America/New_York", "x/".repeat(400_000));
    let started = std::time::Instant::now();
    assert_eq!(
        resolve_tzid(&hostile).map(|zone| zone.name()),
        Some("America/New_York")
    );
    let unknown = format!("/{}Nowhere", "x/".repeat(400_000));
    assert_eq!(resolve_tzid(&unknown), None);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "vendor TZID resolution took {:?}",
        started.elapsed()
    );
    assert_eq!(
        resolve_tzid("/vendor/America/Argentina/Buenos_Aires").map(|zone| zone.name()),
        Some("America/Argentina/Buenos_Aires")
    );
}

#[test]
fn no_iana_zone_name_exceeds_the_vendor_suffix_bound() {
    use super::MAX_IANA_SEGMENTS;

    for zone in chrono_tz::TZ_VARIANTS {
        assert!(
            zone.name().split('/').count() <= MAX_IANA_SEGMENTS,
            "{} has more segments than the vendor-path probe considers",
            zone.name()
        );
    }
}

#[test]
fn vendor_path_probes_stay_bounded_for_long_prefixes() {
    use super::vendor_path_candidates;

    // A hostile TZID parameter with thousands of segments used to be probed
    // once per segment, each probe joining the tail and sweeping every zone.
    let long = format!("/{}America/Argentina/Buenos_Aires", "x/".repeat(4_000));
    let candidates = vendor_path_candidates(&long);
    assert_eq!(
        candidates,
        ["America/Argentina/Buenos_Aires", "Argentina/Buenos_Aires"]
    );
    assert_eq!(
        resolve_tzid(&long).map(|zone| zone.name()),
        Some("America/Argentina/Buenos_Aires")
    );
    assert_eq!(resolve_tzid(&format!("/{}", "x/".repeat(4_000))), None);
}

#[test]
fn vendor_path_candidates_match_the_unbounded_suffix_walk() {
    use super::{MAX_IANA_SEGMENTS, vendor_path_candidates};

    // The previous implementation, minus suffixes no IANA name can match.
    fn reference(name: &str) -> Vec<String> {
        let parts: Vec<&str> = name.trim_start_matches('/').split('/').collect();
        (0..parts.len().saturating_sub(1))
            .map(|start| parts[start..].join("/"))
            .filter(|candidate| candidate.split('/').count() <= MAX_IANA_SEGMENTS)
            .collect()
    }

    for name in [
        "/",
        "/UTC",
        "//UTC",
        "/America/New_York",
        "///America/New_York",
        "/mozilla.org/20050126_1/America/New_York",
        "/a//b/c",
        "/a/b/",
        "/citadel.org/20190101_1/America/Argentina/Buenos_Aires",
    ] {
        assert_eq!(vendor_path_candidates(name), reference(name), "{name:?}");
    }
}

#[test]
fn same_zone_compares_resolved_zones_and_falls_back_to_exact_strings() {
    use super::TzRef;

    let canonical = TzRef::new("America/New_York");
    assert!(canonical.same_zone(&TzRef::new("america/new_york")));
    assert!(!canonical.same_zone(&TzRef::new("America/Chicago")));
    assert!(TzRef::new("Vendor/Opaque").same_zone(&TzRef::new("Vendor/Opaque")));
    assert!(!TzRef::new("Vendor/Opaque").same_zone(&TzRef::new("vendor/opaque")));
    assert!(TzRef::new("").same_zone(&TzRef::new("")));
}

#[test]
fn vtimezone_offset_and_yearly_rule_parsers_are_strict_and_bounded() {
    assert_eq!(parse_vtz_offset("+0530"), Some(19_800));
    assert_eq!(parse_vtz_offset("-0330"), Some(-12_600));
    assert_eq!(parse_vtz_offset("+0000"), Some(0));
    assert_eq!(parse_vtz_offset("+000000"), Some(0));
    assert_eq!(parse_vtz_offset("+053000"), Some(19_800));
    assert_eq!(parse_vtz_offset("+001932"), Some(1_172));
    assert_eq!(parse_vtz_offset("-001932"), Some(-1_172));
    for invalid in [
        "+05:30",
        "+05300",
        "+053060",
        "-0000",
        "-000000",
        "+2400",
        "+0060",
        "0530",
        "+05300000",
        "+0x1932",
    ] {
        assert_eq!(parse_vtz_offset(invalid), None, "accepted {invalid}");
    }
    assert_eq!(
        parse_vtz_yearly_rule("FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU"),
        Some((10, -1, chrono::Weekday::Sun, None))
    );
    assert_eq!(
        parse_vtz_yearly_rule("FREQ=YEARLY;BYMONTH=3;BYDAY=2SU;UNTIL=20301231T000000"),
        Some((
            3,
            2,
            chrono::Weekday::Sun,
            Some(
                chrono::NaiveDate::from_ymd_opt(2030, 12, 31)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        ))
    );
    for invalid in [
        "FREQ=MONTHLY;BYMONTH=3;BYDAY=-1SU",
        "FREQ=YEARLY;BYMONTH=3,4;BYDAY=-1SU",
        "FREQ=YEARLY;BYMONTH=3;BYDAY=SU",
        "FREQ=YEARLY;BYMONTH=3;BYDAY=6SU",
        "FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU;COUNT=3",
    ] {
        assert_eq!(parse_vtz_yearly_rule(invalid), None, "accepted {invalid}");
    }
}

#[test]
fn vtimezone_rules_evaluate_nth_weekday_onsets_and_prefer_the_default_zone() {
    let standard = VtzRules::observance(
        "19701025T030000",
        "+0200",
        "+0100",
        Some("FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU"),
        false,
    )
    .unwrap();
    let daylight = VtzRules::observance(
        "19700329T020000",
        "+0100",
        "+0200",
        Some("FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU"),
        false,
    )
    .unwrap();
    let rules = VtzRules::new(vec![daylight, standard]).unwrap();
    assert_eq!(
        rules.match_zone(2025, Some(chrono_tz::Europe::Berlin)),
        Some(chrono_tz::Europe::Berlin)
    );
    assert_eq!(
        rules.match_zone(2025, Some(chrono_tz::Europe::Paris)),
        Some(chrono_tz::Europe::Paris)
    );
    let fixed = VtzRules::new(vec![
        VtzRules::observance("20250101T000000", "+0000", "+0000", None, false).unwrap(),
    ])
    .unwrap();
    assert_eq!(fixed.match_zone(2025, None), Some(chrono_tz::Etc::GMT));
    assert_eq!(
        nth_weekday(2025, 10, -1, chrono::Weekday::Sun).unwrap(),
        chrono::NaiveDate::from_ymd_opt(2025, 10, 26).unwrap()
    );
    assert_eq!(
        nth_weekday(2025, 3, 2, chrono::Weekday::Sun).unwrap(),
        chrono::NaiveDate::from_ymd_opt(2025, 3, 9).unwrap()
    );
    assert!(VtzRules::new(Vec::new()).is_none());
    assert!(
        VtzRules::new(
            (0..9)
                .map(
                    |_| VtzRules::observance("20250101T000000", "+0000", "+0000", None, false)
                        .unwrap()
                )
                .collect()
        )
        .is_none()
    );
    assert!(VtzRules::observance("20250101T000000", "+0000", "+0000", None, true).is_none());
}

#[test]
fn old_one_shot_onset_does_not_override_preferred_zone_history() {
    let rules = VtzRules::new(vec![
        VtzRules::observance("16010101T000000", "+0400", "+0400", None, false).unwrap(),
    ])
    .unwrap();
    assert_eq!(
        rules.match_zone(2025, Some(chrono_tz::Asia::Dubai)),
        Some(chrono_tz::Asia::Dubai)
    );
}
