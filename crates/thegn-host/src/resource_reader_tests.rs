use std::path::Path;
use std::time::Duration;

use super::*;
use crate::platform::open_beneath::BENEATH_RESOLUTION_SUPPORTED;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nIHDR-image-bytes-0123456789";
const PDF_V1: &[u8] = b"%PDF-1.7\nversion one body bytes\n%%EOF\n";
const PDF_V2: &[u8] = b"%PDF-1.7\nVERSION TWO has different, longer body bytes\n%%EOF\n";

/// Beneath-root resolution fails closed off Linux; the filesystem tests below
/// exercise the supported platform only.
macro_rules! require_beneath {
    () => {
        if !BENEATH_RESOLUTION_SUPPORTED {
            return;
        }
    };
}

fn all_set() -> ResourceSet {
    ResourceSet::new()
        .with_images()
        .with_documents()
        .approve_asset("assets/app.css", AssetType::Css)
        .unwrap()
        .approve_asset("assets/blob.bin", AssetType::Binary)
        .unwrap()
        .approve_asset("assets/font.woff", AssetType::Woff)
        .unwrap()
        .approve_asset("assets/font.woff2", AssetType::Woff2)
        .unwrap()
}

fn reader(root: &Path) -> ResourceReader {
    ResourceReader::new(root, all_set(), ResourceLimits::DEFAULT).unwrap()
}

fn reader_with(root: &Path, limits: ResourceLimits) -> ResourceReader {
    ResourceReader::new(root, all_set(), limits).unwrap()
}

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Replace `rel` the way editors and build tools do: write a sibling, rename.
fn replace_atomically(root: &Path, rel: &str, bytes: &[u8]) {
    let tmp = root.join(format!("{rel}.tmp-replace"));
    std::fs::write(&tmp, bytes).unwrap();
    std::fs::rename(&tmp, root.join(rel)).unwrap();
}

