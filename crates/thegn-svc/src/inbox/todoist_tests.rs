use super::*;
use thegn_core::config::InboxKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TOKEN: &str = "sekrit-todoist-token-123";

/// Serve each canned raw HTTP response once, in order; returns (base, requests).
async fn fake(responses: Vec<String>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for response in responses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            if sock.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            if sock.shutdown().await.is_err() {
                return;
            }
        }
    });
    (base, seen)
}

fn http(status: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{body}",
        body.len()
    )
}

fn backend(base: &str) -> TodoistBackend {
    // SAFETY: the key is unique to this test file (`_B163`), set to the same
    // constant value on every call, and read only by this backend's own token
    // resolution, so no other thread observes a changing value.
    unsafe { std::env::set_var("TODOIST_TEST_TOKEN_B163", TOKEN) };
    TodoistBackend::new(&InboxAccount {
        name: "t".into(),
        kind: InboxKind::Todoist,
        token: "env:TODOIST_TEST_TOKEN_B163".into(),
        filter: "today".into(),
        base_url: base.into(),
        ..Default::default()
    })
    .unwrap()
}

fn backend_with_file_token(base: &str, token_path: &std::path::Path) -> TodoistBackend {
    std::fs::write(token_path, TOKEN).unwrap();
    thegn_core::fsperm::restrict_to_owner(token_path).unwrap();
    TodoistBackend::new(&InboxAccount {
        name: "t".into(),
        kind: InboxKind::Todoist,
        token: format!("file:{}", token_path.display()),
        filter: "today".into(),
        base_url: base.into(),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn two_pages_are_joined_and_mapped() {
    let p1 = r#"{"results":[{"id":"a1","content":"One","priority":4,"labels":["x"],"due":{"date":"2026-11-20"}}],"next_cursor":"c2"}"#;
    let p2 = r#"{"results":[{"id":"b2","content":"Two","priority":1,"labels":[],"due":null}],"next_cursor":null}"#;
    let (base, seen) = fake(vec![http("200 OK", "", p1), http("200 OK", "", p2)]).await;
    let page = backend(&base).fetch("", 10).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].id, "a1");
    assert_eq!(page.items[0].priority, Some(4));
    assert_eq!(page.items[0].due.as_deref(), Some("2026-11-20"));
    assert_eq!(page.items[0].url, "https://app.todoist.com/app/task/a1");
    assert_eq!(page.items[0].from, "");
    assert_eq!(page.items[1].priority, Some(1));
    assert_eq!(page.mode, PageMode::Snapshot);
    assert!(!page.truncated);
    let reqs = seen.lock().unwrap();
    assert!(
        reqs[0].contains("/api/v1/tasks/filter?query=today"),
        "{}",
        reqs[0]
    );
    assert!(reqs[1].contains("cursor=c2"));
    assert!(
        reqs[0]
            .to_lowercase()
            .contains(&format!("bearer {TOKEN}").to_lowercase())
    );
}

#[tokio::test]
async fn repeated_ids_across_pages_are_returned_once_without_false_truncation() {
    let p1 = r#"{"results":[{"id":"same","content":"One"}],"next_cursor":"c2"}"#;
    let p2 = r#"{"results":[{"id":"same","content":"One again"}],"next_cursor":null}"#;
    let (base, _) = fake(vec![http("200 OK", "", p1), http("200 OK", "", p2)]).await;

    let page = backend(&base).fetch("", 1).await.unwrap();

    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, "same");
    assert!(
        !page.truncated,
        "a duplicate did not exceed the unique item limit"
    );
}

#[tokio::test]
async fn unauthorized_is_auth_and_hides_the_token() {
    let (base, _) = fake(vec![http("401 Unauthorized", "", "{}")]).await;
    let err = backend(&base).fetch("", 10).await.unwrap_err();
    assert!(matches!(err, InboxError::Auth(_)), "{err:?}");
    assert!(!err.to_string().contains(TOKEN));
    assert!(!format!("{err:?}").contains(TOKEN));
}

#[tokio::test]
async fn rate_limited_carries_retry_after() {
    let (base, _) = fake(vec![http(
        "429 Too Many Requests",
        "retry-after: 17\r\n",
        "{}",
    )])
    .await;
    let err = backend(&base).fetch("", 10).await.unwrap_err();
    assert_eq!(err, InboxError::RateLimited(Some(17)));
}

#[tokio::test]
async fn a_rate_limited_fetch_can_succeed_on_the_next_refresh() {
    let body = r#"{"results":[{"id":"after-limit","content":"Recovered"}],"next_cursor":null}"#;
    let (base, _) = fake(vec![
        http("429 Too Many Requests", "retry-after: 0\r\n", "{}"),
        http("200 OK", "", body),
    ])
    .await;
    let backend = backend(&base);

    let first = backend.fetch("", 10).await.unwrap_err();
    assert_eq!(first, InboxError::RateLimited(Some(0)));
    assert_eq!(first.class(), super::super::InboxErrorClass::Transient);
    let second = backend.fetch("", 10).await.unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].id, "after-limit");
}

#[tokio::test]
async fn redirects_are_not_followed_with_the_account_token() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nlocation: http://{target_addr}/capture\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    );
    let (base, _) = fake(vec![redirect]).await;

    let err = backend(&base).fetch("", 10).await.unwrap_err();

    assert_eq!(err, InboxError::Api("HTTP 302".into()));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), target.accept())
            .await
            .is_err(),
        "the account token must not be sent to a redirect target"
    );
}

#[tokio::test]
async fn server_error_is_network() {
    let (base, _) = fake(vec![http("503 Service Unavailable", "", "{}")]).await;
    let err = backend(&base).fetch("", 10).await.unwrap_err();
    assert!(matches!(err, InboxError::Network(_)), "{err:?}");
}

