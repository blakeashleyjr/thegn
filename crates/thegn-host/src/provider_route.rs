//! The provider pane route: how a leaf in a provider-placed worktree opens.
//!
//! Resolving it reads the state database (worktree location, env selection,
//! account bindings, warm-pool sandbox binding), may wait on the keyring for
//! the provider token and can run `ssh-keygen` for a first managed key. None of
//! that may run on the compositor loop, so the spec worker resolves one
//! `ProviderPaneRoute` per leaf beside the launch specs and the loop only
//! schedules the decision it is handed.

use std::collections::HashMap;

use thegn_core::config::Config;

/// The launch decision for one leaf, made off the compositor loop.
pub(crate) enum ProviderPaneRoute {
    /// No native provider route applies: the leaf opens through its resolved
    /// launch spec. Provider halt policy is decided by the spec worker first.
    Bridge,
    /// SSH-over-WSS (`connect = "ssh"`): a local `ssh` client over the provider
    /// proxy. `argv` is the complete command line.
    Ssh {
        argv: Vec<String>,
        /// Native route prepared on the same worker, used only if the local
        /// SSH executable cannot be spawned.
        fallback: Box<ProviderPaneRoute>,
    },
    /// Native provider exec: a CLI-free stream pane inside the sandbox.
    /// `program` labels the pane (the agent's command stem, or `sh`).
    Native {
        shell: Box<crate::agent::NativeShell>,
        program: String,
    },
    /// Native exec during the provider's failure cooldown: used only by a leaf
    /// whose saved session lives in this sandbox. Any other leaf opens through
    /// its launch spec, as with `Bridge`.
    NativeSavedOnly {
        shell: Box<crate::agent::NativeShell>,
        program: String,
    },
    /// The active provider account could not be read: open a plain local shell
    /// and say why, instead of starting a provider pane under the wrong account.
    PlainShell { reason: String },
}

impl ProviderPaneRoute {
    fn from_native(
        attempt: crate::agent::PaneNativeExec,
        program: impl FnOnce() -> String,
    ) -> Self {
        match attempt {
            crate::agent::PaneNativeExec::Ready(shell) => Self::Native {
                shell,
                program: program(),
            },
            crate::agent::PaneNativeExec::Cooling(shell) => Self::NativeSavedOnly {
                shell,
                program: program(),
            },
            crate::agent::PaneNativeExec::AccountReadRefused(reason) => Self::PlainShell { reason },
            crate::agent::PaneNativeExec::Unavailable => Self::Bridge,
        }
    }

    /// The native-exec decision for one leaf: the worktree's remembered agent
    /// when it is a real agent this provider can run, else the login shell.
    fn native(cfg: &Config, worktree: &str, agent: Option<&str>) -> Self {
        let attempt = match agent {
            Some(choice) => match crate::agent::native_agent_exec_for_pane(cfg, worktree, choice) {
                crate::agent::PaneNativeExec::Unavailable => {
                    crate::agent::native_shell_exec_for_pane(cfg, worktree)
                }
                decided => decided,
            },
            None => crate::agent::native_shell_exec_for_pane(cfg, worktree),
        };
        Self::from_native(attempt, || {
            agent
                .and_then(|choice| {
                    cfg.agent_command(choice)
                        .map(|cmd| crate::pane::agent_program_name(cmd, choice))
                })
                .unwrap_or_else(|| "sh".into())
        })
    }
}

/// The per-leaf routes a spec batch carries to the compositor loop. A leaf
/// with no entry takes `ProviderPaneRoute::Bridge`.
#[derive(Default)]
pub(crate) struct ProviderPaneRoutes {
    by_leaf: HashMap<u32, ProviderPaneRoute>,
}