fn drain(body: &mut Body) -> Result<Vec<u8>, ResourceError> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1024];
    loop {
        let n = body.read_chunk(&mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

fn get(reader: &ResourceReader, rel: &str, request: RequestHeaders<'_>) -> ResourceResponse {
    reader.open(rel).unwrap().respond(&request).unwrap()
}

fn ranged(range: &str) -> RequestHeaders<'_> {
    RequestHeaders {
        range: Some(range),
        ..RequestHeaders::default()
    }
}

// ---- path policy (lexical; no filesystem needed) ----

#[test]
fn non_canonical_path_variants_are_refused_not_normalized() {
    let limits = ResourceLimits::DEFAULT;
    for rel in [
        "",
        "/etc/passwd",
        "a//b.png",
        "./a.png",
        "a/./b.png",
        "a/../a.png",
        "..",
        "../other/a.png",
        "a.png/",
        "a\\b.png",
        "a\0.png",
        "a\nb.png",
    ] {
        assert!(
            matches!(
                validate_rel(rel, &limits),
                Err(ResourceError::InvalidPath(_))
            ),
            "{rel:?} must be refused"
        );
    }
    assert!(validate_rel("dir with space/it's \"q\" é.png", &limits).is_ok());
}

#[test]
fn path_input_limits_are_enforced() {
    let limits = ResourceLimits {
        max_path_bytes: 32,
        max_component_bytes: 8,
        max_depth: 3,
        ..ResourceLimits::DEFAULT
    };
    for rel in [
        "a".repeat(33),
        "123456789.png".to_owned(),
        "a/b/c/d.png".to_owned(),
    ] {
        assert!(
            matches!(
                validate_rel(&rel, &limits),
                Err(ResourceError::InputTooLarge(_))
            ),
            "{rel:?}"
        );
    }
}

#[test]
fn resource_set_admits_only_its_types() {
    let set = ResourceSet::new().with_images();
    assert_eq!(set.classify("a/B.PNG"), Some(ResourceType::Png));
    assert_eq!(set.classify("x.jpeg"), Some(ResourceType::Jpeg));
    assert_eq!(set.classify("doc.pdf"), None, "documents not enabled");
    for rel in [
        "a.svg",
        "a.html",
        "a.txt",
        "a.css",
        ".png",
        "png",
        "a.png.html",
    ] {
        assert_eq!(set.classify(rel), None, "{rel}");
    }
    let set = all_set();
    assert_eq!(set.classify("doc.pdf"), Some(ResourceType::Pdf));
    assert_eq!(set.classify("assets/app.css"), Some(ResourceType::Css));
    assert_eq!(
        set.classify("assets/other.css"),
        None,
        "assets are exact paths"
    );
    assert!(
        ResourceSet::new()
            .approve_asset("../x.css", AssetType::Css)
            .is_err()
    );
}

// ---- range parsing ----

#[test]
fn range_parsing_covers_full_partial_invalid_and_unsatisfiable() {
    use RangeOutcome::*;
    let r = |start, end| Satisfiable(ByteRange { start, end });
    let cases: &[(&str, u64, RangeOutcome)] = &[
        ("bytes=0-3", 10, r(0, 3)),
        ("bytes=4-", 10, r(4, 9)),
        ("bytes=-3", 10, r(7, 9)),
        ("bytes=-30", 10, r(0, 9)),
        ("bytes=5-500", 10, r(5, 9)),
        ("BYTES = 1-1", 10, r(1, 1)),
        ("bytes=0-99999999999999999999999", 10, r(0, 9)),
        ("bytes=-99999999999999999999999", 10, r(0, 9)),
        ("bytes=10-", 10, Unsatisfiable),
        ("bytes=99999999999999999999999-", 10, Unsatisfiable),
        ("bytes=-0", 10, Unsatisfiable),
        ("bytes=0-", 0, Unsatisfiable),
        ("bytes=-1", 0, Unsatisfiable),
        ("bytes=5-2", 10, Ignore),
        ("bytes=0-1,4-5", 10, Ignore),
        ("items=0-1", 10, Ignore),
        ("bytes=abc", 10, Ignore),
        ("bytes=-", 10, Ignore),
        ("bytes=+1-2", 10, Ignore),
        ("bytes 0-1", 10, Ignore),
    ];
    for (value, len, expected) in cases {
        assert_eq!(&parse_range(value, *len), expected, "{value} of {len}");
    }
}

#[test]
fn filename_parameter_is_ascii_and_cannot_break_the_header() {
    let encoded = encode_filename("it's a \"q\"; name=é.png");
    assert!(encoded.is_ascii());
    assert!(!encoded.contains('"') && !encoded.contains(';') && !encoded.contains(' '));
    assert_eq!(
        encoded,
        "UTF-8''it%27s%20a%20%22q%22%3B%20name%3D%C3%A9.png"
    );
}

// ---- opening and serving ----

#[test]
fn serves_full_png_with_spaces_quotes_and_unicode_in_its_name() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    let rel = "shots/my \"quoted\" it's ünïcødé 图.png";
    write(dir.path(), rel, PNG);
    let reader = reader(dir.path());

    let mut response = get(&reader, rel, RequestHeaders::default());
    assert_eq!(response.status, 200);
    assert_eq!(response.header("Content-Type"), Some("image/png"));
    assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(
        response.header("Content-Length"),
        Some(PNG.len().to_string().as_str())
    );
    assert_eq!(response.header("Accept-Ranges"), Some("bytes"));
    let disposition = response.header("Content-Disposition").unwrap();
    assert!(disposition.starts_with("inline; filename*=UTF-8''"));
    assert!(disposition.is_ascii());
    assert!(response.headers.iter().all(|(_, value)| value.is_ascii()));
    let meta = response.body.as_ref().unwrap().meta().clone();
    assert_eq!(meta.rel, rel);
    assert_eq!(meta.resource_type, ResourceType::Png);
    assert_eq!(meta.len, PNG.len() as u64);
    assert_eq!(drain(response.body.as_mut().unwrap()).unwrap(), PNG);
}

