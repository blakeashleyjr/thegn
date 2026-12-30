//! Native mobile entry points. Platform packaging calls these exported
//! functions after the OS has completed its application bootstrap.

#[cfg(any(target_os = "android", test))]
use std::sync::atomic::{AtomicBool, Ordering};

/// Install the process logger. Android can run `android_main` again in a
/// process that already has one, so an installed logger is kept, not a panic.
#[cfg(any(target_os = "android", test))]
fn init_logging() {
    let env = env_logger::Env::default().default_filter_or("info");
    if let Err(error) = env_logger::Builder::from_env(env).try_init() {
        log::debug!("keeping the installed logger: {error}");
    }
}

/// The `android_main` calls of one process.
///
/// winit 0.30 allows one event loop per process, so only the first entry can
/// run the shell. A later entry needs a new process, but must not take this
/// one away from a shell that is still running.
#[cfg(any(target_os = "android", test))]
struct Entries {
    /// An entry has taken the process's event loop.
    started: AtomicBool,
    /// That entry's shell has stopped.
    ended: AtomicBool,
}

/// What an entry does after `Entries::enter`.
#[cfg(any(target_os = "android", test))]
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Return to the activity glue, so that the activity's destroy completes.
    Return,
    /// End this process, so that Android restarts the activity in a new one.
    RestartProcess,
}

#[cfg(any(target_os = "android", test))]
impl Entries {
    const fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        }
    }

    /// Run `shell` in the first entry. A later entry waits for that shell to
    /// stop, unless its own activity goes first: `own_activity_destroyed`
    /// handles the later entry's events for a moment and reports a destroy.
    fn enter(
        &self,
        shell: impl FnOnce(),
        mut own_activity_destroyed: impl FnMut() -> bool,
    ) -> Next {
        if !self.started.swap(true, Ordering::AcqRel) {
            // Set on unwind too: the activity glue catches a shell panic and
            // keeps the process.
            let _ended = SetOnDrop(&self.ended);
            shell();
            return Next::Return;
        }
        while !self.ended.load(Ordering::Acquire) {
            if own_activity_destroyed() {
                return Next::Return;
            }
        }
        Next::RestartProcess
    }
}

#[cfg(any(target_os = "android", test))]
struct SetOnDrop<'a>(&'a AtomicBool);

#[cfg(any(target_os = "android", test))]
impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Why `drive` stopped.
#[cfg(any(target_os = "android", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The event loop exited with this code.
    Exit(i32),
    /// Android destroyed the activity.
    Destroyed,
}

/// Pump `shell` until its loop exits (`pump` returns a code) or its activity
/// is destroyed. winit 0.30 drops Android's destroy event, so the activity is
/// checked after every pump.
#[cfg(any(target_os = "android", test))]
pub(crate) fn drive<S>(
    shell: &mut S,
    mut pump: impl FnMut(&mut S) -> Option<i32>,
    destroyed: impl Fn(&S) -> bool,
) -> Stop {
    loop {
        if let Some(code) = pump(shell) {
            return Stop::Exit(code);
        }
        if destroyed(shell) {
            return Stop::Destroyed;
        }
    }
}

/// Run the shell for one activity.
///
/// The entry that ran the shell always returns: Android's UI thread waits in
/// `onDestroy` for that, and the glue finishes an activity that is still open.
/// The process is replaced only when a later activity needs an event loop. By
/// then the earlier shell has stopped, and `stateNotNeeded` in the manifest
/// lets Android restart the new activity after its process ends.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: winit::platform::android::activity::AndroidApp) {
    static ENTRIES: Entries = Entries::new();

    init_logging();
    let next = ENTRIES.enter(
        || run_shell(&app),
        || android::poll_for_destroy(&app, std::time::Duration::from_millis(100)),
    );
    if next == Next::RestartProcess {
        log::info!("restarting the process for a new activity");
        // SAFETY: `_exit` takes no pointers and does not return. Unlike `exit`
        // it skips C++ destructors, which would race Android's threads.
        unsafe { libc::_exit(0) }
    }
}

