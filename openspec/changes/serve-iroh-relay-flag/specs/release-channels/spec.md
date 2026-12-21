## MODIFIED Requirements

### Requirement: Experimental CLI verbs are refused in the stable channel

Thegn SHALL refuse the experimental `lead` verb in the stable channel with a
clear error naming the feature and how to enable it (the dev build or
`THEGN_CHANNEL=dev`), rather than silently doing nothing. In the `dev` channel
the verb MUST run normally. The `proxy`, `agent` and `kaneo` verbs are not
channel-gated. Verbs gated on graduated features — `host`, `placement`, and,
when built with the `iroh` feature, `serve --iroh-direct` and `pair direct`
(remote offload, THE-2633) — MUST run in both channels. The relay listener flag
`serve --iroh-relay` MUST run only in the dev channel until M-POL-15 graduates
it, even though the broader Remote feature is stable.

#### Scenario: A gated verb in the stable build

- **WHEN** the user runs `thegn lead` or `thegn serve --iroh-relay` in the
  stable channel
- **THEN** the command exits with an error explaining that it is a dev-channel
  feature and how to enable it
