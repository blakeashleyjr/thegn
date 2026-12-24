# Serve revision-consistent bytes for one selected local file

Linear: THE-2427

## Why

A live viewer for images, PDFs and approved assets in the selected worktree
needs the original bytes, served efficiently and safely. PDF viewers fetch a
file in several range requests, so a file that changes between requests must
not produce a body stitched together from two versions. `preview.fetch` is a
bounded text diagnostic and keeps that contract; it is not a byte server.

## What Changes

- Add a transport-independent resource reader in `thegn-host`
  (`src/resource_reader.rs`) bound to one authorized worktree root and one
  allowed resource set (images and PDFs by extension, assets by exact
  approved path).
- Resolve each path at open time through the held root descriptor with no
  symlink, magic link or mount crossing; refuse non-canonical path variants,
  hard links, directories, special files, `.git` and nested repository roots.
- Return typed metadata, a strong per-version validator (entity tag) and
  bounded streaming reads, re-verifying the version after every chunk.
- Plan HTTP responses for full, single-range, invalid and unsatisfiable
  ranges and for `If-Match`, `If-None-Match` and `If-Range`, with exact MIME
  types and `X-Content-Type-Options: nosniff`.
- Enforce documented path, header, file-size, open-handle, chunk and lifetime
  limits; release descriptors on cancel and close.
- Extend `platform/open_beneath.rs` with a held-root open that refuses mount
  crossings, version stamps and positional reads, so the reader stays free of
  platform `#[cfg]`.

## Not in this change

- No browser route or control-API verb exposes the reader yet. The HTTP
  integration lands with the access contract and must exercise both together
  before a live viewer is exposed.
- Beneath-root resolution is Linux-only today (`openat2`); other platforms
  fail closed with `Unsupported`. Where Linux cannot use `openat2` (before
  kernel 5.6, or under a seccomp filter), it walks each component with a
  no-follow `openat` instead. That walk detects a mount crossing by device
  number, so it does not see a bind mount of the same filesystem.
