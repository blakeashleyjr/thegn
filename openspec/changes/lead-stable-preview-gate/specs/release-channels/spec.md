# Release channels

## MODIFIED Requirements

### Requirement: Experimental CLI verbs are refused in the stable channel

thegn SHALL refuse experimental CLI verbs in the stable channel with a clear error naming the feature
and how to enable it, rather than silently doing nothing. The `lead` verb is not refused by the
channel gate: `thegn lead login` SHALL refuse unless the Lead is enabled for the effective config
(the dev channel, or the stable channel with `[lead] preview = true`), and `thegn lead pause`,
`thegn lead resume` and `thegn lead status` MUST run in every channel. The `proxy`, `agent` and
`kaneo` verbs are not channel-gated. Verbs gated on a graduated feature — `host`, `placement`, and,
when built with the `iroh` feature, `serve --iroh-direct` and `pair direct` (remote offload,
THE-2633) — MUST run in both channels.

#### Scenario: Lead login on stable with the preview set up

- **WHEN** the user runs `thegn lead login` in the stable channel with `[lead] preview = true`
- **THEN** the command runs

#### Scenario: Lead login on stable without the preview

- **WHEN** the user runs `thegn lead login` in the stable channel without `[lead] preview = true`
- **THEN** the command exits with the not-configured error

#### Scenario: Lead kill switch on stable

- **WHEN** the user runs `thegn lead pause` in the stable channel
- **THEN** the command runs
