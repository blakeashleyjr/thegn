# Plugin API — localization delta

## ADDED Requirements

### Requirement: API 0.6 plugin-visible strings are plugin-localized plain text

API 0.6 SHALL treat plugin labels, views, actions, provider errors, and
notifications as plain text selected and localized by the plugin. The host
MUST render these string values without looking them up in the host catalog;
there is no locale negotiation or host-side translation fallback in API 0.6.
Plugins SHOULD provide readable default-language text when their own locale
has no translation, and MUST NOT mutate the host's Fluent resources. Existing
surface-specific byte, cell-width, and sanitization limits continue to apply.
Locale-keyed bundles are not part of API 0.6; adding them requires a new
negotiated API version with namespaced keys, default-text fallback, bounded
bundle size, and compatibility behavior for older hosts.

#### Scenario: Plugin text is preserved by a host projection

- **WHEN** an API 0.6 plugin supplies a translated worktree field value
- **THEN** the host projection preserves that value as literal text and does
  not substitute a host-catalog message

#### Scenario: Plugin has no translation for its own locale

- **WHEN** a plugin cannot localize a string for its own locale
- **THEN** the plugin supplies its readable default-language text and the host
  renders it subject only to the surface's normal layout budget

#### Scenario: Plugin text safety remains surface-specific

- **WHEN** plugin text reaches a surface with a defined sanitizer or size limit
- **THEN** the host applies that existing surface rule before rendering it