#[cfg(target_os = "android")]
fn run_shell(app: &winit::platform::android::activity::AndroidApp) {
    let Some(activity) = android::Activity::new(app) else {
        log::error!("Android shell failed: the activity's lifecycle methods are unavailable");
        return;
    };
    let options = crate::shell::Options {
        demo: true,
        banner: Some("Demo mode: fake data, no daemon.".into()),
        ..Default::default()
    };
    if let Err(error) = crate::shell::run_android(options, app.clone(), || activity.is_destroyed())
    {
        log::error!("Android shell failed: {error}");
    }
    if activity.is_destroyed() {
        // `isDestroyed` turns true before `onDestroy` tears down the window
        // and input queue, so keep acknowledging events until the destroy
        // event. The limit covers winit having already consumed that event.
        android::poll_for_destroy(app, std::time::Duration::from_millis(250));
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::ffi::{CStr, c_void};
    use std::ptr;
    use std::time::{Duration, Instant};

    use winit::platform::android::activity::ndk_sys::ANativeActivity;
    use winit::platform::android::activity::{AndroidApp, MainEvent, PollEvent};

    /// The JNI call the entry point needs on its `android.app.Activity`.
    /// Holds a thread's JNI environment, so it stays on `android_main`'s thread.
    pub(super) struct Activity {
        /// Only `vm`, `env` and `clazz` (the activity object) are set. The
        /// struct supplies the JNI types, which winit does not re-export.
        jni: ANativeActivity,
        /// Keeps the global reference behind `clazz` alive.
        _app: AndroidApp,
        is_destroyed: *mut c_void,
    }

    impl Activity {
        /// `None` when the JNI environment or the method is unavailable.
        pub(super) fn new(app: &AndroidApp) -> Option<Self> {
            // SAFETY: the struct holds raw pointers and integers only, for
            // which all-zero bytes are valid.
            let mut jni: ANativeActivity = unsafe { std::mem::zeroed() };
            jni.vm = app.vm_as_ptr().cast();
            jni.clazz = app.activity_as_ptr().cast();
            let mut env: *mut c_void = ptr::null_mut();
            // SAFETY: `vm` is the process's live JavaVM. This thread is
            // already attached, so the call only fetches its environment.
            let status =
                unsafe { ((**jni.vm).AttachCurrentThread?)(jni.vm, &mut env, ptr::null_mut()) };
            if status != 0 || env.is_null() {
                return None;
            }
            jni.env = env.cast();
            let is_destroyed = method(&jni, c"isDestroyed", c"()Z")?;
            Some(Self {
                jni,
                _app: app.clone(),
                is_destroyed,
            })
        }

        /// Whether Android is destroying the activity. It sets this before
        /// `onDestroy`, so the native teardown may still be under way.
        pub(super) fn is_destroyed(&self) -> bool {
            let env = self.jni.env;
            // SAFETY: `env` belongs to this thread, `clazz` is a live global
            // reference, and the method takes no arguments and returns `Z`.
            unsafe {
                (**env).CallBooleanMethodA.is_some_and(|call| {
                    call(env, self.jni.clazz, self.is_destroyed.cast(), ptr::null()) != 0
                })
            }
        }
    }

    /// Look up a method on the activity's class.
    fn method(jni: &ANativeActivity, name: &CStr, signature: &CStr) -> Option<*mut c_void> {
        let env = jni.env;
        // SAFETY: `env` belongs to this thread, `clazz` is a live reference
        // and both strings are NUL-terminated. The ID outlives the local class
        // reference because the activity keeps its class loaded.
        unsafe {
            let class = ((**env).GetObjectClass?)(env, jni.clazz);
            let id = ((**env).GetMethodID?)(env, class, name.as_ptr(), signature.as_ptr());
            if id.is_null() {
                // A failed lookup leaves a Java exception pending.
                ((**env).ExceptionClear?)(env);
            }
            ((**env).DeleteLocalRef?)(env, class);
            (!id.is_null()).then_some(id.cast())
        }
    }

    /// Handle events for up to `limit` and report whether the activity's
    /// destroy event arrived. Android's UI thread waits for the window and
    /// input teardown to be acknowledged, so they have to be polled rather
    /// than slept through.
    pub(super) fn poll_for_destroy(app: &AndroidApp, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut destroyed = false;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            app.poll_events(Some(left), |event| {
                destroyed |= matches!(event, PollEvent::Main(MainEvent::Destroy));
            });
            if destroyed || left.is_zero() {
                return destroyed;
            }
        }
    }
}

