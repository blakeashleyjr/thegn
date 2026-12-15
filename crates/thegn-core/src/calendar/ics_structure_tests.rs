use super::*;
use crate::calendar::AdmissionPool;
use crate::calendar::validate::EventDefect;

#[test]
fn recurrence_id_parses_for_overrides_and_keeps_the_master() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\n\
UID:standup@x\n\
DTSTART;TZID=Europe/Berlin:20261012T090000\n\
DTEND;TZID=Europe/Berlin:20261012T093000\n\
RRULE:FREQ=DAILY;COUNT=5\n\
END:VEVENT\n\
BEGIN:VEVENT\n\
UID:standup@x\n\
RECURRENCE-ID;TZID=Europe/Berlin:20261013T090000\n\
DTSTART;TZID=Europe/Berlin:20261013T110000\n\
DTEND;TZID=Europe/Berlin:20261013T113000\n\
END:VEVENT\n\
BEGIN:VEVENT\n\
UID:standup@x\n\
RECURRENCE-ID;VALUE=DATE:20261014\n\
DTSTART;VALUE=DATE:20261014\n\
DTEND;VALUE=DATE:20261015\n\
END:VEVENT\n\
END:VCALENDAR";
    let events = parse_ics(input, "UTC");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].recurrence_id, None);
    assert_eq!(events[0].recurrence_key(), "");
    assert_eq!(events[0].id().as_str(), "/standup@x");
    assert_eq!(events[1].recurrence_key(), "20261013T070000Z");
    assert_eq!(events[2].recurrence_key(), "20261014");
    assert!(events[1].recurrence_id.is_some());
    assert!(events[2].recurrence_id.is_some());
    assert_ne!(events[0].id(), events[1].id());
    assert_ne!(events[0].id(), events[2].id());
    assert_ne!(events[1].id(), events[2].id());
}

#[test]
fn duplicate_recurrence_id_quarantines_vevent() {
    let input = one_event(
        "UID:x\nDTSTART:20261012T090000Z\nRECURRENCE-ID:20261012T090000Z\nRECURRENCE-ID:20261013T090000Z",
    );
    assert!(parse_ics(&input, "UTC").is_empty());

    let positive_control =
        one_event("UID:x\nDTSTART:20261012T090000Z\nRECURRENCE-ID:20261012T090000Z");
    let events = parse_ics(&positive_control, "UTC");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].recurrence_key(), "20261012T090000Z");
}

fn parse_report(input: &str) -> (Vec<CalEvent>, IcsReport) {
    let mut meter = AdmissionMeter::isolated(AdmissionBudget::default());
    let mut events = Vec::new();
    let mut report = IcsReport::default();
    parse_ics_window_reported(
        input,
        "UTC",
        None,
        &mut meter,
        &mut events,
        || Ok(()),
        &mut report,
    )
    .unwrap();
    (events, report)
}

fn parse_report_window(
    input: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> (Vec<CalEvent>, IcsReport) {
    let mut meter = AdmissionMeter::isolated(AdmissionBudget::default());
    let mut events = Vec::new();
    let mut report = IcsReport::default();
    parse_ics_window_reported(
        input,
        "UTC",
        Some((from, to)),
        &mut meter,
        &mut events,
        || Ok(()),
        &mut report,
    )
    .unwrap();
    (events, report)
}

fn assert_legacy_matches(input: &str, events: &[CalEvent]) {
    assert_eq!(parse_ics(input, "UTC").as_slice(), events);
}

fn one_event(properties: &str) -> String {
    format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\n{properties}\nEND:VEVENT\nEND:VCALENDAR")
}

#[test]
fn transp_transparent_parses_as_free() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nTRANSP:TRANSPARENT");
    let (events, report) = parse_report(&input);
    assert_eq!(events[0].busy, Busy::Free);
    assert!(report.diagnostics().is_empty());
    assert_legacy_matches(&input, &events);
}

#[test]
fn transp_lowercase_and_padded_values_are_accepted() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nTRANSP: transparent ");
    let (events, report) = parse_report(&input);
    assert_eq!(events[0].busy, Busy::Free);
    assert!(report.diagnostics().is_empty());
}

#[test]
fn transp_invalid_value_is_diagnosed_and_stays_busy() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nTRANSP:MAYBE");
    let (events, report) = parse_report(&input);
    assert_eq!(events[0].busy, Busy::Busy);
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
}

