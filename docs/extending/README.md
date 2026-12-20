# Extending thegn

One recipe per surface. Each ends with **the gate**: the test or lint that
fails if you skip a step, so "did I forget something?" has a mechanical
answer. Architecture context: [`../ARCHITECTURE.md`](../ARCHITECTURE.md).

| I want to add…                                         | Recipe                                                       |
| ------------------------------------------------------ | ------------------------------------------------------------ |
| a config key                                           | [config-key.md](config-key.md)                               |
| an action (keybind / palette row)                      | [action.md](action.md)                                       |
| a help page                                            | [help-page.md](help-page.md)                                 |
| a theme preset                                         | [theme.md](theme.md)                                         |
| a CLI subcommand                                       | [cli-subcommand.md](cli-subcommand.md)                       |
| a completion value source (`<TAB>` on an argument)     | [completion-source.md](completion-source.md)                 |
| a provider (forge / CI / tracker / …)                  | [provider-impl.md](provider-impl.md)                         |
| a remote sandbox provider                              | [remote-provider.md](remote-provider.md)                     |
| qualify the end-to-end Sprites lane                    | [sprites-live-verification.md](sprites-live-verification.md) |
| an agent-only cloud worker provider                    | [worker-provider.md](worker-provider.md)                     |
| an issue tracker provider                              | [tracker-provider.md](tracker-provider.md)                   |
| a calendar command plugin                              | [calendar-plugin.md](calendar-plugin.md)                     |
| a plugin (out of process, or a plugin-backed provider) | [plugin.md](plugin.md)                                       |
| a resident plugin app tab                              | [plugin-apps.md](plugin-apps.md)                             |
| a resident sidebar row field                           | [row-field.md](row-field.md)                                 |
| a host capability (API / MCP / plugin verb)            | [capability.md](capability.md)                               |
| a coding-agent harness (Claude Code / Codex / …)       | [harness.md](harness.md)                                     |
| an IDE integration (the inbound boundary)              | [ide-integration.md](ide-integration.md)                     |

New to plugins? Start with [plugin-hello-world.md](plugin-hello-world.md), a
step-by-step first plugin, then [plugin.md](plugin.md) and
[plugin-apps.md](plugin-apps.md).
