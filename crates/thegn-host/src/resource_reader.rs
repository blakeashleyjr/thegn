//! Revision-consistent bytes for one selected local file (THE-2427).
//!
//! A `ResourceReader` is bound to one authorized worktree root and one
//! `ResourceSet` (which images, documents and explicitly approved assets may
//! be served). `ResourceReader::open` resolves a worktree-relative path to a
//! regular file and returns a `ResourceHandle` carrying typed metadata and a
//! strong per-version `Validator`. The handle answers HTTP-shaped requests
//! (`ResourceHandle::respond`: full, single-range, conditional) and streams
//! the selected bytes in bounded chunks through a `Body`.
//!
//! The reader is transport-independent: it knows HTTP header *values* and
//! status codes, not sockets. A browser-facing route wires it in once the
//! access contract lands; `preview.fetch` (`preview_fetch.rs`) is a separate
//! bounded text diagnostic and does not use this module.
//!
//! # Safety contract
//!
//! - The path is checked lexically first: it must be non-empty, relative, use
//!   `/` separators only, and contain no empty, `.` or `..` components, no
//!   backslash and no control character. Non-canonical variants are refused,
//!   never normalized.
//! - The root is held open as a directory descriptor. The file is opened with
//!   one beneath-root lookup that follows no symlink (or magic link) in any
//!   component and crosses no mount point. A hard-linked file (link count above
//!   one) is refused, since its bytes may also belong to another tree.
//! - A `.git` component, or a directory beneath the root that holds a `.git`
//!   entry (a nested repository, worktree or submodule), is another root and is
//!   refused.
//! - Only regular files are served: directories (no listing), FIFOs, sockets
//!   and devices are refused.
//! - Image, PDF and font types are checked against leading magic bytes; CSS
//!   and approved opaque binary assets are admitted by exact resource-set
//!   entry. Representation responses carry the fixed MIME type and nosniff;
//!   bodyless conditional and unsatisfiable responses carry no Content-Type.
//! - A bounded immutable byte snapshot supplies the body, and its digest forms
//!   the strong validator. The source path and nested-root policy are checked
//!   before metadata responses and every chunk.
//!
//! # Limits
//!
//! `ResourceLimits::DEFAULT` documents the defaults: 4 KiB paths, 255-byte
//! components, 64 levels, 1 KiB request header values, 64 MiB files, eight
//! concurrently open handles per reader, 64 KiB per chunk and a 30-second
//! lifetime per handle. Dropping a handle or body (cancel) or calling
//! `Body::close` releases the descriptor and the concurrency slot.
//!
//! Every call here does blocking file I/O; callers run it off the event loop.

// Wired by the browser resource route once the access contract lands; the
// module is exercised by its tests until then.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use crate::platform::open_beneath::{self, BeneathRefusal, FileStamp};

/// Input, concurrency, time and memory bounds for one reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResourceLimits {
    /// Longest accepted relative path, in bytes.
    pub(crate) max_path_bytes: usize,
    /// Longest accepted path component, in bytes.
    pub(crate) max_component_bytes: usize,
    /// Most path components.
    pub(crate) max_depth: usize,
    /// Longest accepted `Range` / `If-*` header value, in bytes.
    pub(crate) max_header_bytes: usize,
    /// Largest servable file, in bytes.
    pub(crate) max_file_bytes: u64,
    /// Most handles (and bodies) open at once through one reader.
    pub(crate) max_open_handles: usize,
    /// Most bytes returned by one `Body::read_chunk` call.
    pub(crate) chunk_bytes: usize,
    /// How long a handle may be used after it is opened.
    pub(crate) handle_lifetime: Duration,
}

impl ResourceLimits {
    pub(crate) const DEFAULT: Self = Self {
        max_path_bytes: 4 * 1024,
        max_component_bytes: 255,
        max_depth: 64,
        max_header_bytes: 1024,
        max_file_bytes: 64 * 1024 * 1024,
        max_open_handles: 8,
        chunk_bytes: 64 * 1024,
        handle_lifetime: Duration::from_secs(30),
    };
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A servable file type. The MIME type is fixed per variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResourceType {
    Png,
    Jpeg,
    Gif,
    Webp,
    Pdf,
    Css,
    Woff,
    Woff2,
    Binary,
}

/// Which part of the resource set admits a type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResourceClass {
    Image,
    Document,
    Asset,
}

