# Configure SSH build hosts from the CLI

`env create` and `host add` need first-class port, jump-host, and transport
options so SSH build hosts can be configured without hand-editing TOML. Seed
failures must preserve a bounded and sanitized SSH diagnostic through CLI error
rendering, and multiplexing must not reuse a destination socket across jump
routes.
