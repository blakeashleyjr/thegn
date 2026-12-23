//! Allocation-level proof that `automation::evaluate` does not clone the
//! unmatched rules' ledgers (THE-3811).
//!
//! A counting global allocator records the live-heap high-water mark while
//! `evaluate` runs. The persisted state carries several non-matching rules
//! with full `once_keys` ledgers; copying the whole `EvaluationState` would
//! copy every one of those strings on every matching event. Its own binary, so
//! the allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::automation::{
    ActionTemplate, AutomationEvent, AutomationEventKind, AutomationPredicate, AutomationRule,
    EvaluationDecision, EvaluationState, EventKey, RuleState, evaluate,
};
use thegn_core::automation_autonomy::Autonomy;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(live, Ordering::SeqCst);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The tests share one allocator, so they must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

/// Peak heap growth (over the starting live size) while `f` runs.
fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let out = f();
    (out, PEAK.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn evaluate_does_not_clone_unmatched_rule_ledgers() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Four non-matching rules, each with a full ledger of nonempty keys.
    // Cloning the full `EvaluationState` would copy all 8,192 strings.
    let mut state = EvaluationState::new();
    for rule in 0..4 {
        let once_keys: Vec<EventKey> = (0..2_048)
            .map(|key| EventKey(format!("unmatched-{rule}-key-{key:04}")))
            .collect();
        state.insert(
            format!("unmatched-{rule}"),
            RuleState {
                once_keys,
                ..RuleState::default()
            },
        );
    }
    let matching = AutomationRule {
        id: "matching".into(),
        enabled: true,
        event: AutomationEventKind::AgentNeedsYou,
        predicate: AutomationPredicate::default(),
        action: ActionTemplate {
            cap: "notify.push".into(),
            params: BTreeMap::new(),
        },
        debounce_secs: 0,
        idle_secs: None,
        once_per_key: false,
        max_per_hour: 30,
        max_action_per_hour: 30,
        schedule: None,
        autonomy: Autonomy::Review,
    };
    let event = AutomationEvent::bare(
        AutomationEventKind::AgentNeedsYou,
        "session:s1:blocked",
        1_000,
    );

    let (decisions, peak) = peak_growth(|| evaluate(&[matching], &event, &state, 2_000));
    assert!(
        matches!(decisions.as_slice(), [EvaluationDecision::Planned(_)]),
        "matching rule must plan"
    );
    // The planned action itself is small; cloning the unmatched ledgers would
    // add hundreds of kilobytes.
    assert!(peak < 64 * 1024, "peak heap growth {peak} bytes");
}