#[test]
fn document_and_binary_responses_carry_exact_mime_and_nosniff() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "docs/spec.pdf", PDF_V1);
    write(
        dir.path(),
        "assets/blob.bin",
        b"<html><script>alert(1)</script>",
    );
    write(dir.path(), "assets/app.css", b"body { color: red }");
    let reader = reader(dir.path());

    let pdf = get(&reader, "docs/spec.pdf", RequestHeaders::default());
    assert_eq!(pdf.header("Content-Type"), Some("application/pdf"));
    assert_eq!(pdf.header("X-Content-Type-Options"), Some("nosniff"));
    assert!(
        pdf.header("Content-Disposition")
            .unwrap()
            .starts_with("inline;")
    );

    // HTML-looking bytes in an approved binary asset stay opaque binary.
    let bin = get(&reader, "assets/blob.bin", RequestHeaders::default());
    assert_eq!(bin.header("Content-Type"), Some("application/octet-stream"));
    assert_eq!(bin.header("X-Content-Type-Options"), Some("nosniff"));
    assert!(
        bin.header("Content-Disposition")
            .unwrap()
            .starts_with("attachment;")
    );

    let css = get(&reader, "assets/app.css", RequestHeaders::default());
    assert_eq!(css.header("Content-Type"), Some("text/css; charset=utf-8"));
    assert_eq!(css.header("X-Content-Type-Options"), Some("nosniff"));

    write(dir.path(), "assets/font.woff", b"wOFF\0\x01font");
    write(dir.path(), "assets/font.woff2", b"wOF2\0\x01font");
    for (rel, mime) in [
        ("assets/font.woff", "font/woff"),
        ("assets/font.woff2", "font/woff2"),
    ] {
        let font = get(&reader, rel, RequestHeaders::default());
        assert_eq!(font.header("Content-Type"), Some(mime));
        assert_eq!(font.header("X-Content-Type-Options"), Some("nosniff"));
    }
    // A font asset whose bytes are not a font is refused.
    write(dir.path(), "assets/font.woff2", b"<html>");
    assert!(matches!(
        reader.open("assets/font.woff2"),
        Err(ResourceError::TypeMismatch)
    ));
}

#[test]
fn content_that_does_not_match_its_type_is_refused() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "fake.png",
        b"<html><script>alert(1)</script></html>",
    );
    write(dir.path(), "fake.pdf", PNG);
    write(dir.path(), "empty.png", b"");
    let reader = reader(dir.path());
    for rel in ["fake.png", "fake.pdf", "empty.png"] {
        assert!(
            matches!(reader.open(rel), Err(ResourceError::TypeMismatch)),
            "{rel}"
        );
    }
    assert_eq!(reader.open_handles(), 0);
}

#[test]
fn types_outside_the_allowed_set_are_refused_before_any_open() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "page.html", b"<html>");
    write(dir.path(), "icon.svg", b"<svg onload=alert(1)>");
    write(dir.path(), "assets/other.bin", b"x");
    let reader = reader(dir.path());
    for rel in ["page.html", "icon.svg", "assets/other.bin"] {
        assert!(
            matches!(reader.open(rel), Err(ResourceError::NotAllowed)),
            "{rel}"
        );
    }
}

#[test]
fn missing_files_and_directories_are_not_found() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", PNG);
    let reader = reader(dir.path());
    assert!(matches!(
        reader.open("missing.png"),
        Err(ResourceError::NotFound)
    ));
    assert!(matches!(
        reader.open("nodir/a.png"),
        Err(ResourceError::NotFound)
    ));
    assert!(matches!(
        reader.open("a.png/b.png"),
        Err(ResourceError::NotFound)
    ));
}