impl ResourceType {
    pub(crate) fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Pdf => "application/pdf",
            Self::Css => "text/css; charset=utf-8",
            Self::Woff => "font/woff",
            Self::Woff2 => "font/woff2",
            Self::Binary => "application/octet-stream",
        }
    }

    pub(crate) fn class(self) -> ResourceClass {
        match self {
            Self::Png | Self::Jpeg | Self::Gif | Self::Webp => ResourceClass::Image,
            Self::Pdf => ResourceClass::Document,
            Self::Css | Self::Woff | Self::Woff2 | Self::Binary => ResourceClass::Asset,
        }
    }

    /// Opaque binary is downloaded; every other type renders inline.
    fn disposition(self) -> &'static str {
        match self {
            Self::Binary => "attachment",
            _ => "inline",
        }
    }

    /// Image and document types by extension (ASCII case-insensitive). Asset
    /// types are only ever admitted by explicit approval.
    fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "gif" => Some(Self::Gif),
            "webp" => Some(Self::Webp),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }

    /// Whether the file's leading bytes agree with the declared type.
    fn magic_ok(self, head: &[u8]) -> bool {
        match self {
            Self::Png => head.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Jpeg => head.starts_with(b"\xff\xd8\xff"),
            Self::Gif => head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a"),
            Self::Webp => head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP",
            Self::Pdf => head.starts_with(b"%PDF-"),
            Self::Woff => head.starts_with(b"wOFF"),
            Self::Woff2 => head.starts_with(b"wOF2"),
            Self::Css | Self::Binary => true,
        }
    }
}

/// The type an explicitly approved asset is served as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssetType {
    Css,
    Woff,
    Woff2,
    Binary,
}

impl AssetType {
    fn resource_type(self) -> ResourceType {
        match self {
            Self::Css => ResourceType::Css,
            Self::Woff => ResourceType::Woff,
            Self::Woff2 => ResourceType::Woff2,
            Self::Binary => ResourceType::Binary,
        }
    }
}

/// Which files a reader may serve: images and PDFs by extension when enabled,
/// plus individually approved asset paths.
#[derive(Debug, Clone, Default)]
pub(crate) struct ResourceSet {
    images: bool,
    documents: bool,
    assets: BTreeMap<String, AssetType>,
}

impl ResourceSet {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_images(mut self) -> Self {
        self.images = true;
        self
    }

    pub(crate) fn with_documents(mut self) -> Self {
        self.documents = true;
        self
    }

    /// Approve one exact worktree-relative path as an asset of `kind`.
    pub(crate) fn approve_asset(
        mut self,
        rel: &str,
        kind: AssetType,
    ) -> Result<Self, ResourceError> {
        validate_rel(rel, &ResourceLimits::DEFAULT)?;
        self.assets.insert(rel.to_owned(), kind);
        Ok(self)
    }

    fn classify(&self, rel: &str) -> Option<ResourceType> {
        if let Some(kind) = self.assets.get(rel) {
            return Some(kind.resource_type());
        }
        let name = rel.rsplit('/').next()?;
        let (stem, ext) = name.rsplit_once('.')?;
        if stem.is_empty() {
            return None;
        }
        let kind = ResourceType::from_extension(ext)?;
        let admitted = match kind.class() {
            ResourceClass::Image => self.images,
            ResourceClass::Document => self.documents,
            ResourceClass::Asset => false,
        };
        admitted.then_some(kind)
    }
}