// Positive control: RFC 5545's absent default and explicit OPAQUE are busy.
#[test]
fn transp_opaque_and_absent_are_busy() {
    for properties in [
        "UID:opaque\nDTSTART;VALUE=DATE:20261012\nTRANSP:OPAQUE",
        "UID:absent\nDTSTART;VALUE=DATE:20261012",
    ] {
        let (events, report) = parse_report(&one_event(properties));
        assert_eq!(events[0].busy, Busy::Busy);
        assert!(report.diagnostics().is_empty());
    }
}

#[test]
fn transp_duplicate_is_reported_as_a_duplicate_property() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nTRANSP:TRANSPARENT\nTRANSP:OPAQUE");
    let (events, report) = parse_report(&input);
    assert_eq!(events[0].busy, Busy::Busy);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::DuplicateProperty("TRANSP"))
    );
}

#[test]
fn clean_calendar_has_no_diagnostics_and_preserves_legacy_events() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nSUMMARY:feed");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(report.overflow(), 0);
    assert!(!report.is_document_failure());
    assert_eq!(events.len(), 1);
    assert_legacy_matches(&input, &events);
}

#[test]
fn valid_empty_calendar_is_clean() {
    let input = "BEGIN:VCALENDAR\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(events.is_empty());
    assert!(report.diagnostics().is_empty());
    assert!(!report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn named_extension_component_is_matched_and_skipped() {
    let input = one_event(
        "DTSTART;VALUE=DATE:20261012\nBEGIN:X-PROVIDER-COMPONENT\nX-PROVIDER-DATA:ignored\nEND:X-PROVIDER-COMPONENT",
    );
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(events.len(), 1);
    assert_legacy_matches(&input, &events);
}

#[test]
fn malformed_line_is_reported_inside_component() {
    let input = one_event("DTSTART;VALUE=DATE:20261012\nno-colon");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::MalformedLine));
    assert_legacy_matches(&input, &events);
}

#[test]
fn blank_line_inside_event_is_ignored_without_diagnostic() {
    let input = one_event("DTSTART;VALUE=DATE:20261012\n\nSUMMARY:feed");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(events.len(), 1);
    assert_legacy_matches(&input, &events);
}

#[test]
fn trigger_in_nested_extension_is_not_a_reminder() {
    let input = one_event(
        "DTSTART;VALUE=DATE:20261012\nBEGIN:VALARM\nBEGIN:X-CHILD\nTRIGGER:-PT5M\nEND:X-CHILD\nEND:VALARM",
    );
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(events.len(), 1);
    assert!(events[0].reminders.is_empty());
    assert_legacy_matches(&input, &events);
}

#[test]
fn oversized_trigger_in_nested_extension_is_skipped() {
    let trigger = format!("TRIGGER:{}", "-".repeat(MAX_LINE_BYTES));
    let input = one_event(&format!(
        "DTSTART;VALUE=DATE:20261012\nBEGIN:VALARM\nBEGIN:X-CHILD\n{trigger}\nEND:X-CHILD\nEND:VALARM"
    ));
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(events.len(), 1);
    assert!(events[0].reminders.is_empty());
    assert_legacy_matches(&input, &events);
}

#[test]
fn mismatched_end_is_document_failure() {
    let input = "BEGIN:VCALENDAR\nEND:VTODO\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::MismatchedEnd));
    assert!(report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn event_end_with_open_child_reports_unclosed_child() {
    let input = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nDTSTART;VALUE=DATE:20261012\nBEGIN:VALARM\nEND:VEVENT\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::UnclosedChild));
    assert!(report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn unclosed_alarm_does_not_accumulate_across_events() {
    let events_input = (1..=20)
        .map(|day| {
            format!(
                "BEGIN:VEVENT\nUID:{day}\nDTSTART;VALUE=DATE:202610{day:02}\nBEGIN:VALARM\nEND:VEVENT"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let input = format!("BEGIN:VCALENDAR\n{events_input}\nEND:VCALENDAR");
    let (events, report) = parse_report(&input);
    assert_eq!(events.len(), 20);
    assert_eq!(
        report
            .diagnostics()
            .iter()
            .filter(|diagnostic| **diagnostic == IcsDiagnostic::UnclosedChild)
            .count(),
        20
    );
    assert_legacy_matches(&input, &events);
}

#[test]
fn nested_event_is_document_failure() {
    let input = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nDTSTART;VALUE=DATE:20261012\nBEGIN:VEVENT\nDTSTART;VALUE=DATE:20261013\nEND:VEVENT\nEND:VEVENT\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::NestedEvent));
    assert!(report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn event_without_start_is_reported() {
    let input = one_event("SUMMARY:no start");
    let (events, report) = parse_report(&input);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::EventWithoutStart)
    );
    assert_legacy_matches(&input, &events);
}

#[test]
fn invalid_typed_event_value_is_reported() {
    let input = one_event("DTSTART;VALUE=DATE:not-a-date");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
fn duplicate_singleton_property_is_reported() {
    let input = one_event("UID:first\nDTSTART;VALUE=DATE:20261012\nSUMMARY:first\nSUMMARY:second");
    let (events, report) = parse_report(&input);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::DuplicateProperty("SUMMARY"))
    );
    assert_eq!(events.len(), 1);
    assert_legacy_matches(&input, &events);
}

#[test]
fn duplicate_shape_singletons_quarantine_the_event() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDTSTART;VALUE=DATE:20261020");
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::DuplicateProperty("DTSTART"))
    );
    assert_legacy_matches(&input, &events);
}

