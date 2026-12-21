//! Thread quality-of-service — how the OS scheduler is told what a thread is
//! *for*.
//!
//! macOS and Linux act on this, with platform-specific scheduler hints. On
//! macOS, QoS is an input to scheduling policy; it does not promise a core type
//! or placement. A process that says nothing leaves its threads at their
//! defaults, so background work and the render loop have no declared priority
//! distinction.
//!
//! thegn is unusually exposed to this: it is a compositor whose whole
//! performance story is "~0% idle", with ~100 `thread::spawn`/`spawn_blocking`
//! sites in this crate alone. The render/input loop must stay at the default
//! (interactive) class; everything off the loop is, by construction, work the
//! user is not blocking on.
//!
//! Deliberately a **thread-self** call rather than a spawn-time attribute:
//! `pthread_set_qos_class_self_np` is the only supported way to set this (macOS
//! exposes no "set another thread's QoS"), and tokio's blocking pool hands us
//! threads we did not spawn. So each worker declares its own class on entry.
//!
//! Linux applies per-thread nice and best-effort I/O priority to dedicated
//! threads. Those values are inherited by threads and child processes created
//! afterwards, and an unprivileged thread cannot undo a nice increase. Runtime
//! pool threads are therefore left alone. macOS uses its reversible thread QoS
//! API; Windows and other platforms remain no-ops.