#[test]
fn directories_and_special_files_are_refused() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("listing.png")).unwrap();
    let reader = reader(dir.path());
    assert!(matches!(
        reader.open("listing.png"),
        Err(ResourceError::NotRegular)
    ));

    // The supported Linux fixture is created with the platform syscall.
    let fifo = dir.path().join("pipe.png");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            reader.open("pipe.png"),
            Err(ResourceError::NotRegular)
        ));
        let socket_path = dir.path().join("socket.png");
        let _socket = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        assert!(matches!(
            reader.open("socket.png"),
            Err(ResourceError::NotRegular)
        ));
    }
    assert_eq!(reader.open_handles(), 0);
}

#[test]
fn symlinks_and_hard_links_are_unsafe() {
    require_beneath!();
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("wt");
    let outside = base.path().join("outside");
    write(&root, "real.png", PNG);
    write(&outside, "secret.png", PNG);
    crate::platform::symlink_file(&root.join("real.png"), &root.join("inner-link.png")).unwrap();
    crate::platform::symlink_file(&outside.join("secret.png"), &root.join("escape.png")).unwrap();
    crate::platform::symlink_dir_for_test(&outside, &root.join("linked-dir")).unwrap();
    std::fs::hard_link(outside.join("secret.png"), root.join("hard.png")).unwrap();
    let reader = reader(&root);

    for rel in [
        "inner-link.png",
        "escape.png",
        "linked-dir/secret.png",
        "hard.png",
    ] {
        assert!(
            matches!(reader.open(rel), Err(ResourceError::UnsafeLink)),
            "{rel}"
        );
    }
    assert!(reader.open("real.png").is_ok());
}

#[test]
fn nested_repositories_and_git_metadata_are_other_roots() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".git/objects/x.png", PNG);
    write(
        dir.path(),
        "vendor/sub/.git",
        b"gitdir: ../../.git/modules/sub\n",
    );
    write(dir.path(), "vendor/sub/logo.png", PNG);
    write(dir.path(), "vendor/own.png", PNG);
    let reader = reader(dir.path());
    for rel in [
        ".git/objects/x.png",
        ".GIT/objects/x.png",
        "vendor/sub/logo.png",
    ] {
        assert!(
            matches!(reader.open(rel), Err(ResourceError::CrossesRoot)),
            "{rel}"
        );
    }
    assert!(reader.open("vendor/own.png").is_ok());
}

#[test]
fn same_name_files_in_two_worktrees_stay_separate() {
    require_beneath!();
    let base = tempfile::tempdir().unwrap();
    let a = base.path().join("wt-a");
    let b = base.path().join("wt-b");
    write(&a, "docs/spec.pdf", PDF_V1);
    write(&b, "docs/spec.pdf", PDF_V2);
    let reader_a = reader(&a);
    let reader_b = reader(&b);

    let mut from_a = reader_a.open("docs/spec.pdf").unwrap().body(None);
    let mut from_b = reader_b.open("docs/spec.pdf").unwrap().body(None);
    assert_ne!(from_a.meta().validator, from_b.meta().validator);
    assert_eq!(drain(&mut from_a).unwrap(), PDF_V1);
    assert_eq!(drain(&mut from_b).unwrap(), PDF_V2);
    // The other worktree is never reachable by a relative path.
    assert!(matches!(
        reader_a.open("../wt-b/docs/spec.pdf"),
        Err(ResourceError::InvalidPath(_))
    ));
}

#[test]
fn oversize_files_are_refused_at_open() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    let mut big = PNG.to_vec();
    big.resize(4096, 0);
    write(dir.path(), "big.png", &big);
    let reader = reader_with(
        dir.path(),
        ResourceLimits {
            max_file_bytes: 4095,
            ..ResourceLimits::DEFAULT
        },
    );
    assert!(matches!(
        reader.open("big.png"),
        Err(ResourceError::TooLarge {
            len: 4096,
            max: 4095
        })
    ));
    assert_eq!(reader.open_handles(), 0);
}

// ---- ranges and conditional revalidation over HTTP semantics ----

