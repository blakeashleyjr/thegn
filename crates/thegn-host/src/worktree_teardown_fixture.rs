//! Observe/refuse entry to explicit runtime teardown for one owned test path.
//! Automatic cleanup must never reach this ambient-resource boundary.
use std::{cell::Cell, cell::RefCell, path::Path, path::PathBuf, rc::Rc};

type Observation = (PathBuf, Rc<Cell<usize>>);
thread_local! {
    static OBSERVATION: RefCell<Option<Observation>> = const { RefCell::new(None) };
}

type ProviderOverride = (
    PathBuf,
    Result<(), String>,
    Result<(Vec<String>, bool), String>,
    Result<crate::agent_teardown::Teardown, String>,
    Rc<Cell<usize>>,
);
thread_local! {
    static PROVIDER_OVERRIDE: RefCell<Option<ProviderOverride>> = const { RefCell::new(None) };
}

thread_local! {
    static DESTROY_HOOK: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

pub(crate) struct ProviderTeardownOverride {
    previous: Option<ProviderOverride>,
    calls: Rc<Cell<usize>>,
}

impl ProviderTeardownOverride {
    pub(crate) fn install(
        path: &Path,
        sync: Result<(), String>,
        pull_guard: Result<(Vec<String>, bool), String>,
        destroy: Result<crate::agent_teardown::Teardown, String>,
    ) -> Self {
        let calls = Rc::new(Cell::new(0));
        let previous = PROVIDER_OVERRIDE.with(|slot| {
            slot.replace(Some((
                path.into(),
                sync,
                pull_guard,
                destroy,
                calls.clone(),
            )))
        });
        Self { previous, calls }
    }

    /// Run `hook` at the point where the provider destroy would start.
    pub(crate) fn on_destroy(&self, hook: impl Fn() + 'static) {
        DESTROY_HOOK.with(|slot| {
            slot.replace(Some(Rc::new(hook)));
        });
    }

    pub(crate) fn destroy_calls(&self) -> usize {
        self.calls.get()
    }
}

impl Drop for ProviderTeardownOverride {
    fn drop(&mut self) {
        DESTROY_HOOK.with(|slot| {
            slot.replace(None);
        });
        PROVIDER_OVERRIDE.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

pub(super) fn run_destroy_hook() {
    let hook = DESTROY_HOOK.with(|slot| slot.borrow().clone());
    if let Some(hook) = hook {
        hook();
    }
}

/// A fixture's provider sync result, pull guard, destroy result and destroy
/// call counter for one worktree path.
pub(crate) type ProviderTeardownFixture = (
    Result<(), String>,
    Result<(Vec<String>, bool), String>,
    Result<crate::agent_teardown::Teardown, String>,
    Rc<Cell<usize>>,
);

pub(crate) fn provider_teardown_override(path: &str) -> Option<ProviderTeardownFixture> {
    PROVIDER_OVERRIDE.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|(expected, sync, guard, destroy, calls)| {
                (expected == Path::new(path))
                    .then(|| (sync.clone(), guard.clone(), destroy.clone(), calls.clone()))
            })
    })
}

pub(crate) struct RuntimeTeardownObservation {
    previous: Option<Observation>,
    calls: Rc<Cell<usize>>,
}
impl RuntimeTeardownObservation {
    pub(crate) fn install(path: &Path) -> Self {
        let calls = Rc::new(Cell::new(0));
        let previous = OBSERVATION.with(|slot| slot.replace(Some((path.into(), calls.clone()))));
        Self { previous, calls }
    }
    pub(crate) fn calls(&self) -> usize {
        self.calls.get()
    }
}
impl Drop for RuntimeTeardownObservation {
    fn drop(&mut self) {
        OBSERVATION.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

pub(super) fn refuse_observed_path(path: &Path) -> Result<(), String> {
    OBSERVATION.with(|slot| {
        if let Some((expected, calls)) = slot.borrow().as_ref()
            && expected == path
        {
            calls.set(calls.get() + 1);
            return Err("private fixture refused explicit runtime teardown".into());
        }
        Ok(())
    })
}