#[test]
fn cancel_only_override_hides_one_occurrence() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\n\
UID:s\n\
DTSTART:20261012T090000Z\n\
DTEND:20261012T100000Z\n\
RRULE:FREQ=DAILY;COUNT=5\n\
END:VEVENT\n\
BEGIN:VEVENT\n\
UID:s\n\
RECURRENCE-ID:20261013T090000Z\n\
STATUS:CANCELLED\n\
SEQUENCE:1\n\
END:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 2);
    let override_event = &events[1];
    assert_eq!(override_event.status, EventStatus::Cancelled);
    assert_eq!(override_event.sequence, Some(1));
    assert_eq!(
        override_event.recurrence_id.as_ref(),
        Some(&override_event.start)
    );
    assert_eq!(report.cancellations().len(), 1);
    assert_eq!(report.cancellations()[0].uid, "s");
    assert_eq!(report.cancellations()[0].recurrence_id, override_event.recurrence_id);
    assert_eq!(report.cancellations()[0].sequence, Some(1));
    assert!(
        !report
            .diagnostics()
            .contains(&IcsDiagnostic::EventWithoutStart)
    );
    let expanded = crate::calendar::expand_calendar(
        &events,
        NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(),
        NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(),
        chrono_tz::UTC,
    )
    .unwrap();
    assert_eq!(expanded.occurrences.len(), 4);
    assert!(
        !expanded
            .by_date
            .contains_key(&NaiveDate::from_ymd_opt(2026, 10, 13).unwrap())
    );
}

#[test]
fn cancel_only_master_removes_the_series() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\n\
UID:s\nSEQUENCE:0\nDTSTART:20261012T090000Z\nEND:VEVENT\n\
BEGIN:VEVENT\n\
UID:s\nRECURRENCE-ID:20261013T090000Z\nDTSTART:20261013T110000Z\nEND:VEVENT\n\
BEGIN:VEVENT\n\
UID:s\nSTATUS:CANCELLED\nSEQUENCE:1\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(events.is_empty());
    assert_eq!(report.cancelled_uids(), &[String::from("s")]);
    assert_eq!(report.cancellations().len(), 1);
    assert_eq!(report.cancellations()[0].uid, "s");
    assert_eq!(report.cancellations()[0].recurrence_id, None);
    assert_eq!(report.cancellations()[0].sequence, Some(1));
}

#[test]
fn cancel_tombstone_without_sequence_removes_a_sequence_less_series() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nDTSTART:20261012T090000Z\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nSTATUS:CANCELLED\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(events.is_empty());
    assert_eq!(report.cancelled_uids(), &[String::from("s")]);
    assert_eq!(report.cancellations()[0].sequence, None);
}

#[test]
fn cancel_stale_tombstone_is_ignored() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nSEQUENCE:3\nDTSTART:20261012T090000Z\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nSTATUS:CANCELLED\nSEQUENCE:2\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert!(report.cancelled_uids().is_empty());
    assert!(report.cancellations().is_empty());
}

#[test]
fn cancel_stale_override_cancellation_is_ignored() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261013T090000Z\nDTSTART:20261013T110000Z\nSEQUENCE:2\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261013T090000Z\nSTATUS:CANCELLED\nSEQUENCE:1\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].status, EventStatus::Confirmed);
    assert!(
        !report
            .diagnostics()
            .contains(&IcsDiagnostic::EventWithoutStart)
    );
}

#[test]
fn cancel_newer_override_cancellation_wins() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261013T090000Z\nDTSTART:20261013T110000Z\nSEQUENCE:1\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261013T090000Z\nSTATUS:CANCELLED\nSEQUENCE:2\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, _) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].status, EventStatus::Cancelled);
    assert_eq!(events[0].sequence, Some(2));
}