/// Why a resource could not be opened or read.
#[derive(Debug)]
pub(crate) enum ResourceError {
    /// The path is not a plain relative path (absolute, empty component, `.`,
    /// `..`, backslash, control character).
    InvalidPath(&'static str),
    /// A path or header value exceeds its documented limit.
    InputTooLarge(&'static str),
    /// The resource set does not admit this path.
    NotAllowed,
    NotFound,
    /// A directory, FIFO, socket or device.
    NotRegular,
    /// A symlink in any component, or a hard-linked file.
    UnsafeLink,
    /// The path enters another root: a nested repository, `.git`, another
    /// mount, or outside the worktree.
    CrossesRoot,
    TooLarge {
        len: u64,
        max: u64,
    },
    /// The reader's open-handle limit is reached.
    Busy,
    /// The file's leading bytes do not match its declared type.
    TypeMismatch,
    /// The file is no longer the version the caller pinned.
    VersionChanged,
    /// The open file was written or truncated during a read.
    ChangedDuringRead,
    /// The path stopped resolving to the open file during a read.
    PathChanged,
    /// The handle outlived its lifetime.
    TimedOut,
    /// Beneath-root resolution is not available on this platform.
    Unsupported,
    Io(io::Error),
}

impl ResourceError {
    /// The HTTP status a transport should answer with.
    pub(crate) fn http_status(&self) -> u16 {
        match self {
            Self::InvalidPath(_) => 400,
            Self::InputTooLarge(_) => 414,
            Self::NotAllowed | Self::UnsafeLink | Self::CrossesRoot => 403,
            Self::NotFound | Self::NotRegular => 404,
            Self::TooLarge { .. } => 413,
            Self::TypeMismatch => 415,
            Self::Busy => 503,
            Self::VersionChanged => 412,
            Self::ChangedDuringRead | Self::PathChanged => 409,
            Self::TimedOut => 504,
            Self::Unsupported => 501,
            Self::Io(_) => 500,
        }
    }
}

impl std::fmt::Display for ResourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPath(why) => write!(f, "invalid resource path: {why}"),
            Self::InputTooLarge(what) => write!(f, "{what} exceeds its limit"),
            Self::NotAllowed => f.write_str("resource is not in the allowed set"),
            Self::NotFound => f.write_str("resource not found"),
            Self::NotRegular => f.write_str("resource is not a regular file"),
            Self::UnsafeLink => f.write_str("resource path contains a link"),
            Self::CrossesRoot => f.write_str("resource path enters another root"),
            Self::TooLarge { len, max } => {
                write!(f, "resource is {len} bytes, over the {max}-byte limit")
            }
            Self::Busy => f.write_str("too many open resources"),
            Self::TypeMismatch => f.write_str("resource content does not match its type"),
            Self::VersionChanged => f.write_str("resource version changed"),
            Self::ChangedDuringRead => f.write_str("resource changed during read"),
            Self::PathChanged => f.write_str("resource path changed during read"),
            Self::TimedOut => f.write_str("resource handle expired"),
            Self::Unsupported => f.write_str("resource reads are unsupported on this platform"),
            Self::Io(error) => write!(f, "resource I/O: {error}"),
        }
    }
}

impl std::error::Error for ResourceError {}

fn open_error(error: io::Error) -> ResourceError {
    match open_beneath::beneath_refusal(&error) {
        Some(BeneathRefusal::Link) => return ResourceError::UnsafeLink,
        Some(BeneathRefusal::CrossesRoot) => return ResourceError::CrossesRoot,
        None => {}
    }
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => ResourceError::NotFound,
        // The lexical check already passed, so this is the opened entry's
        // "not a regular file" refusal.
        io::ErrorKind::InvalidInput | io::ErrorKind::IsADirectory => ResourceError::NotRegular,
        io::ErrorKind::Unsupported => ResourceError::Unsupported,
        _ => ResourceError::Io(error),
    }
}

/// Lexically validate a worktree-relative path. Refuses rather than normalizes.
fn validate_rel(rel: &str, limits: &ResourceLimits) -> Result<PathBuf, ResourceError> {
    if rel.is_empty() {
        return Err(ResourceError::InvalidPath("empty"));
    }
    if rel.len() > limits.max_path_bytes {
        return Err(ResourceError::InputTooLarge("resource path"));
    }
    if rel.chars().any(char::is_control) {
        return Err(ResourceError::InvalidPath("control character"));
    }
    if rel.contains('\\') {
        return Err(ResourceError::InvalidPath("backslash separator"));
    }
    if rel.starts_with('/') {
        return Err(ResourceError::InvalidPath("absolute"));
    }
    let mut depth = 0usize;
    for part in rel.split('/') {
        depth += 1;
        match part {
            "" => return Err(ResourceError::InvalidPath("empty component")),
            "." | ".." => return Err(ResourceError::InvalidPath("dot component")),
            _ if part.len() > limits.max_component_bytes => {
                return Err(ResourceError::InputTooLarge("resource path component"));
            }
            _ => {}
        }
    }
    if depth > limits.max_depth {
        return Err(ResourceError::InputTooLarge("resource path depth"));
    }
    Ok(PathBuf::from(rel))
}

/// A strong validator for one version of one file. Stable while the file is
/// unchanged; any write, truncation, replacement or rename changes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Validator(String);