#[test]
fn partial_ranges_return_206_with_content_range() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader(dir.path());
    let len = PDF_V1.len();

    for (range, start, end) in [
        ("bytes=0-4", 0, 4),
        ("bytes=9-", 9, len - 1),
        ("bytes=-6", len - 6, len - 1),
        ("bytes=3-100000", 3, len - 1),
    ] {
        let mut response = get(&reader, "doc.pdf", ranged(range));
        assert_eq!(response.status, 206, "{range}");
        assert_eq!(
            response.header("Content-Range").unwrap(),
            format!("bytes {start}-{end}/{len}")
        );
        assert_eq!(
            response.header("Content-Length").unwrap(),
            (end - start + 1).to_string()
        );
        assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(
            drain(response.body.as_mut().unwrap()).unwrap(),
            &PDF_V1[start..=end]
        );
    }
}

#[test]
fn invalid_ranges_serve_the_whole_file_and_unsatisfiable_ranges_416() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader(dir.path());
    let len = PDF_V1.len();

    for range in ["bytes=9-2", "bytes=0-1,5-6", "pages=1-2", "garbage"] {
        let mut response = get(&reader, "doc.pdf", ranged(range));
        assert_eq!(response.status, 200, "{range}");
        assert_eq!(response.header("Content-Range"), None);
        assert_eq!(drain(response.body.as_mut().unwrap()).unwrap(), PDF_V1);
    }
    for range in [format!("bytes={len}-"), "bytes=-0".to_owned()] {
        let response = get(&reader, "doc.pdf", ranged(&range));
        assert_eq!(response.status, 416, "{range}");
        assert_eq!(
            response.header("Content-Range").unwrap(),
            format!("bytes */{len}")
        );
        assert_eq!(response.header("Content-Length"), Some("0"));
        assert!(response.body.is_none());
    }
    assert_eq!(
        reader.open_handles(),
        0,
        "bodiless responses release the handle"
    );
}

#[test]
fn conditional_revalidation_uses_the_strong_validator() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", PNG);
    let reader = reader(dir.path());
    let etag = reader.open("a.png").unwrap().meta().validator.etag();
    let weak = format!("W/{etag}");

    let cached = |value: &str| {
        get(
            &reader,
            "a.png",
            RequestHeaders {
                if_none_match: Some(value),
                ..RequestHeaders::default()
            },
        )
    };
    for value in [etag.as_str(), weak.as_str(), "*", &format!("\"x\", {etag}")] {
        let response = cached(value);
        assert_eq!(response.status, 304, "{value}");
        assert_eq!(response.header("ETag"), Some(etag.as_str()));
        assert!(response.body.is_none());
    }
    assert_eq!(cached("\"stale\"").status, 200);

    let guarded = |value: &str| {
        get(
            &reader,
            "a.png",
            RequestHeaders {
                if_match: Some(value),
                ..RequestHeaders::default()
            },
        )
        .status
    };
    assert_eq!(guarded(&etag), 200);
    assert_eq!(guarded("*"), 200);
    assert_eq!(guarded(&weak), 412, "If-Match uses strong comparison");
    assert_eq!(guarded("\"stale\""), 412);
    assert_eq!(cached("\"a,*,b\"").status, 200);
    assert_eq!(guarded("\"a,*,b\""), 412);
    assert_eq!(cached(&format!("\"a,*,b\", {etag}")).status, 304);

    let if_range = |value: &str| {
        get(
            &reader,
            "a.png",
            RequestHeaders {
                range: Some("bytes=0-3"),
                if_range: Some(value),
                ..RequestHeaders::default()
            },
        )
        .status
    };
    assert_eq!(if_range(&etag), 206);
    assert_eq!(if_range(&weak), 200);
    assert_eq!(if_range("Wed, 21 Oct 2015 07:28:00 GMT"), 200);
    assert_eq!(reader.open_handles(), 0);
}

#[test]
fn validator_changes_for_different_bytes_with_identical_stat_identity() {
    let stamp = FileStamp {
        dev: 1,
        ino: 2,
        len: PDF_V1.len() as u64,
        mtime_ns: 3,
        ctime_ns: 4,
        nlink: 1,
    };
    let first = Validator::compute(&stamp, "doc.pdf", PDF_V1);
    let mut changed = PDF_V1.to_vec();
    changed[10] ^= 1;
    let second = Validator::compute(&stamp, "doc.pdf", &changed);
    assert_ne!(first, second);
}