#[test]
fn windowed_moved_override_keeps_newer_bodyless_cancellation() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261008T090000Z\nDTSTART:20261012T110000Z\nSEQUENCE:1\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261008T090000Z\nSTATUS:CANCELLED\nSEQUENCE:2\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report_window(
        input,
        NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(),
        NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(),
    );
    assert_eq!(events.len(), 1, "windowed event output keeps its old admission rule");
    assert_eq!(report.cancellations().len(), 1);
    assert_eq!(report.cancellations()[0].recurrence_id, events[0].recurrence_id);
    assert_eq!(report.cancellations()[0].sequence, Some(2));
}

#[test]
fn windowed_full_cancellation_uses_recurrence_identity_not_start() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261012T090000Z\nDTSTART:20261020T090000Z\nSTATUS:CANCELLED\nSEQUENCE:4\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report_window(
        input,
        NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(),
        NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(),
    );
    assert!(events.is_empty());
    assert_eq!(report.cancellations().len(), 1);
    assert_eq!(report.cancellations()[0].sequence, Some(4));
    assert_eq!(
        report.cancellations()[0]
            .recurrence_id
            .as_ref()
            .map(ics_key)
            .as_deref(),
        Some("2026-10-12T09:00:00+00:00")
    );
}

#[test]
fn full_cancellation_without_source_uid_keeps_fallback_event_but_no_target() {
    let input = one_event("DTSTART:20261012T090000Z\nSUMMARY:no source uid\nSTATUS:CANCELLED");
    let (events, report) = parse_report(&input);
    assert_eq!(events.len(), 1);
    assert!(!events[0].uid.is_empty());
    assert!(report.cancellations().is_empty());
}

#[test]
fn tied_bodyless_masters_preserve_missing_and_explicit_zero_revisions() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nSTATUS:CANCELLED\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nSTATUS:CANCELLED\nSEQUENCE:0\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(events.is_empty());
    assert_eq!(report.cancelled_uids(), &[String::from("s")]);
    assert_eq!(report.cancellations().len(), 2);
    assert_eq!(report.cancellations()[0].sequence, None);
    assert_eq!(report.cancellations()[1].sequence, Some(0));
}

#[test]
fn cancellation_report_bytes_are_reserved_before_records_are_cloned() {
    let uid = "s";
    let initial_bytes =
        2 * std::mem::size_of::<CalEvent>() + uid.len() + ENTRY_OVERHEAD + uid.len();
    let report_bytes = std::mem::size_of::<IcsCancellation>() + uid.len();
    let pool = AdmissionPool::new(10, initial_bytes + report_bytes - 1);
    let mut meter = AdmissionMeter::new(AdmissionBudget::default(), pool.clone());
    let mut events = Vec::new();
    let mut report = IcsReport::default();
    let result = parse_ics_window_reported(
        "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nSTATUS:CANCELLED\nEND:VEVENT\nEND:VCALENDAR",
        "UTC",
        None,
        &mut meter,
        &mut events,
        || Ok(()),
        &mut report,
    );
    assert_eq!(result.unwrap_err().limit, AdmissionLimit::GlobalBytes);
    assert!(report.cancellations().is_empty());
}

#[test]
fn tied_revisions_keep_both_components_and_report_the_cancellation() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261013T090000Z\nDTSTART:20261013T110000Z\nSEQUENCE:2\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20261013T090000Z\nSTATUS:CANCELLED\nSEQUENCE:2\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 2, "ties preserve in-document components");
    assert!(events.iter().all(|event| event.sequence == Some(2)));
    assert_eq!(report.cancellations().len(), 1);
    assert_eq!(report.cancellations()[0].sequence, Some(2));
    assert!(report.cancellations()[0].recurrence_id.is_some());
}

#[test]
fn cancellation_revisions_are_scoped_to_each_component_uid() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:active\nSEQUENCE:4\nDTSTART:20261012T090000Z\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:cancelled\nSTATUS:CANCELLED\nSEQUENCE:5\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].uid, "active");
    assert_eq!(events[0].sequence, Some(4));
    assert_eq!(report.cancellations().len(), 1);
    assert_eq!(report.cancellations()[0].uid, "cancelled");
    assert_eq!(report.cancellations()[0].sequence, Some(5));
    assert_eq!(events[0].sequence, Some(2));
}

#[test]
fn cancel_tombstone_only_touches_its_uid() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:a\nSTATUS:CANCELLED\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:b\nDTSTART:20261012T090000Z\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].uid, "b");
    assert_eq!(report.cancelled_uids(), &[String::from("a")]);
}

#[test]
fn cancel_invalid_sequence_is_reported() {
    let input = one_event("UID:s\nDTSTART:20261012T090000Z\nSEQUENCE:x");
    let (events, report) = parse_report(&input);
    assert_eq!(events.len(), 1);
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
}