impl Validator {
    fn compute(root: &FileStamp, rel: &str, content: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"thegn-resource-v1\0");
        hash.update(root.dev.to_le_bytes());
        hash.update(root.ino.to_le_bytes());
        hash.update(rel.as_bytes());
        hash.update(b"\0");
        hash.update((content.len() as u64).to_le_bytes());
        hash.update(content);
        let digest = hash.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest.iter() {
            hex.push_str(&format!("{byte:02x}"));
        }
        Self(hex)
    }

    /// The quoted strong entity tag.
    pub(crate) fn etag(&self) -> String {
        format!("\"{}\"", self.0)
    }

    /// Whether an `If-Match` / `If-None-Match` list names this version. Weak
    /// tags match only under weak comparison.
    fn listed_in(&self, header: &str, weak: bool) -> bool {
        let header = header.trim();
        if header == "*" {
            return true;
        }
        split_entity_tags(header).into_iter().any(|tag| {
            let (is_weak, opaque) = match tag.strip_prefix("W/") {
                Some(rest) => (true, rest),
                None => (false, tag),
            };
            (weak || !is_weak)
                && opaque.strip_prefix('"').and_then(|t| t.strip_suffix('"'))
                    == Some(self.0.as_str())
        })
    }

    /// Strong comparison for `If-Range`; an HTTP-date never matches, so a
    /// date-conditioned range falls back to the full current version.
    fn matches_if_range(&self, header: &str) -> bool {
        header
            .trim()
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            == Some(self.0.as_str())
    }
}

fn split_entity_tags(header: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let mut quoted = false;
    let mut start = 0;
    for (index, byte) in header.bytes().enumerate() {
        if byte == b'"' {
            quoted = !quoted;
        }
        if byte == b',' && !quoted {
            tags.push(header[start..index].trim());
            start = index + 1;
        }
    }
    tags.push(header[start..].trim());
    tags
}

/// Typed metadata of an opened resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResourceMeta {
    pub(crate) rel: String,
    pub(crate) resource_type: ResourceType,
    pub(crate) len: u64,
    pub(crate) validator: Validator,
}

impl ResourceMeta {
    pub(crate) fn mime(&self) -> &'static str {
        self.resource_type.mime()
    }
}

struct Inner {
    root: File,
    root_path: PathBuf,
    root_stamp: FileStamp,
    set: ResourceSet,
    limits: ResourceLimits,
    open: AtomicUsize,
}