#[test]
fn content_snapshot_validator_and_stream_are_bound_to_opened_bytes() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = PDF_V1.to_vec();
    write(dir.path(), "doc.pdf", &bytes);
    let reader = reader_with(dir.path(), small_chunks());
    let mut body = reader.open("doc.pdf").unwrap().body(None);
    let validator = body.meta().validator.clone();
    let mut buf = [0; 8];
    assert_eq!(body.read_chunk(&mut buf).unwrap(), 8);
    bytes[10] ^= 1;
    let path = dir.path().join("doc.pdf");
    let opened_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::fs::write(&path, &bytes).unwrap();
    // A same-length rewrite within one kernel timestamp tick leaves the stamp
    // unchanged, so move the mtime explicitly.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(opened_mtime + Duration::from_secs(1))
        .unwrap();
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::ChangedDuringRead)
    ));
    assert_ne!(reader.open("doc.pdf").unwrap().meta().validator, validator);
}

#[test]
fn nested_root_inserted_after_open_and_root_path_swap_are_refused() {
    require_beneath!();
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("wt");
    write(&root, "vendor/logo.png", PNG);
    let reader = reader_with(&root, small_chunks());
    let mut body = reader.open("vendor/logo.png").unwrap().body(None);
    write(&root, "vendor/.git", b"gitdir: elsewhere");
    let mut buf = [0; 8];
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::CrossesRoot)
    ));

    std::fs::remove_file(root.join("vendor/.git")).unwrap();
    let opened = reader.open("vendor/logo.png").unwrap();
    let moved = base.path().join("moved-wt");
    std::fs::rename(&root, &moved).unwrap();
    write(&root, "vendor/logo.png", PNG);
    assert!(matches!(
        opened.respond(&RequestHeaders::default()),
        Err(ResourceError::PathChanged)
    ));
}

#[test]
fn stale_conditional_response_after_replacement_is_revalidated() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader(dir.path());
    let opened = reader.open("doc.pdf").unwrap();
    replace_atomically(dir.path(), "doc.pdf", PDF_V2);
    assert!(matches!(
        opened.respond(&RequestHeaders {
            if_none_match: Some("*"),
            ..RequestHeaders::default()
        }),
        Err(ResourceError::PathChanged)
    ));
}

#[test]
fn expired_conditional_response_is_rejected() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", PNG);
    let reader = reader(dir.path());
    let mut handle = reader.open("a.png").unwrap();
    handle.deadline = Instant::now();
    assert!(matches!(
        handle.respond(&RequestHeaders {
            if_none_match: Some("*"),
            ..RequestHeaders::default()
        }),
        Err(ResourceError::TimedOut)
    ));
}

#[test]
fn unsupported_platform_returns_typed_error_at_construction() {
    if BENEATH_RESOLUTION_SUPPORTED {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        ResourceReader::new(dir.path(), all_set(), ResourceLimits::DEFAULT),
        Err(ResourceError::Unsupported)
    ));
}

#[test]
fn oversized_request_headers_are_refused() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", PNG);
    let reader = reader(dir.path());
    let long = format!("bytes=0-{}", "9".repeat(2000));
    let result = reader.open("a.png").unwrap().respond(&ranged(&long));
    assert!(matches!(result, Err(ResourceError::InputTooLarge(_))));
    assert_eq!(reader.open_handles(), 0);
}

