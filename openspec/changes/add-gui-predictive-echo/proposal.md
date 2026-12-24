# Add predictive local echo to the graphical client

## Why

Remote panes can take hundreds of milliseconds to echo typed input. The TUI
already predicts printable input after authoritative echo confirms the prompt
and measured latency exceeds its floor; the graphical client should share those
gates and model.

## Scope

Move the pure predictor into `thegn-ui-core`, retain the host module path through
a re-export, and render a dimmed ASCII prediction overlay in the GUI until
authoritative output reconciles it. Full-screen applications and no-echo prompts
remain ineligible.