/// What a thread is for, in scheduler terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Qos {
    /// Work the user is actively waiting on: the render/input loop. The default
    /// class — set explicitly only to *restore* it.
    Interactive,
    /// Work the user started and will notice the result of, but is not blocked
    /// on: model hydration, a git fan-out behind a visible panel, a pane spawn.
    Utility,
    /// Housekeeping the user never asked for and would not miss: the metrics
    /// sampler, fs-watch registration, cache cleanup, orphan GC.
    Background,
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Qos;

    // From <sys/qos.h>. Not in the `libc` crate's darwin bindings, so the values
    // are spelled out; they are ABI-stable (a public, versioned system header).
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    const QOS_CLASS_USER_INITIATED: u32 = 0x19;
    pub(super) const QOS_CLASS_DEFAULT: u32 = 0x15;
    const QOS_CLASS_UTILITY: u32 = 0x11;
    const QOS_CLASS_BACKGROUND: u32 = 0x09;
    const QOS_CLASS_UNSPECIFIED: u32 = 0x00;

    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(
            qos_class: u32,
            relative_priority: std::os::raw::c_int,
        ) -> std::os::raw::c_int;
        fn pthread_get_qos_class_np(
            thread: libc::pthread_t,
            qos_class: *mut u32,
            relative_priority: *mut std::os::raw::c_int,
        ) -> std::os::raw::c_int;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct State {
        pub(super) class: u32,
        pub(super) relative_priority: std::os::raw::c_int,
    }

    impl State {
        pub(super) fn restorable(self) -> bool {
            matches!(
                self.class,
                QOS_CLASS_USER_INTERACTIVE
                    | QOS_CLASS_USER_INITIATED
                    | QOS_CLASS_DEFAULT
                    | QOS_CLASS_UTILITY
                    | QOS_CLASS_BACKGROUND
            )
        }
    }

    /// The calling thread's current class, as one of ours. `None` for a class we
    /// never set (e.g. `QOS_CLASS_UNSPECIFIED` on a workqueue thread).
    #[cfg(test)]
    pub(super) fn current() -> Option<Qos> {
        match current_state()?.class {
            QOS_CLASS_USER_INTERACTIVE => Some(Qos::Interactive),
            QOS_CLASS_UTILITY => Some(Qos::Utility),
            QOS_CLASS_BACKGROUND => Some(Qos::Background),
            _ => None,
        }
    }

    pub(super) fn current_state() -> Option<State> {
        let mut class = QOS_CLASS_UNSPECIFIED;
        let mut relative_priority = 0;
        // SAFETY: pthread_self returns this live thread; both output pointers
        // refer to initialized stack values for the duration of the call.
        let result = unsafe {
            pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative_priority)
        };
        (result == 0).then_some(State {
            class,
            relative_priority,
        })
    }

    pub(super) fn apply(qos: Qos) {
        let class = match qos {
            Qos::Interactive => QOS_CLASS_USER_INTERACTIVE,
            Qos::Utility => QOS_CLASS_UTILITY,
            Qos::Background => QOS_CLASS_BACKGROUND,
        };
        // SAFETY: a libSystem call taking two scalars and affecting only the
        // CALLING thread. `relative_priority` must be <= 0; 0 is the default.
        // Failure (EPERM on a thread with a workqueue-managed class) is a
        // best-effort no-op — scheduling is a hint, never a correctness input.
        unsafe {
            pthread_set_qos_class_self_np(class, 0);
        }
    }

    pub(super) fn restore(state: State) {
        // SAFETY: class and priority were returned by pthread_get_qos_class_np
        // and were checked as setter-supported before this guard was created.
        unsafe {
            pthread_set_qos_class_self_np(state.class, state.relative_priority);
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxSched {
    nice_offset: i32,
    io_be_level: Option<u8>,
}

#[cfg(any(test, target_os = "linux"))]
fn linux_sched(qos: Qos) -> LinuxSched {
    match qos {
        Qos::Interactive => LinuxSched {
            nice_offset: 0,
            io_be_level: None,
        },
        Qos::Utility => LinuxSched {
            nice_offset: 5,
            io_be_level: None,
        },
        Qos::Background => LinuxSched {
            nice_offset: 10,
            io_be_level: Some(7),
        },
    }
}

#[cfg(any(test, target_os = "linux"))]
fn target_nice(baseline: i32, current: i32, qos: Qos) -> Option<i32> {
    let target = baseline
        .saturating_add(linux_sched(qos).nice_offset)
        .clamp(-20, 19);
    (target > current).then_some(target)
}

#[cfg(any(test, target_os = "linux"))]
const POOLED_RUNTIME_THREAD_NAME: &str = "thegn-rt";

#[cfg(any(test, target_os = "linux"))]
fn is_pooled_thread(name: Option<&str>) -> bool {
    name.is_some_and(|name| {
        name == POOLED_RUNTIME_THREAD_NAME || name.starts_with("tokio-runtime-worker")
    })
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{Qos, is_pooled_thread, linux_sched, target_nice};
    use std::io;

    pub(super) fn priority(who: libc::id_t) -> Option<i32> {
        // SAFETY: `__errno_location` returns this thread's errno slot.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: getpriority reads the specified Linux thread's scheduling
        // priority; `who` is either this process's pid or a gettid result.
        let value = unsafe { libc::getpriority(libc::PRIO_PROCESS, who) };
        // SAFETY: the errno pointer is valid for this thread.
        let error = unsafe { *libc::__errno_location() };
        if value == -1 && error != 0 {
            tracing::debug!(target: "thegn::qos", %error, "could not read Linux thread nice value");
            None
        } else {
            Some(value)
        }
    }

    pub(super) fn apply(qos: Qos) {
        if is_pooled_thread(std::thread::current().name()) {
            return;
        }

        // SAFETY: gettid takes no arguments and returns the calling thread ID.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        if tid < 0 {
            let error = io::Error::last_os_error();
            tracing::debug!(target: "thegn::qos", %error, "could not read Linux thread id");
            return;
        }
        let Some(baseline) = priority(std::process::id()) else {
            return;
        };
        let Some(current) = priority(tid as libc::id_t) else {
            return;
        };

        if let Some(target) = target_nice(baseline, current, qos) {
            // SAFETY: setpriority applies a valid nice value to the calling
            // Linux thread identified by its tid.
            let result =
                unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, target) };
            if result != 0 {
                let error = io::Error::last_os_error();
                tracing::debug!(target: "thegn::qos", %error, target, "could not raise Linux thread nice value");
            }
        }

        if let Some(level) = linux_sched(qos).io_be_level {
            // Linux does not expose these ioprio constants through libc.
            const IOPRIO_WHO_PROCESS: libc::c_int = 1;
            const IOPRIO_CLASS_BE: libc::c_int = 2;
            const IOPRIO_CLASS_SHIFT: u32 = 13;
            let ioprio = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | i32::from(level);
            // SAFETY: syscall uses Linux's ioprio_set ABI, targeting only this
            // thread (IOPRIO_WHO_PROCESS with its tid).
            let result =
                unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, ioprio) };
            if result != 0 {
                let error = io::Error::last_os_error();
                tracing::debug!(target: "thegn::qos", %error, "could not set Linux thread I/O priority");
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    use super::Qos;
    pub(super) fn apply(_qos: Qos) {}
}