#[tokio::test]
async fn oversize_body_is_body_limit() {
    let big = format!(
        r#"{{"results":[],"pad":"{}"}}"#,
        "x".repeat(MAX_BODY_BYTES + 10)
    );
    let (base, _) = fake(vec![http("200 OK", "", &big)]).await;
    let err = backend(&base).fetch("", 10).await.unwrap_err();
    assert_eq!(err, InboxError::BodyLimit);
}

#[tokio::test]
async fn max_items_truncates() {
    let p = r#"{"results":[{"id":"1","content":"a"},{"id":"2","content":"b"},{"id":"3","content":"c"}],"next_cursor":null}"#;
    let (base, _) = fake(vec![http("200 OK", "", p)]).await;
    let page = backend(&base).fetch("", 2).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(page.truncated);
}

#[tokio::test]
async fn exactly_max_items_across_pages_is_not_truncated() {
    // The first page fills max_items and names a next page; that page is
    // empty and final, so nothing was left out.
    let p1 = r#"{"results":[{"id":"1","content":"a"}],"next_cursor":"c2"}"#;
    let p2 = r#"{"results":[],"next_cursor":null}"#;
    let (base, _) = fake(vec![http("200 OK", "", p1), http("200 OK", "", p2)]).await;
    let dir = tempfile::tempdir().unwrap();
    let page = backend_with_file_token(&base, &dir.path().join("token"))
        .fetch("", 1)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(!page.truncated, "the final page had no next cursor");
}

#[tokio::test]
async fn page_cap_with_a_pending_cursor_is_truncated() {
    // A provider that keeps naming a next page stops at MAX_PAGES; the
    // snapshot is then incomplete even though max_items was never reached.
    let p = r#"{"results":[{"id":"1","content":"a"}],"next_cursor":"again"}"#;
    let responses = (0..MAX_PAGES).map(|_| http("200 OK", "", p)).collect();
    let (base, seen) = fake(responses).await;
    let dir = tempfile::tempdir().unwrap();
    let page = backend_with_file_token(&base, &dir.path().join("token"))
        .fetch("", 500)
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), MAX_PAGES);
    assert_eq!(page.items.len(), 1, "repeated ids are returned once");
    assert!(page.truncated, "pages were left unfetched");
}

#[tokio::test]
async fn usize_max_item_limit_is_capped_before_request_limit_arithmetic() {
    let (base, seen) = fake(vec![http(
        "200 OK",
        "",
        r#"{"results":[],"next_cursor":null}"#,
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let page = backend_with_file_token(&base, &dir.path().join("token"))
        .fetch("", usize::MAX)
        .await
        .unwrap();
    assert!(page.items.is_empty());
    assert!(seen.lock().unwrap()[0].contains("limit=200"));
}

#[tokio::test]
async fn unresolved_token_is_auth_without_network() {
    let b = TodoistBackend::new(&InboxAccount {
        name: "t".into(),
        kind: InboxKind::Todoist,
        token: "env:THEGN_B163_DEFINITELY_UNSET".into(),
        base_url: "http://127.0.0.1:1".into(),
        ..Default::default()
    })
    .unwrap();
    let err = b.fetch("", 5).await.unwrap_err();
    assert!(matches!(err, InboxError::Auth(_)), "{err:?}");
}

/// One deadline covers every page: a server that answers each page well
/// inside the request timeout but never stops paginating is cut off at the
/// operation deadline, not after `MAX_PAGES` request timeouts.
#[tokio::test]
async fn the_operation_deadline_spans_every_page() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = served.clone();
    tokio::spawn(async move {
        for _ in 0..10 {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let count = count.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                if sock.read(&mut buf).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = format!(
                    r#"{{"results":[{{"id":"t{n}","content":"x"}}],"next_cursor":"c{n}"}}"#
                );
                if sock
                    .write_all(http("200 OK", "", &body).as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                if sock.shutdown().await.is_err() {
                    // The client gave up first.
                }
            });
        }
    });
    let mut backend = backend(&base);
    backend.operation_timeout = Duration::from_millis(500);
    let started = std::time::Instant::now();
    let result = backend.fetch("", 1000).await;
    let elapsed = started.elapsed();
    assert_eq!(result.err(), Some(InboxError::Timeout));
    assert!(
        elapsed < Duration::from_secs(2),
        "the fetch ran {elapsed:?}; 20 pages x 150 ms would be 3 s"
    );
    assert!(
        served.load(std::sync::atomic::Ordering::SeqCst) > 1,
        "the operation deadline fired before pagination was exercised"
    );
}

/// HUNT2-perf-svc-23: fetches share one process-wide client. Two backends
/// (one is built per poll) polling the same host reuse the pooled connection;
/// a client built per fetch opened a second one.
#[tokio::test]
async fn fetches_share_one_client_and_its_connection_pool() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let accepts = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = accepts.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let body = r#"{"results":[{"id":"a1","content":"One"}],"next_cursor":null}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                // Keep-alive: answer every request head on this connection.
                let mut pending = Vec::new();
                let mut buf = vec![0u8; 8192];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => pending.extend_from_slice(&buf[..n]),
                    }
                    while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                        pending.drain(..end + 4);
                        if sock.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let token_path = dir.path().join("token");
    let first = backend_with_file_token(&base, &token_path)
        .fetch("", 10)
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    // The connection goes back to the pool once its driver task has run.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = backend_with_file_token(&base, &token_path)
        .fetch("", 10)
        .await
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "the second fetch must reuse the first fetch's connection"
    );
}