#[test]
fn validator_is_stable_per_version_and_moves_on_every_change() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader(dir.path());
    let v1 = reader.open("doc.pdf").unwrap().meta().validator.clone();
    assert_eq!(reader.open("doc.pdf").unwrap().meta().validator, v1);
    assert_eq!(
        reader.open_version("doc.pdf", &v1).unwrap().meta().len,
        PDF_V1.len() as u64
    );

    replace_atomically(dir.path(), "doc.pdf", PDF_V2);
    let v2 = reader.open("doc.pdf").unwrap().meta().validator.clone();
    assert_ne!(v1, v2);

    // In-place rewrite with identical length still changes the version.
    let mut same_len = PDF_V2.to_vec();
    same_len[10] ^= 0x20;
    std::fs::write(dir.path().join("doc.pdf"), &same_len).unwrap();
    let v3 = reader.open("doc.pdf").unwrap().meta().validator.clone();
    assert_ne!(v2, v3);
}

#[test]
fn pdf_changed_between_range_requests_is_never_mixed() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader(dir.path());

    // First request: a viewer reads the head of version one.
    let mut first = get(&reader, "doc.pdf", ranged("bytes=0-9"));
    let v1 = first.header("ETag").unwrap().to_owned();
    assert_eq!(drain(first.body.as_mut().unwrap()).unwrap(), &PDF_V1[..10]);

    replace_atomically(dir.path(), "doc.pdf", PDF_V2);

    // A range conditioned on version one gets the whole new version instead.
    let mut second = get(
        &reader,
        "doc.pdf",
        RequestHeaders {
            range: Some("bytes=10-"),
            if_range: Some(&v1),
            ..RequestHeaders::default()
        },
    );
    assert_eq!(second.status, 200);
    assert_ne!(second.header("ETag").unwrap(), v1);
    assert_eq!(drain(second.body.as_mut().unwrap()).unwrap(), PDF_V2);

    // A range pinned to version one is refused.
    let pinned = get(
        &reader,
        "doc.pdf",
        RequestHeaders {
            range: Some("bytes=10-"),
            if_match: Some(&v1),
            ..RequestHeaders::default()
        },
    );
    assert_eq!(pinned.status, 412);
    assert!(pinned.body.is_none());

    let v1 = Validator(v1.trim_matches('"').to_owned());
    assert!(matches!(
        reader.open_version("doc.pdf", &v1),
        Err(ResourceError::VersionChanged)
    ));
}

// ---- changes during a read ----

fn small_chunks() -> ResourceLimits {
    ResourceLimits {
        chunk_bytes: 8,
        ..ResourceLimits::DEFAULT
    }
}

#[test]
fn chunks_are_bounded_by_the_memory_limit() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader_with(dir.path(), small_chunks());
    let mut body = reader.open("doc.pdf").unwrap().body(None);
    let mut buf = vec![0u8; 4096];
    let mut collected = Vec::new();
    loop {
        let n = body.read_chunk(&mut buf).unwrap();
        assert!(n <= 8);
        if n == 0 {
            break;
        }
        collected.extend_from_slice(&buf[..n]);
    }
    assert_eq!(collected, PDF_V1);
}

#[test]
fn atomic_replacement_during_a_read_fails_the_read() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader_with(dir.path(), small_chunks());
    let mut body = reader.open("doc.pdf").unwrap().body(None);
    let mut buf = [0u8; 8];
    assert_eq!(body.read_chunk(&mut buf).unwrap(), 8);
    replace_atomically(dir.path(), "doc.pdf", PDF_V2);
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::PathChanged)
    ));
}

#[test]
fn rename_during_a_read_fails_the_read() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader_with(dir.path(), small_chunks());
    let mut body = reader.open("doc.pdf").unwrap().body(None);
    let mut buf = [0u8; 8];
    assert_eq!(body.read_chunk(&mut buf).unwrap(), 8);
    std::fs::rename(dir.path().join("doc.pdf"), dir.path().join("moved.pdf")).unwrap();
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::PathChanged)
    ));
}