#[cfg(target_os = "ios")]
#[unsafe(no_mangle)]
pub extern "C" fn start_winit_app() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let options = crate::shell::Options {
        demo: true,
        banner: Some("Demo mode: fake data, no daemon.".into()),
        ..Default::default()
    };
    if let Err(error) = crate::shell::run(options) {
        log::error!("iOS shell failed: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::{Entries, Next, Stop, drive};

    /// A shell whose activity Android destroys after three pumps.
    fn shell_until_destroyed() {
        let mut pumps = 0;
        let stop = drive(
            &mut pumps,
            |pumps| {
                *pumps += 1;
                assert!(*pumps <= 3, "the shell outlived its activity");
                None
            },
            |pumps| *pumps == 3,
        );
        assert_eq!(stop, Stop::Destroyed);
    }

    #[test]
    fn leaving_and_reopening_five_times_always_reaches_a_running_shell() {
        let shells = Cell::new(0);
        let run = || {
            shells.set(shells.get() + 1);
            shell_until_destroyed();
        };
        let mut process = Entries::new();
        // The entry returns, so Android's destroy can complete.
        assert_eq!(process.enter(run, || false), Next::Return);
        for reopened in 1..=5 {
            // The kept process has no event loop left to give.
            let next = process.enter(|| panic!("second event loop"), || false);
            assert_eq!(next, Next::RestartProcess);
            process = Entries::new();
            assert_eq!(process.enter(run, || false), Next::Return);
            assert_eq!(shells.get(), reopened + 1);
        }
    }

    #[test]
    fn an_overlapping_entry_never_ends_the_running_shell() {
        let process = Entries::new();
        let polls = Cell::new(0);
        let first = process.enter(
            || {
                // The second activity closes while the first still runs.
                let second = process.enter(
                    || panic!("second event loop"),
                    || {
                        polls.set(polls.get() + 1);
                        polls.get() == 3
                    },
                );
                assert_eq!(second, Next::Return);
            },
            || false,
        );
        assert_eq!(first, Next::Return);
        assert_eq!(polls.get(), 3);
    }

    #[test]
    fn a_panicked_shell_does_not_strand_the_next_activity() {
        let process = Entries::new();
        let first = std::panic::AssertUnwindSafe(|| process.enter(|| panic!("shell"), || false));
        assert!(std::panic::catch_unwind(first).is_err());
        let next = process.enter(|| panic!("second event loop"), || true);
        assert_eq!(next, Next::RestartProcess);
    }

    #[test]
    fn a_shell_that_quits_reports_its_exit_code() {
        assert_eq!(drive(&mut 0, |_| Some(7), |_| true), Stop::Exit(7));
    }

    #[test]
    fn a_second_entry_in_one_process_keeps_the_installed_logger() {
        super::init_logging();
        super::init_logging();
    }

    #[test]
    fn the_manifest_allows_one_activity_and_restarts_it_without_saved_state() {
        let manifest = include_str!("../../platform/android/app/src/main/AndroidManifest.xml");
        assert!(manifest.contains("android:launchMode=\"singleTask\""));
        assert!(manifest.contains("android:stateNotNeeded=\"true\""));
    }

    /// The inset listener needs its class packaged and the library loaded
    /// through Java; without either Android never delivers an inset.
    #[test]
    fn the_manifest_starts_the_activity_that_reports_insets() {
        let manifest = include_str!("../../platform/android/app/src/main/AndroidManifest.xml");
        assert!(manifest.contains("android:name=\".ThegnActivity\""));
        assert!(!manifest.contains("android:hasCode=\"false\""));
        assert!(manifest.contains("android:value=\"thegn_gui\""));
        let activity = include_str!(
            "../../platform/android/app/src/main/java/dev/thegn/mobile/ThegnActivity.java"
        );
        assert!(activity.contains("System.loadLibrary(\"thegn_gui\")"));
        assert!(activity.contains("setOnApplyWindowInsetsListener"));
    }

    #[test]
    fn the_manifest_handles_configuration_changes_in_place() {
        let manifest = include_str!("../../platform/android/app/src/main/AndroidManifest.xml");
        let handled: Vec<&str> = manifest
            .split_once("android:configChanges=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value.split('|').collect())
            .expect("the activity declares configChanges");
        for change in [
            "orientation",
            "screenSize",
            "smallestScreenSize",
            "screenLayout",
            "density",
            "fontScale",
            "fontWeightAdjustment",
            "locale",
            "layoutDirection",
        ] {
            assert!(handled.contains(&change), "{change} recreates the activity");
        }
    }
}
