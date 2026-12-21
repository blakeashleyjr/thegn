# Qualify compatible provider operations and routing constraints

THE-2292 tracks operation-level qualification for compatible cloud providers,
local runtimes and explicitly enrolled iroh hosts. The gateway must consume the
same versioned evidence when it advertises and admits an operation. A shared
wire adapter alone does not qualify Responses or embeddings.

The delivery includes approved-endpoint discovery with an explicit authorization
step, bounded OpenAI-compatible embeddings dispatch and response validation,
trusted OpenRouter ultimate-provider/region/retention constraints applied before
every attempt, and independent per-lane context routing coverage. Unknown or
unverifiable evidence leaves existing configured routes unchanged. Balance
alerts remain advisory and outside eligibility and hard-budget decisions.

The Azure qualification row is scoped to the fixture deployment
`fixture-deployment` and Azure REST API version `2024-10-21`; it does not claim
account, region, model-family or retention qualification.