impl ProviderPaneRoutes {
    /// Resolve the route of every leaf in `leaves`. Blocking: call it from the
    /// spec worker, never from the compositor loop.
    ///
    /// `remembered_agent` is the worktree's `worktrees.agent` row; a tool
    /// drawer or the plain shell is not the worktree's agent, so those open
    /// the login shell. A config without a provider env resolves nothing and
    /// opens no database.
    // off-loop: state DB reads, keyring token read and ssh-keygen.
    pub(crate) fn resolve(
        cfg: &Config,
        worktree: &str,
        leaves: &[u32],
        remembered_agent: Option<&str>,
    ) -> Self {
        if leaves.is_empty() || worktree.is_empty() || !crate::agent::provider_envs_configured(cfg)
        {
            return Self::default();
        }
        // `connect = "ssh"` takes precedence over native exec. Its inputs are
        // plain data, so one resolution serves every leaf.
        let ssh = crate::agent::sprite_ssh_connect(cfg, worktree).map(|(key, user, workdir)| {
            let exe = thegn_core::util::self_exe_str();
            crate::agent::sprite_ssh_argv(&exe, worktree, &key, &user, &workdir)
        });
        let agent = remembered_agent.filter(|choice| cfg.tool_command(choice).is_none());
        let by_leaf = leaves
            .iter()
            .map(|leaf| {
                let route = match &ssh {
                    Some(argv) => ProviderPaneRoute::Ssh {
                        argv: argv.clone(),
                        fallback: Box::new(ProviderPaneRoute::native(cfg, worktree, agent)),
                    },
                    // A native shell owns its provider client, so each leaf
                    // resolves its own.
                    None => ProviderPaneRoute::native(cfg, worktree, agent),
                };
                (*leaf, route)
            })
            .collect();
        Self { by_leaf }
    }

    /// `resolve` for a worker's resolved spec batch: the leaves are the
    /// ones the batch has specs for, and the remembered agent is read through
    /// the worker's open state handle when it has one.
    // off-loop: see `resolve`.
    pub(crate) fn resolve_for_specs<E>(
        cfg: &Config,
        worktree: &str,
        specs: &Result<Vec<(u32, crate::agent::LaunchSpec)>, E>,
        db: Option<&thegn_core::db::Db>,
    ) -> Self {
        let Ok(specs) = specs else {
            return Self::default();
        };
        if specs.is_empty() || worktree.is_empty() || !crate::agent::provider_envs_configured(cfg) {
            return Self::default();
        }
        let remembered_agent = match db {
            Some(db) => crate::handlers::provision::remembered_agent_row_in(cfg, worktree, db),
            None => crate::handlers::provision::remembered_agent_row(cfg, worktree),
        };
        let leaves: Vec<u32> = specs.iter().map(|(leaf, _)| *leaf).collect();
        Self::resolve(cfg, worktree, &leaves, remembered_agent.as_deref())
    }

    /// Take `leaf`'s route. Each route is consumed by the one pane it opens.
    pub(crate) fn take(&mut self, leaf: u32) -> ProviderPaneRoute {
        self.by_leaf
            .remove(&leaf)
            .unwrap_or(ProviderPaneRoute::Bridge)
    }

    #[cfg(test)]
    pub(crate) fn with(mut self, leaf: u32, route: ProviderPaneRoute) -> Self {
        self.by_leaf.insert(leaf, route);
        self
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_leaf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_read_refusal_routes_to_a_plain_shell_not_the_bridge() {
        let route = ProviderPaneRoute::from_native(
            crate::agent::PaneNativeExec::AccountReadRefused("database is locked".into()),
            || "claude".into(),
        );
        match route {
            ProviderPaneRoute::PlainShell { reason } => {
                assert!(reason.contains("database is locked"));
            }
            _ => panic!("an account-read refusal must not reach the provider CLI fallback"),
        }
    }

    #[test]
    fn a_leaf_without_a_decision_takes_the_bridge() {
        let mut routes = ProviderPaneRoutes::default().with(
            3,
            ProviderPaneRoute::Ssh {
                argv: vec!["ssh".into()],
                fallback: Box::new(ProviderPaneRoute::Bridge),
            },
        );
        assert!(matches!(routes.take(3), ProviderPaneRoute::Ssh { .. }));
        // Consumed by the pane it opened; an unknown leaf was never routed.
        assert!(matches!(routes.take(3), ProviderPaneRoute::Bridge));
        assert!(matches!(routes.take(8), ProviderPaneRoute::Bridge));
    }
}