/// One concurrency slot; returned on drop.
struct Permit(Arc<Inner>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Serves bytes from one authorized worktree. Cheap to clone; clones share
/// the open-handle limit.
#[derive(Clone)]
pub(crate) struct ResourceReader {
    inner: Arc<Inner>,
}

impl ResourceReader {
    /// Bind a reader to `worktree_root` (resolved once, then held open).
    pub(crate) fn new(
        worktree_root: &Path,
        set: ResourceSet,
        limits: ResourceLimits,
    ) -> Result<Self, ResourceError> {
        if !open_beneath::BENEATH_RESOLUTION_SUPPORTED {
            return Err(ResourceError::Unsupported);
        }
        let root_path = worktree_root.canonicalize().map_err(open_error)?;
        let root = open_beneath::open_root_dir(&root_path).map_err(open_error)?;
        let root_stamp = open_beneath::file_stamp(&root).map_err(ResourceError::Io)?;
        Ok(Self {
            inner: Arc::new(Inner {
                root,
                root_path,
                root_stamp,
                set,
                limits,
                open: AtomicUsize::new(0),
            }),
        })
    }

    /// Handles (and bodies) currently open through this reader.
    pub(crate) fn open_handles(&self) -> usize {
        self.inner.open.load(Ordering::Acquire)
    }

    /// Open `rel` if it is an allowed regular file inside the worktree.
    pub(crate) fn open(&self, rel: &str) -> Result<ResourceHandle, ResourceError> {
        let limits = &self.inner.limits;
        let rel_path = validate_rel(rel, limits)?;
        let resource_type = self
            .inner
            .set
            .classify(rel)
            .ok_or(ResourceError::NotAllowed)?;
        // Decided by the name alone, so it does not reveal whether the file
        // exists.
        if rel.split('/').any(|part| part.eq_ignore_ascii_case(".git")) {
            return Err(ResourceError::CrossesRoot);
        }
        let permit = self.acquire()?;
        let file = open_beneath::open_regular_beneath_dir(&self.inner.root, &rel_path, true)
            .map_err(open_error)?;
        self.refuse_nested_roots(&rel_path)?;
        let stamp = open_beneath::file_stamp(&file).map_err(ResourceError::Io)?;
        if stamp.nlink > 1 {
            return Err(ResourceError::UnsafeLink);
        }
        if stamp.dev != self.inner.root_stamp.dev {
            return Err(ResourceError::CrossesRoot);
        }
        if stamp.len > limits.max_file_bytes {
            return Err(ResourceError::TooLarge {
                len: stamp.len,
                max: limits.max_file_bytes,
            });
        }
        let mut content = vec![
            0;
            usize::try_from(stamp.len)
                .map_err(|_| ResourceError::InputTooLarge("resource"))?
        ];
        let content_len = read_full_at(&file, &mut content, 0).map_err(ResourceError::Io)?;
        if content_len != content.len() {
            return Err(ResourceError::ChangedDuringRead);
        }
        if !resource_type.magic_ok(&content[..content.len().min(16)]) {
            return Err(ResourceError::TypeMismatch);
        }
        let validator = Validator::compute(&self.inner.root_stamp, rel, &content);
        let stamp_after = open_beneath::file_stamp(&file).map_err(ResourceError::Io)?;
        if stamp_after != stamp {
            return Err(ResourceError::ChangedDuringRead);
        }
        let snapshot: Arc<[u8]> = content.into();
        let handle = ResourceHandle {
            meta: ResourceMeta {
                rel: rel.to_owned(),
                resource_type,
                len: stamp.len,
                validator,
            },
            file,
            snapshot,
            rel: rel_path,
            stamp,
            deadline: Instant::now() + limits.handle_lifetime,
            permit,
        };
        handle.verify()?;
        Ok(handle)
    }

    /// Open `rel` only if it is still the version `expected` names.
    pub(crate) fn open_version(
        &self,
        rel: &str,
        expected: &Validator,
    ) -> Result<ResourceHandle, ResourceError> {
        let handle = self.open(rel)?;
        if &handle.meta.validator != expected {
            return Err(ResourceError::VersionChanged);
        }
        Ok(handle)
    }

    fn acquire(&self) -> Result<Permit, ResourceError> {
        let max = self.inner.limits.max_open_handles;
        self.inner
            .open
            .try_update(Ordering::AcqRel, Ordering::Acquire, |open| {
                (open < max).then_some(open + 1)
            })
            .map_err(|_| ResourceError::Busy)?;
        Ok(Permit(Arc::clone(&self.inner)))
    }

    /// Refuse directories that are themselves another repository root (they
    /// hold a `.git` file or directory). The descriptor
    /// lookup that follows is what pins the bytes; this is the policy check.
    fn refuse_nested_roots(&self, rel_path: &Path) -> Result<(), ResourceError> {
        if open_beneath::has_nested_git_dir(&self.inner.root, rel_path)
            .map_err(|_| ResourceError::PathChanged)?
        {
            return Err(ResourceError::CrossesRoot);
        }
        Ok(())
    }
}

/// Fill `buf` from `offset` until it is full or the file ends.
fn read_full_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match open_beneath::read_at(file, &mut buf[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// One opened version of one file. Dropping it releases the descriptor and
/// the reader's concurrency slot.
pub(crate) struct ResourceHandle {
    meta: ResourceMeta,
    file: File,
    snapshot: Arc<[u8]>,
    rel: PathBuf,
    stamp: FileStamp,
    deadline: Instant,
    permit: Permit,
}

/// An inclusive byte range within a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteRange {
    pub(crate) start: u64,
    pub(crate) end: u64,
}

/// The request headers that select and condition a response. Values are the
/// raw header values; absent headers are `None`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RequestHeaders<'a> {
    pub(crate) range: Option<&'a str>,
    pub(crate) if_range: Option<&'a str>,
    pub(crate) if_match: Option<&'a str>,
    pub(crate) if_none_match: Option<&'a str>,
}

/// A planned response: status, headers and, for 200/206, the body to stream.
pub(crate) struct ResourceResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Option<Body>,
}