/// Declare what the **calling** thread is for. Best-effort and idempotent; call
/// it as the first statement in a worker's body. Linux applies per-thread
/// niceness (and Background I/O priority); new threads and child processes
/// inherit those settings. Nice can only be raised by an unprivileged thread,
/// so Linux leaves pooled runtime threads alone.
///
/// Never call this on the event loop with anything but [`Qos::Interactive`] — a
/// demoted render thread is exactly the frame-latency regression the perf
/// invariants exist to catch.
pub fn set_self(qos: Qos) {
    imp::apply(qos);
}

/// Set a temporary QoS class and restore the prior macOS class and relative
/// priority when this guard drops. Threads whose state cannot be restored are
/// left unchanged; this API is a no-op on platforms without reversible QoS.
pub(crate) fn scoped(_qos: Qos) -> QosGuard {
    #[cfg(target_os = "macos")]
    {
        let Some(previous) = imp::current_state().filter(|state| state.restorable()) else {
            return QosGuard { previous: None };
        };
        set_self(_qos);
        QosGuard {
            previous: Some(previous),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        QosGuard
    }
}

#[cfg(target_os = "macos")]
pub(crate) struct QosGuard {
    previous: Option<imp::State>,
}

#[cfg(not(target_os = "macos"))]
pub(crate) struct QosGuard;

impl Drop for QosGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(previous) = self.previous {
            imp::restore(previous);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_a_class_is_best_effort_on_every_platform() {
        // The contract is "best-effort, never observable as a failure": macOS
        // and Linux make real system calls, unsupported platforms are no-ops.
        // Either way it must not panic. Keep Linux's one-way nice adjustment
        // off the shared test-runner thread.
        std::thread::spawn(|| {
            set_self(Qos::Interactive);
            set_self(Qos::Utility);
            set_self(Qos::Background);
            set_self(Qos::Interactive);
        })
        .join()
        .expect("worker thread must not panic setting its QoS");
    }

    #[test]
    fn scoped_class_restores_the_previous_class() {
        std::thread::spawn(|| {
            set_self(Qos::Utility);
            {
                let _guard = scoped(Qos::Background);
                #[cfg(target_os = "macos")]
                assert_eq!(imp::current(), Some(Qos::Background));
            }
            #[cfg(target_os = "macos")]
            assert_eq!(imp::current(), Some(Qos::Utility));
        })
        .join()
        .expect("worker thread must not panic restoring its QoS");
    }

    #[test]
    fn linux_sched_maps_every_class() {
        assert_eq!(
            linux_sched(Qos::Interactive),
            LinuxSched {
                nice_offset: 0,
                io_be_level: None
            }
        );
        assert_eq!(
            linux_sched(Qos::Utility),
            LinuxSched {
                nice_offset: 5,
                io_be_level: None
            }
        );
        assert_eq!(
            linux_sched(Qos::Background),
            LinuxSched {
                nice_offset: 10,
                io_be_level: Some(7)
            }
        );
    }

    #[test]
    fn target_nice_only_ever_raises() {
        assert_eq!(target_nice(0, 0, Qos::Background), Some(10));
        assert_eq!(target_nice(0, 10, Qos::Utility), None);
        assert_eq!(target_nice(0, 0, Qos::Interactive), None);
        assert_eq!(target_nice(15, 15, Qos::Background), Some(19));
        assert_eq!(target_nice(0, 5, Qos::Background), Some(10));
    }

    #[test]
    fn pooled_runtime_threads_are_recognised() {
        assert!(is_pooled_thread(Some("thegn-rt")));
        assert!(is_pooled_thread(Some("tokio-runtime-worker")));
        assert!(is_pooled_thread(Some("tokio-runtime-worker-2")));
        assert!(!is_pooled_thread(Some("thegn-glyph-scan")));
        assert!(!is_pooled_thread(None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_actually_lowers_a_dedicated_thread() {
        std::thread::Builder::new()
            .name("thegn-qos-test".to_owned())
            .spawn(|| {
                // SAFETY: gettid reads the calling thread's Linux tid.
                let tid = unsafe { libc::syscall(libc::SYS_gettid) };
                assert!(tid >= 0);
                let start = imp::priority(tid as libc::id_t).unwrap();
                // The process ID identifies the main thread, whose nice value
                // is the baseline used by the implementation.
                let baseline = imp::priority(std::process::id()).unwrap();
                // SAFETY: ioprio_get reads this thread's I/O priority.
                let before_ioprio = unsafe { libc::syscall(libc::SYS_ioprio_get, 1, tid) };
                set_self(Qos::Background);
                // SAFETY: ioprio_get reads this thread's I/O priority.
                let after_ioprio = unsafe { libc::syscall(libc::SYS_ioprio_get, 1, tid) };
                let after = imp::priority(tid as libc::id_t).unwrap();
                assert_eq!(
                    after,
                    target_nice(baseline, start, Qos::Background).unwrap_or(start)
                );
                set_self(Qos::Utility);
                assert_eq!(
                    imp::priority(tid as libc::id_t).unwrap(),
                    after,
                    "a later class must not lower nice"
                );

                // A sandbox may allow ioprio_get while denying ioprio_set.
                // Assert the requested value only when the best-effort set
                // changed the value; otherwise the syscall may be unavailable.
                if before_ioprio >= 0 && after_ioprio >= 0 && before_ioprio != after_ioprio {
                    assert_eq!((after_ioprio as i32) & 0x1fff, 7);
                    assert_eq!((after_ioprio as i32) >> 13, 2);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pooled_threads_are_never_demoted() {
        std::thread::Builder::new()
            .name("thegn-rt".to_owned())
            .spawn(|| {
                // SAFETY: gettid reads the calling thread's Linux tid.
                let tid = unsafe { libc::syscall(libc::SYS_gettid) };
                assert!(tid >= 0);
                let before = imp::priority(tid as libc::id_t).unwrap();
                set_self(Qos::Background);
                assert_eq!(imp::priority(tid as libc::id_t), Some(before));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_qos_is_a_noop_on_linux() {
        std::thread::Builder::new()
            .name("thegn-qos-scoped-test".to_owned())
            .spawn(|| {
                // SAFETY: gettid reads the calling thread's Linux tid.
                let tid = unsafe { libc::syscall(libc::SYS_gettid) };
                assert!(tid >= 0);
                let before_nice = imp::priority(tid as libc::id_t).unwrap();
                // SAFETY: ioprio_get reads this thread's I/O priority.
                let before_ioprio = unsafe { libc::syscall(libc::SYS_ioprio_get, 1, tid) };
                {
                    let _guard = scoped(Qos::Background);
                }
                assert_eq!(imp::priority(tid as libc::id_t), Some(before_nice));
                // SAFETY: ioprio_get reads this thread's I/O priority.
                let after_ioprio = unsafe { libc::syscall(libc::SYS_ioprio_get, 1, tid) };
                assert_eq!(after_ioprio, before_ioprio);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Proof the FFI actually lands, not just that it doesn't crash. Without
    /// this the whole module could be a no-op on its one supported platform and
    /// every other test would still pass.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_actually_applies_the_requested_class() {
        // On its own thread: this test must not leave the shared test-runner
        // thread demoted for whatever runs on it next.
        std::thread::spawn(|| {
            for want in [Qos::Background, Qos::Utility, Qos::Interactive] {
                set_self(want);
                assert_eq!(
                    imp::current(),
                    Some(want),
                    "pthread_set_qos_class_self_np did not take effect"
                );
            }
        })
        .join()
        .unwrap();
    }

    /// Tokio reuses blocking-pool threads. Scoped work must restore both the
    /// prior class and relative priority for the next job on that worker.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reused_blocking_thread_restores_default_class_and_relative_priority() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (worker, previous) = tokio::task::spawn_blocking(|| {
                imp::restore(imp::State {
                    class: imp::QOS_CLASS_DEFAULT,
                    relative_priority: -3,
                });
                let previous = imp::current_state().expect("QoS state should be readable");
                assert_eq!(previous.class, imp::QOS_CLASS_DEFAULT);
                assert_eq!(previous.relative_priority, -3);
                {
                    let _guard = scoped(Qos::Utility);
                    assert_eq!(imp::current(), Some(Qos::Utility));
                }
                assert_eq!(imp::current_state(), Some(previous));
                (std::thread::current().id(), previous)
            })
            .await
            .unwrap();
            let (next_worker, next_state) =
                tokio::task::spawn_blocking(|| (std::thread::current().id(), imp::current_state()))
                    .await
                    .unwrap();

            assert_eq!(worker, next_worker, "blocking worker should be reused");
            assert_eq!(next_state, Some(previous));
        });
    }
}
