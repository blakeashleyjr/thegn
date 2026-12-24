# Honour an explicit `model_credentials = "none"` on every provider

Only Vercel and Sprites acted on `model_credentials`. A Fly, VPS, machine0,
Daytona or custom provider env that set `none` still received host model API
keys and agent login files (THE-4103).

An explicit `none` now withholds both on every provider. An unset key keeps the
existing behaviour, because `none` is also the default and existing envs must not
lose their credentials. Config validation still refuses `upload`, `proxy` and
`inject` on these providers; its message now says what `none` does.
