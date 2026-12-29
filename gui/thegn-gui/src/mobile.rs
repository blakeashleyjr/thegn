//! Native mobile entry points. Platform packaging calls these exported
//! functions after the OS has completed its application bootstrap.

/// Install the process logger. Android can run `android_main` again in a
/// process that already has one, so an installed logger is kept, not a panic.
fn init_logging() {
    let env = env_logger::Env::default().default_filter_or("info");
    if let Err(error) = env_logger::Builder::from_env(env).try_init() {
        log::debug!("keeping the installed logger: {error}");
    }
}

/// Run the shell for one activity, then end the process with that activity.
///
/// winit 0.30 allows one event loop per process, so a second activity in this
/// process could never open a window. Ending the process makes Android start
/// a new one for the next activity.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: winit::platform::android::activity::AndroidApp) {
    init_logging();
    let Some(activity) = android::Activity::new(&app) else {
        // Returning makes the activity glue finish the activity.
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
    if !activity.is_destroyed() {
        // The shell quit on its own: close the activity before the process.
        activity.finish();
        android::wait_for_destroy(&app);
    }
    // SAFETY: `_exit` takes no pointers and does not return. Unlike `exit` it
    // skips C++ destructors, which would race Android's still-running threads.
    unsafe { libc::_exit(0) }
}

#[cfg(target_os = "android")]
mod android {
    use std::ffi::{CStr, c_void};
    use std::ptr;

    use winit::platform::android::activity::ndk_sys::ANativeActivity;
    use winit::platform::android::activity::{AndroidApp, MainEvent, PollEvent};

    /// The few JNI calls the entry point needs on its `android.app.Activity`.
    /// Holds a thread's JNI environment, so it stays on `android_main`'s thread.
    pub(super) struct Activity {
        /// Only `vm`, `env` and `clazz` (the activity object) are set. The
        /// struct supplies the JNI types, which winit does not re-export.
        jni: ANativeActivity,
        /// Keeps the global reference behind `clazz` alive.
        _app: AndroidApp,
        is_destroyed: *mut c_void,
        finish: *mut c_void,
    }

    impl Activity {
        /// `None` when the JNI environment or a method is unavailable.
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
            let finish = method(&jni, c"finish", c"()V")?;
            Some(Self {
                jni,
                _app: app.clone(),
                is_destroyed,
                finish,
            })
        }

        /// Whether Android has destroyed the activity. It sets this before
        /// `onDestroy`, so it holds by the time the destroy event is polled.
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

        /// Ask Android to close the activity.
        pub(super) fn finish(&self) {
            let env = self.jni.env;
            // SAFETY: as in `is_destroyed`, for a method returning `V`.
            unsafe {
                if let Some(call) = (**env).CallVoidMethodA {
                    call(env, self.jni.clazz, self.finish.cast(), ptr::null());
                }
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

    /// Handle events until the activity's destroy event arrives. Android's UI
    /// thread waits for the window and input teardown to be acknowledged, so
    /// they have to be polled rather than slept through.
    pub(super) fn wait_for_destroy(app: &AndroidApp) {
        let mut destroyed = false;
        while !destroyed {
            app.poll_events(None, |event| {
                destroyed |= matches!(event, PollEvent::Main(MainEvent::Destroy));
            });
        }
    }
}

#[cfg(target_os = "ios")]
#[unsafe(no_mangle)]
pub extern "C" fn start_winit_app() {
    init_logging();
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
    #[test]
    fn a_second_entry_in_one_process_keeps_the_installed_logger() {
        super::init_logging();
        super::init_logging();
    }

    #[test]
    fn the_manifest_handles_split_screen_and_density_changes_in_place() {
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
        ] {
            assert!(handled.contains(&change), "{change} recreates the activity");
        }
    }
}
