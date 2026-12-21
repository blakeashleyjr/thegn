use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::oneshot;

use super::*;

#[derive(Default)]
struct Counting(AtomicUsize);

impl Waker for Counting {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn driver() -> (Driver<u32>, Arc<Counting>) {
    let waker = Arc::new(Counting::default());
    (Driver::new(Handle::current(), waker.clone()), waker)
}

/// Yield until `done` holds; fails the test instead of hanging.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..2000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Sets its flag when dropped: proof a future was cancelled mid-flight.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A call that never finishes and reports being dropped.
fn forever(flag: &Arc<AtomicBool>) -> impl Future<Output = u32> + Send + 'static + use<> {
    let guard = DropFlag(flag.clone());
    async move {
        let _guard = guard;
        std::future::pending::<u32>().await
    }
}

fn drained(driver: &mut Driver<u32>) -> Vec<Completion<u32>> {
    let mut out = Vec::new();
    driver.drain(&mut out);
    out
}

fn key(target: &str) -> Key {
    Key::new("panel", target)
}

#[tokio::test]
async fn a_call_returns_at_once_and_its_result_arrives_with_one_wake() {
    let (mut driver, waker) = driver();
    let id = driver.read(key("w"), async { 7 }).unwrap();
    assert_eq!(driver.in_flight(), 1);

    until("the wake", || waker.0.load(Ordering::SeqCst) == 1).await;
    let done = drained(&mut driver);
    assert_eq!(
        done,
        vec![Completion {
            id,
            kind: Kind::Read,
            key: Some(key("w")),
            outcome: Outcome::Done(7),
        }]
    );
    assert_eq!(driver.in_flight(), 0);
    assert!(drained(&mut driver).is_empty(), "delivered once");
    assert_eq!(waker.0.load(Ordering::SeqCst), 1, "one wake per completion");
}

#[tokio::test]
async fn a_newer_read_of_the_same_key_aborts_the_older_and_only_the_newer_is_delivered() {
    let (mut driver, waker) = driver();
    let dropped = Arc::new(AtomicBool::new(false));
    let first = driver.read(key("a"), forever(&dropped)).unwrap();
    let second = driver.read(key("a"), async { 2 }).unwrap();
    assert_ne!(first, second);
    assert_eq!(driver.in_flight(), 1, "the older read left the pending set");

    until("the older read to be aborted", || {
        dropped.load(Ordering::SeqCst)
    })
    .await;
    until("the wake", || waker.0.load(Ordering::SeqCst) == 1).await;
    let done = drained(&mut driver);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, second);
}

#[tokio::test]
async fn a_result_that_already_arrived_is_discarded_when_its_read_is_superseded() {
    let (mut driver, waker) = driver();
    driver.read(key("a"), async { 1 }).unwrap();
    // The answer is in the channel, undrained, when the question is replaced.
    until("the first result to land", || {
        waker.0.load(Ordering::SeqCst) == 1
    })
    .await;
    let dropped = Arc::new(AtomicBool::new(false));
    driver.read(key("a"), forever(&dropped)).unwrap();
    assert!(
        drained(&mut driver).is_empty(),
        "the stale answer never surfaces"
    );
    assert_eq!(driver.in_flight(), 1, "only the newer read is pending");
}

#[tokio::test]
async fn different_keys_do_not_supersede_each_other() {
    let (mut driver, waker) = driver();
    driver.read(key("a"), async { 1 }).unwrap();
    driver
        .read(Key::new("worktrees", "a"), async { 2 })
        .unwrap();
    driver.read(key("b"), async { 3 }).unwrap();
    until("three wakes", || waker.0.load(Ordering::SeqCst) == 3).await;
    let mut got: Vec<u32> = drained(&mut driver)
        .into_iter()
        .map(|c| match c.outcome {
            Outcome::Done(value) => value,
            Outcome::Lost => panic!("lost"),
        })
        .collect();
    got.sort_unstable();
    assert_eq!(got, vec![1, 2, 3]);
}

