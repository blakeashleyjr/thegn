# Tasks

## 1. Core derivation

- [x] 1.1 Detect supported source artefacts in precedence order.
- [x] 1.2 Hash source, platform, and recipe version into a stable image key.
- [x] 1.3 Add unit cases for detection, precedence, and key changes.

## 2. Integration

- [ ] 2.1 Connect the derived image to the SSH builder lifecycle. When the SSH
  bake path lands, wire start, success and failure to the same attempt token on
  the record owner, and verify both terminal outcomes through that path.