impl ResourceResponse {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RangeOutcome {
    /// No usable range: serve the whole representation.
    Ignore,
    Satisfiable(ByteRange),
    Unsatisfiable,
}

/// Parse one `Range` value against a representation of `len` bytes. Invalid
/// syntax, other units and multi-range requests are ignored (served whole).
fn parse_range(value: &str, len: u64) -> RangeOutcome {
    let value = value.trim();
    let Some((unit, spec)) = value.split_once('=') else {
        return RangeOutcome::Ignore;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return RangeOutcome::Ignore;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return RangeOutcome::Ignore;
    };
    let number = |text: &str| -> Option<u64> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        // Saturate: a position past u64 is past any file.
        Some(text.parse::<u64>().unwrap_or(u64::MAX))
    };
    match (first.is_empty(), last.is_empty()) {
        (true, true) => RangeOutcome::Ignore,
        (true, false) => {
            let Some(suffix) = number(last) else {
                return RangeOutcome::Ignore;
            };
            if suffix == 0 || len == 0 {
                return RangeOutcome::Unsatisfiable;
            }
            RangeOutcome::Satisfiable(ByteRange {
                start: len.saturating_sub(suffix),
                end: len - 1,
            })
        }
        (false, _) => {
            let Some(start) = number(first) else {
                return RangeOutcome::Ignore;
            };
            let end = if last.is_empty() {
                u64::MAX
            } else {
                match number(last) {
                    Some(end) if end >= start => end,
                    _ => return RangeOutcome::Ignore,
                }
            };
            if start >= len {
                return RangeOutcome::Unsatisfiable;
            }
            RangeOutcome::Satisfiable(ByteRange {
                start,
                end: end.min(len - 1),
            })
        }
    }
}

