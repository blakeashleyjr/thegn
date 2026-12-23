//! Allocation regression check for calendar presence and cadence queries.
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use thegn_core::config_calendar::{CalendarAccount, CalendarConfig, CalendarProviderKind};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
/// The allocator counter is process-wide, so this test must run alone.
static SERIAL: Mutex<()> = Mutex::new(());
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}
#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn presence_and_cadence_queries_do_not_allocate() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let mut cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                name: "work".into(),
                provider: CalendarProviderKind::IcsUrl,
                url: "https://calendar.example/work.ics?token=opaque".into(),
                token: "token-value".into(),
                command: vec!["khal-thegn".into(), "--format".into(), "json".into()],
                env: BTreeMap::from([("CALDAV_TOKEN".into(), "env-value".into())]),
                refresh_interval_secs: 300,
                ..CalendarAccount::default()
            },
            CalendarAccount {
                name: "home".into(),
                provider: CalendarProviderKind::Command,
                command: vec!["khal-thegn".into(), "list".into()],
                refresh_interval_secs: 900,
                ..CalendarAccount::default()
            },
        ],
        ..CalendarConfig::default()
    };

    let before = ALLOCS.load(Ordering::SeqCst);
    assert!(cfg.has_active_accounts());
    assert_eq!(cfg.poll_secs(), Some(300));
    assert_eq!(
        ALLOCS.load(Ordering::SeqCst),
        before,
        "presence and cadence queries must borrow without cloning accounts"
    );

    cfg.enabled = false;
    let before = ALLOCS.load(Ordering::SeqCst);
    assert!(!cfg.has_active_accounts());
    assert_eq!(cfg.poll_secs(), None);
    assert_eq!(
        ALLOCS.load(Ordering::SeqCst),
        before,
        "disabled calendar presence and cadence queries must not allocate"
    );
}