#[test]
fn cancel_duplicate_sequence_is_reported_without_quarantining() {
    let input = one_event("UID:s\nDTSTART:20261012T090000Z\nSEQUENCE:1\nSEQUENCE:2");
    let (events, report) = parse_report(&input);
    assert_eq!(events.len(), 1);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::DuplicateProperty("SEQUENCE"))
    );
}

// Positive control: a cancellation without UID remains an invalid start-less event.
#[test]
fn cancel_without_uid_still_reports_missing_start() {
    let (events, report) = parse_report(&one_event("STATUS:CANCELLED"));
    assert!(events.is_empty());
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::EventWithoutStart)
    );
}

// Positive control: equal, absent sequences keep both same-key components.
#[test]
fn cancel_equal_sequence_duplicates_are_unchanged() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\nUID:s\nDTSTART:20261012T090000Z\nSUMMARY:first\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:s\nDTSTART:20261012T090000Z\nSUMMARY:second\nEND:VEVENT\n\
END:VCALENDAR";
    let (events, _) = parse_report(input);
    assert_eq!(events.len(), 2);
}

#[test]
fn equal_sequence_components_have_stable_order_when_reversed() {
    let first = "BEGIN:VEVENT\nUID:s\nDTSTART:20261012T090000Z\nSUMMARY:first\nEND:VEVENT\n";
    let second = "BEGIN:VEVENT\nUID:s\nDTSTART:20261012T090000Z\nSUMMARY:second\nEND:VEVENT\n";
    let parse = |components: &str| {
        parse_report(&format!("BEGIN:VCALENDAR\n{components}END:VCALENDAR"))
            .0
            .into_iter()
            .map(|event| event.title)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        parse(&format!("{first}{second}")),
        parse(&format!("{second}{first}"))
    );
}