#[tokio::test]
async fn a_mutation_is_never_aborted_only_its_result_is_dropped() {
    let (mut driver, _waker) = driver();
    let ran = Arc::new(AtomicBool::new(false));
    let (release, gate) = oneshot::channel::<()>();
    let flag = ran.clone();
    let id = driver
        .mutate(async move {
            gate.await.expect("released");
            flag.store(true, Ordering::SeqCst);
            9
        })
        .unwrap();
    assert!(driver.cancel(id), "it was pending");
    assert_eq!(driver.in_flight(), 0);
    assert!(!driver.cancel(id), "cancelling twice is a no-op");

    release.send(()).unwrap();
    until("the mutation to run to completion anyway", || {
        ran.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        drained(&mut driver).is_empty(),
        "its result is not delivered"
    );
}

#[tokio::test]
async fn cancelling_a_read_aborts_it() {
    let (mut driver, _waker) = driver();
    let dropped = Arc::new(AtomicBool::new(false));
    driver.read(key("a"), forever(&dropped)).unwrap();
    assert!(driver.cancel_key(&key("a")));
    assert!(!driver.cancel_key(&key("a")));
    until("the read to be aborted", || dropped.load(Ordering::SeqCst)).await;
    assert_eq!(driver.in_flight(), 0);
}

#[tokio::test]
async fn the_in_flight_bound_refuses_new_calls_but_never_a_supersede() {
    let (mut driver, _waker) = driver();
    let never = Arc::new(AtomicBool::new(false));
    for index in 0..MAX_IN_FLIGHT {
        driver
            .read(key(&index.to_string()), forever(&never))
            .unwrap();
    }
    assert_eq!(
        driver.read(key("one more"), forever(&never)).unwrap_err(),
        CallRefused::TooManyInFlight
    );
    assert_eq!(
        driver.mutate(forever(&never)).unwrap_err(),
        CallRefused::TooManyInFlight
    );
    // Replacing a standing read frees its own slot, so it is always allowed.
    driver.read(key("0"), forever(&never)).unwrap();
    assert_eq!(driver.in_flight(), MAX_IN_FLIGHT);
}

#[tokio::test]
async fn a_call_that_panics_is_reported_lost_not_pending_forever() {
    let (mut driver, _waker) = driver();
    let id = driver
        .mutate(async {
            panic!("the call blew up");
        })
        .unwrap();
    until("the lost call", || {
        let done = drained(&mut driver);
        if done.is_empty() {
            return false;
        }
        assert_eq!(done[0].id, id);
        assert_eq!(done[0].outcome, Outcome::Lost);
        assert_eq!(done[0].kind, Kind::Mutation);
        true
    })
    .await;
    assert_eq!(driver.in_flight(), 0);
}

#[tokio::test]
async fn dropping_the_driver_aborts_its_reads_and_leaves_mutations_running() {
    let (mut driver, _waker) = driver();
    let read_dropped = Arc::new(AtomicBool::new(false));
    let mutation_dropped = Arc::new(AtomicBool::new(false));
    driver.read(key("a"), forever(&read_dropped)).unwrap();
    driver.mutate(forever(&mutation_dropped)).unwrap();
    drop(driver);
    until("the read to be aborted", || {
        read_dropped.load(Ordering::SeqCst)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !mutation_dropped.load(Ordering::SeqCst),
        "a mutation may already have taken effect, so it is left to finish"
    );
}

// --- the overlay ---------------------------------------------------------------

fn ids(count: u64) -> Vec<ReqId> {
    (0..count).map(ReqId).collect()
}

#[test]
fn a_patch_shows_until_a_revision_newer_than_its_settle_point_arrives() {
    let id = ids(1)[0];
    let mut overlay: Overlay<&str> = Overlay::default();
    overlay.push(id, "staged", 1_000);
    // In flight, no revision can confirm it.
    assert_eq!(overlay.observe(10), 0);
    assert_eq!(overlay.len(), 1);

    overlay.succeeded(id, 10);
    assert_eq!(overlay.observe(10), 0, "a revision no newer may predate it");
    assert_eq!(overlay.observe(9), 0);
    assert_eq!(overlay.len(), 1);
    assert_eq!(overlay.observe(11), 1, "a newer one has seen the change");
    assert!(overlay.is_empty());
}

#[test]
fn a_failed_patch_is_dropped_and_handed_back() {
    let [a, b] = ids(2)[..] else { unreachable!() };
    let mut overlay: Overlay<&str> = Overlay::default();
    overlay.push(a, "one", 0);
    overlay.push(b, "two", 0);
    assert_eq!(overlay.failed(a), Some("one"));
    assert_eq!(overlay.failed(a), None, "already gone");
    assert_eq!(overlay.patches().collect::<Vec<_>>(), vec![&"two"]);
}

#[test]
fn an_unknown_request_changes_nothing() {
    let mut overlay: Overlay<u8> = Overlay::default();
    overlay.push(ReqId(1), 1, 0);
    overlay.succeeded(ReqId(99), 5);
    assert_eq!(overlay.failed(ReqId(99)), None);
    assert_eq!(overlay.observe(100), 0, "the real one is still in flight");
    assert_eq!(overlay.len(), 1);
}

#[test]
fn patches_apply_in_the_order_they_were_issued_over_the_confirmed_body() {
    let mut overlay: Overlay<char> = Overlay::default();
    for (index, patch) in ['x', 'y', 'z'].into_iter().enumerate() {
        overlay.push(ReqId(index as u64), patch, 0);
    }
    let shown = overlay.project(String::from("confirmed:"), |text, patch| text.push(*patch));
    assert_eq!(shown, "confirmed:xyz");
    overlay.failed(ReqId(1));
    let shown = overlay.project(String::from("confirmed:"), |text, patch| text.push(*patch));
    assert_eq!(shown, "confirmed:xz");
}

#[test]
fn an_old_patch_expires_even_if_no_revision_ever_comes() {
    let mut overlay: Overlay<u8> = Overlay::default();
    overlay.push(ReqId(0), 0, 1_000);
    overlay.push(ReqId(1), 1, 4_000);
    overlay.succeeded(ReqId(0), 3);
    assert_eq!(
        overlay.expire(5_000, 5_000),
        0,
        "neither is over five seconds old"
    );
    assert_eq!(overlay.expire(6_001, 5_000), 1, "the first is");
    assert_eq!(overlay.patches().collect::<Vec<_>>(), vec![&1]);
    assert_eq!(
        overlay.expire(0, 5_000),
        0,
        "a clock that went backwards expires nothing"
    );
}