#[test]
fn truncation_and_in_place_writes_during_a_read_fail_the_read() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "doc.pdf", PDF_V1);
    let reader = reader_with(dir.path(), small_chunks());
    let mut buf = [0u8; 8];

    let mut body = reader.open("doc.pdf").unwrap().body(None);
    assert_eq!(body.read_chunk(&mut buf).unwrap(), 8);
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("doc.pdf"))
        .unwrap()
        .set_len(4)
        .unwrap();
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::ChangedDuringRead)
    ));
    drop(body);

    write(dir.path(), "doc.pdf", PDF_V1);
    let mut body = reader.open("doc.pdf").unwrap().body(None);
    assert_eq!(body.read_chunk(&mut buf).unwrap(), 8);
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("doc.pdf"))
            .unwrap();
        file.write_all(b"appended").unwrap();
    }
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::ChangedDuringRead)
    ));
}

// ---- concurrency, time and release ----

#[test]
fn open_handle_limit_is_enforced_and_released_on_cancel_and_close() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", PNG);
    let reader = reader_with(
        dir.path(),
        ResourceLimits {
            max_open_handles: 2,
            ..ResourceLimits::DEFAULT
        },
    );
    let first = reader.open("a.png").unwrap();
    let mut second = reader.open("a.png").unwrap().body(None);
    assert_eq!(reader.open_handles(), 2);
    assert!(matches!(reader.open("a.png"), Err(ResourceError::Busy)));

    // Cancel: drop a handle mid-flight.
    drop(first);
    assert_eq!(reader.open_handles(), 1);
    let third = reader.open("a.png").unwrap();

    // Close: an explicit close after a partial read.
    let mut buf = [0u8; 4];
    assert_eq!(second.read_chunk(&mut buf).unwrap(), 4);
    second.close();
    assert_eq!(reader.open_handles(), 1);

    // A cloned reader shares the same limit.
    let clone = reader.clone();
    let _fourth = clone.open("a.png").unwrap();
    assert!(matches!(clone.open("a.png"), Err(ResourceError::Busy)));
    drop(third);
    drop(_fourth);
    assert_eq!(reader.open_handles(), 0);

    // Failed opens never leak a slot.
    for _ in 0..4 {
        assert!(reader.open("missing.png").is_err());
    }
    assert_eq!(reader.open_handles(), 0);
}

#[test]
fn expired_handles_stop_reading() {
    require_beneath!();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", PNG);
    // Opening reads the whole snapshot, so a lifetime that is already over
    // fails there.
    let expired = reader_with(
        dir.path(),
        ResourceLimits {
            handle_lifetime: Duration::ZERO,
            ..ResourceLimits::DEFAULT
        },
    );
    assert!(matches!(
        expired.open("a.png"),
        Err(ResourceError::TimedOut)
    ));
    assert_eq!(expired.open_handles(), 0);

    let lifetime = Duration::from_secs(1);
    let reader = reader_with(
        dir.path(),
        ResourceLimits {
            handle_lifetime: lifetime,
            ..ResourceLimits::DEFAULT
        },
    );
    let mut body = reader.open("a.png").unwrap().body(None);
    std::thread::sleep(lifetime);
    let mut buf = [0u8; 16];
    assert!(matches!(
        body.read_chunk(&mut buf),
        Err(ResourceError::TimedOut)
    ));
    drop(body);
    assert_eq!(reader.open_handles(), 0);
}

#[test]
fn errors_map_to_http_statuses() {
    assert_eq!(ResourceError::InvalidPath("x").http_status(), 400);
    assert_eq!(ResourceError::NotAllowed.http_status(), 403);
    assert_eq!(ResourceError::UnsafeLink.http_status(), 403);
    assert_eq!(ResourceError::CrossesRoot.http_status(), 403);
    assert_eq!(ResourceError::NotFound.http_status(), 404);
    assert_eq!(ResourceError::NotRegular.http_status(), 404);
    assert_eq!(
        ResourceError::TooLarge { len: 2, max: 1 }.http_status(),
        413
    );
    assert_eq!(ResourceError::TypeMismatch.http_status(), 415);
    assert_eq!(ResourceError::VersionChanged.http_status(), 412);
    assert_eq!(ResourceError::Busy.http_status(), 503);
    assert_eq!(ResourceError::TimedOut.http_status(), 504);
}