#[test]
fn invalid_dtend_quarantines_instead_of_defaulting() {
    let input = one_event("UID:x\nDTSTART:20261012T090000Z\nDTEND:garbage");
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
fn invalid_duration_quarantines_instead_of_defaulting() {
    let input = one_event("UID:x\nDTSTART:20261012T090000Z\nDURATION:bogus");
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
fn duration_parser_accepts_rfc_units_and_rejects_malformed_or_overflowing_values() {
    assert_eq!(parse_duration("+P1W"), Some(chrono::Duration::days(7)));
    assert_eq!(
        parse_duration("P1DT2H3M4S"),
        Some(chrono::Duration::seconds(93_784))
    );
    assert_eq!(
        parse_duration("-PT30S"),
        Some(chrono::Duration::seconds(-30))
    );
    for invalid in [
        "",
        "P",
        "P1",
        "P1DT",
        "PT",
        "P1D1D",
        "P1WD",
        "PT1M1H",
        "P1DT1HT1M",
    ] {
        assert!(parse_duration(invalid).is_none(), "accepted {invalid:?}");
    }
    assert!(parse_duration("PT9223372036854775807S").is_none());
}

#[test]
fn invalid_rrule_quarantines_instead_of_becoming_one_off() {
    let input = one_event("UID:x\nDTSTART:20261012T090000Z\nRRULE:FREQ=DAILY;INTERVAL=0");
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
fn invalid_exdate_member_quarantines_instead_of_reappearing() {
    let input = one_event(
        "UID:x\nDTSTART:20261012T090000Z\nRRULE:FREQ=DAILY\nEXDATE:20261013T090000Z,nonsense",
    );
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
fn empty_exdate_members_are_skipped() {
    for exdate in ["20261013T090000Z,", ",20261013T090000Z,,", ""] {
        let input = one_event(&format!(
            "UID:x\nDTSTART:20261012T090000Z\nRRULE:FREQ=DAILY\nEXDATE:{exdate}"
        ));
        let (events, report) = parse_report(&input);
        assert_eq!(events.len(), 1, "EXDATE {exdate:?}");
        assert!(
            !report.diagnostics().contains(&IcsDiagnostic::InvalidEvent),
            "EXDATE {exdate:?}"
        );
    }
}

#[test]
// positive control: passes on main too
fn conflicting_repeated_timezone_parameter_quarantines_event() {
    let input =
        one_event("UID:x\nDTSTART;TZID=America/New_York;TZID=Europe/London:20261012T090000");
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(report.diagnostics().contains(&IcsDiagnostic::MalformedLine));
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
// positive control: passes on main too
fn identical_repeated_timezone_parameter_is_accepted() {
    let line = parse_line("DTSTART;TZID=Europe/London;TZID=Europe/London:20261012T090000");
    assert!(line.is_some());
    assert_eq!(
        line.and_then(|line| line.param("TZID").map(str::to_string)),
        Some("Europe/London".to_string())
    );
}

#[test]
fn param_cardinality_repeated_member_keeps_both() {
    let line =
        parse_line(r#"ATTENDEE;MEMBER="mailto:a@x";MEMBER="mailto:b@x":mailto:c@x"#).unwrap();
    assert_eq!(line.param_values("MEMBER"), ["mailto:a@x", "mailto:b@x"]);
}

#[test]
fn param_cardinality_comma_delegated_to_is_two_members() {
    let line = parse_line(r#"ATTENDEE;DELEGATED-TO="mailto:a@x","mailto:b@x":mailto:c@x"#).unwrap();
    assert_eq!(
        line.param_values("DELEGATED-TO"),
        ["mailto:a@x", "mailto:b@x"]
    );
    assert_eq!(line.param("DELEGATED-TO"), None);
}

#[test]
fn param_cardinality_quoted_comma_is_one_member() {
    let line = parse_line(r#"ATTENDEE;MEMBER="mailto:a,b@x":mailto:c@x"#).unwrap();
    assert_eq!(line.param_values("MEMBER"), ["mailto:a,b@x"]);
}

#[test]
fn param_cardinality_conflicting_singleton_repeat_rejects_the_line() {
    assert!(parse_line("TRIGGER;RELATED=START;RELATED=END:-PT15M").is_none());
    assert!(parse_line("ATTENDEE;ROLE=CHAIR;ROLE=OPT-PARTICIPANT:mailto:a@x").is_none());

    let input = one_event(
        "UID:x\nDTSTART:20261012T090000Z\nBEGIN:VALARM\nTRIGGER;RELATED=START;RELATED=END:-PT15M\nEND:VALARM",
    );
    let (_, report) = parse_report(&input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::MalformedLine));
}

#[test]
fn param_cardinality_identical_singleton_repeat_is_kept_once() {
    let line = parse_line("ATTENDEE;CN=A;CN=A:mailto:a@x").unwrap();
    assert_eq!(line.param_values("CN"), ["A"]);
    assert_eq!(line.param("CN"), Some("A"));
}

#[test]
fn param_cardinality_unknown_x_param_accumulates() {
    let line = parse_line("ATTENDEE;X-TAG=a;X-TAG=b:mailto:a@x").unwrap();
    assert_eq!(line.param_values("X-TAG"), ["a", "b"]);
}

#[test]
fn param_cardinality_multi_member_tzid_is_rejected() {
    assert!(parse_line("DTSTART;TZID=Europe/London,Europe/Paris:20261012T090000").is_none());
}

#[test]
fn param_cardinality_multi_member_related_is_rejected() {
    assert!(parse_line("TRIGGER;RELATED=START,END:-PT15M").is_none());
}

#[test]
fn param_cardinality_value_date_and_tzid_still_parse() {
    let date_input = one_event("UID:date\nDTSTART;VALUE=DATE:20261012");
    let (date_events, date_report) = parse_report(&date_input);
    assert_eq!(date_events.len(), 1);
    assert_eq!(
        date_events[0].start,
        EventTime::Date {
            date: chrono::NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(),
        }
    );
    assert!(date_report.diagnostics().is_empty());

    let zoned_input = one_event("UID:zoned\nDTSTART;TZID=Europe/Berlin:20261012T090000");
    let (zoned_events, zoned_report) = parse_report(&zoned_input);
    assert_eq!(zoned_events.len(), 1);
    assert_eq!(
        zoned_events[0].start,
        EventTime::Zoned {
            local: chrono::NaiveDate::from_ymd_opt(2026, 10, 12)
                .unwrap()
                .and_hms_opt(9, 0, 0)
                .unwrap(),
            zone: super::super::TzRef::new("Europe/Berlin"),
        }
    );
    assert!(zoned_report.diagnostics().is_empty());
}

#[test]
fn malformed_shape_property_quarantines_only_its_event() {
    let input = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:bad\nDTSTART;VALUE=DATE:20261012\nRRULE;broken\nEND:VEVENT\nBEGIN:VEVENT\nUID:good\nDTSTART;VALUE=DATE:20261013\nEND:VEVENT\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].uid, "good");
    assert!(report.diagnostics().contains(&IcsDiagnostic::MalformedLine));
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert!(!report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn singleton_property_set_is_recognized() {
    let input = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:x\nSUMMARY:s\nDESCRIPTION:d\nLOCATION:l\nURL:https://example.test\nSTATUS:CONFIRMED\nDTSTART;VALUE=DATE:20261012\nDTEND;VALUE=DATE:20261013\nORGANIZER:mailto:a@example.test\nLAST-MODIFIED:20261012T000000Z\nDTSTAMP:20261012T000000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:y\nDTSTART;VALUE=DATE:20261013\nDURATION:P1D\nEND:VEVENT\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(events.len(), 2);
    assert_legacy_matches(input, &events);
}

#[test]
fn all_day_duration_adds_its_full_number_of_days() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDURATION:P3D");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().is_empty());
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].end,
        EventTime::Date {
            date: NaiveDate::from_ymd_opt(2026, 10, 15).unwrap()
        }
    );
    assert_legacy_matches(&input, &events);
}

#[test]
fn non_day_all_day_duration_is_reported_and_uses_one_day_default() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDURATION:PT1H");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].end,
        EventTime::Date {
            date: NaiveDate::from_ymd_opt(2026, 10, 13).unwrap()
        }
    );
    assert_legacy_matches(&input, &events);
}

#[test]
fn dtend_and_duration_together_are_reported_and_dropped() {
    let input =
        one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDTEND;VALUE=DATE:20261013\nDURATION:P1D");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_eq!(
        report
            .diagnostics()
            .iter()
            .filter(|diagnostic| **diagnostic == IcsDiagnostic::InvalidEvent)
            .count(),
        1
    );
    assert!(events.is_empty());
    assert_legacy_matches(&input, &events);
}

#[test]
fn date_start_with_timed_end_is_reported_and_dropped() {
    let input = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDTEND:20261012T100000Z");
    let (events, report) = parse_report(&input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert!(events.is_empty());
    assert_legacy_matches(&input, &events);
}

#[test]
fn rejected_events_record_their_defect() {
    let mixed = one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDTEND:20261012T100000Z");
    let (events, report) = parse_report(&mixed);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::RejectedEvent(EventDefect::MixedShape))
    );
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert!(events.is_empty());

    let reversed = one_event("UID:r\nDTSTART:20261012T100000Z\nDTEND:20261012T090000Z");
    let (events, report) = parse_report(&reversed);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::RejectedEvent(EventDefect::Reversed))
    );
    assert!(events.is_empty());
}

