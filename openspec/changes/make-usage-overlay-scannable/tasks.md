# Tasks — scannable usage dashboard

## 1. Compact overview

- [x] 1.1 Build one selectable overview row per account, using peak-window
      metrics and global worst-first ordering; preserve provider grouping for
      the Providers tab when it lands.
- [x] 1.2 Add a regression for a non-first peak window, displayed percentage,
      and account row order across providers.
- [ ] 1.3 Add loading/unavailable overlay-height, narrow-width rendered-content,
      and normal-width rendered-content assertions.

## 2. Detail and navigation

- [ ] 2.1 Add Overview, Providers, and History tab state with keyboard and mouse
      navigation, active account, range, source, and freshness indicators.
- [ ] 2.2 Add stable-identity account expansion/collapse and preserve selection
      and expansion through refresh; show abbreviated home compactly and full
      facts when expanded.
- [ ] 2.3 Keep token rollup collapsed by default and expose its model breakdown
      on expansion.
- [ ] 2.4 Keep forecastless available history visible with labeled limit and
      history graphs; compare only compatible units.
- [ ] 2.5 Verify navigation and widths on macOS and update affected e2e
      snapshots where required.

## 3. Codex source

- [x] 3.1 Read quota windows and cumulative token counters from admitted local
      Codex rollout events without consent; omit windows with missing usage
      percentages and keep rollout contents out of the usage model.
- [ ] 3.2 Cover multiple admitted homes, duplicate sessions, stale and missing
      data, collection errors, and content exclusion through gather and modal.

## 4. Cached snapshot capability

- [ ] 4.1 Add the read-scoped `usage.snapshot` capability and its control
      projections; resolve remote parity under THE-98.
- [ ] 4.2 Change `thegn usage --json` to read cached state only and include
      explicit freshness/state without credentials or session contents.
- [ ] 4.3 Test scope gating, no gather/provider fetch on reads, privacy, and
      cache invalidation.

## 5. Documentation and gates

- [ ] 5.1 Document actual tab/selection/expansion keys, cached JSON semantics,
      freshness, and private metadata fields in `docs/help/ai-usage.md`.
- [x] 5.2 Reconcile Codex local-source behavior and the tabbed dashboard
      requirements in the OpenSpec proposal, design, and specs.
- [ ] 5.3 Run the regular build, test, macOS, and snapshot gates centrally;
      these remain pending in this lane.