/// RFC 8187 `filename*` value: UTF-8, percent-encoded outside `attr-char`.
fn encode_filename(name: &str) -> String {
    let mut out = String::from("UTF-8''");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl ResourceHandle {
    pub(crate) fn meta(&self) -> &ResourceMeta {
        &self.meta
    }

    /// Check the handle is still within its lifetime and still the version
    /// that was opened, both through the descriptor and through the path.
    fn verify(&self) -> Result<(), ResourceError> {
        if Instant::now() >= self.deadline {
            return Err(ResourceError::TimedOut);
        }
        // The path must still name the opened inode: a rename, removal or
        // atomic replacement is a path change even though the descriptor
        // still reads the old bytes.
        let root_check = open_beneath::open_root_dir(&self.permit.0.root_path)
            .map_err(|_| ResourceError::PathChanged)?;
        let checked_root = open_beneath::file_stamp(&root_check).map_err(ResourceError::Io)?;
        if (checked_root.dev, checked_root.ino)
            != (self.permit.0.root_stamp.dev, self.permit.0.root_stamp.ino)
        {
            return Err(ResourceError::PathChanged);
        }
        if open_beneath::has_nested_git_dir(&self.permit.0.root, &self.rel)
            .map_err(|_| ResourceError::PathChanged)?
        {
            return Err(ResourceError::CrossesRoot);
        }
        let again = open_beneath::open_regular_beneath_dir(&self.permit.0.root, &self.rel, true)
            .map_err(|_| ResourceError::PathChanged)?;
        let resolved = open_beneath::file_stamp(&again).map_err(ResourceError::Io)?;
        if (resolved.dev, resolved.ino) != (self.stamp.dev, self.stamp.ino) {
            return Err(ResourceError::PathChanged);
        }
        // Same inode: any size, time or link change is a write in place.
        let now = open_beneath::file_stamp(&self.file).map_err(ResourceError::Io)?;
        if now != self.stamp {
            return Err(ResourceError::ChangedDuringRead);
        }
        if Instant::now() >= self.deadline {
            return Err(ResourceError::TimedOut);
        }
        Ok(())
    }

    fn common_headers(&self, headers: &mut Vec<(&'static str, String)>) {
        headers.push(("ETag", self.meta.validator.etag()));
        headers.push(("Accept-Ranges", "bytes".to_owned()));
        headers.push(("Cache-Control", "no-cache".to_owned()));
        headers.push(("X-Content-Type-Options", "nosniff".to_owned()));
        headers.push(("Cross-Origin-Resource-Policy", "same-origin".to_owned()));
    }

    fn empty_response(
        self,
        status: u16,
        extra: Option<(&'static str, String)>,
    ) -> ResourceResponse {
        let mut headers = Vec::new();
        self.common_headers(&mut headers);
        if status != 304 {
            headers.push(("Content-Length", "0".to_owned()));
        }
        headers.extend(extra);
        ResourceResponse {
            status,
            headers,
            body: None,
        }
    }

    /// Plan the response to one request: conditional checks first
    /// (`If-Match` → 412, `If-None-Match` → 304), then the range (`If-Range`
    /// guards it; 206 or 416), else the full 200. Bodiless outcomes release the
    /// handle immediately.
    pub(crate) fn respond(
        self,
        request: &RequestHeaders<'_>,
    ) -> Result<ResourceResponse, ResourceError> {
        let max = self.permit.0.limits.max_header_bytes;
        for value in [
            request.range,
            request.if_range,
            request.if_match,
            request.if_none_match,
        ]
        .into_iter()
        .flatten()
        {
            if value.len() > max {
                return Err(ResourceError::InputTooLarge("request header"));
            }
        }
        self.verify()?;
        let validator = &self.meta.validator;
        if let Some(if_match) = request.if_match
            && !validator.listed_in(if_match, false)
        {
            return Ok(self.empty_response(412, None));
        }
        if let Some(if_none_match) = request.if_none_match
            && validator.listed_in(if_none_match, true)
        {
            return Ok(self.empty_response(304, None));
        }
        let len = self.meta.len;
        let range = match request.range {
            Some(range)
                if request
                    .if_range
                    .is_none_or(|if_range| validator.matches_if_range(if_range)) =>
            {
                parse_range(range, len)
            }
            _ => RangeOutcome::Ignore,
        };
        let (status, range) = match range {
            RangeOutcome::Unsatisfiable => {
                return Ok(
                    self.empty_response(416, Some(("Content-Range", format!("bytes */{len}"))))
                );
            }
            RangeOutcome::Satisfiable(range) => (206, Some(range)),
            RangeOutcome::Ignore => (200, None),
        };
        let mut headers = vec![("Content-Type", self.meta.mime().to_owned())];
        self.common_headers(&mut headers);
        let name = self.meta.rel.rsplit('/').next().unwrap_or_default();
        headers.push((
            "Content-Disposition",
            format!(
                "{}; filename*={}",
                self.meta.resource_type.disposition(),
                encode_filename(name)
            ),
        ));
        let body = self.body(range);
        headers.push(("Content-Length", body.remaining().to_string()));
        if let Some(range) = range {
            headers.push((
                "Content-Range",
                format!("bytes {}-{}/{len}", range.start, range.end),
            ));
        }
        Ok(ResourceResponse {
            status,
            headers,
            body: Some(body),
        })
    }

    /// Stream `range` (or the whole file). The range must lie within the file.
    pub(crate) fn body(self, range: Option<ByteRange>) -> Body {
        let (pos, end) = match range {
            Some(range) => (
                range.start.min(self.meta.len),
                range.end.saturating_add(1).min(self.meta.len),
            ),
            None => (0, self.meta.len),
        };
        Body {
            handle: self,
            pos,
            end: end.max(pos),
        }
    }
}

/// A bounded stream over one selected byte range of one version.
pub(crate) struct Body {
    handle: ResourceHandle,
    pos: u64,
    end: u64,
}

impl Body {
    pub(crate) fn meta(&self) -> &ResourceMeta {
        &self.handle.meta
    }

    /// Bytes not yet returned.
    pub(crate) fn remaining(&self) -> u64 {
        self.end - self.pos
    }

    /// Read the next chunk into `buf`, returning its length (0 at the end).
    /// A chunk is at most `ResourceLimits::chunk_bytes`. The bytes are
    /// returned only after the version is re-verified, so a change during the
    /// read is an error rather than a mixed body.
    pub(crate) fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ResourceError> {
        if self.pos == self.end {
            return Ok(0);
        }
        if Instant::now() >= self.handle.deadline {
            return Err(ResourceError::TimedOut);
        }
        let want = buf
            .len()
            .min(self.handle.permit.0.limits.chunk_bytes)
            .min(usize::try_from(self.remaining()).unwrap_or(usize::MAX));
        if want == 0 {
            return Ok(0);
        }
        self.handle.verify()?;
        let start = usize::try_from(self.pos).map_err(|_| ResourceError::ChangedDuringRead)?;
        buf[..want].copy_from_slice(&self.handle.snapshot[start..start + want]);
        let got = want;
        if Instant::now() >= self.handle.deadline {
            return Err(ResourceError::TimedOut);
        }
        self.pos += got as u64;
        Ok(got)
    }

    /// Release the descriptor and concurrency slot now.
    pub(crate) fn close(self) {}
}

#[cfg(test)]
#[path = "resource_reader_tests.rs"]
mod tests;