#[test]
fn rejected_events_keep_the_dtend_duration_count() {
    let input =
        one_event("UID:x\nDTSTART;VALUE=DATE:20261012\nDTEND;VALUE=DATE:20261013\nDURATION:P1D");
    let (events, report) = parse_report(&input);
    assert_eq!(
        report
            .diagnostics()
            .iter()
            .filter(|diagnostic| **diagnostic == IcsDiagnostic::InvalidEvent)
            .count(),
        1
    );
    // The InvalidEvent assertion above is the positive control: DTEND plus DURATION
    // is rejected before the shared validator runs.
    assert!(
        !report
            .diagnostics()
            .iter()
            .any(|diagnostic| matches!(diagnostic, IcsDiagnostic::RejectedEvent(_)))
    );
    assert!(events.is_empty());
}

#[test]
fn rejected_events_at_capacity_do_not_double_count_overflow() {
    let events = (0..20)
        .map(|i| {
            format!(
                "BEGIN:VEVENT\nUID:m{i}\nDTSTART;VALUE=DATE:20261012\nDTEND:20261012T100000Z\nEND:VEVENT"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let input = format!("BEGIN:VCALENDAR\n{events}\nEND:VCALENDAR");
    let (_, report) = parse_report(&input);
    let invalid_events = report
        .diagnostics()
        .iter()
        .filter(|diagnostic| **diagnostic == IcsDiagnostic::InvalidEvent)
        .count();

    assert_eq!(report.overflow() + invalid_events, 20);
}

#[test]
fn rejected_event_in_the_last_slot_keeps_its_paired_invalid_event() {
    // One malformed line shifts every reject/invalid pair by one slot, so a
    // RejectedEvent lands on the final retained slot.
    let events = (0..20)
        .map(|i| {
            format!(
                "BEGIN:VEVENT\nUID:m{i}\nDTSTART;VALUE=DATE:20261012\nDTEND:20261012T100000Z\nEND:VEVENT"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let input = format!("BEGIN:VCALENDAR\nno-colon\n{events}\nEND:VCALENDAR");
    let (_, report) = parse_report(&input);
    let diagnostics = report.diagnostics();
    assert_eq!(diagnostics[0], IcsDiagnostic::MalformedLine);
    for (index, diagnostic) in diagnostics.iter().enumerate() {
        if matches!(diagnostic, IcsDiagnostic::RejectedEvent(_)) {
            assert_eq!(
                diagnostics.get(index + 1),
                Some(&IcsDiagnostic::InvalidEvent),
                "RejectedEvent at {index} lost its paired InvalidEvent"
            );
        }
    }
    let invalid_events = diagnostics
        .iter()
        .filter(|diagnostic| **diagnostic == IcsDiagnostic::InvalidEvent)
        .count();
    assert_eq!(report.overflow() + invalid_events, 20);
}

#[test]
fn eof_with_open_calendar_is_truncated() {
    let input = "BEGIN:VCALENDAR";
    let (events, report) = parse_report(input);
    assert!(report.diagnostics().contains(&IcsDiagnostic::Truncated));
    assert!(report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn missing_calendar_envelope_is_reported() {
    let input = "";
    let (events, report) = parse_report(input);
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::MissingEnvelope)
    );
    assert_legacy_matches(input, &events);
}

#[test]
fn diagnostics_are_capped_and_overflow_is_counted() {
    let input = format!(
        "BEGIN:VCALENDAR\n{}\nEND:VCALENDAR",
        "no-colon\n".repeat(40)
    );
    let (_, report) = parse_report(&input);
    assert_eq!(report.diagnostics().len(), MAX_ICS_DIAGNOSTICS);
    assert_eq!(report.overflow(), 8);
    assert!(!report.is_document_failure());
}

#[test]
fn per_event_diagnostic_overflow_is_not_document_failure() {
    let summaries = std::iter::repeat_n("SUMMARY:duplicate", MAX_ICS_DIAGNOSTICS + 2)
        .collect::<Vec<_>>()
        .join("\n");
    let input = one_event(&format!("DTSTART;VALUE=DATE:20261012\n{summaries}"));
    let (_, report) = parse_report(&input);
    assert_eq!(report.diagnostics().len(), MAX_ICS_DIAGNOSTICS);
    assert_eq!(report.overflow(), 1);
    assert!(!report.is_document_failure());
}

#[test]
fn structural_diagnostic_overflow_remains_document_failure() {
    let mismatched_ends = std::iter::repeat_n("END:VTODO", MAX_ICS_DIAGNOSTICS + 1)
        .collect::<Vec<_>>()
        .join("\n");
    let input = format!("BEGIN:VCALENDAR\n{mismatched_ends}\nEND:VCALENDAR");
    let (_, report) = parse_report(&input);
    assert_eq!(report.diagnostics().len(), MAX_ICS_DIAGNOSTICS);
    assert_eq!(report.overflow(), 1);
    assert!(report.is_document_failure());
}

#[test]
fn mixed_feed_reports_invalid_rdate_and_keeps_valid_event() {
    let input = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:good\nDTSTART;VALUE=DATE:20261012\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\nBEGIN:VEVENT\nUID:bad\nDTSTART;VALUE=DATE:20261012\nRRULE:FREQ=DAILY;COUNT=2\nRDATE:20261015T090000Z\nEND:VEVENT\nEND:VCALENDAR";
    let (events, report) = parse_report(input);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].uid, "good");
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::InvalidRecurrenceValue(
                super::super::recur::RecurValueError {
                    property: super::super::recur::RecurProperty::Rdate,
                    index: 0,
                    defect: super::super::recur::RecurValueDefect::ShapeMismatch,
                }
            ))
    );
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert!(!report.is_document_failure());
    assert_legacy_matches(input, &events);
}

#[test]
fn invalid_recurrence_value_reports_member_index() {
    let input = one_event(
        "UID:indexed\nDTSTART;VALUE=DATE:20261012\nRRULE:FREQ=DAILY\nRDATE;VALUE=DATE:20261014\nRDATE:20261016T090000Z",
    );
    let (events, report) = parse_report(&input);
    assert!(events.is_empty());
    assert!(
        report
            .diagnostics()
            .contains(&IcsDiagnostic::InvalidRecurrenceValue(
                super::super::recur::RecurValueError {
                    property: super::super::recur::RecurProperty::Rdate,
                    index: 1,
                    defect: super::super::recur::RecurValueDefect::ShapeMismatch,
                }
            ))
    );
    assert!(report.diagnostics().contains(&IcsDiagnostic::InvalidEvent));
    assert_legacy_matches(&input, &events);
}

#[test]
fn recurrence_value_diagnostic_carries_no_feed_text() {
    let input = one_event(
        "UID:private-feed-identity\nDTSTART;VALUE=DATE:20261012\nRRULE:FREQ=DAILY\nRDATE:20261015T090000Z",
    );
    let (events, report) = parse_report(&input);
    let diagnostics = format!("{:?}", report.diagnostics());
    assert!(diagnostics.contains("InvalidRecurrenceValue"));
    assert!(!diagnostics.contains("20261015T090000Z"));
    assert!(!diagnostics.contains("private-feed-identity"));
    assert_legacy_matches(&input, &events);
}
